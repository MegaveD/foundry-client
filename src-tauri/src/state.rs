//! Общее состояние приложения и мелкие помощники.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fc_master::foundry::FoundryProcess;
use fc_master::tunnel::TunnelProcess;
use fc_proxy::ProxyHandle;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

use crate::config::AppConfig;

/// Сколько строк лога Foundry держать.
pub const LOG_LIMIT: usize = 2000;

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub config_path: PathBuf,
    /// `app_local_data_dir/cache`
    pub cache_root: PathBuf,
    /// Запущенные прокси: id сервера → прокси. tokio-мьютекс, потому что
    /// запуск прокси асинхронный и двойное нажатие не должно запустить два.
    pub proxies: tokio::sync::Mutex<HashMap<String, ProxyHandle>>,
    /// Для какого сервера открыто окно игры.
    pub game_server: Mutex<Option<String>>,
    /// Идущие предзагрузки: id сервера → токен отмены.
    pub prefetch: Mutex<HashMap<String, CancellationToken>>,
    /// Запущенный сервер Foundry мастера.
    pub foundry: Mutex<Option<FoundryProcess>>,
    /// Запущенный встроенный туннель (Tuna / Cloudflare).
    pub tunnel: Mutex<Option<TunnelProcess>>,
    /// Сервер Foundry сейчас останавливается.
    pub foundry_stopping: AtomicBool,
    pub foundry_port: Mutex<u16>,
    pub log: Mutex<VecDeque<String>>,
    /// Идёт установка/обновление/импорт модулей.
    pub modules_busy: AtomicBool,
    pub manifest_busy: AtomicBool,
    /// Идёт сжатие медиа (аудио/картинки).
    pub media_busy: AtomicBool,
    pub media_cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// Идёт резервное копирование мира.
    pub backup_busy: AtomicBool,
    /// Идёт загрузка/установка обновления приложения.
    pub update_busy: AtomicBool,
    /// Приложение уже закрывается (не спрашивать второй раз).
    pub exiting: AtomicBool,
}

impl AppState {
    pub fn new(config: AppConfig, config_path: PathBuf, cache_root: PathBuf) -> Self {
        Self {
            config: Mutex::new(config),
            config_path,
            cache_root,
            proxies: tokio::sync::Mutex::new(HashMap::new()),
            game_server: Mutex::new(None),
            prefetch: Mutex::new(HashMap::new()),
            foundry: Mutex::new(None),
            tunnel: Mutex::new(None),
            foundry_stopping: AtomicBool::new(false),
            foundry_port: Mutex::new(0),
            log: Mutex::new(VecDeque::new()),
            modules_busy: AtomicBool::new(false),
            manifest_busy: AtomicBool::new(false),
            media_busy: AtomicBool::new(false),
            media_cancel: Mutex::new(None),
            backup_busy: AtomicBool::new(false),
            update_busy: AtomicBool::new(false),
            exiting: AtomicBool::new(false),
        }
    }

    /// Изменить настройки и сразу сохранить.
    pub fn update_config<T>(&self, f: impl FnOnce(&mut AppConfig) -> Result<T, String>) -> Result<T, String> {
        let mut cfg = lock(&self.config);
        let mut copy = cfg.clone();
        let out = f(&mut copy)?;
        copy.normalize();
        copy.save(&self.config_path)?;
        *cfg = copy;
        Ok(out)
    }

    pub fn config(&self) -> AppConfig {
        lock(&self.config).clone()
    }

    /// Сервер Foundry запущен или останавливается.
    pub fn foundry_active(&self) -> bool {
        self.foundry_stopping.load(Ordering::SeqCst) || lock(&self.foundry).is_some()
    }

    pub fn push_log(&self, line: String) {
        let mut log = lock(&self.log);
        log.push_back(line);
        while log.len() > LOG_LIMIT {
            log.pop_front();
        }
    }
}

/// Взять мьютекс, даже если другой поток упал с ним (данные всё равно целы).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Отправить событие только главному окну (окно игры событий не получает).
pub fn emit_main<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    let _ = app.emit_to("main", event, payload);
}

/// Текст ошибки anyhow со всей цепочкой причин.
pub fn err_text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// Текст ошибки упавшей задачи (паника, например нереализованная функция).
pub fn join_err(e: tokio::task::JoinError) -> String {
    if e.is_panic() {
        let p = e.into_panic();
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        if msg.contains("not yet implemented") || msg.contains("not implemented") {
            "Функция ещё не реализована в этой версии (fc-master)".into()
        } else {
            format!("Внутренняя ошибка: {msg}")
        }
    } else {
        "Операция прервана".into()
    }
}

/// Выполнить блокирующую работу в отдельном потоке, не блокируя интерфейс.
pub async fn blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(join_err(e)),
    }
}

/// Флаг занятости, который сам снимается при выходе из области видимости.
pub struct BusyGuard<'a>(&'a AtomicBool);

impl<'a> BusyGuard<'a> {
    pub fn take(flag: &'a AtomicBool, msg: &str) -> Result<Self, String> {
        if flag.swap(true, Ordering::SeqCst) {
            return Err(msg.to_string());
        }
        Ok(BusyGuard(flag))
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Ограничитель частоты событий (не чаще одного раза в `ms`).
pub struct Throttle {
    last: Mutex<Option<std::time::Instant>>,
    every: std::time::Duration,
}

impl Throttle {
    pub fn new(ms: u64) -> Self {
        Self { last: Mutex::new(None), every: std::time::Duration::from_millis(ms) }
    }
    /// Пора ли отправлять (force — отправить в любом случае).
    pub fn ready(&self, force: bool) -> bool {
        let mut last = lock(&self.last);
        let now = std::time::Instant::now();
        if force || last.map_or(true, |t| now.duration_since(t) >= self.every) {
            *last = Some(now);
            true
        } else {
            false
        }
    }
}
