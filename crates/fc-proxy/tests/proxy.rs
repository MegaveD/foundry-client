//! Тесты прокси с фейковым хостом.

mod common;

use std::time::{Duration, Instant};

use common::*;
use fc_proxy::{cache_size, start_proxy};
use hyper::{Method, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn miss_then_hit() {
    let up = Fake::start().await;
    let d = data(300_000, 1);
    up.put("/icons/a.png", d.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let url = format!("{}/icons/a.png", p.local_origin());

    let r = get(&url).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.tag(), "MISS");
    assert_eq!(r.body.as_ref(), d.as_slice());

    let r = get(&url).await;
    assert_eq!(r.tag(), "HIT");
    assert_eq!(r.body.as_ref(), d.as_slice());
    assert_eq!(r.header("content-length"), d.len().to_string());
    assert_eq!(r.header("cache-control"), "no-cache");
    assert_eq!(r.header("content-type"), "application/x-test");
    assert!(r.header("etag").starts_with("W/\""));
    assert_eq!(up.count("/icons/a.png"), 1, "второй запрос не должен доходить до хоста");

    // 304 от прокси на If-None-Match браузера.
    let etag = r.header("etag");
    let r = get_h(&url, &[("if-none-match", &etag)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert_eq!(up.count("/icons/a.png"), 1);

    // HEAD из кеша.
    let r = request(Method::HEAD, &url, &[], b"").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.tag(), "HIT");
    assert_eq!(r.header("content-length"), d.len().to_string());
    assert!(r.body.is_empty());

    let s = p.stats();
    assert_eq!((s.misses, s.hits), (1, 3));
    assert_eq!(cache_size(dir.path()), (d.len() as u64, 1));
    p.shutdown().await;
}

#[tokio::test]
async fn cyrillic_spaces_ampersand() {
    let up = Fake::start().await;
    let path = "/modules/тест папка/D&D Ambience - [CoS] #1.mp3";
    let d = data(50_000, 2);
    up.put(path, d.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let url = format!(
        "{}/modules/%D1%82%D0%B5%D1%81%D1%82%20%D0%BF%D0%B0%D0%BF%D0%BA%D0%B0/D%26D%20Ambience%20-%20%5BCoS%5D%20%231.mp3",
        p.local_origin()
    );
    let r = get(&url).await;
    assert_eq!((r.status, r.tag().as_str()), (StatusCode::OK, "MISS"));
    assert_eq!(r.body.as_ref(), d.as_slice());
    let r = get(&url).await;
    assert_eq!(r.tag(), "HIT");
    assert_eq!(r.body.as_ref(), d.as_slice());
    assert_eq!(up.count(path), 1);
    p.shutdown().await;
}

#[tokio::test]
async fn range_miss_background_fill_then_hit() {
    let up = Fake::start().await;
    let path = "/music/track.ogg";
    let d = data(2 * 1024 * 1024, 3);
    up.put(path, d.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let url = format!("{}{path}", p.local_origin());

    let r = get_h(&url, &[("range", "bytes=0-1023")]).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.tag(), "MISS");
    assert_eq!(r.header("content-range"), format!("bytes 0-1023/{}", d.len()));
    assert_eq!(r.body.as_ref(), &d[..1024]);

    // Ждём фоновую докачку.
    let t0 = Instant::now();
    let r = loop {
        let r = get_h(&url, &[("range", "bytes=1000-1999")]).await;
        if r.tag() == "HIT" {
            break r;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "фоновая докачка не завершилась");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.header("content-range"), format!("bytes 1000-1999/{}", d.len()));
    assert_eq!(r.body.as_ref(), &d[1000..2000]);
    let before = up.count(path);

    // Хвост файла и полный файл с диска.
    let r = get_h(&url, &[("range", "bytes=-100")]).await;
    assert_eq!(r.body.as_ref(), &d[d.len() - 100..]);
    let r = get(&url).await;
    assert_eq!((r.status, r.tag().as_str()), (StatusCode::OK, "HIT"));
    assert_eq!(r.body.as_ref(), d.as_slice());

    // Диапазон за концом файла.
    let r = get_h(&url, &[("range", "bytes=99999999-")]).await;
    assert_eq!(r.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(r.header("content-range"), format!("bytes */{}", d.len()));
    assert_eq!(up.count(path), before, "попадания не должны ходить к хосту");
    p.shutdown().await;
}

#[tokio::test]
async fn changed_file_is_refetched() {
    let up = Fake::start().await;
    let path = "/tokens/goblin.webp";
    let v1 = data(10_000, 4);
    let v2 = data(10_000, 5);
    up.put(path, v1.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 0)).await.unwrap();
    let url = format!("{}{path}", p.local_origin());

    assert_eq!(get(&url).await.tag(), "MISS");
    let r = get(&url).await;
    assert_eq!(r.tag(), "REVALIDATED");
    assert_eq!(r.body.as_ref(), v1.as_slice());
    assert_eq!(up.count(path), 2);

    up.put(path, v2.clone()); // тот же размер, новый mtime → новый ETag
    let r = get(&url).await;
    assert_eq!(r.tag(), "MISS");
    assert_eq!(r.body.as_ref(), v2.as_slice(), "после изменения на хосте должно прийти новое");
    let r = get(&url).await;
    assert_eq!(r.tag(), "REVALIDATED");
    assert_eq!(r.body.as_ref(), v2.as_slice());
    assert_eq!(p.stats().revalidated, 2);
    p.shutdown().await;
}

#[tokio::test]
async fn fresh_by_time_window() {
    let up = Fake::start().await;
    up.put("/a.jpg", data(1000, 6));
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 1)).await.unwrap();
    let url = format!("{}/a.jpg", p.local_origin());
    assert_eq!(get(&url).await.tag(), "MISS");
    assert_eq!(get(&url).await.tag(), "HIT");
    assert_eq!(up.count("/a.jpg"), 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(get(&url).await.tag(), "REVALIDATED");
    assert_eq!(up.count("/a.jpg"), 2);
    p.shutdown().await;
}

#[tokio::test]
async fn fresh_by_manifest() {
    let up = Fake::start().await;
    let d = data(5000, 7);
    up.put("/maps/дом.png", d.clone());
    up.set_manifest(&["/maps/дом.png"]);
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 0)).await.unwrap();
    let url = format!("{}/maps/%D0%B4%D0%BE%D0%BC.png", p.local_origin());
    assert_eq!(get(&url).await.tag(), "MISS");
    let r = get(&url).await;
    assert_eq!(r.tag(), "HIT");
    assert_eq!(r.body.as_ref(), d.as_slice());
    assert_eq!(up.count("/maps/дом.png"), 1, "совпадение с манифестом — без запроса к хосту");
    p.shutdown().await;
}

