//! Резервное копирование мира Foundry (`Data/worlds/<id>`) в ZIP-архив
//! внутри `<data>/Backups/fc-<id>-<дата>.zip` с автоматическим удалением
//! старых копий в Корзину Windows.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Сколько последних автобэкапов одного мира хранить по умолчанию.
pub const DEFAULT_KEEP_BACKUPS: usize = 5;

/// Информация о созданном бэкапе мира.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupInfo {
    pub path: String,
    pub file_name: String,
    pub bytes: u64,
    pub files: u64,
    pub pruned: u64,
}

/// Дата/время в UTC в формате `YYYYMMDD-HHMMSS` (без внешних зависимостей).
fn utc_stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Алгоритм Howard Hinnant: дни с 1970-01-01 → (год, месяц, день).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Упаковать мир `<data>/Data/worlds/<world_id>` в `<data>/Backups/fc-<world_id>-<stamp>.zip`.
pub fn backup_world(data_path: &Path, world_id: &str, keep_last: usize) -> anyhow::Result<BackupInfo> {
    let wid = world_id.trim();
    if wid.is_empty() || wid.contains('/') || wid.contains('\\') || wid.contains("..") {
        bail!("Неверное имя мира «{world_id}»");
    }
    let world_dir = data_path.join("Data").join("worlds").join(wid);
    if !world_dir.is_dir() {
        bail!("Папка мира «{}» не найдена", world_dir.display());
    }
    let backups_dir = data_path.join("Backups");
    std::fs::create_dir_all(&backups_dir)
        .with_context(|| format!("Не удалось создать папку бэкапов «{}»", backups_dir.display()))?;

    let prefix = format!("fc-{wid}-");
    let file_name = format!("{prefix}{}.zip", utc_stamp(SystemTime::now()));
    let dest = backups_dir.join(&file_name);
    let tmp = backups_dir.join(format!(".{file_name}.{}.tmp", std::process::id()));

    let zip_file = File::create(&tmp).with_context(|| format!("Не удалось создать «{}»", tmp.display()))?;
    let mut zip = ZipWriter::new(zip_file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut files = 0u64;
    let mut buf = vec![0u8; 64 * 1024];

    for entry in WalkDir::new(&world_dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        // Файлы LOCK LevelDB могут быть заблокированы — пропускаем.
        if entry.file_name().to_string_lossy().eq_ignore_ascii_case("LOCK") {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&world_dir) else { continue };
        let name = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        if name.is_empty() {
            continue;
        }
        let Ok(mut f) = File::open(entry.path()) else {
            log::warn!("пропущен занятый файл при бэкапе: {}", entry.path().display());
            continue;
        };
        zip.start_file(&name, opts).with_context(|| format!("Ошибка упаковки «{name}»"))?;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            std::io::Write::write_all(&mut zip, &buf[..n])?;
        }
        files += 1;
    }
    zip.finish().context("Ошибка финализации ZIP-архива")?;

    if dest.exists() {
        let _ = std::fs::remove_file(&dest);
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("Не удалось сохранить бэкап «{}»: {e}", dest.display())
    })?;
    let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);

    // Очистка старых автобэкапов этого же мира сверх keep_last (в Корзину).
    let mut pruned = 0u64;
    if keep_last > 0 {
        let mut existing: Vec<(String, PathBuf)> = std::fs::read_dir(&backups_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(&prefix) && n.ends_with(".zip") {
                    Some((n, e.path()))
                } else {
                    None
                }
            })
            .collect();
        existing.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, old_path) in existing.into_iter().skip(keep_last) {
            if trash::delete(&old_path).is_ok() {
                pruned += 1;
            }
        }
    }

    Ok(BackupInfo { path: dest.to_string_lossy().to_string(), file_name, bytes, files, pruned })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_creates_valid_zip_and_skips_lock() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path().join("Data").join("worlds").join("test-world");
        std::fs::create_dir_all(w.join("data")).unwrap();
        std::fs::write(w.join("world.json"), r#"{"id":"test-world","title":"Test"}"#).unwrap();
        std::fs::write(w.join("data").join("LOCK"), b"").unwrap();
        std::fs::write(w.join("data").join("00001.ldb"), b"leveldb-data").unwrap();

        let info = backup_world(dir.path(), "test-world", 5).unwrap();
        assert_eq!(info.files, 2);
        assert!(info.bytes > 0);
        assert!(Path::new(&info.path).is_file());

        let f = File::open(&info.path).unwrap();
        let mut arc = zip::ZipArchive::new(f).unwrap();
        assert_eq!(arc.len(), 2);
        assert!(arc.by_name("world.json").is_ok());
        assert!(arc.by_name("data/00001.ldb").is_ok());
    }
}
