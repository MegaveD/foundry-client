//! Проверка с настоящим сервером Foundry. Запуск:
//! `FC_FOUNDRY_MAIN=<путь к main.js> FC_FOUNDRY_DATA=<папка данных>
//!  cargo test -p fc-proxy --test foundry_integration -- --ignored --nocapture`

mod common;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use fc_proxy::start_proxy;
use hyper::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PORT: u16 = 30998;
const MP3: &str = "/modules/cosrl-escape-from-death-house/assets/sounds/D%26D%20Ambience%20-%20%5BCoS%5D%20-%20Death%20House%20Dungeon.mp3";

/// Убивает node при выходе из теста (в том числе при панике).
struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_port(port: u16, limit: Duration) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

/// Открыть вебсокет socket.io через прокси и вернуть текст первого сообщения.
async fn socket_first_message(port: u16, session: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!(
        "GET /socket.io/?session={session}&EIO=4&transport=websocket HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\nCookie: session={session}\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.unwrap();
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "нет апгрейда: {head}");
    // Кадр сервера без маски: [FIN|opcode][len] [ext len] payload.
    let mut h = [0u8; 2];
    s.read_exact(&mut h).await.unwrap();
    let mut len = (h[1] & 0x7f) as usize;
    if len == 126 {
        let mut e = [0u8; 2];
        s.read_exact(&mut e).await.unwrap();
        len = u16::from_be_bytes(e) as usize;
    } else if len == 127 {
        let mut e = [0u8; 8];
        s.read_exact(&mut e).await.unwrap();
        len = u64::from_be_bytes(e) as usize;
    }
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).await.unwrap();
    String::from_utf8_lossy(&payload).to_string()
}

#[tokio::test]
#[ignore]
async fn real_foundry() {
    let (Ok(main), Ok(data_path)) = (std::env::var("FC_FOUNDRY_MAIN"), std::env::var("FC_FOUNDRY_DATA")) else {
        eprintln!("FC_FOUNDRY_MAIN / FC_FOUNDRY_DATA не заданы — тест пропущен");
        return;
    };
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", PORT)).await.is_err(),
        "порт {PORT} уже занят"
    );
    let t_start = Instant::now();
    let _node = Node(
        Command::new("node")
            .arg(&main)
            .arg(format!("--dataPath={data_path}"))
            .arg(format!("--port={PORT}"))
            .arg("--noupdate")
            .arg("--noupnp")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("не удалось запустить node"),
    );
    assert!(wait_port(PORT, Duration::from_secs(90)).await, "Foundry не открыл порт {PORT}");
    eprintln!("Foundry запущен за {:?}", t_start.elapsed());

    let dir = tempfile::tempdir().unwrap();
    let p = start_proxy(cfg(&format!("http://127.0.0.1:{PORT}"), dir.path(), 30)).await.unwrap();
    let o = p.local_origin();

    // /setup: cookie сессии проходит через прокси.
    let r = get(&format!("{o}/setup")).await;
    let cookie = r.header("set-cookie");
    eprintln!("/setup: {} Set-Cookie: {cookie} Location: {}", r.status, r.header("location"));
    assert!(cookie.starts_with("session="), "нет Set-Cookie: {cookie}");
    let session = cookie.trim_start_matches("session=").split(';').next().unwrap().to_string();

    // Иконка: MISS → HIT.
    let url = format!("{o}/icons/svg/mystery-man.svg");
    let t = Instant::now();
    let a = get(&url).await;
    let ta = t.elapsed();
    let t = Instant::now();
    let b = get(&url).await;
    let tb = t.elapsed();
    eprintln!("mystery-man.svg: {} {} {} байт за {ta:?}; затем {} за {tb:?}", a.status, a.tag(), a.body.len(), b.tag());
    assert_eq!((a.status, a.tag().as_str()), (StatusCode::OK, "MISS"));
    assert_eq!(b.tag(), "HIT");
    assert_eq!(a.body, b.body);
    assert_eq!(a.header("etag"), b.header("etag"));

    // Большой mp3 по Range: 206 сразу, без ожидания всего файла.
    let url = format!("{o}{MP3}");
    let t = Instant::now();
    let r = get_h(&url, &[("range", "bytes=0-1048575")]).await;
    let tr = t.elapsed();
    eprintln!("mp3 Range 0-1048575: {} {} {} байт за {tr:?}, Content-Range: {}", r.status, r.tag(), r.body.len(), r.header("content-range"));
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.body.len(), 1_048_576);
    assert!(r.header("content-range").starts_with("bytes 0-1048575/"));
    assert!(tr < Duration::from_secs(3), "Range отдан слишком медленно: {tr:?}");
    let first = r.body.clone();

    // Ждём фоновую докачку всего файла.
    let t = Instant::now();
    loop {
        let r = get_h(&url, &[("range", "bytes=0-1048575")]).await;
        if r.tag() == "HIT" {
            assert_eq!(r.body, first);
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(120), "фоновая докачка mp3 не завершилась");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (bytes, files) = fc_proxy::cache_size(dir.path());
    eprintln!("mp3 докачан в кеш в фоне за {:?}; кеш: {files} файлов, {bytes} байт", t.elapsed());

    // socket.io через прокси.
    let msg = tokio::time::timeout(Duration::from_secs(10), socket_first_message(p.port(), &session)).await.expect("сокет молчит");
    eprintln!("socket.io первое сообщение: {}", &msg[..msg.len().min(120)]);
    assert!(msg.starts_with("0{"), "{msg}");

    eprintln!("статистика: {:?}", p.stats());
    p.shutdown().await;
}
