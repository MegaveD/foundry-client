//! Сжатие тяжёлых медиа у мастера через FFmpeg:
//! - аудио (`mp3`/`wav` → `ogg/opus`);
//! - картинки и карты (`png`/`jpg`/`jpeg` → `webp`).
//!
//! Оригинальные файлы Foundry **не изменяются и не удаляются**. Сжатые копии
//! складываются в `<data>/Data/fc-media-opt/<относительный путь>.(ogg|webp)` и
//! указываются в `fc-asset-manifest.json` как `opt_path`. Прокси игрока
//! прозрачно качает лёгкую копию вместо оригинала, а обычные браузеры без
//! клиента по-прежнему получают оригинальный файл.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::assets::mtime_ms;
use crate::modules::DISABLED_DIR;

/// Папка со сжатыми копиями внутри `<data>/Data` (без ведущей точки, чтобы
/// сервер Express в Foundry отдавал её игрокам по HTTP).
pub const OPT_DIR: &str = "fc-media-opt";

/// Битрейт Opus по умолчанию (кбит/с): на слух близок к MP3 256+, а весит в 3–4 раза меньше.
pub const DEFAULT_BITRATE_KBPS: u32 = 96;

/// Качество WebP по умолчанию (0–100): визуально почти неотличимо, вес в 3–5 раз меньше.
pub const DEFAULT_WEBP_QUALITY: u8 = 82;

/// Минимальный размер аудиофайла для сжатия (200 КБ).
pub const DEFAULT_MIN_SIZE_BYTES: u64 = 200 * 1024;

/// Минимальный размер картинки для сжатия (250 КБ — мелкие иконки не трогаем).
pub const DEFAULT_IMAGE_MIN_SIZE_BYTES: u64 = 250 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Тип медиафайла для сжатия.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Image,
}

/// Поддерживается ли сжатие аудио для данного пути.
pub fn is_compressible_audio(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((_, ext)) => ext.eq_ignore_ascii_case("mp3") || ext.eq_ignore_ascii_case("wav"),
        None => false,
    }
}

/// Поддерживается ли сжатие картинки для данного пути.
pub fn is_compressible_image(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((_, ext)) => {
            ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
        }
        None => false,
    }
}

/// Определить тип сжимаемого медиа по пути.
pub fn media_kind(path: &str) -> Option<MediaKind> {
    if is_compressible_audio(path) {
        Some(MediaKind::Audio)
    } else if is_compressible_image(path) {
        Some(MediaKind::Image)
    } else {
        None
    }
}

/// Расширение сжатой копии (`.ogg` для аудио, `.webp` для картинок).
pub fn opt_ext(rel_url_path: &str) -> &'static str {
    if is_compressible_image(rel_url_path) {
        "webp"
    } else {
        "ogg"
    }
}

/// Путь сжатой копии на диске для относительного URL-пути внутри `Data`.
pub fn opt_file_path(data_dir: &Path, rel_url_path: &str) -> PathBuf {
    let mut p = data_dir.join(OPT_DIR);
    for seg in rel_url_path.split('/') {
        if !seg.is_empty() {
            p.push(seg);
        }
    }
    let mut os = p.into_os_string();
    os.push(".");
    os.push(opt_ext(rel_url_path));
    PathBuf::from(os)
}

/// URL-путь сжатой копии (без ведущего `/`).
pub fn opt_url_path(rel_url_path: &str) -> String {
    format!("{OPT_DIR}/{rel_url_path}.{}", opt_ext(rel_url_path))
}

/// Проверить `ffmpeg` и вернуть первую строку `ffmpeg -version`.
pub fn ffmpeg_version(ffmpeg_path: Option<&Path>) -> anyhow::Result<String> {
    let bin = ffmpeg_path.unwrap_or_else(|| Path::new("ffmpeg"));
    let mut cmd = Command::new(bin);
    cmd.arg("-version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().with_context(|| {
        if let Some(p) = ffmpeg_path {
            format!("Не удалось запустить ffmpeg по пути «{}»", p.display())
        } else {
            "ffmpeg не найден в PATH. Установите FFmpeg или укажите путь к ffmpeg.exe".to_string()
        }
    })?;
    if !out.status.success() {
        bail!("ffmpeg завершился с кодом {}", out.status);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() {
        bail!("ffmpeg не вернул строку версии");
    }
    Ok(first)
}

