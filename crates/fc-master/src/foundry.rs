//! Запуск сервера Foundry мастера: `node <install>/resources/app/main.js
//! --dataPath=<data> --port=<port> [--world=<id>] --noupdate --noupnp`.
//! Лицензию и пароли не трогаем: если Foundry не активирован, он сам покажет
//! экран лицензии в браузере.
//!
//! Как устроена остановка. На Windows нельзя послать Ctrl+C (SIGINT) процессу
//! без окна консоли, поэтому node запускается не с main.js, а с маленькой
//! обёрткой `fc-launch.mjs`. Обёртка подключает main.js и слушает свой stdin:
//! строка `stop` или закрытие stdin → `process.exit(0)`, а на выходе Foundry
//! сам штатно закрывает сервер («Shutting down …»). Если приложение упадёт,
//! stdin закроется сам, и Foundry тоже завершится — «висящих» серверов нет.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context};
use serde::{Deserialize, Serialize};

/// Пути, которые мастер указывает в настройках.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FoundryPaths {
    /// Папка установки Foundry (где лежит `Foundry Virtual Tabletop.exe`)
    /// или сразу `resources/app` — принимаются оба варианта.
    pub install_dir: PathBuf,
    /// Папка данных пользователя (внутри неё `Data`, `Config`, `Logs`).
    pub data_path: PathBuf,
    /// Путь к node.exe. Пустой — искать `node` в PATH.
    pub node_path: Option<PathBuf>,
}

/// Флаг WinAPI: не создавать окно консоли для дочернего процесса.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Сколько ждать мягкой остановки, прежде чем завершить принудительно.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Текст скрипта-обёртки. Первый аргумент — путь к main.js, он убирается из
/// `process.argv`, чтобы Foundry видел только свои `--dataPath=…` и прочие.
const LAUNCH_SCRIPT: &str = r#"// Обёртка Foundry Client: запускает Foundry и даёт остановить его мягко.
// Создаётся приложением автоматически, править не нужно.
import { pathToFileURL } from "node:url";

const mainJs = process.argv[2];
process.argv.splice(2, 1);

let buffer = "";
let quitting = false;
const quit = () => {
  if (quitting) return;
  quitting = true;
  console.log("Foundry Client: штатная остановка сервера");
  process.exit(0);
};
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let i;
  while ((i = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, i).trim();
    buffer = buffer.slice(i + 1);
    if (line === "stop") quit();
  }
});
process.stdin.on("end", quit);
process.stdin.on("close", quit);
process.stdin.on("error", quit);

await import(pathToFileURL(mainJs).href);
"#;

/// Автоматически найденные пути Foundry на этом ПК.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DetectedPaths {
    pub install_dir: Option<String>,
    pub data_path: Option<String>,
}

