//! HTTP-сервер прокси: прозрачная передача на хост и раздача статики из кеша.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{combinators::BoxBody, BodyExt, Empty, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use percent_encoding::percent_decode_str;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::manifest::{self, AssetManifest, MANIFEST_FILE};
use crate::store::{self, now_ms, Entry, FillGuard, Meta, Writer};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Body = BoxBody<Bytes, BoxError>;
pub type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Body>;

/// Отладочный заголовок: откуда отдан ответ.
pub const X_FC_CACHE: &str = "x-fc-cache";

/// Таймаут проверки свежести: дольше ждать нельзя, отдаём из кеша.
const REVALIDATE_TIMEOUT: Duration = Duration::from_secs(15);
/// Как часто перечитывать манифест хоста.
const MANIFEST_REFRESH: Duration = Duration::from_secs(60);

pub fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|e| match e {}).boxed()
}

pub fn empty() -> Body {
    Empty::<Bytes>::new().map_err(|e| match e {}).boxed()
}

/// Настройки TLS для https-хостов (корневые сертификаты встроены в приложение).
#[allow(deprecated)] // ring без постквантовых алгоритмов: aws-lc не собирается без лишних инструментов
fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("протоколы TLS по умолчанию")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

/// Клиент с пулом keep-alive соединений к хосту (http и https).
pub fn make_client() -> HttpClient {
    let mut c = HttpConnector::new();
    c.set_connect_timeout(Some(Duration::from_secs(5)));
    c.set_nodelay(true);
    c.enforce_http(false);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls_config()).clone())
        .https_or_http()
        .enable_http1()
        .wrap_connector(c);
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        // Node закрывает простаивающее соединение через 5 с — отпускаем раньше.
        .pool_idle_timeout(Duration::from_secs(4))
        .pool_max_idle_per_host(32)
        .build(https)
}

/// Адрес хоста.
#[derive(Debug, Clone)]
pub struct Upstream {
    /// `http://host:port` или `https://host[:port]`
    pub origin: String,
    /// `host:port` — куда открывать TCP-соединение
    pub authority: String,
    /// Значение заголовка Host
    pub host_header: String,
    /// Имя хоста без порта и скобок (для проверки сертификата)
    pub host: String,
    /// Хост по https
    pub tls: bool,
}

pub fn parse_upstream(s: &str) -> anyhow::Result<Upstream> {
    let s = s.trim().trim_end_matches('/');
    let lower = s.to_ascii_lowercase();
    let (tls, rest) = if lower.starts_with("http://") {
        (false, &s["http://".len()..])
    } else if lower.starts_with("https://") {
        (true, &s["https://".len()..])
    } else {
        anyhow::bail!("адрес хоста должен начинаться с http:// или https:// ({s})");
    };
    if rest.is_empty() || rest.contains('/') || rest.contains('?') {
        anyhow::bail!("адрес хоста должен быть без пути: {s}");
    }
    let has_port = match rest.rsplit_once(':') {
        Some((h, p)) => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && !h.is_empty() && (!h.contains(':') || h.ends_with(']')),
        None => false,
    };
    let default_port = if tls { 443 } else { 80 };
    let authority = if has_port { rest.to_string() } else { format!("{rest}:{default_port}") };
    let parsed = authority
        .parse::<hyper::http::uri::Authority>()
        .map_err(|e| anyhow::anyhow!("неверный адрес хоста {s}: {e}"))?;
    let host = parsed.host().trim_start_matches('[').trim_end_matches(']').to_string();
    if !tls {
        // Как раньше: http://host:port, Host с портом.
        return Ok(Upstream { origin: format!("http://{authority}"), host_header: authority.clone(), authority, host, tls });
    }
    let host_header = if parsed.port_u16() == Some(443) { parsed.host().to_string() } else { authority.clone() };
    Ok(Upstream { origin: format!("https://{host_header}"), host_header, authority, host, tls })
}

/// Атомарные счётчики.
#[derive(Default)]
pub struct Stats {
    pub hits: AtomicU64,
    pub revalidated: AtomicU64,
    pub misses: AtomicU64,
    pub passthrough: AtomicU64,
    pub stale_on_error: AtomicU64,
    pub bytes_from_cache: AtomicU64,
    pub bytes_from_upstream: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> crate::ProxyStats {
        crate::ProxyStats {
            hits: self.hits.load(Relaxed),
            revalidated: self.revalidated.load(Relaxed),
            misses: self.misses.load(Relaxed),
            passthrough: self.passthrough.load(Relaxed),
            stale_on_error: self.stale_on_error.load(Relaxed),
            bytes_from_cache: self.bytes_from_cache.load(Relaxed),
            bytes_from_upstream: self.bytes_from_upstream.load(Relaxed),
        }
    }
}