/// Сводка по аудио и картинкам в `<data>/Data`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaStats {
    /// Всего исходных файлов (mp3/wav + png/jpg/jpeg) в Data.
    pub source_files: u64,
    pub source_bytes: u64,
    /// Подходящих для сжатия (по порогу размера).
    pub compressible_files: u64,
    pub compressible_bytes: u64,
    /// Уже сжатых (есть свежая копия в `fc-media-opt`).
    pub optimized_files: u64,
    pub optimized_orig_bytes: u64,
    pub optimized_bytes: u64,
    /// Раздельно: аудио.
    pub audio_compressible_files: u64,
    pub audio_compressible_bytes: u64,
    pub audio_optimized_files: u64,
    pub audio_saved_bytes: u64,
    /// Раздельно: картинки.
    pub image_compressible_files: u64,
    pub image_compressible_bytes: u64,
    pub image_optimized_files: u64,
    pub image_saved_bytes: u64,
}

struct MediaItem {
    kind: MediaKind,
    rel_url: String,
    src_path: PathBuf,
    src_size: u64,
    src_mtime_ms: u64,
    opt_path: PathBuf,
}

fn scan_media(data_path: &Path) -> anyhow::Result<Vec<MediaItem>> {
    let data = data_path.join("Data");
    if !data.is_dir() {
        bail!("В папке данных «{}» нет папки Data.", data_path.display());
    }
    let mut items = Vec::new();
    let walker = WalkDir::new(&data).follow_links(true).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        if name.starts_with('.') {
            return false;
        }
        if e.depth() == 1 && (name.eq_ignore_ascii_case(DISABLED_DIR) || name.eq_ignore_ascii_case(OPT_DIR)) {
            return false;
        }
        true
    });
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&data) else { continue };
        let mut parts = Vec::new();
        let mut ok = true;
        for c in rel.components() {
            match c.as_os_str().to_str() {
                Some(s) => parts.push(s),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || parts.is_empty() {
            continue;
        }
        let rel_url = parts.join("/");
        let Some(kind) = media_kind(&rel_url) else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        let src_mtime_ms = meta.modified().map(mtime_ms).unwrap_or(0);
        let opt_path = opt_file_path(&data, &rel_url);
        items.push(MediaItem {
            kind,
            rel_url,
            src_path: entry.path().to_path_buf(),
            src_size: meta.len(),
            src_mtime_ms,
            opt_path,
        });
    }
    items.sort_by(|a, b| b.src_size.cmp(&a.src_size));
    Ok(items)
}

/// Свежая ли уже существующая сжатая копия (размер > 0, меньше оригинала, не старше оригинала).
pub fn fresh_opt_meta(opt_path: &Path, src_size: u64, src_mtime_ms: u64) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(opt_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let sz = meta.len();
    let mt = meta.modified().map(mtime_ms).unwrap_or(0);
    if sz > 0 && sz < src_size && mt >= src_mtime_ms {
        Some((sz, mt))
    } else {
        None
    }
}

/// Подсчитать статистику аудио, картинок и уже сжатых копий.
pub fn media_stats(data_path: &Path, min_audio_bytes: u64) -> anyhow::Result<MediaStats> {
    media_stats_with_thresholds(data_path, min_audio_bytes, DEFAULT_IMAGE_MIN_SIZE_BYTES)
}

pub fn media_stats_with_thresholds(
    data_path: &Path,
    min_audio_bytes: u64,
    min_image_bytes: u64,
) -> anyhow::Result<MediaStats> {
    let items = scan_media(data_path)?;
    let mut st = MediaStats::default();
    for it in items {
        st.source_files += 1;
        st.source_bytes += it.src_size;
        let threshold = match it.kind {
            MediaKind::Audio => min_audio_bytes,
            MediaKind::Image => min_image_bytes,
        };
        if it.src_size >= threshold {
            st.compressible_files += 1;
            st.compressible_bytes += it.src_size;
            match it.kind {
                MediaKind::Audio => {
                    st.audio_compressible_files += 1;
                    st.audio_compressible_bytes += it.src_size;
                }
                MediaKind::Image => {
                    st.image_compressible_files += 1;
                    st.image_compressible_bytes += it.src_size;
                }
            }
        }
        if let Some((opt_sz, _)) = fresh_opt_meta(&it.opt_path, it.src_size, it.src_mtime_ms) {
            st.optimized_files += 1;
            st.optimized_orig_bytes += it.src_size;
            st.optimized_bytes += opt_sz;
            let saved = it.src_size.saturating_sub(opt_sz);
            match it.kind {
                MediaKind::Audio => {
                    st.audio_optimized_files += 1;
                    st.audio_saved_bytes += saved;
                }
                MediaKind::Image => {
                    st.image_optimized_files += 1;
                    st.image_saved_bytes += saved;
                }
            }
        }
    }
    Ok(st)
}

