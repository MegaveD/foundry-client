//! Фейковый хост Foundry для тестов: отдаёт файлы как express.static
//! (ETag, Last-Modified, 304, 206, 416) и считает запросы.
#![allow(dead_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use fc_proxy::manifest::{foundry_etag, AssetEntry, AssetManifest};
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

type Body = BoxBody<Bytes, std::io::Error>;

struct FileRec {
    data: Bytes,
    mtime_ms: u64,
    slow: bool,
}

#[derive(Default)]
struct State {
    files: Mutex<HashMap<String, FileRec>>,
    counts: Mutex<HashMap<String, usize>>,
    manifest: Mutex<Option<String>>,
    clock: AtomicU64,
}

pub struct Fake {
    pub origin: String,
    st: Arc<State>,
    cancel: CancellationToken,
}

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|e| match e {}).boxed()
}

impl Fake {
    pub async fn start() -> Self {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let st = Arc::new(State { clock: AtomicU64::new(1_700_000_000_000), ..Default::default() });
        let cancel = CancellationToken::new();
        let (st2, c2) = (st.clone(), cancel.clone());
        tokio::spawn(async move {
            loop {
                let s = tokio::select! {
                    _ = c2.cancelled() => break,
                    r = l.accept() => r.unwrap().0,
                };
                let (st, c) = (st2.clone(), c2.clone());
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |r| {
                        let st = st.clone();
                        async move { Ok::<_, Infallible>(handle(st, r).await) }
                    });
                    let conn = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(s), svc).with_upgrades();
                    tokio::select! { _ = conn => {}, _ = c.cancelled() => {} }
                });
            }
        });
        Self { origin: format!("http://127.0.0.1:{port}"), st, cancel }
    }

    fn put_inner(&self, path: &str, data: Vec<u8>, slow: bool) {
        let mtime_ms = self.st.clock.fetch_add(1000, Ordering::SeqCst);
        self.st.files.lock().unwrap().insert(path.to_string(), FileRec { data: data.into(), mtime_ms, slow });
    }

    /// Положить файл (путь декодированный, с «/»). Каждый раз новый mtime.
    pub fn put(&self, path: &str, data: Vec<u8>) {
        self.put_inner(path, data, false)
    }

    /// Файл, который отдаётся медленно (кусками по 64 КБ с паузой).
    pub fn put_slow(&self, path: &str, data: Vec<u8>) {
        self.put_inner(path, data, true)
    }

    /// Сколько запросов пришло на этот путь.
    pub fn count(&self, path: &str) -> usize {
        *self.st.counts.lock().unwrap().get(path).unwrap_or(&0)
    }

    /// Время изменения файла (мс), заданное при `put`.
    pub fn mtime(&self, path: &str) -> u64 {
        self.st.files.lock().unwrap().get(path).map(|f| f.mtime_ms).unwrap_or(0)
    }

    /// Манифест из текущих файлов + лишние записи для несуществующих путей.
    pub fn set_manifest(&self, paths: &[&str]) {
        let files = self.st.files.lock().unwrap();
        let entries = paths
            .iter()
            .map(|p| match files.get(*p) {
                Some(f) => AssetEntry {
                    path: p.trim_start_matches('/').into(),
                    size: f.data.len() as u64,
                    mtime_ms: f.mtime_ms,
                    ..Default::default()
                },
                None => AssetEntry { path: p.trim_start_matches('/').into(), size: 10, mtime_ms: 1, ..Default::default() },
            })
            .collect();
        self.set_raw_manifest(AssetManifest { version: 1, generated_ms: 0, entries, ..Default::default() });
    }

    /// Задать произвольный манифест целиком.
    pub fn set_raw_manifest(&self, m: AssetManifest) {
        *self.st.manifest.lock().unwrap() = Some(serde_json::to_string(&m).unwrap());
    }

    /// Выключить сервер и оборвать все соединения.
    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn resp(status: StatusCode, body: Body) -> Response<Body> {
    let mut r = Response::new(body);
    *r.status_mut() = status;
    r
}

