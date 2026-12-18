//! Манифест ассетов для предзагрузки у игроков.
//! Обходит `<data>/Data` (modules, systems, worlds, assets и прочие папки) и
//! `<install>/resources/app/public`, берёт только статические файлы
//! (`fc_proxy::manifest::is_static_path`) и пишет
//! `<data>/Data/fc-asset-manifest.json`, который Foundry отдаёт игрокам.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use fc_proxy::manifest::{is_static_path, AssetEntry, AssetManifest, MANIFEST_FILE, MANIFEST_VERSION};

use crate::media::{fresh_opt_meta, is_compressible_audio, opt_file_path, opt_url_path, OPT_DIR};
use crate::modules::DISABLED_DIR;

/// Время изменения в мс точно так же, как его считает Node (`mtime.getTime()`):
/// сначала в double `сек*1000 + нс/1e6`, потом `Math.round`. Считать целыми
/// числами нельзя: при дробной части около .5 ошибка округления double даёт
/// другое значение (пример: 670.4999 мс → 670.5 → 671), и ETag не совпадёт.
pub fn mtime_ms(t: SystemTime) -> u64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => {
            let ms = d.as_secs() as f64 * 1000.0 + d.subsec_nanos() as f64 / 1_000_000.0;
            (ms + 0.5).floor() as u64
        }
        Err(_) => 0,
    }
}

#[cfg(windows)]
fn has_hidden_attr(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}
#[cfg(not(windows))]
fn has_hidden_attr(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Добавить статические файлы из `root` в `out` (уже имеющиеся пути не трогать).
/// `is_data` — корень Data: там пропускаются служебные папки приложения.
fn collect(root: &Path, is_data: bool, out: &mut HashMap<String, AssetEntry>) -> anyhow::Result<()> {
    let walker = walkdir::WalkDir::new(root).follow_links(true).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        // Скрытые файлы и папки (express их тоже не отдаёт), а также наши
        // временные/резервные папки `.fc-…`.
        if name.starts_with('.') {
            return false;
        }
        if is_data && e.depth() == 1 && (name.eq_ignore_ascii_case(DISABLED_DIR) || name.eq_ignore_ascii_case(OPT_DIR)) {
            return false;
        }
        true
    });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // Нет доступа, битая ссылка, петля — просто пропускаем.
                log::warn!("пропущено при обходе {}: {e}", root.display());
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else { continue };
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
        let path = parts.join("/");
        if !is_static_path(&path) || out.contains_key(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if has_hidden_attr(&meta) {
            continue;
        }
        let mtime_ms = meta.modified().map(mtime_ms).unwrap_or(0);
        let (opt_path, opt_size, opt_mtime_ms) = if is_data && is_compressible_audio(&path) {
            let opt_disk = opt_file_path(root, &path);
            match fresh_opt_meta(&opt_disk, meta.len(), mtime_ms) {
                Some((sz, mt)) => (Some(opt_url_path(&path)), Some(sz), Some(mt)),
                None => (None, None, None),
            }
        } else {
            (None, None, None)
        };
        out.insert(
            path.clone(),
            AssetEntry { path, size: meta.len(), mtime_ms, opt_path, opt_size, opt_mtime_ms },
        );
    }
    Ok(())
}

/// Построить манифест. `public_dir` — `resources/app/public` (может быть None).
/// Если один URL-путь есть и в Data, и в public, брать public (так ищет express:
/// public подключён раньше Data). Пути — с «/», без %-кодирования.
pub fn build_manifest(data_path: &Path, public_dir: Option<&Path>) -> anyhow::Result<AssetManifest> {
    let data = data_path.join("Data");
    if !data.is_dir() {
        bail!("В папке данных «{}» нет папки Data.", data_path.display());
    }
    let mut map = HashMap::new();
    if let Some(p) = public_dir {
        if p.is_dir() {
            collect(p, false, &mut map)?;
        } else {
            log::warn!("папка public не найдена: {}", p.display());
        }
    }
    collect(&data, true, &mut map)?;
    let mut entries: Vec<AssetEntry> = map.into_values().collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(AssetManifest { version: MANIFEST_VERSION, generated_ms: mtime_ms(SystemTime::now()), entries })
}

/// Построить и записать `<data>/Data/fc-asset-manifest.json` (атомарно, через
/// временный файл). Вернуть манифест.
pub fn write_manifest(data_path: &Path, public_dir: Option<&Path>) -> anyhow::Result<AssetManifest> {
    let manifest = build_manifest(data_path, public_dir)?;
    let data = data_path.join("Data");
    let dest = data.join(MANIFEST_FILE);
    let tmp = data.join(format!(".{MANIFEST_FILE}.{}.tmp", std::process::id()));
    let json = serde_json::to_vec(&manifest)?;
    std::fs::write(&tmp, &json).with_context(|| format!("Не удалось записать «{}»", tmp.display()))?;
    let mut last = None;
    for attempt in 0..10 {
        match std::fs::rename(&tmp, &dest) {
            Ok(()) => return Ok(manifest),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(100 * (attempt + 1)));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(anyhow!("Не удалось сохранить манифест ассетов «{}»: {}", dest.display(), last.unwrap()))
}

#[cfg(test)]
mod tests {
    use super::mtime_ms;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn mtime_like_node_double_rounding() {
        // Реальный файл: mtimeNs = 1777659601670499900, Node даёт getTime() = 1777659601671.
        let t = UNIX_EPOCH + Duration::new(1_777_659_601, 670_499_900);
        assert_eq!(mtime_ms(t), 1_777_659_601_671);
        // Целое число мс не меняется.
        let t = UNIX_EPOCH + Duration::new(1_773_084_377, 648_000_000);
        assert_eq!(mtime_ms(t), 1_773_084_377_648);
    }
}
