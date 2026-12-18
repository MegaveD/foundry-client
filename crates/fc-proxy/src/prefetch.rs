//! Предзагрузка всех файлов из манифеста хоста в кеш.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use http_body_util::BodyExt;
use hyper::{header, Request, StatusCode};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tokio_util::sync::CancellationToken;

use crate::manifest::{is_static_path, AssetEntry, MANIFEST_FILE};
use crate::proxy::{self, content_length, empty, meta_from_headers, HttpClient, Upstream};
use crate::store::{self, now_ms, Writer};
use crate::{PrefetchOptions, PrefetchProgress};

/// Символы сегмента пути, которые оставляем как есть.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// Закодировать декодированный путь для URL.
pub fn encode_path(decoded: &str) -> String {
    decoded.split('/').map(|s| utf8_percent_encode(s, SEGMENT).to_string()).collect::<Vec<_>>().join("/")
}

/// Общий на все загрузки ограничитель скорости (token bucket с долгом).
pub struct Limiter {
    rate: f64,
    cap: f64,
    st: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        // Ведро начинается пустым и маленькое, чтобы не было рывка на старте.
        Self { rate, cap: (rate / 4.0).max(16384.0), st: Mutex::new((0.0, Instant::now())) }
    }

    pub async fn take(&self, n: usize) {
        let wait = {
            let mut g = self.st.lock().unwrap();
            let now = Instant::now();
            g.0 = (g.0 + now.duration_since(g.1).as_secs_f64() * self.rate).min(self.cap);
            g.1 = now;
            g.0 -= n as f64;
            if g.0 < 0.0 {
                -g.0 / self.rate
            } else {
                0.0
            }
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

type Callback = Arc<dyn Fn(&PrefetchProgress) + Send + Sync>;

struct State {
    p: Mutex<PrefetchProgress>,
    last: Mutex<Option<Instant>>,
    cb: Callback,
}

impl State {
    fn update(&self, f: impl FnOnce(&mut PrefetchProgress)) {
        f(&mut self.p.lock().unwrap());
    }

    /// Вызвать колбэк не чаще 5 раз в секунду (force — всегда).
    fn emit(&self, force: bool) {
        {
            let mut last = self.last.lock().unwrap();
            if !force && matches!(*last, Some(t) if t.elapsed() < Duration::from_millis(200)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let snap = self.p.lock().unwrap().clone();
        (self.cb)(&snap);
    }
}

enum Outcome {
    Done,
    Skipped,
    Cancelled,
}

pub async fn run(
    upstream: &str,
    cache_dir: &Path,
    opts: PrefetchOptions,
    cancel: CancellationToken,
    cb: Callback,
) -> anyhow::Result<PrefetchProgress> {
    let up = proxy::parse_upstream(upstream)?;
    let client = proxy::make_client();
    let manifest = match proxy::fetch_manifest(&client, &up).await {
        Ok(Some(m)) => m,
        Ok(None) => anyhow::bail!("Мастер не включил раздачу манифеста: на хосте нет файла {MANIFEST_FILE}"),
        Err(e) => anyhow::bail!("Не удалось получить манифест с хоста {}: {e}", up.origin),
    };
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| anyhow::anyhow!("не удалось создать папку кеша {}: {e}", cache_dir.display()))?;
    let all: Vec<AssetEntry> = manifest.entries.into_iter().filter(|e| is_static_path(&e.path)).collect();
    let (total_files, total_bytes) = (all.len() as u64, all.iter().map(AssetEntry::effective_size).sum::<u64>());

    // Быстрый проход: какие файлы уже свежие. Чтение метаданных идёт в 64 потока,
    // иначе на тысячах файлов при concurrency=3 повторная проверка длится секунды.
    let checked: Vec<(AssetEntry, bool)> = futures_util::stream::iter(all)
        .map(|e| async move {
            let path = format!("/{}", e.path.trim_start_matches('/'));
            let want = e.effective_etag();
            let fresh = store::entry(cache_dir, &path)
                .load()
                .await
                .is_some_and(|m| m.etag.as_deref() == Some(want.as_str()));
            (e, fresh)
        })
        .buffer_unordered(64)
        .collect()
        .await;
    let (mut skipped_files, mut skipped_bytes) = (0u64, 0u64);
    let mut entries = Vec::new();
    for (e, fresh) in checked {
        if fresh {
            skipped_files += 1;
            skipped_bytes += e.effective_size();
        } else {
            entries.push(e);
        }
    }

    let st = State {
        p: Mutex::new(PrefetchProgress {
            total_files,
            total_bytes,
            done_files: skipped_files,
            skipped_files,
            done_bytes: skipped_bytes,
            ..Default::default()
        }),
        last: Mutex::new(None),
        cb,
    };
    st.emit(true);
    let limiter = opts.max_bytes_per_sec.filter(|&r| r > 0).map(Limiter::new);
    let (client, up, st, limiter, cancel_ref) = (&client, &up, &st, limiter.as_ref(), &cancel);

    futures_util::stream::iter(entries)
        .for_each_concurrent(opts.concurrency.max(1), |e| async move {
            if cancel_ref.is_cancelled() {
                return;
            }
            st.update(|p| p.current = Some(e.path.clone()));
            let mut got = 0u64;
            let r = one(client, up, cache_dir, &e, limiter, cancel_ref, st, &mut got).await;
            st.update(|p| match &r {
                Ok(Outcome::Done) => p.done_files += 1,
                Ok(Outcome::Skipped) => {
                    p.done_files += 1;
                    p.skipped_files += 1;
                    p.done_bytes += e.effective_size();
                }
                Ok(Outcome::Cancelled) => p.done_bytes -= got,
                Err(_) => {
                    p.errors += 1;
                    p.done_bytes -= got;
                }
            });
            if let Err(err) = &r {
                log::warn!("предзагрузка {}: {err}", e.path);
            }
            st.emit(false);
        })
        .await;

    st.update(|p| {
        p.finished = true;
        p.cancelled = cancel.is_cancelled();
        p.current = None;
    });
    st.emit(true);
    let res = st.p.lock().unwrap().clone();
    Ok(res)
}

#[allow(clippy::too_many_arguments)]
async fn one(
    client: &HttpClient,
    up: &Upstream,
    cache_dir: &Path,
    e: &AssetEntry,
    limiter: Option<&Limiter>,
    cancel: &CancellationToken,
    st: &State,
    got: &mut u64,
) -> anyhow::Result<Outcome> {
    let path = format!("/{}", e.path.trim_start_matches('/'));
    let fetch_path = format!("/{}", e.fetch_path().trim_start_matches('/'));
    let ent = store::entry(cache_dir, &path);
    let want = e.effective_etag();
    // Ждём, если файл сейчас качает прокси, и проверяем, не свежий ли он уже.
    let _guard = loop {
        if let Some(m) = ent.load().await {
            if m.etag.as_deref() == Some(want.as_str()) {
                return Ok(Outcome::Skipped);
            }
        }
        if let Some(g) = ent.try_lock() {
            break g;
        }
        tokio::select! {
            _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    };
    if let Some(m) = ent.load().await {
        if m.etag.as_deref() == Some(want.as_str()) {
            return Ok(Outcome::Skipped);
        }
    }

    let req = Request::get(format!("{}{}", up.origin, encode_path(&fetch_path)))
        .header(header::HOST, up.host_header.as_str())
        .body(empty())?;
    let mut resp = tokio::select! {
        _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
        r = tokio::time::timeout(Duration::from_secs(30), client.request(req)) => {
            r.map_err(|_| anyhow::anyhow!("хост не отвечает"))??
        }
    };
    // Если сжатая копия пропала на хосте — откатываемся на оригинальный файл.
    if e.is_optimized() && (resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE) {
        let req = Request::get(format!("{}{}", up.origin, encode_path(&path)))
            .header(header::HOST, up.host_header.as_str())
            .body(empty())?;
        resp = tokio::select! {
            _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            r = tokio::time::timeout(Duration::from_secs(30), client.request(req)) => {
                r.map_err(|_| anyhow::anyhow!("хост не отвечает"))??
            }
        };
    }
    if resp.status() != StatusCode::OK {
        anyhow::bail!("хост ответил {}", resp.status());
    }
    let (parts, mut body) = resp.into_parts();
    if parts.headers.get(header::CONTENT_ENCODING).is_some_and(|v| v != "identity") {
        anyhow::bail!("хост отдал сжатый файл");
    }
    let mut meta = meta_from_headers(&parts.headers, &path);
    let expected = content_length(&parts.headers);
    let mut w = Writer::create(&ent).await?;
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
            f = tokio::time::timeout(Duration::from_secs(60), body.frame()) => {
                f.map_err(|_| anyhow::anyhow!("загрузка зависла"))?
            }
        };
        let Some(frame) = frame else { break };
        let Ok(data) = frame.map_err(|e| anyhow::anyhow!("обрыв загрузки: {e}"))?.into_data() else { continue };
        if let Some(l) = limiter {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Outcome::Cancelled),
                _ = l.take(data.len()) => {}
            }
        }
        w.write(&data).await?;
        let n = data.len() as u64;
        *got += n;
        st.update(|p| p.done_bytes += n);
        st.emit(false);
    }
    meta.validated_at = now_ms();
    w.finish(meta, expected).await?;
    Ok(Outcome::Done)
}