fn inc(c: &AtomicU64) {
    c.fetch_add(1, Relaxed);
}

/// Запись манифеста в памяти прокси: ожидаемый ETag и (если есть) путь к сжатой копии.
#[derive(Debug, Clone)]
pub struct ManifestTarget {
    pub etag: String,
    /// Закодированный URL-путь с «/» к сжатой копии на хосте (например `/fc-media-opt/.../song.mp3.ogg`).
    pub upstream_raw: Option<String>,
}

/// Общее состояние прокси.
pub struct Shared {
    pub up: Upstream,
    pub local_origin: String,
    pub cache_dir: PathBuf,
    pub revalidate_ms: u64,
    pub client: HttpClient,
    /// Декодированный путь с «/» → цель по манифесту хоста.
    pub manifest: RwLock<HashMap<String, ManifestTarget>>,
    pub stats: Stats,
    pub cancel: CancellationToken,
}

impl Shared {
    fn manifest_target(&self, decoded: &str) -> Option<ManifestTarget> {
        self.manifest.read().unwrap().get(decoded).cloned()
    }

    /// Можно ли отдать файл без запроса к хосту.
    fn is_fresh(&self, decoded: &str, meta: &Meta) -> bool {
        if let Some(t) = self.manifest.read().unwrap().get(decoded) {
            // Манифест знает файл: верим только ему.
            return meta.etag.as_deref() == Some(t.etag.as_str());
        }
        now_ms().saturating_sub(meta.validated_at) < self.revalidate_ms
    }
}

/// Скачать манифест хоста. `Ok(None)` — манифеста нет (404).
pub async fn fetch_manifest(client: &HttpClient, up: &Upstream) -> Result<Option<AssetManifest>, BoxError> {
    let req = Request::get(format!("{}/{}", up.origin, MANIFEST_FILE))
        .header(header::HOST, up.host_header.as_str())
        .body(empty())?;
    let resp = tokio::time::timeout(Duration::from_secs(10), client.request(req))
        .await
        .map_err(|_| "таймаут запроса манифеста")??;
    match resp.status() {
        StatusCode::NOT_FOUND => Ok(None),
        StatusCode::OK => {
            let data = tokio::time::timeout(Duration::from_secs(60), resp.into_body().collect())
                .await
                .map_err(|_| "таймаут загрузки манифеста")??
                .to_bytes();
            let m: AssetManifest = serde_json::from_slice(&data).map_err(|e| format!("манифест повреждён: {e}"))?;
            Ok(Some(m))
        }
        s => Err(format!("хост ответил {s} на запрос манифеста").into()),
    }
}

fn manifest_map(m: &AssetManifest) -> HashMap<String, ManifestTarget> {
    m.entries
        .iter()
        .map(|e| {
            let key = format!("/{}", e.path.trim_start_matches('/'));
            let upstream_raw = e
                .is_optimized()
                .then(|| crate::prefetch::encode_path(&format!("/{}", e.fetch_path().trim_start_matches('/'))));
            (key, ManifestTarget { etag: e.effective_etag(), upstream_raw })
        })
        .collect()
}

async fn refresh_manifest(sh: &Shared) {
    match fetch_manifest(&sh.client, &sh.up).await {
        Ok(Some(m)) => *sh.manifest.write().unwrap() = manifest_map(&m),
        Ok(None) => sh.manifest.write().unwrap().clear(),
        Err(e) => log::debug!("манифест не обновлён: {e}"),
    }
}