#[tokio::test]
async fn stale_when_upstream_down() {
    let up = Fake::start().await;
    let d = data(20_000, 8);
    up.put("/a.svg", d.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 0)).await.unwrap();
    let url = format!("{}/a.svg", p.local_origin());
    assert_eq!(get(&url).await.tag(), "MISS");
    up.stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let r = get(&url).await;
    assert_eq!((r.status, r.tag().as_str()), (StatusCode::OK, "STALE"));
    assert_eq!(r.body.as_ref(), d.as_slice());
    assert_eq!(p.stats().stale_on_error, 1);
    // Некешируемое при выключенном хосте — 502.
    let r = get(&format!("{}/game", p.local_origin())).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    p.shutdown().await;
}

#[tokio::test]
async fn non_cacheable_goes_to_upstream() {
    let up = Fake::start().await;
    up.put("/img.png", data(3000, 9));
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let o = p.local_origin();

    for _ in 0..2 {
        let r = get(&format!("{o}/page.html")).await;
        assert_eq!(r.body.as_ref(), b"<html>page</html>");
        assert_eq!(r.tag(), "");
        let r = get(&format!("{o}/data.json")).await;
        assert_eq!(r.body.as_ref(), b"{\"a\":1}");
        let r = get(&format!("{o}/img.png?v=3")).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.tag(), "");
        let r = request(Method::POST, &format!("{o}/img.png"), &[], b"hello").await;
        assert_eq!(r.body.as_ref(), b"POST:hello");
    }
    assert_eq!(up.count("/page.html"), 2);
    assert_eq!(up.count("/data.json"), 2);
    assert_eq!(up.count("/img.png"), 4); // 2 GET с query + 2 POST
    assert_eq!(cache_size(dir.path()), (0, 0), "в кеш ничего не должно попасть");

    // fc-retry — кешируется под ключом без query.
    assert_eq!(get(&format!("{o}/img.png?fc-retry=2")).await.tag(), "MISS");
    assert_eq!(get(&format!("{o}/img.png")).await.tag(), "HIT");
    assert_eq!(up.count("/img.png"), 5);
    assert_eq!(p.stats().passthrough, 8);
    p.shutdown().await;
}

#[tokio::test]
async fn cookies_and_location() {
    let up = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let o = p.local_origin();
    let r = get_h(&format!("{o}/cookie"), &[("cookie", "session=xyz; a=b")]).await;
    assert_eq!(r.body.as_ref(), b"session=xyz; a=b");
    assert_eq!(r.header("set-cookie"), "session=abc; Path=/; SameSite=Strict");
    let r = get(&format!("{o}/redirect")).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), format!("{o}/game"));
    p.shutdown().await;
}

