//! Режим «Мастер»: пути, версия node, запуск Foundry, лог, манифест ассетов, ссылка для игроков.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use fc_master::foundry::{FoundryPaths, FoundryProcess, LaunchOptions, WorldInfo};
use fc_master::media::{CompressOptions, CompressProgress, MediaStats, DEFAULT_MIN_SIZE_BYTES};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::config::{MasterSettings, DEFAULT_FOUNDRY_PORT};
use crate::state::{blocking, emit_main, err_text, lock, AppState, BusyGuard, Throttle};

fn opt_path(s: &str) -> Option<PathBuf> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(PathBuf::from(t))
    }
}

/// Папка `resources/app/public` по папке установки (принимаем и саму `resources/app`).
fn public_dir(install_dir: &Path) -> Option<PathBuf> {
    [install_dir.join("resources").join("app").join("public"), install_dir.join("public")]
        .into_iter()
        .find(|p| p.is_dir())
}

#[tauri::command]
pub fn save_master_settings(state: State<'_, AppState>, settings: MasterSettings) -> Result<(), String> {
    state.update_config(|cfg| {
        cfg.master = settings;
        Ok(())
    })
}

#[derive(Serialize, Clone)]
pub struct NodeInfo {
    pub version: String,
    pub major: Option<u32>,
    pub ok: bool,
    pub warning: Option<String>,
}

#[tauri::command]
pub async fn check_node(node_path: String) -> Result<NodeInfo, String> {
    let path = opt_path(&node_path);
    blocking(move || {
        let version = fc_master::foundry::node_version(path.as_deref()).map_err(|e| {
            if path.is_some() {
                format!("Не удалось запустить node.exe: {}", err_text(e))
            } else {
                format!("node не найден в PATH. Установите Node.js 22 или укажите путь к node.exe ({})", err_text(e))
            }
        })?;
        Ok(node_info(version))
    })
    .await
}

fn node_info(version: String) -> NodeInfo {
    let major = version.trim().trim_start_matches('v').split('.').next().and_then(|m| m.parse::<u32>().ok());
    let ok = matches!(major, Some(20..=22));
    let warning = if ok {
        None
    } else {
        Some(format!(
            "Foundry v13 работает на Node 20–22 (лучше 22). У вас {} — сервер может не запуститься",
            version.trim()
        ))
    };
    NodeInfo { version: version.trim().to_string(), major, ok, warning }
}

#[tauri::command]
pub async fn list_worlds(data_path: String) -> Result<Vec<WorldInfo>, String> {
    let dp = opt_path(&data_path).ok_or("Укажите папку данных Foundry")?;
    blocking(move || fc_master::foundry::list_worlds(&dp).map_err(|e| format!("Не удалось прочитать миры: {}", err_text(e)))).await
}

#[derive(Serialize, Clone)]
pub struct FoundryStatus {
    pub running: bool,
    pub stopping: bool,
    pub pid: Option<u32>,
    pub port: u16,
}

#[tauri::command]
pub async fn foundry_status(app: AppHandle) -> Result<FoundryStatus, String> {
    blocking(move || {
        let state = app.state::<AppState>();
        let mut guard = lock(&state.foundry);
        let mut exited = false;
        let pid = match guard.as_mut() {
            Some(p) => {
                if p.is_running() {
                    Some(p.pid())
                } else {
                    exited = true;
                    None
                }
            }
            None => None,
        };
        if exited {
            *guard = None;
            drop(guard);
            let line = "— сервер Foundry завершил работу —".to_string();
            state.push_log(line.clone());
            emit_main(&app, "foundry-log", line);
        }
        let port = *lock(&state.foundry_port);
        let stopping = state.foundry_stopping.load(Ordering::SeqCst);
        Ok(FoundryStatus { running: pid.is_some(), stopping, pid, port })
    })
    .await
}

#[tauri::command]
pub async fn start_foundry(app: AppHandle, state: State<'_, AppState>, settings: MasterSettings) -> Result<(), String> {
    let mut settings = settings;
    if settings.port == 0 {
        settings.port = DEFAULT_FOUNDRY_PORT;
    }
    let install = opt_path(&settings.install_dir).ok_or("Укажите папку Foundry")?;
    let data = opt_path(&settings.data_path).ok_or("Укажите папку данных Foundry")?;
    if state.foundry_active() {
        return Err("Сервер Foundry уже запущен".into());
    }
    if state.modules_busy.load(Ordering::SeqCst) {
        return Err("Идёт установка или обновление модулей. Дождитесь окончания и запустите сервер".into());
    }
    let s2 = settings.clone();
    state.update_config(move |cfg| {
        cfg.master = s2;
        Ok(())
    })?;

    let opts = LaunchOptions {
        paths: FoundryPaths { install_dir: install.clone(), data_path: data.clone(), node_path: opt_path(&settings.node_path) },
        port: settings.port,
        world: opt_path(&settings.world).map(|_| settings.world.trim().to_string()),
    };

    let log_app = app.clone();
    let start_app = app.clone();
    let port = settings.port;
    blocking(move || {
        let state = start_app.state::<AppState>();
        let mut guard = lock(&state.foundry);
        if guard.is_some() {
            return Err("Сервер Foundry уже запущен".into());
        }
        let line = format!("— запуск Foundry на порту {port} —");
        state.push_log(line.clone());
        emit_main(&start_app, "foundry-log", line);
        let process = FoundryProcess::start(&opts, move |line: String| {
            log_app.state::<AppState>().push_log(line.clone());
            emit_main(&log_app, "foundry-log", line);
        })
        .map_err(|e| format!("Не удалось запустить Foundry: {}", err_text(e)))?;
        *guard = Some(process);
        *lock(&state.foundry_port) = port;
        Ok(())
    })
    .await?;

    if settings.share_manifest {
        spawn_manifest(app, data, public_dir(&install));
    }
    Ok(())
}

