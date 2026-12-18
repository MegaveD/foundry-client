//! Хранилище кеша на диске.
//!
//! Файл с путём `/a/b.png` лежит в `cache_dir/objects/<2 символа>/<sha256>`,
//! рядом `<sha256>.json` с метаданными. Ключ — sha256 декодированного пути,
//! поэтому запрещённые в Windows символы и длинные пути не мешают.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// Метаданные файла в кеше.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Meta {
    /// Декодированный путь URL с ведущим «/».
    pub path: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub size: u64,
    pub content_type: Option<String>,
    /// Когда последний раз подтверждён у хоста, мс Unix-эпохи.
    pub validated_at: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Пути одного объекта кеша.
#[derive(Debug, Clone)]
pub struct Entry {
    pub data: PathBuf,
    pub meta: PathBuf,
    dir: PathBuf,
    hash: String,
}

/// Объект кеша по декодированному пути (`/modules/x.png`).
pub fn entry(cache_dir: &Path, decoded_path: &str) -> Entry {
    let hash = hex::encode(Sha256::digest(decoded_path.as_bytes()));
    let dir = cache_dir.join("objects").join(&hash[..2]);
    Entry { data: dir.join(&hash), meta: dir.join(format!("{hash}.json")), dir, hash }
}

impl Entry {
    /// Метаданные, если файл в кеше цел (размер совпадает).
    pub async fn load(&self) -> Option<Meta> {
        let raw = tokio::fs::read(&self.meta).await.ok()?;
        let meta: Meta = serde_json::from_slice(&raw).ok()?;
        let len = tokio::fs::metadata(&self.data).await.ok()?.len();
        (len == meta.size).then_some(meta)
    }

    /// Атомарно записать метаданные.
    pub async fn save_meta(&self, meta: &Meta) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let tmp = self.tmp_path();
        let json = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        tokio::fs::write(&tmp, json).await?;
        if let Err(e) = tokio::fs::rename(&tmp, &self.meta).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        Ok(())
    }

    /// Удалить объект из кеша (файл удалён у хоста).
    pub async fn remove(&self) {
        let _ = tokio::fs::remove_file(&self.meta).await;
        let _ = tokio::fs::remove_file(&self.data).await;
    }

    fn tmp_path(&self) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        self.dir.join(format!("{}.{}-{}.tmp", self.hash, std::process::id(), n))
    }

    /// Захватить право докачки (одна докачка файла одновременно на процесс).
    pub fn try_lock(&self) -> Option<FillGuard> {
        let mut set = INFLIGHT.lock().unwrap();
        set.insert(self.data.clone()).then(|| FillGuard(self.data.clone()))
    }

}

static INFLIGHT: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Пока жив — файл докачивается, второй докачки не будет.
pub struct FillGuard(PathBuf);

impl Drop for FillGuard {
    fn drop(&mut self) {
        INFLIGHT.lock().unwrap().remove(&self.0);
    }
}

/// Запись файла во временный файл с последующим rename.
/// Если не вызвать `finish`, временный файл удаляется.
pub struct Writer {
    file: Option<tokio::fs::File>,
    tmp: PathBuf,
    entry: Entry,
    pub written: u64,
}

impl Writer {
    pub async fn create(entry: &Entry) -> std::io::Result<Self> {
        tokio::fs::create_dir_all(&entry.dir).await?;
        let tmp = entry.tmp_path();
        let file = tokio::fs::File::create(&tmp).await?;
        Ok(Self { file: Some(file), tmp, entry: entry.clone(), written: 0 })
    }

    pub async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        let f = self.file.as_mut().ok_or_else(|| std::io::Error::other("файл закрыт"))?;
        f.write_all(data).await?;
        self.written += data.len() as u64;
        Ok(())
    }

    /// Завершить запись: проверить размер, переименовать, записать метаданные.
    pub async fn finish(mut self, mut meta: Meta, expected: Option<u64>) -> std::io::Result<()> {
        if let Some(n) = expected {
            if n != self.written {
                return Err(std::io::Error::other(format!("недокачано: {} из {n} байт", self.written)));
            }
        }
        let mut f = self.file.take().unwrap();
        f.flush().await?;
        f.sync_all().await?;
        drop(f);
        // Сначала убираем старые метаданные, чтобы не было пары «новые данные + старый etag».
        let _ = tokio::fs::remove_file(&self.entry.meta).await;
        tokio::fs::rename(&self.tmp, &self.entry.data).await?;
        meta.size = self.written;
        self.entry.save_meta(&meta).await
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // finish() уже переименовал файл — тогда удалять нечего.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// Размер данных в кеше и число файлов.
pub fn cache_size(cache_dir: &Path) -> (u64, u64) {
    let mut bytes = 0;
    let mut files = 0;
    let Ok(dirs) = std::fs::read_dir(cache_dir.join("objects")) else { return (0, 0) };
    for d in dirs.flatten() {
        let Ok(items) = std::fs::read_dir(d.path()) else { continue };
        for f in items.flatten() {
            let name = f.file_name();
            let name = name.to_string_lossy();
            if name.contains('.') {
                continue; // .json и .tmp
            }
            if let Ok(m) = f.metadata() {
                if m.is_file() {
                    bytes += m.len();
                    files += 1;
                }
            }
        }
    }
    (bytes, files)
}

/// Удалить всё содержимое cache_dir (саму папку оставить).
pub fn clear_cache(cache_dir: &Path) -> anyhow::Result<()> {
    let items = match std::fs::read_dir(cache_dir) {
        Ok(i) => i,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(anyhow::anyhow!("не удалось открыть папку кеша {}: {e}", cache_dir.display())),
    };
    for it in items {
        let it = it?;
        let p = it.path();
        let ft = it.file_type()?;
        // Ссылку (junction) удаляем саму, не заходя внутрь.
        let r = if ft.is_symlink() {
            std::fs::remove_dir(&p).or_else(|_| std::fs::remove_file(&p))
        } else if ft.is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        r.map_err(|e| anyhow::anyhow!("не удалось удалить {}: {e}", p.display()))?;
    }
    Ok(())
}