/// Попробовать найти стандартную установку Foundry VTT и папку данных на Windows.
pub fn detect_foundry_paths() -> DetectedPaths {
    let mut install_candidates = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        install_candidates.push(PathBuf::from(&pf).join("Foundry Virtual Tabletop"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        install_candidates.push(PathBuf::from(&pf86).join("Foundry Virtual Tabletop"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        install_candidates.push(PathBuf::from(&local).join("Programs").join("Foundry Virtual Tabletop"));
    }
    let install_dir = install_candidates
        .into_iter()
        .find(|p| resolve_main_js(p).is_ok())
        .map(|p| p.to_string_lossy().to_string());

    let mut data_candidates = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        data_candidates.push(PathBuf::from(&local).join("FoundryVTT"));
    }
    let data_path = data_candidates
        .into_iter()
        .find(|p| p.join("Data").is_dir())
        .map(|p| p.to_string_lossy().to_string());

    DetectedPaths { install_dir, data_path }
}

/// Найти `main.js` по папке установки. Ошибка с понятным русским текстом.
///
/// Принимает: папку установки (с `Foundry Virtual Tabletop.exe`), папку
/// `resources/app` или сам файл `main.js`.
pub fn resolve_main_js(install_dir: &Path) -> anyhow::Result<PathBuf> {
    if install_dir.as_os_str().is_empty() {
        bail!("Не указана папка установки Foundry.");
    }
    if !install_dir.exists() {
        bail!("Папка «{}» не найдена.", install_dir.display());
    }
    if install_dir.is_file() {
        let is_main = install_dir
            .file_name()
            .map(|n| n.eq_ignore_ascii_case("main.js"))
            .unwrap_or(false);
        if is_main {
            return Ok(install_dir.to_path_buf());
        }
        // Указали сам exe — берём папку, где он лежит.
        if let Some(parent) = install_dir.parent() {
            if let Ok(p) = resolve_main_js(parent) {
                return Ok(p);
            }
        }
        bail!(
            "«{}» — это не main.js. Укажите папку установки Foundry (где лежит «Foundry Virtual Tabletop.exe»).",
            install_dir.display()
        );
    }
    let candidates = [
        install_dir.join("resources").join("app").join("main.js"),
        install_dir.join("main.js"),
        install_dir.join("app").join("main.js"),
    ];
    for c in candidates {
        if c.is_file() {
            return Ok(c);
        }
    }
    bail!(
        "В папке «{}» не найден Foundry (нет resources\\app\\main.js). Укажите папку установки Foundry — ту, где лежит «Foundry Virtual Tabletop.exe».",
        install_dir.display()
    )
}

/// Папка `resources/app/public` для установки Foundry (для манифеста ассетов).
/// None, если найти не удалось.
pub fn public_dir(install_dir: &Path) -> Option<PathBuf> {
    let main = resolve_main_js(install_dir).ok()?;
    let p = main.parent()?.join("public");
    p.is_dir().then_some(p)
}

/// Подходит ли версия node для Foundry v13 (20.18 ≤ версия < 23).
/// Другие версии часто тоже работают, поэтому это только предупреждение.
pub fn node_version_supported(version: &str) -> bool {
    let v = version.trim().trim_start_matches(['v', 'V']);
    let mut it = v.split('.').map(|s| s.parse::<u32>().unwrap_or(0));
    let major = it.next().unwrap_or(0);
    let minor = it.next().unwrap_or(0);
    (major == 20 && minor >= 18) || major == 21 || major == 22
}

fn node_command(node_path: Option<&Path>) -> Command {
    let exe: &Path = match node_path {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("node"),
    };
    #[allow(unused_mut)]
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Проверить версию node (`node --version`), вернуть строку вида `v22.11.0`.
/// Foundry v13 требует Node 20.18–22; другую версию вернуть с предупреждением
/// (не ошибкой) — решает интерфейс (см. [`node_version_supported`]).
pub fn node_version(node_path: Option<&Path>) -> anyhow::Result<String> {
    let out = node_command(node_path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!("Node.js не найден. Установите Node.js 22 LTS с nodejs.org или укажите путь к node.exe в настройках.")
            } else {
                anyhow!("Не удалось запустить node: {e}")
            }
        })?;
    if !out.status.success() {
        bail!("node не смог показать свою версию (код выхода {:?}).", out.status.code());
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() {
        bail!("node не вернул номер версии.");
    }
    Ok(v)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchOptions {
    pub paths: FoundryPaths,
    pub port: u16,
    /// Мир для автозапуска (id папки в Data/worlds) или None.
    pub world: Option<String>,
}

/// Мир из Data/worlds/<id>/world.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorldInfo {
    pub id: String,
    pub title: String,
    pub system: String,
}

/// Прочитать JSON-файл, допуская BOM в начале.
pub(crate) fn read_json_file(path: &Path) -> anyhow::Result<serde_json::Value> {
    let bytes = std::fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(serde_json::from_slice(bytes)?)
}

/// Строковое поле JSON (строка или число → строка).
pub(crate) fn json_str(v: &serde_json::Value, key: &str) -> Option<String> {
    match v.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Список миров в `<data_path>/Data/worlds`. Битые и неполные пропускаются.
pub fn list_worlds(data_path: &Path) -> anyhow::Result<Vec<WorldInfo>> {
    if !data_path.is_dir() {
        bail!("Папка данных «{}» не найдена.", data_path.display());
    }
    let dir = data_path.join("Data").join("worlds");
    let mut worlds = Vec::new();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(worlds),
        Err(e) => return Err(anyhow!("Не удалось прочитать папку миров «{}»: {e}", dir.display())),
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().to_string();
        let Ok(json) = read_json_file(&path.join("world.json")) else {
            log::warn!("пропущен мир без читаемого world.json: {}", path.display());
            continue;
        };
        if !json.is_object() {
            continue;
        }
        let id = json_str(&json, "id").unwrap_or_else(|| folder.clone());
        let title = json_str(&json, "title").unwrap_or_else(|| id.clone());
        let system = json_str(&json, "system").unwrap_or_default();
        worlds.push(WorldInfo { id: folder, title, system });
    }
    worlds.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()).then(a.id.cmp(&b.id)));
    Ok(worlds)
}