/// Запустить сервер. Возвращает порт, состояние и задачу приёма соединений.
pub async fn start(cfg: crate::ProxyConfig) -> anyhow::Result<(u16, Arc<Shared>, tokio::task::JoinHandle<()>)> {
    let up = parse_upstream(&cfg.upstream)?;
    std::fs::create_dir_all(&cfg.cache_dir)
        .map_err(|e| anyhow::anyhow!("не удалось создать папку кеша {}: {e}", cfg.cache_dir.display()))?;
    let listener = TcpListener::bind(("127.0.0.1", cfg.listen_port))
        .await
        .map_err(|e| anyhow::anyhow!("не удалось занять порт {}: {e}", cfg.listen_port))?;
    let port = listener.local_addr()?.port();
    let local_host = cfg.local_host.as_deref().filter(|h| !h.trim().is_empty()).unwrap_or("127.0.0.1");
    let sh = Arc::new(Shared {
        up,
        local_origin: format!("http://{local_host}:{port}"),
        cache_dir: cfg.cache_dir.clone(),
        revalidate_ms: cfg.revalidate_after_secs.saturating_mul(1000),
        client: make_client(),
        manifest: RwLock::new(HashMap::new()),
        stats: Stats::default(),
        cancel: CancellationToken::new(),
    });

    // Первая загрузка манифеста — недолго, хост может быть выключен.
    let _ = tokio::time::timeout(Duration::from_secs(3), refresh_manifest(&sh)).await;
    {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sh.cancel.cancelled() => break,
                    _ = tokio::time::sleep(MANIFEST_REFRESH) => refresh_manifest(&sh).await,
                }
            }
        });
    }

    let task = tokio::spawn(accept_loop(listener, sh.clone()));
    Ok((port, sh, task))
}

async fn accept_loop(listener: TcpListener, sh: Arc<Shared>) {
    let tracker = tokio_util::task::TaskTracker::new();
    loop {
        let stream = tokio::select! {
            _ = sh.cancel.cancelled() => break,
            r = listener.accept() => match r {
                Ok((s, _)) => s,
                Err(e) => {
                    log::warn!("ошибка приёма соединения: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let _ = stream.set_nodelay(true);
        let sh = sh.clone();
        tracker.spawn(async move {
            let cancel = sh.cancel.clone();
            let svc = hyper::service::service_fn(move |r| {
                let sh = sh.clone();
                async move { Ok::<_, Infallible>(handle(sh, r).await) }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades();
            tokio::select! {
                _ = conn => {}
                _ = cancel.cancelled() => {}
            }
        });
    }
    drop(listener);
    tracker.close();
    tracker.wait().await;
}

async fn handle(sh: Arc<Shared>, req: Request<Incoming>) -> Response<Body> {
    let res = match cache_target(&req) {
        Some((raw, decoded)) => handle_static(&sh, req, raw, decoded).await,
        None => passthrough(&sh, req).await,
    };
    res.unwrap_or_else(|e| {
        log::warn!("ошибка запроса к хосту: {e}");
        text_response(StatusCode::BAD_GATEWAY, format!("Хост недоступен: {e}"))
    })
}

fn text_response(status: StatusCode, text: String) -> Response<Body> {
    let mut r = Response::new(full(text));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

/// Query `fc-retry=<число>` ставит скрипт исправлений при повторе загрузки.
pub fn is_retry_query(q: &str) -> bool {
    matches!(q.strip_prefix("fc-retry="), Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Если запрос можно обслужить из кеша — (сырой путь, декодированный путь).
fn cache_target(req: &Request<Incoming>) -> Option<(String, String)> {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return None;
    }
    if req.headers().contains_key(header::UPGRADE) {
        return None;
    }
    let uri = req.uri();
    if let Some(q) = uri.query() {
        if !is_retry_query(q) {
            return None;
        }
    }
    let raw = uri.path();
    let decoded = percent_decode_str(raw).decode_utf8().ok()?.into_owned();
    manifest::is_static_path(&decoded).then(|| (raw.to_string(), decoded))
}

fn is_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "te" | "trailer" | "upgrade"
    )
}

fn strip_hop(h: &mut HeaderMap) {
    let listed: Vec<String> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(',').map(|s| s.trim().to_ascii_lowercase()))
        .filter(|s| !s.is_empty())
        .collect();
    for n in listed {
        h.remove(n.as_str());
    }
    for n in ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "te", "trailer", "upgrade"] {
        h.remove(n);
    }
}

fn rewrite_location(sh: &Shared, h: &mut HeaderMap) {
    let Some(loc) = h.get(header::LOCATION).and_then(|v| v.to_str().ok()) else { return };
    let o = &sh.up.origin;
    if loc.len() >= o.len() && loc[..o.len()].eq_ignore_ascii_case(o) {
        let rest = &loc[o.len()..];
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
            if let Ok(v) = HeaderValue::from_str(&format!("{}{rest}", sh.local_origin)) {
                h.insert(header::LOCATION, v);
            }
        }
    }
}

/// Ответ хоста клиенту как есть (с подсчётом байт).
fn relay(sh: &Arc<Shared>, resp: Response<Incoming>, tag: Option<&'static str>) -> Response<Body> {
    let (mut parts, body) = resp.into_parts();
    strip_hop(&mut parts.headers);
    rewrite_location(sh, &mut parts.headers);
    if let Some(t) = tag {
        parts.headers.insert(X_FC_CACHE, HeaderValue::from_static(t));
    }
    let sh = sh.clone();
    let body = body
        .map_frame(move |f| {
            if let Some(d) = f.data_ref() {
                sh.stats.bytes_from_upstream.fetch_add(d.len() as u64, Relaxed);
            }
            f
        })
        .map_err(BoxError::from)
        .boxed();
    Response::from_parts(parts, body)
}

/// Прозрачная передача (HTML, API, POST, вебсокет).
async fn passthrough(sh: &Arc<Shared>, req: Request<Incoming>) -> Result<Response<Body>, BoxError> {
    inc(&sh.stats.passthrough);
    if req.headers().contains_key(header::UPGRADE) {
        return upgrade(sh, req).await;
    }
    let (mut parts, body) = req.into_parts();
    let pq = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
    parts.uri = format!("{}{pq}", sh.up.origin).parse()?;
    parts.version = hyper::Version::HTTP_11;
    strip_hop(&mut parts.headers);
    parts.headers.insert(header::HOST, HeaderValue::from_str(&sh.up.host_header)?);
    let req = Request::from_parts(parts, body.map_err(BoxError::from).boxed());
    let resp = sh.client.request(req).await?;
    Ok(relay(sh, resp, None))
}

/// Вебсокет: отдельное соединение к хосту и двусторонняя перекачка байт.
async fn upgrade(sh: &Arc<Shared>, mut req: Request<Incoming>) -> Result<Response<Body>, BoxError> {
    let client_up = hyper::upgrade::on(&mut req);
    let (mut parts, body) = req.into_parts();
    let pq = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
    parts.uri = pq.parse()?;
    parts.headers.insert(header::HOST, HeaderValue::from_str(&sh.up.host_header)?);
    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(sh.up.authority.as_str()))
        .await
        .map_err(|_| "таймаут подключения к хосту")??;
    tcp.set_nodelay(true)?;
    let req = Request::from_parts(parts, body.map_err(BoxError::from).boxed());
    let mut resp = if sh.up.tls {
        // https-хост: сначала TLS, потом тот же запрос на апгрейд.
        let name = rustls::pki_types::ServerName::try_from(sh.up.host.clone())
            .map_err(|e| format!("неверное имя хоста для TLS: {e}"))?;
        let tls = tokio::time::timeout(Duration::from_secs(10), tokio_rustls::TlsConnector::from(tls_config()).connect(name, tcp))
            .await
            .map_err(|_| "таймаут TLS-подключения к хосту")??;
        send_upgrade(tls, req).await?
    } else {
        send_upgrade(tcp, req).await?
    };
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Ok(relay(sh, resp, None));
    }
    let server_up = hyper::upgrade::on(&mut resp);
    let cancel = sh.cancel.clone();
    tokio::spawn(async move {
        let (Ok(c), Ok(s)) = tokio::join!(client_up, server_up) else { return };
        let (mut c, mut s) = (TokioIo::new(c), TokioIo::new(s));
        tokio::select! {
            r = tokio::io::copy_bidirectional(&mut c, &mut s) => log::debug!("вебсокет закрыт: {r:?}"),
            _ = cancel.cancelled() => {}
        }
    });
    let (parts, _) = resp.into_parts();
    Ok(Response::from_parts(parts, empty()))
}

/// Отправить запрос на апгрейд по готовому соединению (TCP или TLS).
async fn send_upgrade<S>(io: S, req: Request<Body>) -> Result<Response<Incoming>, BoxError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    Ok(sender.send_request(req).await?)
}