#[tokio::test]
async fn websocket_upgrade() {
    let up = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", p.port())).await.unwrap();
    s.write_all(
        b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
    )
    .await
    .unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.unwrap();
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    for msg in [&b"hello-ws"[..], &b"second message"[..]] {
        s.write_all(msg).await.unwrap();
        let mut back = vec![0u8; msg.len()];
        tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut back)).await.unwrap().unwrap();
        assert_eq!(back, msg);
    }
    // После shutdown туннель закрывается.
    p.shutdown().await;
    let mut rest = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut rest)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0);
}

#[tokio::test]
async fn client_abort_still_fills_cache() {
    let up = Fake::start().await;
    let path = "/video/intro.webm";
    let d = data(4 * 1024 * 1024, 10);
    up.put_slow(path, d.clone());
    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();
    {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", p.port())).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 100_000];
        s.read_exact(&mut buf).await.unwrap();
        // соединение закрывается на выходе из блока
    }
    let t0 = Instant::now();
    loop {
        let (bytes, files) = cache_size(dir.path());
        if files == 1 {
            assert_eq!(bytes, d.len() as u64);
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(15), "докачка после обрыва клиента не завершилась");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let r = get(&format!("{}{path}", p.local_origin())).await;
    assert_eq!(r.tag(), "HIT");
    assert_eq!(r.body.as_ref(), d.as_slice());
    assert_eq!(up.count(path), 1);
    p.shutdown().await;
}

#[tokio::test]
async fn clear_cache_works() {
    let up = Fake::start().await;
    up.put("/a.png", data(1000, 11));
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("srv");
    let p = start_proxy(cfg(&up.origin, &cache, 30)).await.unwrap();
    get(&format!("{}/a.png", p.local_origin())).await;
    p.shutdown().await;
    assert_eq!(cache_size(&cache).1, 1);
    fc_proxy::clear_cache(&cache).unwrap();
    assert_eq!(cache_size(&cache), (0, 0));
    assert!(cache.exists());
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
}

#[tokio::test]
async fn optimized_opus_served_and_fallback_on_404() {
    use fc_proxy::manifest::{AssetEntry, AssetManifest};

    let up = Fake::start().await;
    let orig = data(20_000, 31);
    let opus = data(4_000, 32);
    up.put("/music/boss.mp3", orig.clone());
    up.put("/fc-media-opt/music/boss.mp3.ogg", opus.clone());
    up.put("/music/fallback.mp3", orig.clone());

    up.set_raw_manifest(AssetManifest {
        version: 1,
        generated_ms: 0,
        host_id: None,
        world_id: None,
        entries: vec![
            AssetEntry {
                path: "music/boss.mp3".into(),
                size: orig.len() as u64,
                mtime_ms: up.mtime("/music/boss.mp3"),
                opt_path: Some("fc-media-opt/music/boss.mp3.ogg".into()),
                opt_size: Some(opus.len() as u64),
                opt_mtime_ms: Some(up.mtime("/fc-media-opt/music/boss.mp3.ogg")),
            },
            AssetEntry {
                path: "music/fallback.mp3".into(),
                size: orig.len() as u64,
                mtime_ms: up.mtime("/music/fallback.mp3"),
                opt_path: Some("fc-media-opt/music/missing.mp3.ogg".into()),
                opt_size: Some(100),
                opt_mtime_ms: Some(1000),
            },
        ],
    });

    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&up.origin, dir.path(), 30)).await.unwrap();

    // 1. Запрос .mp3 прозрачно получает сжатый .ogg и кеширует его под .mp3.
    let r1 = get(&format!("{}/music/boss.mp3", p.local_origin())).await;
    assert_eq!(r1.status, 200);
    assert_eq!(r1.tag(), "MISS");
    assert_eq!(r1.header("content-type"), "audio/ogg");
    assert_eq!(r1.body.as_ref(), opus.as_slice());
    assert_eq!(up.count("/music/boss.mp3"), 0);
    assert_eq!(up.count("/fc-media-opt/music/boss.mp3.ogg"), 1);

    // Повторный запрос — HIT из кеша с audio/ogg.
    let r2 = get(&format!("{}/music/boss.mp3", p.local_origin())).await;
    assert_eq!(r2.status, 200);
    assert_eq!(r2.tag(), "HIT");
    assert_eq!(r2.header("content-type"), "audio/ogg");
    assert_eq!(r2.body.as_ref(), opus.as_slice());
    assert_eq!(up.count("/fc-media-opt/music/boss.mp3.ogg"), 1);

    // 2. Если сжатая копия пропала (404), прокси откатывается на оригинал .mp3.
    let r3 = get(&format!("{}/music/fallback.mp3", p.local_origin())).await;
    assert_eq!(r3.status, 200);
    assert_eq!(r3.header("content-type"), "audio/mpeg");
    assert_eq!(r3.body.as_ref(), orig.as_slice());
    assert_eq!(up.count("/music/fallback.mp3"), 1);

    p.shutdown().await;
}
