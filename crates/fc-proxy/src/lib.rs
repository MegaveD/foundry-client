//! fc-proxy: локальный кеширующий прокси игрока.
//!
//! WebView игрока открывает `http://127.0.0.1:<port>/...`. Прокси прозрачно
//! передаёт на хост всё (HTML, API, socket.io с вебсокетом, cookie), а тяжёлые
//! статические файлы (картинки, звук, видео, шрифты) отдаёт из кеша на диске.
//!
//! КОНТРАКТ API (используется приложением src-tauri). Сигнатуры не менять без
//! согласования с оркестратором.

pub mod manifest;
mod prefetch;
mod proxy;
mod store;

pub use proxy::X_FC_CACHE;

use std::path::PathBuf;

use serde::Serialize;

/// Настройки прокси для одного сервера.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Origin хоста, например `http://26.1.2.3:30000` (без пути). Только http.
    pub upstream: String,
    /// Папка кеша этого сервера (у каждого сервера своя).
    pub cache_dir: PathBuf,
    /// Порт на 127.0.0.1; 0 — выбрать свободный автоматически.
    pub listen_port: u16,
    /// Локальное имя хоста для origin (например `s1a.localhost` для изоляции cookie между серверами);
    /// `None` — `127.0.0.1`. TCP всё равно слушается на `127.0.0.1`.
    pub local_host: Option<String>,
    /// Сколько секунд после успешной проверки файл считается свежим без
    /// повторного запроса к хосту (по умолчанию 30).
    pub revalidate_after_secs: u64,
}

impl ProxyConfig {
    pub fn new(upstream: impl Into<String>, cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            upstream: upstream.into(),
            cache_dir: cache_dir.into(),
            listen_port: 0,
            local_host: None,
            revalidate_after_secs: 30,
        }
    }
}

/// Счётчики для интерфейса.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProxyStats {
    /// Отдано из кеша без обращения к хосту.
    pub hits: u64,
    /// Отдано из кеша после проверки у хоста (304).
    pub revalidated: u64,
    /// Файла не было или он устарел — скачан с хоста.
    pub misses: u64,
    /// Запросы, переданные хосту без кеширования (HTML, API, сокет и т. п.).
    pub passthrough: u64,
    /// Хост недоступен, отдан файл из кеша без проверки.
    pub stale_on_error: u64,
    pub bytes_from_cache: u64,
    pub bytes_from_upstream: u64,
}

/// Запущенный прокси.
pub struct ProxyHandle {
    port: u16,
    shared: std::sync::Arc<proxy::Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl ProxyHandle {
    /// Фактический порт.
    pub fn port(&self) -> u16 {
        self.port
    }
    /// `http://127.0.0.1:<port>`
    pub fn local_origin(&self) -> String {
        self.shared.local_origin.clone()
    }
    pub fn stats(&self) -> ProxyStats {
        self.shared.stats.snapshot()
    }
    /// Остановить приём соединений (открытые вебсокеты закрываются).
    pub async fn shutdown(self) {
        self.shared.cancel.cancel();
        let _ = self.task.await;
    }
}

/// Запустить прокси.
pub async fn start_proxy(cfg: ProxyConfig) -> anyhow::Result<ProxyHandle> {
    let (port, shared, task) = proxy::start(cfg).await?;
    Ok(ProxyHandle { port, shared, task })
}

/// Прочитать манифест ассетов хоста (если есть) — нужно для определения `host_id` / `world_id`.
pub async fn probe_manifest(upstream: &str) -> anyhow::Result<Option<manifest::AssetManifest>> {
    let up = proxy::parse_upstream(upstream)?;
    let client = proxy::make_client();
    proxy::fetch_manifest(&client, &up).await.map_err(|e| anyhow::anyhow!("{e}"))
}

/// Настройки предзагрузки.
#[derive(Debug, Clone)]
pub struct PrefetchOptions {
    /// Ограничение скорости, байт/с; None — без ограничения.
    pub max_bytes_per_sec: Option<u64>,
    /// Одновременных загрузок (по умолчанию 3).
    pub concurrency: usize,
}

impl Default for PrefetchOptions {
    fn default() -> Self { Self { max_bytes_per_sec: None, concurrency: 3 } }
}

/// Прогресс предзагрузки (отправляется в интерфейс).
#[derive(Debug, Clone, Default, Serialize)]
pub struct PrefetchProgress {
    pub total_files: u64,
    /// Готово файлов: скачанные + пропущенные (ошибки — только в `errors`).
    pub done_files: u64,
    /// Файлов, которые уже были в кеше и свежие.
    pub skipped_files: u64,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub errors: u64,
    pub current: Option<String>,
    pub finished: bool,
    pub cancelled: bool,
}

/// Скачать заранее все файлы из манифеста хоста в кеш сервера.
/// Читает `<upstream>/fc-asset-manifest.json`. Если манифеста нет — ошибка
/// с понятным текстом («мастер не включил раздачу манифеста»).
/// Кеш — тот же, что у прокси (можно вызывать при запущенном прокси).
pub async fn prefetch(
    upstream: &str,
    cache_dir: &std::path::Path,
    opts: PrefetchOptions,
    cancel: tokio_util::sync::CancellationToken,
    on_progress: impl Fn(&PrefetchProgress) + Send + Sync + 'static,
) -> anyhow::Result<PrefetchProgress> {
    prefetch::run(upstream, cache_dir, opts, cancel, std::sync::Arc::new(on_progress)).await
}

/// Размер кеша на диске (байт) и число файлов — для интерфейса.
pub fn cache_size(cache_dir: &std::path::Path) -> (u64, u64) {
    store::cache_size(cache_dir)
}

/// Очистить кеш сервера (удаляет только содержимое cache_dir).
pub fn clear_cache(cache_dir: &std::path::Path) -> anyhow::Result<()> {
    store::clear_cache(cache_dir)
}