/// Запрос к хосту по пути статического файла.
/// `for_cache` — для записи в кеш: без Range, условных заголовков и сжатия.
fn upstream_request(sh: &Shared, method: Method, raw: &str, client: &HeaderMap, for_cache: bool) -> Result<Request<Body>, BoxError> {
    let mut b = Request::builder().method(method).uri(format!("{}{raw}", sh.up.origin));
    let h = b.headers_mut().unwrap();
    for (k, v) in client {
        if is_hop(k) || k == header::HOST {
            continue;
        }
        if for_cache
            && (k == header::RANGE
                || k == header::IF_RANGE
                || k == header::IF_NONE_MATCH
                || k == header::IF_MODIFIED_SINCE
                || k == header::ACCEPT_ENCODING)
        {
            continue;
        }
        h.append(k, v.clone());
    }
    h.insert(header::HOST, HeaderValue::from_str(&sh.up.host_header)?);
    Ok(b.body(empty())?)
}

async fn forward(sh: &Arc<Shared>, method: Method, raw: &str, h: &HeaderMap, tag: Option<&'static str>) -> Result<Response<Body>, BoxError> {
    let resp = sh.client.request(upstream_request(sh, method, raw, h, false)?).await?;
    Ok(relay(sh, resp, tag))
}

/// Ответ хоста годится для кеша (не HTML, без сжатия).
fn cacheable_response(h: &HeaderMap) -> bool {
    let enc = h.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("identity");
    let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    enc.eq_ignore_ascii_case("identity") && !ct.to_ascii_lowercase().starts_with("text/html")
}