/// Параметры сжатия медиа.
#[derive(Debug, Clone)]
pub struct CompressOptions {
    pub ffmpeg_path: Option<PathBuf>,
    pub compress_audio: bool,
    pub compress_images: bool,
    pub bitrate_kbps: u32,
    pub webp_quality: u8,
    pub min_size_bytes: u64,
    pub image_min_size_bytes: u64,
    pub concurrency: usize,
}

impl Default for CompressOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        Self {
            ffmpeg_path: None,
            compress_audio: true,
            compress_images: true,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            webp_quality: DEFAULT_WEBP_QUALITY,
            min_size_bytes: DEFAULT_MIN_SIZE_BYTES,
            image_min_size_bytes: DEFAULT_IMAGE_MIN_SIZE_BYTES,
            concurrency: (cores / 2).clamp(1, 4),
        }
    }
}

/// Прогресс сжатия медиа.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompressProgress {
    pub total_files: u64,
    pub done_files: u64,
    pub compressed_files: u64,
    pub skipped_files: u64,
    pub errors: u64,
    pub orig_bytes: u64,
    pub opt_bytes: u64,
    pub current: Option<String>,
    pub finished: bool,
    pub cancelled: bool,
}

fn transcode_one(
    ffmpeg: &Path,
    kind: MediaKind,
    src: &Path,
    dst: &Path,
    bitrate_kbps: u32,
    webp_quality: u8,
    src_size: u64,
) -> anyhow::Result<Option<u64>> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("не удалось создать папку {}", parent.display()))?;
    }
    let tmp = {
        let mut os = dst.as_os_str().to_os_string();
        os.push(format!(".{}.tmp", std::process::id()));
        PathBuf::from(os)
    };
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-y", "-v", "error", "-i"]).arg(src);
    match kind {
        MediaKind::Audio => {
            let bitrate = format!("{}k", bitrate_kbps.clamp(32, 192));
            cmd.args([
                "-vn", "-map", "0:a:0", "-c:a", "libopus", "-b:a", &bitrate, "-vbr", "on", "-application", "audio", "-f",
                "ogg",
            ]);
        }
        MediaKind::Image => {
            let q = webp_quality.clamp(50, 95).to_string();
            cmd.args(["-frames:v", "1", "-c:v", "libwebp", "-quality", &q, "-compression_level", "4", "-f", "webp"]);
        }
    }
    cmd.arg(&tmp).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().with_context(|| format!("не удалось запустить ffmpeg для {}", src.display()))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("ffmpeg вернул {}: {}", out.status, stderr);
    }
    let new_size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if new_size == 0 || new_size >= src_size {
        let _ = std::fs::remove_file(&tmp);
        return Ok(None);
    }
    if dst.exists() {
        let _ = std::fs::remove_file(dst);
    }
    std::fs::rename(&tmp, dst).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("не удалось сохранить {}: {e}", dst.display())
    })?;
    Ok(Some(new_size))
}