/// Убрать ANSI-последовательности (цвета) из строки лога.
pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                // CSI: параметры до конечного символа 0x40..=0x7E.
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: до BEL или ESC \
                while let Some(c) = chars.next() {
                    if c == '\u{07}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn spawn_log_reader(
    stream: impl Read + Send + 'static,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("foundry-log".into())
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        while matches!(buf.last(), Some(b'\n' | b'\r')) {
                            buf.pop();
                        }
                        let line = strip_ansi(&String::from_utf8_lossy(&buf));
                        on_log(line);
                    }
                }
            }
        })
        .expect("не удалось создать поток чтения лога")
}

/// Занят ли TCP-порт на этом компьютере.
pub fn port_in_use(port: u16) -> bool {
    if TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_err() {
        return true;
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// Занята ли папка данных другим запущенным Foundry (свежий lock-файл).
/// Foundry обновляет `Config/options.json.lock` каждые ~5 с и считает его
/// устаревшим через 10 с — так же поступаем и мы.
pub fn data_path_locked(data_path: &Path) -> bool {
    let lock = data_path.join("Config").join("options.json.lock");
    let Ok(meta) = std::fs::metadata(&lock) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age < Duration::from_secs(10),
        Err(_) => true, // время изменения в будущем — считаем занятым
    }
}

fn launch_script_path() -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join("foundry-client");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Не удалось создать временную папку «{}»", dir.display()))?;
    let path = dir.join("fc-launch.mjs");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(LAUNCH_SCRIPT) {
        // Пишем через временный файл: два окна приложения не помешают друг другу.
        let tmp = dir.join(format!("fc-launch.{}.tmp", std::process::id()));
        std::fs::write(&tmp, LAUNCH_SCRIPT)
            .with_context(|| format!("Не удалось записать «{}»", tmp.display()))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            if std::fs::read_to_string(&path).ok().as_deref() != Some(LAUNCH_SCRIPT) {
                return Err(anyhow!("Не удалось записать «{}»: {e}", path.display()));
            }
        }
    }
    Ok(path)
}

/// Запущенный процесс Foundry.
pub struct FoundryProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    pid: u32,
    exited: bool,
    killed: bool,
    readers: Vec<JoinHandle<()>>,
}

