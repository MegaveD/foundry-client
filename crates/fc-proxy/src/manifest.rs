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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetEntry {
    /// Путь в URL без ведущего «/» и без %-кодирования, например
    /// `modules/dice-so-nice/sfx/roll.ogg`.
    pub path: String,
    /// Размер в байтах.
    pub size: u64,
    /// Время изменения в миллисекундах Unix-эпохи (как `mtime.getTime()` в Node).
    pub mtime_ms: u64,
    /// Сжатая копия аудио (например `fc-media-opt/modules/.../song.mp3.ogg`),
    /// если мастер сжал тяжёлые mp3/wav в ogg/opus. Оригиналы не трогаются.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_path: Option<String>,
    /// Размер сжатой копии в байтах.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_size: Option<u64>,
    /// Время изменения сжатой копии в мс Unix-эпохи.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_mtime_ms: Option<u64>,
}

impl AssetEntry {
    /// ETag, который выдаст для этого файла сервер Foundry (express/send):
    /// `W/"<размер hex>-<mtime мс hex>"`. Проверено: 1454 байт → `W/"5ae-…"`.
    pub fn etag(&self) -> String {
        foundry_etag(self.size, self.mtime_ms)
    }

    /// Есть ли у записи валидная сжатая копия.
    pub fn is_optimized(&self) -> bool {
        self.opt_path.as_deref().is_some_and(|p| !p.is_empty())
            && self.opt_size.is_some()
            && self.opt_mtime_ms.is_some()
    }

    /// Путь на хосте, откуда качать файл (сжатую копию, если есть, иначе оригинал).
    pub fn fetch_path(&self) -> &str {
        if self.is_optimized() {
            self.opt_path.as_deref().unwrap_or(&self.path)
        } else {
            &self.path
        }
    }

    /// Фактический размер скачивания (сжатой копии, если есть).
    pub fn effective_size(&self) -> u64 {
        if self.is_optimized() {
            self.opt_size.unwrap_or(self.size)
        } else {
            self.size
        }
    }

    /// ETag фактически скачиваемого файла (сжатой копии, если есть).
    pub fn effective_etag(&self) -> String {
        if let (Some(sz), Some(mt)) = (self.opt_size, self.opt_mtime_ms) {
            if self.opt_path.as_deref().is_some_and(|p| !p.is_empty()) {
                return foundry_etag(sz, mt);
            }
        }
        self.etag()
    }
}

/// Слабый ETag в формате express (`etag` npm-пакет для fs.Stats).
pub fn foundry_etag(size: u64, mtime_ms: u64) -> String {
    format!("W/\"{:x}-{:x}\"", size, mtime_ms)
}

/// Весь манифест.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetManifest {
    pub version: u32,
    /// Когда создан, мс Unix-эпохи.
    pub generated_ms: u64,
    /// Постоянный анонимный ID хоста мастера (чтобы обновлять ссылку Tuna без потери кеша).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// ID выбранного мира (если манифест собран для конкретного мира).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_id: Option<String>,
    pub entries: Vec<AssetEntry>,
}

impl AssetManifest {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(AssetEntry::effective_size).sum()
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

    #[test]
    fn optimized_entry_fields_and_compat() {
        let plain: AssetEntry = serde_json::from_str(r#"{"path":"a/b.mp3","size":1000,"mtime_ms":50}"#).unwrap();
        assert!(!plain.is_optimized());
        assert_eq!(plain.fetch_path(), "a/b.mp3");
        assert_eq!(plain.effective_size(), 1000);
        assert_eq!(plain.effective_etag(), foundry_etag(1000, 50));

        let opt = AssetEntry {
            path: "a/b.mp3".into(),
            size: 1000,
            mtime_ms: 50,
            opt_path: Some("fc-media-opt/a/b.mp3.ogg".into()),
            opt_size: Some(250),
            opt_mtime_ms: Some(60),
        };
        assert!(opt.is_optimized());
        assert_eq!(opt.fetch_path(), "fc-media-opt/a/b.mp3.ogg");
        assert_eq!(opt.effective_size(), 250);
        assert_eq!(opt.effective_etag(), foundry_etag(250, 60));
    }
}
