//! Манифест ассетов: общий формат для мастера (создаёт) и игрока (читает).
//!
//! Мастер кладёт файл `fc-asset-manifest.json` в корень папки Data. Foundry сам
//! отдаёт его по адресу `http://<хост>:<порт>/fc-asset-manifest.json`,
//! поэтому отдельный порт не нужен.

use serde::{Deserialize, Serialize};

/// Имя файла манифеста в корне Data (и путь в URL).
pub const MANIFEST_FILE: &str = "fc-asset-manifest.json";

/// Версия формата манифеста.
pub const MANIFEST_VERSION: u32 = 1;

/// Один статический файл, который игрок может скачать заранее.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetEntry {
    /// Путь в URL без ведущего «/» и без %-кодирования, например
    /// `modules/dice-so-nice/sfx/roll.ogg`.
    pub path: String,
    /// Размер в байтах.
    pub size: u64,
    /// Время изменения в миллисекундах Unix-эпохи (как `mtime.getTime()` в Node).
    pub mtime_ms: u64,
}

impl AssetEntry {
    /// ETag, который выдаст для этого файла сервер Foundry (express/send):
    /// `W/"<размер hex>-<mtime мс hex>"`. Проверено: 1454 байт → `W/"5ae-…"`.
    pub fn etag(&self) -> String {
        foundry_etag(self.size, self.mtime_ms)
    }
}

/// Слабый ETag в формате express (`etag` npm-пакет для fs.Stats).
pub fn foundry_etag(size: u64, mtime_ms: u64) -> String {
    format!("W/\"{:x}-{:x}\"", size, mtime_ms)
}

/// Весь манифест.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetManifest {
    pub version: u32,
    /// Когда создан, мс Unix-эпохи.
    pub generated_ms: u64,
    pub entries: Vec<AssetEntry>,
}

impl AssetManifest {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
}

/// Расширения статических файлов, которые разрешено кешировать и предзагружать.
/// HTML, JS, CSS, JSON и всё остальное идёт напрямую к хосту.
pub const STATIC_EXTENSIONS: &[&str] = &[
    "webp", "png", "jpg", "jpeg", "gif", "svg", "avif", "bmp", "tif", "tiff",
    "mp3", "ogg", "oga", "opus", "wav", "flac", "m4a", "aac",
    "webm", "mp4", "m4v", "ogv",
    "woff", "woff2", "ttf", "otf", "pdf",
];

/// Является ли путь (без query) статическим файлом по расширению.
pub fn is_static_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    match name.rsplit_once('.') {
        Some((_, ext)) => STATIC_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_matches_express() {
        // Значение снято с реального сервера Foundry: mystery-man.svg, 1454 байт.
        assert!(foundry_etag(1454, 0x19cd41dc230).eq("W/\"5ae-19cd41dc230\""));
    }

    #[test]
    fn static_detection() {
        assert!(is_static_path("/modules/a/b c.WEBP"));
        assert!(!is_static_path("/game"));
        assert!(!is_static_path("/scripts/foundry.mjs"));
        assert!(!is_static_path("/fc-asset-manifest.json"));
    }
}