impl FoundryProcess {
    /// Запустить. `on_log` вызывается для каждой строки stdout/stderr (из
    /// фонового потока). Окно консоли не показывать (CREATE_NO_WINDOW).
    pub fn start(opts: &LaunchOptions, on_log: impl Fn(String) + Send + Sync + 'static) -> anyhow::Result<Self> {
        let main_js = resolve_main_js(&opts.paths.install_dir)?;
        let data = &opts.paths.data_path;
        if data.as_os_str().is_empty() {
            bail!("Не указана папка данных Foundry.");
        }
        if !data.is_dir() {
            bail!("Папка данных «{}» не найдена. Создайте её или выберите другую.", data.display());
        }
        let data = std::path::absolute(data).unwrap_or_else(|_| data.clone());
        if data.to_string_lossy().contains('=') {
            bail!("Путь к папке данных не должен содержать знак «=» — Foundry его не поймёт. Переименуйте папку.");
        }
        if opts.port == 0 {
            bail!("Не указан порт сервера.");
        }
        if data_path_locked(&data) {
            bail!(
                "Эта папка данных уже занята другим запущенным Foundry. Закройте его (в том числе обычное приложение Foundry) и попробуйте снова."
            );
        }
        if port_in_use(opts.port) {
            bail!(
                "Порт {} уже занят — возможно, Foundry уже запущен или порт использует другая программа. Закройте её или выберите другой порт.",
                opts.port
            );
        }
        if let Some(w) = &opts.world {
            if w.is_empty() || w.contains(['/', '\\', '=']) || w.contains("..") {
                bail!("Неверное имя мира «{w}».");
            }
        }
        let script = launch_script_path()?;

        let mut cmd = node_command(opts.paths.node_path.as_deref());
        cmd.arg(&script)
            .arg(&main_js)
            .arg(format!("--dataPath={}", data.display()))
            .arg(format!("--port={}", opts.port));
        if let Some(w) = &opts.world {
            cmd.arg(format!("--world={w}"));
        }
        cmd.arg("--noupdate").arg("--noupnp");
        if let Some(dir) = main_js.parent() {
            cmd.current_dir(dir);
        }
        // Чтобы node не раскрашивал вывод (цвета мы бы всё равно вырезали).
        cmd.env("NO_COLOR", "1").env("FORCE_COLOR", "0");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!("Node.js не найден. Установите Node.js 22 LTS с nodejs.org или укажите путь к node.exe в настройках.")
            } else {
                anyhow!("Не удалось запустить Foundry: {e}")
            }
        })?;
        let pid = child.id();
        let on_log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_log);
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(spawn_log_reader(out, on_log.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(spawn_log_reader(err, on_log));
        }
        let stdin = child.stdin.take();
        Ok(Self { child, stdin, pid, exited: false, killed: false, readers })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Жив ли процесс.
    pub fn is_running(&mut self) -> bool {
        if self.exited {
            return false;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.exited = true;
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Пришлось ли при последней остановке завершать процесс принудительно.
    pub fn was_killed(&self) -> bool {
        self.killed
    }

    /// Остановить (сначала мягко, через несколько секунд — принудительно,
    /// вместе с дочерними процессами).
    pub fn stop(&mut self) -> anyhow::Result<()> {
        if !self.is_running() {
            self.stdin = None;
            self.join_readers();
            return Ok(());
        }
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"stop\n");
            let _ = stdin.flush();
            // stdin закрывается при выходе из блока — это тоже сигнал остановки.
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if !self.is_running() {
                self.join_readers();
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        log::warn!("Foundry не остановился за {} с, завершаю принудительно", STOP_TIMEOUT.as_secs());
        self.killed = true;
        self.kill_tree();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !self.is_running() {
                self.join_readers();
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("Не удалось остановить Foundry (процесс {}). Завершите node.exe в диспетчере задач.", self.pid)
    }

    fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &self.pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
    }

    fn join_readers(&mut self) {
        // Дочитываем последние строки лога (после выхода процесса трубы закрыты).
        for h in self.readers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for FoundryProcess {
    fn drop(&mut self) {
        // Закрытие stdin — сигнал обёртке завершить Foundry штатно. Не ждём.
        self.stdin = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_is_stripped() {
        assert_eq!(strip_ansi("\u{1b}[32minfo\u{1b}[39m: Привет"), "info: Привет");
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{07}b"), "ab");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn node_versions() {
        assert!(node_version_supported("v22.11.0"));
        assert!(node_version_supported("v20.18.1"));
        assert!(!node_version_supported("v20.10.0"));
        assert!(!node_version_supported("v26.15.0"));
    }
}