fn header_str(h: &HeaderMap, n: HeaderName) -> Option<String> {
    h.get(n).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

pub fn content_length(h: &HeaderMap) -> Option<u64> {
    h.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

pub fn meta_from_headers(h: &HeaderMap, decoded: &str) -> Meta {
    Meta {
        path: decoded.to_string(),
        etag: header_str(h, header::ETAG),
        last_modified: header_str(h, header::LAST_MODIFIED),
        size: 0,
        content_type: header_str(h, header::CONTENT_TYPE),
        validated_at: 0,
    }
}

async fn handle_static(sh: &Arc<Shared>, req: Request<Incoming>, raw: String, decoded: String) -> Result<Response<Body>, BoxError> {
    let (parts, _) = req.into_parts();
    let h = &parts.headers;
    let is_head = parts.method == Method::HEAD;
    let has_range = h.contains_key(header::RANGE);
    let ent = store::entry(&sh.cache_dir, &decoded);
    let opt_raw = sh.manifest_target(&decoded).and_then(|t| t.upstream_raw);
    let fetch_raw = opt_raw.as_deref().unwrap_or(&raw);
    let using_opt = opt_raw.is_some();

    if let Some(meta) = ent.load().await {
        if sh.is_fresh(&decoded, &meta) {
            inc(&sh.stats.hits);
            return serve_cached(sh, &ent, &meta, h, is_head, "HIT").await;
        }
        if is_head {
            inc(&sh.stats.passthrough);
            return forward(sh, Method::HEAD, fetch_raw, h, None).await;
        }
        // Условный запрос к хосту.
        let mut req = upstream_request(sh, Method::GET, fetch_raw, h, true)?;
        if let Some(v) = meta.etag.as_deref().and_then(|e| HeaderValue::from_str(e).ok()) {
            req.headers_mut().insert(header::IF_NONE_MATCH, v);
        }
        if let Some(v) = meta.last_modified.as_deref().and_then(|e| HeaderValue::from_str(e).ok()) {
            req.headers_mut().insert(header::IF_MODIFIED_SINCE, v);
        }
        let mut resp = match tokio::time::timeout(REVALIDATE_TIMEOUT, sh.client.request(req)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                log::debug!("хост недоступен, отдаём из кеша {decoded}: {e}");
                inc(&sh.stats.stale_on_error);
                return serve_cached(sh, &ent, &meta, h, is_head, "STALE").await;
            }
            Err(_) => {
                inc(&sh.stats.stale_on_error);
                return serve_cached(sh, &ent, &meta, h, is_head, "STALE").await;
            }
        };
        // Если мастер удалил сжатую копию до обновления манифеста — откатываемся на оригинал.
        let mut active_raw = fetch_raw;
        if using_opt && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
            active_raw = &raw;
            let req = upstream_request(sh, Method::GET, active_raw, h, true)?;
            resp = match tokio::time::timeout(REVALIDATE_TIMEOUT, sh.client.request(req)).await {
                Ok(Ok(r)) => r,
                _ => {
                    inc(&sh.stats.stale_on_error);
                    return serve_cached(sh, &ent, &meta, h, is_head, "STALE").await;
                }
            };
        }
        let st = resp.status();
        if st == StatusCode::NOT_MODIFIED {
            let mut m = meta.clone();
            m.validated_at = now_ms();
            let _ = ent.save_meta(&m).await;
            inc(&sh.stats.revalidated);
            return serve_cached(sh, &ent, &m, h, is_head, "REVALIDATED").await;
        }
        if st == StatusCode::OK && cacheable_response(resp.headers()) {
            // Файл изменился на хосте.
            inc(&sh.stats.misses);
            if !has_range {
                return Ok(match ent.try_lock() {
                    Some(g) => tee(sh, ent, &decoded, resp, g),
                    None => relay(sh, resp, Some("MISS")),
                });
            }
            if let Some(g) = ent.try_lock() {
                let (p, body) = resp.into_parts();
                let meta = meta_from_headers(&p.headers, &decoded);
                tokio::spawn(pump(sh.clone(), ent, meta, content_length(&p.headers), body, g, None));
            }
            return forward(sh, Method::GET, active_raw, h, Some("MISS")).await;
        }
        if st == StatusCode::NOT_FOUND || st == StatusCode::GONE {
            ent.remove().await;
            inc(&sh.stats.passthrough);
            return Ok(relay(sh, resp, None));
        }
        if st.is_server_error() {
            inc(&sh.stats.stale_on_error);
            return serve_cached(sh, &ent, &meta, h, is_head, "STALE").await;
        }
        inc(&sh.stats.passthrough);
        return Ok(relay(sh, resp, None));
    }

    // Промах.
    if is_head {
        inc(&sh.stats.passthrough);
        let resp = sh.client.request(upstream_request(sh, Method::HEAD, fetch_raw, h, false)?).await?;
        if using_opt && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
            return forward(sh, Method::HEAD, &raw, h, None).await;
        }
        return Ok(relay(sh, resp, None));
    }
    inc(&sh.stats.misses);
    if has_range {
        // Клиенту — сразу кусок с хоста, в фоне — весь файл в кеш.
        let resp = sh.client.request(upstream_request(sh, Method::GET, fetch_raw, h, false)?).await?;
        let (resp, bg_raw) = if using_opt && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
            (sh.client.request(upstream_request(sh, Method::GET, &raw, h, false)?).await?, raw.clone())
        } else {
            (resp, fetch_raw.to_string())
        };
        if let Some(g) = ent.try_lock() {
            tokio::spawn(background_fill(sh.clone(), ent, decoded, bg_raw, h.clone(), g));
        }
        return Ok(relay(sh, resp, Some("MISS")));
    }
    let Some(g) = ent.try_lock() else {
        // Файл уже докачивается другим запросом.
        let resp = sh.client.request(upstream_request(sh, Method::GET, fetch_raw, h, false)?).await?;
        if using_opt && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
            return forward(sh, Method::GET, &raw, h, Some("MISS")).await;
        }
        return Ok(relay(sh, resp, Some("MISS")));
    };
    let mut resp = sh.client.request(upstream_request(sh, Method::GET, fetch_raw, h, true)?).await?;
    if using_opt && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
        resp = sh.client.request(upstream_request(sh, Method::GET, &raw, h, true)?).await?;
    }
    if resp.status() == StatusCode::OK && cacheable_response(resp.headers()) {
        Ok(tee(sh, ent, &decoded, resp, g))
    } else {
        Ok(relay(sh, resp, Some("MISS")))
    }
}