/// Сжать выбранные медиафайлы (аудио и/или картинки) в `<data>/Data` в `fc-media-opt/`.
pub fn compress_media(
    data_path: &Path,
    opts: CompressOptions,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(&CompressProgress) + Send + Sync,
) -> anyhow::Result<CompressProgress> {
    if !opts.compress_audio && !opts.compress_images {
        bail!("Выберите хотя бы один тип файлов для сжатия (аудио или картинки).");
    }
    ffmpeg_version(opts.ffmpeg_path.as_deref())?;
    let items: Vec<MediaItem> = scan_media(data_path)?
        .into_iter()
        .filter(|it| match it.kind {
            MediaKind::Audio => opts.compress_audio && it.src_size >= opts.min_size_bytes,
            MediaKind::Image => opts.compress_images && it.src_size >= opts.image_min_size_bytes,
        })
        .collect();

    let mut progress = CompressProgress { total_files: items.len() as u64, ..Default::default() };
    let mut todo = VecDeque::new();
    for it in items {
        if let Some((opt_sz, _)) = fresh_opt_meta(&it.opt_path, it.src_size, it.src_mtime_ms) {
            progress.done_files += 1;
            progress.skipped_files += 1;
            progress.orig_bytes += it.src_size;
            progress.opt_bytes += opt_sz;
        } else {
            todo.push_back(it);
        }
    }
    on_progress(&progress);

    let queue = Mutex::new(todo);
    let state = Mutex::new(progress);
    let ffmpeg = opts.ffmpeg_path.unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let bitrate = opts.bitrate_kbps.clamp(32, 192);
    let webp_q = opts.webp_quality.clamp(50, 95);
    let workers = opts.concurrency.clamp(1, 8);
    let on_progress = &on_progress;

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = &queue;
            let state = &state;
            let cancel = &cancel;
            let ffmpeg = &ffmpeg;
            scope.spawn(move || loop {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                let item = { queue.lock().unwrap().pop_front() };
                let Some(item) = item else { break };
                {
                    let mut p = state.lock().unwrap();
                    p.current = Some(item.rel_url.clone());
                    on_progress(&p);
                }
                let res = transcode_one(ffmpeg, item.kind, &item.src_path, &item.opt_path, bitrate, webp_q, item.src_size);
                let mut p = state.lock().unwrap();
                p.done_files += 1;
                match res {
                    Ok(Some(new_sz)) => {
                        p.compressed_files += 1;
                        p.orig_bytes += item.src_size;
                        p.opt_bytes += new_sz;
                    }
                    Ok(None) => {
                        p.skipped_files += 1;
                    }
                    Err(e) => {
                        p.errors += 1;
                        log::warn!("сжатие {}: {e}", item.rel_url);
                    }
                }
                on_progress(&p);
            });
        }
    });

    let mut final_p = state.into_inner().unwrap();
    final_p.finished = true;
    final_p.cancelled = cancel.load(Ordering::SeqCst);
    final_p.current = None;
    on_progress(&final_p);
    Ok(final_p)
}

/// Совместимая обёртка для сжатия (по умолчанию сжимает то, что задано в `opts`).
pub fn compress_audio(
    data_path: &Path,
    opts: CompressOptions,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(&CompressProgress) + Send + Sync,
) -> anyhow::Result<CompressProgress> {
    compress_media(data_path, opts, cancel, on_progress)
}

/// Переместить папку со сжатыми копиями (`Data/fc-media-opt`) в Корзину Windows.
pub fn clear_optimized(data_path: &Path) -> anyhow::Result<bool> {
    let dir = data_path.join("Data").join(OPT_DIR);
    if !dir.exists() {
        return Ok(false);
    }
    trash::delete(&dir).with_context(|| format!("Не удалось переместить «{}» в Корзину", dir.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_compressible_extensions() {
        assert!(is_compressible_audio("modules/a/track.mp3"));
        assert!(is_compressible_audio("modules/a/SFX.WAV"));
        assert!(!is_compressible_audio("modules/a/track.ogg"));
        assert!(is_compressible_image("worlds/w/map.png"));
        assert!(is_compressible_image("worlds/w/bg.JPEG"));
        assert!(!is_compressible_image("modules/a/map.webp"));
    }

    #[test]
    fn builds_opt_paths() {
        let data = Path::new("D:/Foundry/Data");
        assert_eq!(opt_url_path("modules/m/song.mp3"), "fc-media-opt/modules/m/song.mp3.ogg");
        assert_eq!(opt_url_path("worlds/w/map.png"), "fc-media-opt/worlds/w/map.png.webp");
        assert_eq!(
            opt_file_path(data, "modules/m/song.mp3"),
            data.join("fc-media-opt").join("modules").join("m").join("song.mp3.ogg")
        );
        assert_eq!(
            opt_file_path(data, "worlds/w/map.png"),
            data.join("fc-media-opt").join("worlds").join("w").join("map.png.webp")
        );
    }
}