#[tauri::command]
pub async fn stop_foundry(app: AppHandle) -> Result<(), String> {
    stop_foundry_blocking_task(app).await
}

/// Остановить сервер (в фоне). Используется и при закрытии приложения.
pub async fn stop_foundry_blocking_task(app: AppHandle) -> Result<(), String> {
    blocking(move || {
        let state = app.state::<AppState>();
        // Флаг ставим до того, как забрать процесс: модули не должны
        // разблокироваться, пока сервер ещё не остановлен.
        state.foundry_stopping.store(true, Ordering::SeqCst);
        let process = lock(&state.foundry).take();
        let Some(mut process) = process else {
            state.foundry_stopping.store(false, Ordering::SeqCst);
            return Ok(());
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process.stop()))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("внутренняя ошибка при остановке")));
        state.foundry_stopping.store(false, Ordering::SeqCst);
        let line = "— сервер Foundry остановлен —".to_string();
        state.push_log(line.clone());
        emit_main(&app, "foundry-log", line);
        r.map_err(|e| format!("Ошибка при остановке Foundry: {}", err_text(e)))
    })
    .await
}

#[tauri::command]
pub fn get_foundry_log(state: State<'_, AppState>) -> Vec<String> {
    lock(&state.log).iter().cloned().collect()
}

#[tauri::command]
pub fn clear_foundry_log(state: State<'_, AppState>) {
    lock(&state.log).clear();
}

// ---------- Манифест ассетов ----------

#[derive(Serialize, Clone)]
pub struct ManifestInfo {
    pub ok: bool,
    pub files: u64,
    pub bytes: u64,
    pub error: Option<String>,
}

fn build_manifest_now(app: &AppHandle, data: &Path, public: Option<&Path>) -> ManifestInfo {
    let state = app.state::<AppState>();
    let _busy = match BusyGuard::take(&state.manifest_busy, "Манифест уже строится") {
        Ok(g) => g,
        Err(e) => return ManifestInfo { ok: false, files: 0, bytes: 0, error: Some(e) },
    };
    match fc_master::assets::write_manifest(data, public) {
        Ok(m) => ManifestInfo { ok: true, files: m.entries.len() as u64, bytes: m.total_bytes(), error: None },
        Err(e) => ManifestInfo { ok: false, files: 0, bytes: 0, error: Some(format!("Не удалось построить манифест: {}", err_text(e))) },
    }
}

fn spawn_manifest(app: AppHandle, data: PathBuf, public: Option<PathBuf>) {
    tauri::async_runtime::spawn(async move {
        let a = app.clone();
        let info = blocking(move || Ok(build_manifest_now(&a, &data, public.as_deref())))
            .await
            .unwrap_or_else(|e| ManifestInfo { ok: false, files: 0, bytes: 0, error: Some(e) });
        let line = match &info.error {
            None => format!("— манифест ассетов: {} файлов, {:.2} ГБ —", info.files, info.bytes as f64 / 1e9),
            Some(e) => format!("— {e} —"),
        };
        app.state::<AppState>().push_log(line.clone());
        emit_main(&app, "foundry-log", line);
        emit_main(&app, "manifest-done", info);
    });
}

/// Кнопка «Обновить манифест ассетов».
#[tauri::command]
pub async fn rebuild_manifest(app: AppHandle, state: State<'_, AppState>) -> Result<ManifestInfo, String> {
    let m = state.config().master;
    let install = opt_path(&m.install_dir).ok_or("Укажите папку Foundry")?;
    let data = opt_path(&m.data_path).ok_or("Укажите папку данных Foundry")?;
    let public = public_dir(&install);
    let info = blocking(move || Ok(build_manifest_now(&app, &data, public.as_deref()))).await?;
    match info.error.clone() {
        Some(e) => Err(e),
        None => Ok(info),
    }
}

// ---------- Оптимизация аудио (mp3/wav → ogg/opus) ----------

#[tauri::command]
pub async fn check_ffmpeg(ffmpeg_path: String) -> Result<String, String> {
    let path = opt_path(&ffmpeg_path);
    blocking(move || fc_master::media::ffmpeg_version(path.as_deref()).map_err(err_text)).await
}

