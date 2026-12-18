//! Тесты предзагрузки.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use fc_proxy::{cache_size, prefetch, start_proxy, PrefetchOptions, PrefetchProgress};
use tokio_util::sync::CancellationToken;

fn collector() -> (Arc<Mutex<Vec<PrefetchProgress>>>, impl Fn(&PrefetchProgress) + Send + Sync + 'static) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    (log, move |p: &PrefetchProgress| l2.lock().unwrap().push(p.clone()))
}

/// Есть ли недокачанные временные файлы.
fn has_tmp(dir: &std::path::Path) -> bool {
    fn walk(d: &std::path::Path) -> bool {
        std::fs::read_dir(d).map_or(false, |it| {
            it.flatten().any(|e| {
                let p = e.path();
                if p.is_dir() {
                    walk(&p)
                } else {
                    p.extension().is_some_and(|x| x == "tmp")
                }
            })
        })
    }
    walk(dir)
}

#[tokio::test]
async fn progress_skip_and_proxy_hit() {
    let up = Fake::start().await;
    let files = ["/modules/m/a.png", "/modules/m/звук 1.ogg", "/worlds/w/[карта] & #1.webp"];
    for (i, f) in files.iter().enumerate() {
        up.put(f, data(100_000 + i * 1000, i as u8));
    }
    let mut list = files.to_vec();
    list.push("/modules/m/module.json"); // не статика — пропускается
    up.set_manifest(&list);
    let dir = tempfile::tempdir().unwrap();

    let (log, cb) = collector();
    let r = prefetch(&up.origin, dir.path(), PrefetchOptions::default(), CancellationToken::new(), cb).await.unwrap();
    assert_eq!((r.total_files, r.done_files, r.skipped_files, r.errors), (3, 3, 0, 0));
    assert_eq!(r.done_bytes, r.total_bytes);
    assert!(r.finished && !r.cancelled);
    let log = log.lock().unwrap();
    assert!(!log.is_empty());
    assert!(log.last().unwrap().finished);
    assert_eq!(cache_size(dir.path()).1, 3);
    drop(log);

    // Второй раз — всё свежее, к хосту не ходим.
    let r = prefetch(&up.origin, dir.path(), PrefetchOptions::default(), CancellationToken::new(), |_| {}).await.unwrap();
    assert_eq!((r.done_files, r.skipped_files), (3, 3));
    for f in files {
        assert_eq!(up.count(f), 1);
    }

    // Прокси сразу отдаёт предзагруженное (свежее по манифесту).
    let p = start_proxy(cfg(&up.origin, dir.path(), 0)).await.unwrap();
    let url = format!("{}/worlds/w/%5B%D0%BA%D0%B0%D1%80%D1%82%D0%B0%5D%20%26%20%231.webp", p.local_origin());
    let g = get(&url).await;
    assert_eq!(g.tag(), "HIT");
    assert_eq!(g.body.len(), 102_000);
    assert_eq!(up.count(files[2]), 1);
    p.shutdown().await;
}

#[tokio::test]
async fn errors_are_counted() {
    let up = Fake::start().await;
    up.put("/a.png", data(1000, 1));
    up.put("/b.png", data(2000, 2));
    up.set_manifest(&["/a.png", "/missing.png", "/b.png"]);
    let dir = tempfile::tempdir().unwrap();
    let r = prefetch(&up.origin, dir.path(), PrefetchOptions::default(), CancellationToken::new(), |_| {}).await.unwrap();
    assert_eq!((r.done_files, r.errors), (2, 1));
    assert_eq!(cache_size(dir.path()), (3000, 2));
}

#[tokio::test]
async fn no_manifest_error() {
    let up = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let e = prefetch(&up.origin, dir.path(), PrefetchOptions::default(), CancellationToken::new(), |_| {}).await.unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("манифест"), "{msg}");
}

#[tokio::test]
async fn rate_limit() {
    let up = Fake::start().await;
    up.put("/big.mp3", data(1024 * 1024, 3));
    up.set_manifest(&["/big.mp3"]);
    let dir = tempfile::tempdir().unwrap();
    let (log, cb) = collector();
    let opts = PrefetchOptions { max_bytes_per_sec: Some(512 * 1024), concurrency: 3 };
    let t0 = Instant::now();
    let r = prefetch(&up.origin, dir.path(), opts, CancellationToken::new(), cb).await.unwrap();
    let el = t0.elapsed();
    assert_eq!(r.done_files, 1);
    assert!(el >= Duration::from_millis(1500), "слишком быстро: {el:?}");
    assert!(el < Duration::from_secs(5), "слишком медленно: {el:?}");
    // Не чаще ~5 раз в секунду (плюс первый и последний вызов).
    let n = log.lock().unwrap().len();
    assert!(n >= 3 && n as f64 <= el.as_secs_f64() * 5.0 + 3.0, "вызовов прогресса: {n} за {el:?}");
}

#[tokio::test]
async fn cancel_leaves_no_partial_files() {
    let up = Fake::start().await;
    up.put("/v1.webm", data(4 * 1024 * 1024, 4));
    up.put("/v2.webm", data(4 * 1024 * 1024, 5));
    up.set_manifest(&["/v1.webm", "/v2.webm"]);
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        c2.cancel();
    });
    let opts = PrefetchOptions { max_bytes_per_sec: Some(512 * 1024), concurrency: 2 };
    let t0 = Instant::now();
    let r = prefetch(&up.origin, dir.path(), opts, cancel, |_| {}).await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(3));
    assert!(r.cancelled && r.finished);
    assert_eq!(r.done_files, 0);
    assert_eq!(r.done_bytes, 0);
    assert_eq!(cache_size(dir.path()), (0, 0));
    assert!(!has_tmp(dir.path()), "остался временный файл");
}
