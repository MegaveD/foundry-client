//! Режим «Мастер»: пути, версия node, запуск Foundry, лог, манифест ассетов, ссылка для игроков.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use fc_master::foundry::{FoundryPaths, FoundryProcess, LaunchOptions, WorldInfo};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::config::{MasterSettings, DEFAULT_FOUNDRY_PORT};
use crate::state::{blocking, emit_main, err_text, lock, AppState, BusyGuard};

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