#[tauri::command]
pub async fn media_stats(data_path: String) -> Result<MediaStats, String> {
    let dp = opt_path(&data_path).ok_or("Укажите папку данных Foundry")?;
    blocking(move || fc_master::media::media_stats(&dp, DEFAULT_MIN_SIZE_BYTES).map_err(err_text)).await
}

#[derive(Serialize, Clone)]
pub struct MediaDone {
    pub ok: bool,
    pub progress: Option<CompressProgress>,
    pub error: Option<String>,
}

#[tauri::command]
pub async fn start_media_compress(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: MasterSettings,
) -> Result<(), String> {
    let data = opt_path(&settings.data_path).ok_or("Укажите папку данных Foundry")?;
    let install = opt_path(&settings.install_dir);
    let ffmpeg = opt_path(&settings.ffmpeg_path);
    let bitrate = settings.audio_bitrate_kbps;
    let share_manifest = settings.share_manifest;

    // Проверяем ffmpeg до запуска фоновой задачи, чтобы сразу вернуть понятную ошибку.
    let ff_check = ffmpeg.clone();
    blocking(move || fc_master::media::ffmpeg_version(ff_check.as_deref()).map_err(err_text)).await?;

    state.update_config(|cfg| {
        cfg.master = settings;
        Ok(())
    })?;

    if state.media_busy.swap(true, Ordering::SeqCst) {
        return Err("Сжатие аудио уже выполняется".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    *lock(&state.media_cancel) = Some(cancel.clone());

    tauri::async_runtime::spawn(async move {
        let opts = CompressOptions { ffmpeg_path: ffmpeg, bitrate_kbps: bitrate, ..CompressOptions::default() };
        let app_prog = app.clone();
        let data_for_job = data.clone();
        let cancel_for_job = cancel.clone();
        let res = blocking(move || {
            let throttle = Throttle::new(200);
            fc_master::media::compress_audio(&data_for_job, opts, cancel_for_job, move |p| {
                if throttle.ready(p.finished) {
                    emit_main(&app_prog, "media-progress", p.clone());
                }
            })
            .map_err(err_text)
        })
        .await;

        let st = app.state::<AppState>();
        *lock(&st.media_cancel) = None;
        st.media_busy.store(false, Ordering::SeqCst);

        match res {
            Ok(p) => {
                if share_manifest && (p.compressed_files > 0 || p.skipped_files > 0) {
                    spawn_manifest(app.clone(), data, install.as_deref().and_then(public_dir));
                }
                emit_main(&app, "media-done", MediaDone { ok: true, progress: Some(p), error: None });
            }
            Err(e) => {
                emit_main(&app, "media-done", MediaDone { ok: false, progress: None, error: Some(e) });
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub fn cancel_media_compress(state: State<'_, AppState>) {
    if let Some(c) = lock(&state.media_cancel).as_ref() {
        c.store(true, Ordering::SeqCst);
    }
}

#[tauri::command]
pub async fn clear_media_optimized(app: AppHandle, state: State<'_, AppState>) -> Result<bool, String> {
    if state.media_busy.load(Ordering::SeqCst) {
        return Err("Дождитесь окончания или отмените текущее сжатие аудио".into());
    }
    let m = state.config().master;
    let data = opt_path(&m.data_path).ok_or("Укажите папку данных Foundry")?;
    let install = opt_path(&m.install_dir);
    let data2 = data.clone();
    let removed = blocking(move || fc_master::media::clear_optimized(&data2).map_err(err_text)).await?;
    if removed && m.share_manifest {
        spawn_manifest(app, data, install.as_deref().and_then(public_dir));
    }
    Ok(removed)
}

// ---------- Ссылка для игроков ----------

#[derive(Serialize, Clone)]
pub struct LocalAddr {
    pub ip: String,
    pub iface: String,
    pub radmin: bool,
}

/// Локальные IPv4-адреса компьютера (внешний IP через интернет не определяем).
#[tauri::command]
pub async fn local_addresses() -> Result<Vec<LocalAddr>, String> {
    blocking(|| {
        let list = local_ip_address::list_afinet_netifas().map_err(|e| format!("Не удалось получить список сетевых адресов: {e}"))?;
        let mut out: Vec<LocalAddr> = list
            .into_iter()
            .filter_map(|(name, ip)| match ip {
                std::net::IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified() => {
                    Some(LocalAddr { ip: v4.to_string(), iface: name, radmin: v4.octets()[0] == 26 })
                }
                _ => None,
            })
            .collect();
        out.sort_by(|a, b| b.radmin.cmp(&a.radmin).then(a.ip.cmp(&b.ip)));
        out.dedup_by(|a, b| a.ip == b.ip);
        Ok(out)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_versions() {
        assert!(node_info("v22.11.0\n".into()).ok);
        assert!(node_info("v20.18.1".into()).ok);
        let old = node_info("v18.19.0".into());
        assert!(!old.ok);
        assert!(old.warning.unwrap().contains("v18.19.0"));
        assert!(!node_info("v24.0.0".into()).ok);
        assert_eq!(node_info("мусор".into()).major, None);
    }
}