/// Тело ответа из канала.
struct ChannelBody(mpsc::Receiver<Result<Bytes, BoxError>>);

impl hyper::body::Body for ChannelBody {
    type Data = Bytes;
    type Error = BoxError;
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.0.poll_recv(cx).map(|o| o.map(|r| r.map(Frame::data)))
    }
}

/// Отдать ответ хоста клиенту и одновременно записать в кеш.
fn tee(sh: &Arc<Shared>, ent: Entry, decoded: &str, resp: Response<Incoming>, g: FillGuard) -> Response<Body> {
    let (mut parts, body) = resp.into_parts();
    let meta = meta_from_headers(&parts.headers, decoded);
    let expected = content_length(&parts.headers);
    strip_hop(&mut parts.headers);
    parts.headers.insert(X_FC_CACHE, HeaderValue::from_static("MISS"));
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(pump(sh.clone(), ent, meta, expected, body, g, Some(tx)));
    Response::from_parts(parts, ChannelBody(rx).boxed())
}

/// Докачка в кеш (и, если есть канал, передача клиенту).
/// Если клиент ушёл — докачка продолжается. При ошибке временный файл удаляется.
async fn pump(
    sh: Arc<Shared>,
    ent: Entry,
    mut meta: Meta,
    expected: Option<u64>,
    mut body: Incoming,
    _g: FillGuard,
    mut tx: Option<mpsc::Sender<Result<Bytes, BoxError>>>,
) {
    let mut writer = match Writer::create(&ent).await {
        Ok(w) => Some(w),
        Err(e) => {
            log::warn!("не удалось создать файл кеша: {e}");
            None
        }
    };
    loop {
        let frame = tokio::select! {
            _ = sh.cancel.cancelled() => return,
            f = body.frame() => f,
        };
        match frame {
            None => break,
            Some(Err(e)) => {
                log::debug!("обрыв загрузки {}: {e}", meta.path);
                if let Some(t) = &tx {
                    let _ = t.send(Err(e.into())).await;
                }
                return;
            }
            Some(Ok(f)) => {
                let Ok(data) = f.into_data() else { continue };
                sh.stats.bytes_from_upstream.fetch_add(data.len() as u64, Relaxed);
                if let Some(w) = writer.as_mut() {
                    if let Err(e) = w.write(&data).await {
                        log::warn!("ошибка записи кеша: {e}");
                        writer = None;
                    } else if expected == Some(w.written) {
                        // Последний кусок: фиксируем кеш до отправки, иначе следующий
                        // запрос клиента может прийти раньше rename.
                        let w = writer.take().unwrap();
                        meta.validated_at = now_ms();
                        if let Err(e) = w.finish(meta.clone(), expected).await {
                            log::warn!("файл не сохранён в кеш: {e}");
                        }
                    }
                }
                if let Some(t) = &tx {
                    if t.send(Ok(data)).await.is_err() {
                        tx = None; // клиент ушёл, докачиваем в кеш
                    }
                }
                if writer.is_none() && tx.is_none() {
                    return;
                }
            }
        }
    }
    // Сначала фиксируем кеш, потом закрываем ответ: следующий запрос уже попадёт в кеш.
    if let Some(w) = writer {
        meta.validated_at = now_ms();
        if let Err(e) = w.finish(meta, expected).await {
            log::warn!("файл не сохранён в кеш: {e}");
        }
    }
    drop(tx);
}