async fn handle(st: Arc<State>, mut req: Request<Incoming>) -> Response<Body> {
    let path = percent_encoding::percent_decode_str(req.uri().path()).decode_utf8_lossy().into_owned();
    *st.counts.lock().unwrap().entry(path.clone()).or_default() += 1;

    if req.headers().contains_key(header::UPGRADE) && path == "/ws" {
        let up = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            if let Ok(u) = up.await {
                let mut io = TokioIo::new(u);
                let mut buf = [0u8; 4096];
                loop {
                    match io.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if io.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let mut r = resp(StatusCode::SWITCHING_PROTOCOLS, full(""));
        r.headers_mut().insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        r.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        return r;
    }

    if req.method() == Method::POST {
        let body = req.into_body().collect().await.unwrap().to_bytes();
        let mut out = b"POST:".to_vec();
        out.extend_from_slice(&body);
        return resp(StatusCode::OK, full(out));
    }

    match path.as_str() {
        "/fc-asset-manifest.json" => {
            return match st.manifest.lock().unwrap().clone() {
                Some(m) => {
                    let mut r = resp(StatusCode::OK, full(m));
                    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    r
                }
                None => resp(StatusCode::NOT_FOUND, full("not found")),
            }
        }
        "/page.html" => {
            let mut r = resp(StatusCode::OK, full("<html>page</html>"));
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
            return r;
        }
        "/data.json" => {
            let mut r = resp(StatusCode::OK, full("{\"a\":1}"));
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            return r;
        }
        "/cookie" => {
            let c = req.headers().get(header::COOKIE).map(|v| v.as_bytes().to_vec()).unwrap_or_default();
            let mut r = resp(StatusCode::OK, full(c));
            r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static("session=abc; Path=/; SameSite=Strict"));
            return r;
        }
        "/redirect" => {
            let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let mut r = resp(StatusCode::FOUND, full(""));
            r.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&format!("http://{host}/game")).unwrap());
            return r;
        }
        _ => {}
    }

    let (data, mtime_ms, slow) = match st.files.lock().unwrap().get(&path) {
        Some(f) => (f.data.clone(), f.mtime_ms, f.slow),
        None => return resp(StatusCode::NOT_FOUND, full("Not Found")),
    };
    let len = data.len() as u64;
    let etag = foundry_etag(len, mtime_ms);
    let lm = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(mtime_ms));
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    h.insert(header::LAST_MODIFIED, HeaderValue::from_str(&lm).unwrap());
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let ct = if path.ends_with(".ogg") {
        "audio/ogg"
    } else if path.ends_with(".mp3") {
        "audio/mpeg"
    } else {
        "application/x-test"
    };
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));

    if req.headers().get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        let mut r = resp(StatusCode::NOT_MODIFIED, full(""));
        *r.headers_mut() = h;
        return r;
    }

    let (status, part) = match req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(r) => {
            let r = r.trim_start_matches("bytes=");
            let (a, b) = r.split_once('-').unwrap();
            let s: u64 = a.parse().unwrap();
            if s >= len {
                let mut r = resp(StatusCode::RANGE_NOT_SATISFIABLE, full(""));
                r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{len}")).unwrap());
                return r;
            }
            let e = if b.is_empty() { len - 1 } else { b.parse::<u64>().unwrap().min(len - 1) };
            h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {s}-{e}/{len}")).unwrap());
            (StatusCode::PARTIAL_CONTENT, data.slice(s as usize..=e as usize))
        }
        None => (StatusCode::OK, data),
    };
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(part.len() as u64));
    let body = if req.method() == Method::HEAD {
        full("")
    } else if slow {
        let chunks: Vec<Bytes> = part.chunks(64 * 1024).map(Bytes::copy_from_slice).collect();
        let s = futures_util::stream::unfold(chunks.into_iter(), |mut it| async move {
            let c = it.next()?;
            tokio::time::sleep(Duration::from_millis(10)).await;
            Some((Ok::<_, std::io::Error>(Frame::data(c)), it))
        });
        StreamBody::new(s).boxed()
    } else {
        full(part)
    };
    let mut r = resp(status, body);
    *r.headers_mut() = h;
    r
}

/// Ответ клиента в тестах.
pub struct Got {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Got {
    /// Значение X-FC-Cache (пусто, если нет).
    pub fn tag(&self) -> String {
        self.headers.get("x-fc-cache").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
    }
    pub fn header(&self, n: &str) -> String {
        self.headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
    }
}

pub async fn request(method: Method, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Got {
    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).pool_max_idle_per_host(0).build(HttpConnector::new());
    let mut b = Request::builder().method(method).uri(url);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let r = client.request(b.body(Full::new(Bytes::copy_from_slice(body))).unwrap()).await.unwrap();
    let (p, body) = r.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    Got { status: p.status, headers: p.headers, body }
}

pub async fn get(url: &str) -> Got {
    request(Method::GET, url, &[], b"").await
}

pub async fn get_h(url: &str, headers: &[(&str, &str)]) -> Got {
    request(Method::GET, url, headers, b"").await
}

/// Псевдослучайные байты.
pub fn data(n: usize, seed: u8) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678 ^ seed as u32;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

pub fn cfg(upstream: &str, dir: &std::path::Path, revalidate: u64) -> fc_proxy::ProxyConfig {
    let mut c = fc_proxy::ProxyConfig::new(upstream, dir);
    c.revalidate_after_secs = revalidate;
    c
}
