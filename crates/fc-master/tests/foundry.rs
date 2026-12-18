//! Тесты запуска Foundry: фейковый main.js и (по запросу) настоящий Foundry.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fc_master::foundry::*;

const FAKE_MAIN: &str = r#"
const net = require("net");
const port = Number((process.argv.find(a => a.startsWith("--port=")) || "=0").split("=")[1]);
console.log("ARGS " + JSON.stringify(process.argv.slice(2)));
console.error("\x1b[31mошибка-тест\x1b[39m из stderr");
if (process.env.FC_STUBBORN) process.exit = () => console.log("exit ignored");
net.createServer().listen(port, () => console.log("listening " + port));
process.on("exit", () => console.log("Shutting down fake"));
"#;

/// Фейковая установка: <tmp>/inst/resources/app/main.js и папка данных.
fn fake_install(stubborn: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let t = tempfile::Builder::new().prefix("fc-master-foundry-").tempdir().unwrap();
    let app = t.path().join("inst").join("resources").join("app");
    std::fs::create_dir_all(&app).unwrap();
    let src = if stubborn { format!("process.env.FC_STUBBORN='1';{FAKE_MAIN}") } else { FAKE_MAIN.to_string() };
    std::fs::write(app.join("main.js"), src).unwrap();
    let data = t.path().join("data с пробелом");
    std::fs::create_dir_all(data.join("Data")).unwrap();
    std::fs::create_dir_all(data.join("Config")).unwrap();
    let inst = t.path().join("inst");
    (t, inst, data)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn collector() -> (Arc<Mutex<Vec<String>>>, impl Fn(String) + Send + Sync + 'static) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    (log, move |line: String| l.lock().unwrap().push(line))
}

fn wait_for(log: &Arc<Mutex<Vec<String>>>, needle: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if log.lock().unwrap().iter().any(|l| l.contains(needle)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn resolve_real_install() {
    let inst = Path::new("D:/foundry/Foundry Virtual Tabletop");
    if !inst.exists() {
        eprintln!("нет реальной установки Foundry — пропуск");
        return;
    }
    let main = resolve_main_js(inst).unwrap();
    assert!(main.ends_with("resources/app/main.js"), "{}", main.display());
    assert_eq!(resolve_main_js(&inst.join("resources").join("app")).unwrap(), main);
    assert_eq!(resolve_main_js(&main).unwrap(), main);
    assert!(public_dir(inst).unwrap().join("icons").is_dir());
    let err = resolve_main_js(Path::new("D:/foundry")).unwrap_err().to_string();
    assert!(err.contains("не найден Foundry"), "{err}");
    let err = resolve_main_js(Path::new("D:/нет/такой/папки")).unwrap_err().to_string();
    assert!(err.contains("не найдена"), "{err}");
}

#[test]
fn node_version_works() {
    let v = node_version(None).unwrap();
    assert!(v.starts_with('v'), "{v}");
    let err = node_version(Some(Path::new("C:/нет/node.exe"))).unwrap_err().to_string();
    assert!(err.contains("Node.js не найден"), "{err}");
}

#[test]
fn worlds_list() {
    let t = tempfile::tempdir().unwrap();
    let w = t.path().join("Data").join("worlds");
    for (id, json) in [
        ("strahd", r#"{"id":"strahd","title":"Проклятие Страда","system":"dnd5e"}"#),
        ("alpha", r#"{"id":"alpha","title":"Alpha","system":"dnd5e"}"#),
        ("broken", "{ битый"),
    ] {
        std::fs::create_dir_all(w.join(id)).unwrap();
        std::fs::write(w.join(id).join("world.json"), json).unwrap();
    }
    std::fs::create_dir_all(w.join("nojson")).unwrap();
    let list = list_worlds(t.path()).unwrap();
    assert_eq!(
        list,
        vec![
            WorldInfo { id: "alpha".into(), title: "Alpha".into(), system: "dnd5e".into() },
            WorldInfo { id: "strahd".into(), title: "Проклятие Страда".into(), system: "dnd5e".into() },
        ]
    );
    let empty = tempfile::tempdir().unwrap();
    assert!(list_worlds(empty.path()).unwrap().is_empty());
    assert!(list_worlds(&empty.path().join("нет")).is_err());
}

#[test]
fn start_log_stop_and_busy_port() {
    let (_t, inst, data) = fake_install(false);
    let port = free_port();
    let opts = LaunchOptions {
        paths: FoundryPaths { install_dir: inst.clone(), data_path: data.clone(), node_path: None },
        port,
        world: Some("my-world".into()),
    };
    let (log, on_log) = collector();
    let mut p = FoundryProcess::start(&opts, on_log).unwrap();
    assert!(p.pid() > 0);
    assert!(wait_for(&log, &format!("listening {port}"), Duration::from_secs(15)), "{:?}", log.lock().unwrap());
    assert!(p.is_running());

    let lines = log.lock().unwrap().clone();
    let args = lines.iter().find(|l| l.starts_with("ARGS ")).expect("нет строки с аргументами");
    let args: Vec<String> = serde_json::from_str(&args[5..]).unwrap();
    let data_abs = std::path::absolute(&data).unwrap();
    assert!(args.contains(&format!("--dataPath={}", data_abs.display())), "{args:?}");
    assert!(args.contains(&format!("--port={port}")));
    assert!(args.contains(&"--world=my-world".to_string()));
    assert!(args.contains(&"--noupdate".to_string()) && args.contains(&"--noupnp".to_string()));
    assert!(!args.iter().any(|a| a.ends_with("main.js")), "main.js не должен попадать в аргументы: {args:?}");
    // stderr приходит, ANSI-цвета вырезаны, кириллица цела.
    assert!(lines.iter().any(|l| l == "ошибка-тест из stderr"), "{lines:?}");

    // Второй запуск на том же порту — понятная ошибка.
    let (_l2, on_log2) = collector();
    let err = FoundryProcess::start(&opts, on_log2).err().expect("должна быть ошибка").to_string();
    assert!(err.contains(&format!("Порт {port} уже занят")), "{err}");

    let t0 = Instant::now();
    p.stop().unwrap();
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(3), "остановка заняла {took:?}");
    assert!(!p.is_running());
    assert!(!p.was_killed());
    assert!(log.lock().unwrap().iter().any(|l| l == "Shutting down fake"), "{:?}", log.lock().unwrap());
    assert!(log.lock().unwrap().iter().any(|l| l.contains("штатная остановка")));
    assert!(!port_in_use(port));
    p.stop().unwrap(); // повторная остановка — без ошибки
}

#[test]
fn stubborn_process_is_killed() {
    let (_t, inst, data) = fake_install(true);
    let port = free_port();
    let opts = LaunchOptions { paths: FoundryPaths { install_dir: inst, data_path: data, node_path: None }, port, world: None };
    let (log, on_log) = collector();
    let mut p = FoundryProcess::start(&opts, on_log).unwrap();
    assert!(wait_for(&log, "listening", Duration::from_secs(15)));
    let t0 = Instant::now();
    p.stop().unwrap();
    assert!(t0.elapsed() >= Duration::from_secs(9));
    assert!(p.was_killed());
    assert!(!p.is_running());
    assert!(!port_in_use(port));
}

#[test]
fn start_checks() {
    let (_t, inst, data) = fake_install(false);
    let mk = |install: PathBuf, data: PathBuf, port: u16| LaunchOptions {
        paths: FoundryPaths { install_dir: install, data_path: data, node_path: None },
        port,
        world: None,
    };
    let err = FoundryProcess::start(&mk(inst.join("нет"), data.clone(), free_port()), |_| {}).err().unwrap().to_string();
    assert!(err.contains("не найдена"), "{err}");
    let err = FoundryProcess::start(&mk(inst.clone(), data.join("нет"), free_port()), |_| {}).err().unwrap().to_string();
    assert!(err.contains("Папка данных"), "{err}");

    // Свежий lock — папка занята другим Foundry.
    let lock = data.join("Config").join("options.json.lock");
    std::fs::create_dir_all(&lock).unwrap();
    let err = FoundryProcess::start(&mk(inst.clone(), data.clone(), free_port()), |_| {}).err().unwrap().to_string();
    assert!(err.contains("уже занята"), "{err}");
    std::fs::remove_dir(&lock).unwrap();

    // Порт занят чужой программой.
    let busy = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let err = FoundryProcess::start(&mk(inst, data, port), |_| {}).err().unwrap().to_string();
    assert!(err.contains("уже занят"), "{err}");
}

/// Настоящий Foundry. Запуск:
/// FC_FOUNDRY_INSTALL=... FC_FOUNDRY_DATA=... cargo test -p fc-master -- --ignored real_foundry --nocapture
#[test]
#[ignore]
fn real_foundry_start_stop() {
    let (Ok(inst), Ok(data)) = (std::env::var("FC_FOUNDRY_INSTALL"), std::env::var("FC_FOUNDRY_DATA")) else {
        panic!("нужны переменные FC_FOUNDRY_INSTALL и FC_FOUNDRY_DATA");
    };
    let port = 30997;
    println!("node: {}", node_version(None).unwrap());
    let opts = LaunchOptions {
        paths: FoundryPaths { install_dir: inst.into(), data_path: data.into(), node_path: None },
        port,
        world: None,
    };
    let (log, on_log) = collector();
    let started = Instant::now();
    let mut p = FoundryProcess::start(&opts, on_log).unwrap();
    let ok = wait_for(&log, &format!("Server started and listening on port {port}"), Duration::from_secs(90));
    println!("запуск занял {:?}", started.elapsed());
    if !ok {
        let _ = p.stop();
        panic!("сервер не сообщил о запуске: {:#?}", log.lock().unwrap());
    }
    std::thread::sleep(Duration::from_secs(1));
    let t0 = Instant::now();
    p.stop().unwrap();
    println!("остановка заняла {:?}, принудительно: {}", t0.elapsed(), p.was_killed());
    let lines = log.lock().unwrap().clone();
    println!("---- лог ----");
    for l in &lines {
        println!("{l}");
    }
    assert!(!p.is_running());
    assert!(lines.iter().any(|l| l.contains("Shutting down")) || !p.was_killed(), "остановка была не мягкой");
    assert!(!p.was_killed());
    assert!(lines.iter().any(|l| l.contains("Foundry Client: штатная остановка")));
    // Foundry снял свою блокировку папки данных — значит, вышел штатно.
    let lock = std::path::Path::new(&std::env::var("FC_FOUNDRY_DATA").unwrap()).join("Config/options.json.lock");
    assert!(!lock.exists(), "lock-файл остался");
    assert!(!port_in_use(port), "порт не освободился");
}
