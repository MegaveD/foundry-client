//! Вкладка «Модули» (мастер): обёртки над fc_master::modules.

use std::path::PathBuf;

use fc_master::modules::{ImportReport, InstalledModule, ModuleSet, UpdateInfo};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::state::{blocking, emit_main, err_text, join_err, AppState, BusyGuard, Throttle};

const BUSY: &str = "Уже идёт установка или обновление модулей. Дождитесь окончания";
const RUNNING: &str = "Остановите сервер Foundry: пока он запущен, модули менять нельзя";

fn data_path(state: &AppState) -> Result<PathBuf, String> {
    let p = state.config().master.data_path.trim().to_string();
    if p.is_empty() {
        return Err("Укажите папку данных Foundry на вкладке «Мастер»".into());
    }
    Ok(PathBuf::from(p))
}

fn ensure_stopped(state: &AppState) -> Result<(), String> {
    if state.foundry_active() {
        Err(RUNNING.into())
    } else {
        Ok(())
    }
}

#[tauri::command]
pub async fn list_modules(state: State<'_, AppState>) -> Result<Vec<InstalledModule>, String> {
    let dp = data_path(&state)?;
    blocking(move || fc_master::modules::list_modules(&dp).map_err(|e| format!("Не удалось прочитать модули: {}", err_text(e)))).await
}

#[derive(Serialize, Clone)]
struct ModuleProgress {
    done: u64,
    total: Option<u64>,
}

#[tauri::command]
pub async fn install_module(app: AppHandle, state: State<'_, AppState>, manifest_url: String) -> Result<InstalledModule, String> {
    let url = manifest_url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Нужна ссылка на module.json (manifest), начинается с https://".into());
    }
    ensure_stopped(&state)?;
    let dp = data_path(&state)?;
    let _busy = BusyGuard::take(&state.modules_busy, BUSY)?;
    let ev = app.clone();
    let throttle = Throttle::new(200);
    let task = tokio::spawn(async move {
        fc_master::modules::install_from_manifest(&dp, &url, move |done, total| {
            if throttle.ready(total == Some(done)) {
                emit_main(&ev, "module-progress", ModuleProgress { done, total });
            }
        })
        .await
    });
    match task.await {
        Ok(r) => r.map_err(|e| format!("Не удалось установить модуль: {}", err_text(e))),
        Err(e) => Err(join_err(e)),
    }
}

#[tauri::command]
pub async fn check_module_updates(state: State<'_, AppState>) -> Result<Vec<UpdateInfo>, String> {
    let dp = data_path(&state)?;
    let task = tokio::spawn(async move { fc_master::modules::check_updates(&dp).await });
    match task.await {
        Ok(r) => r.map_err(|e| format!("Не удалось проверить обновления: {}", err_text(e))),
        Err(e) => Err(join_err(e)),
    }
}

#[tauri::command]
pub async fn update_module(state: State<'_, AppState>, id: String) -> Result<InstalledModule, String> {
    ensure_stopped(&state)?;
    let dp = data_path(&state)?;
    let _busy = BusyGuard::take(&state.modules_busy, BUSY)?;
    let task = tokio::spawn(async move { fc_master::modules::update_module(&dp, &id).await });
    match task.await {
        Ok(r) => r.map_err(|e| format!("Не удалось обновить модуль: {}", err_text(e))),
        Err(e) => Err(join_err(e)),
    }
}

#[tauri::command]
pub async fn set_module_enabled(app: AppHandle, id: String, enabled: bool) -> Result<(), String> {
    blocking(move || {
        let state = app.state::<AppState>();
        ensure_stopped(&state)?;
        let dp = data_path(&state)?;
        let _busy = BusyGuard::take(&state.modules_busy, BUSY)?;
        fc_master::modules::set_enabled(&dp, &id, enabled).map_err(|e| {
            let what = if enabled { "включить" } else { "отключить" };
            format!("Не удалось {what} модуль: {}", err_text(e))
        })
    })
    .await
}

#[tauri::command]
pub async fn remove_module(app: AppHandle, id: String) -> Result<(), String> {
    blocking(move || {
        let state = app.state::<AppState>();
        ensure_stopped(&state)?;
        let dp = data_path(&state)?;
        let _busy = BusyGuard::take(&state.modules_busy, BUSY)?;
        fc_master::modules::remove_module(&dp, &id).map_err(|e| format!("Не удалось удалить модуль: {}", err_text(e)))
    })
    .await
}

/// Сохранить набор модулей в файл. Возвращает число модулей в наборе.
#[tauri::command]
pub async fn export_module_set(state: State<'_, AppState>, path: String) -> Result<usize, String> {
    let dp = data_path(&state)?;
    blocking(move || {
        let set = fc_master::modules::export_set(&dp).map_err(|e| format!("Не удалось собрать набор: {}", err_text(e)))?;
        let text = serde_json::to_string_pretty(&set).map_err(|e| format!("Ошибка записи набора: {e}"))?;
        std::fs::write(&path, text).map_err(|e| format!("Не удалось сохранить файл {path}: {e}"))?;
        Ok(set.modules.len())
    })
    .await
}

#[tauri::command]
pub async fn import_module_set(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<ImportReport, String> {
    ensure_stopped(&state)?;
    let dp = data_path(&state)?;
    let text = tokio::fs::read_to_string(&path).await.map_err(|e| format!("Не удалось прочитать файл {path}: {e}"))?;
    let set: ModuleSet = serde_json::from_str(&text).map_err(|e| format!("Файл не похож на набор модулей: {e}"))?;
    let _busy = BusyGuard::take(&state.modules_busy, BUSY)?;
    let ev = app.clone();
    let task = tokio::spawn(async move {
        fc_master::modules::import_set(&dp, &set, move |msg: &str| emit_main(&ev, "module-import-progress", msg.to_string())).await
    });
    match task.await {
        Ok(r) => r.map_err(|e| format!("Не удалось импортировать набор: {}", err_text(e))),
        Err(e) => Err(join_err(e)),
    }
}