async fn background_fill(sh: Arc<Shared>, ent: Entry, decoded: String, raw: String, h: HeaderMap, g: FillGuard) {
    let Ok(req) = upstream_request(&sh, Method::GET, &raw, &h, true) else { return };
    let resp = tokio::select! {
        _ = sh.cancel.cancelled() => return,
        r = sh.client.request(req) => r,
    };
    match resp {
        Ok(resp) if resp.status() == StatusCode::OK && cacheable_response(resp.headers()) => {
            let (p, body) = resp.into_parts();
            let meta = meta_from_headers(&p.headers, &decoded);
            pump(sh, ent, meta, content_length(&p.headers), body, g, None).await;
        }
        Ok(r) => log::debug!("фоновая докачка {decoded}: хост ответил {}", r.status()),
        Err(e) => log::debug!("фоновая докачка {decoded}: {e}"),
    }
}

/// Совпадает ли If-None-Match с ETag (слабое сравнение).
fn etag_matches(inm: &str, etag: &str) -> bool {
    let strip = |s: &str| s.trim().trim_start_matches("W/").to_string();
    let e = strip(etag);
    inm.split(',').any(|t| t.trim() == "*" || strip(t) == e)
}

pub enum RangeSpec {
    /// Отдать байты start..=end.
    Part(u64, u64),
    /// Диапазон за пределами файла — 416.
    Unsatisfiable,
    /// Непонятный заголовок — отдать файл целиком.
    Ignore,
}

pub fn parse_range(h: &str, len: u64) -> RangeSpec {
    let Some(r) = h.trim().strip_prefix("bytes=") else { return RangeSpec::Ignore };
    if r.contains(',') {
        return RangeSpec::Ignore;
    }
    let Some((a, b)) = r.split_once('-') else { return RangeSpec::Ignore };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else { return RangeSpec::Ignore };
        if n == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        return RangeSpec::Part(len - n.min(len), len - 1);
    }
    let Ok(s) = a.parse::<u64>() else { return RangeSpec::Ignore };
    let e = if b.is_empty() {
        None
    } else {
        match b.parse::<u64>() {
            Ok(e) if e >= s => Some(e),
            _ => return RangeSpec::Ignore,
        }
    };
    if s >= len {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Part(s, e.map_or(len - 1, |e| e.min(len - 1)))
}

pub fn mime_for(path: &str) -> &'static str {
    let ext = path.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("webp") => "image/webp",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("avif") => "image/avif",
        Some("bmp") => "image/bmp",
        Some("tif" | "tiff") => "image/tiff",
        Some("mp3") => "audio/mpeg",
        Some("ogg" | "oga" | "opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("webm") => "video/webm",
        Some("mp4" | "m4v") => "video/mp4",
        Some("ogv") => "video/ogg",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Отдать файл из кеша (Range, HEAD, 304 по If-None-Match).
async fn serve_cached(sh: &Arc<Shared>, ent: &Entry, meta: &Meta, h: &HeaderMap, is_head: bool, tag: &'static str) -> Result<Response<Body>, BoxError> {
    let range = h.get(header::RANGE).and_then(|v| v.to_str().ok());
    let mut rb = Response::builder()
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(X_FC_CACHE, tag);
    if let Some(e) = &meta.etag {
        rb = rb.header(header::ETAG, e.as_str());
    }
    if let Some(lm) = &meta.last_modified {
        rb = rb.header(header::LAST_MODIFIED, lm.as_str());
    }
    if range.is_none() {
        if let (Some(inm), Some(e)) = (h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()), &meta.etag) {
            if etag_matches(inm, e) {
                return Ok(rb.status(StatusCode::NOT_MODIFIED).body(empty())?);
            }
        }
    }
    let ct = meta.content_type.clone().unwrap_or_else(|| mime_for(&meta.path).to_string());
    rb = rb.header(header::CONTENT_TYPE, ct);

    let mut file = tokio::fs::File::open(&ent.data).await?;
    let len = file.metadata().await?.len();
    let (start, n, status) = match range.map(|r| parse_range(r, len)) {
        Some(RangeSpec::Part(s, e)) => {
            rb = rb.header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{len}"));
            (s, e - s + 1, StatusCode::PARTIAL_CONTENT)
        }
        Some(RangeSpec::Unsatisfiable) => {
            return Ok(rb
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .header(header::CONTENT_LENGTH, 0)
                .body(empty())?);
        }
        Some(RangeSpec::Ignore) | None => (0, len, StatusCode::OK),
    };
    rb = rb.status(status).header(header::CONTENT_LENGTH, n);
    if is_head {
        return Ok(rb.body(empty())?);
    }
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let sh = sh.clone();
    let stream = tokio_util::io::ReaderStream::with_capacity(file.take(n), 256 * 1024)
        .map_ok(move |b| {
            sh.stats.bytes_from_cache.fetch_add(b.len() as u64, Relaxed);
            Frame::data(b)
        })
        .map_err(BoxError::from);
    Ok(rb.body(StreamBody::new(stream).boxed())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_parse() {
        let u = parse_upstream("http://26.1.2.3:30000/").unwrap();
        assert_eq!(u.origin, "http://26.1.2.3:30000");
        assert_eq!(u.authority, "26.1.2.3:30000");
        assert_eq!(parse_upstream("http://host").unwrap().authority, "host:80");
        assert_eq!(u.host_header, "26.1.2.3:30000");
        assert!(!u.tls);
        assert!(parse_upstream("http://host/game").is_err());
        assert!(parse_upstream("ftp://host").is_err());

        // Туннель (Tuna и т.п.): порт 443 по умолчанию, Host без порта.
        let t = parse_upstream("https://example-name-1234.a.tuna.free").unwrap();
        assert!(t.tls);
        assert_eq!(t.origin, "https://example-name-1234.a.tuna.free");
        assert_eq!(t.authority, "example-name-1234.a.tuna.free:443");
        assert_eq!(t.host_header, "example-name-1234.a.tuna.free");
        assert_eq!(t.host, "example-name-1234.a.tuna.free");
        let p = parse_upstream("HTTPS://host:8443/").unwrap();
        assert_eq!(p.origin, "https://host:8443");
        assert_eq!(p.host_header, "host:8443");
    }

    #[test]
    fn retry_query() {
        assert!(is_retry_query("fc-retry=3"));
        assert!(!is_retry_query("fc-retry="));
        assert!(!is_retry_query("fc-retry=1&x=2"));
        assert!(!is_retry_query("v=1"));
    }

    #[test]
    fn ranges() {
        assert!(matches!(parse_range("bytes=0-9", 100), RangeSpec::Part(0, 9)));
        assert!(matches!(parse_range("bytes=90-", 100), RangeSpec::Part(90, 99)));
        assert!(matches!(parse_range("bytes=-10", 100), RangeSpec::Part(90, 99)));
        assert!(matches!(parse_range("bytes=50-500", 100), RangeSpec::Part(50, 99)));
        assert!(matches!(parse_range("bytes=100-", 100), RangeSpec::Unsatisfiable));
        assert!(matches!(parse_range("bytes=5-1", 100), RangeSpec::Ignore));
        assert!(matches!(parse_range("items=0-1", 100), RangeSpec::Ignore));
    }

    #[test]
    fn etags() {
        assert!(etag_matches("W/\"5ae-1\"", "W/\"5ae-1\""));
        assert!(etag_matches("\"x\", W/\"5ae-1\"", "W/\"5ae-1\""));
        assert!(!etag_matches("W/\"5ae-2\"", "W/\"5ae-1\""));
    }
}
