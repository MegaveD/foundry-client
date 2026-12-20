//! Foundry Client: приложение для игроков и мастеров Foundry VTT.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Тулчейн windows-gnu (WinLibs) сам добавляет свой манифест (longPathAware),
// и ld пишет «.rsrc merge failure: multiple non-default manifests». Проверено:
// в работающем exe активен манифест Tauri (comctl32 v6 из WinSxS), так что
// предупреждение безвредно — заглушаем его.
#![cfg_attr(target_env = "gnu", allow(linker_messages))]

mod config;
mod master;
mod mods;
mod player;
mod state;
mod updater;

use std::sync::atomic::Ordering;

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use state::AppState;

/// Аргументы WebView2. Должны быть ОДИНАКОВЫМИ у всех окон приложения,
/// иначе WebView2 откажется создать второе окно (общая среда браузера).
/// Флаги msWebOOUI и т. п. — те, что wry ставит по умолчанию, когда аргументы
/// не заданы; автозапуск звука нужен для музыки и эффектов Foundry.
pub const BROWSER_ARGS: &str =
    "--autoplay-policy=no-user-gesture-required --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            updater::cleanup_old_exe();
            let config_dir = app.path().app_config_dir().map_err(|e| format!("Нет папки настроек: {e}"))?;
            let data_dir = app.path().app_local_data_dir().map_err(|e| format!("Нет папки данных: {e}"))?;
            let config_path = config_dir.join("config.json");
            let cfg = config::AppConfig::load(&config_path);
            app.manage(AppState::new(cfg, config_path, data_dir.join("cache")));

            // Главное окно создаём в коде, чтобы задать те же browser args, что у окна игры.
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("Foundry Client")
                .inner_size(1100.0, 760.0)
                .min_inner_size(860.0, 600.0)
                .center()
                .additional_browser_args(BROWSER_ARGS)
                .build()?;
            Ok(())
        })
        .on_window_event(|window, event| match window.label() {
            "main" => match event {
                WindowEvent::CloseRequested { api, .. } => {
                    let app = window.app_handle().clone();
                    let state = app.state::<AppState>();
                    if state.exiting.load(Ordering::SeqCst) {
                        return;
                    }
                    if state.foundry_active() {
                        api.prevent_close();
                        let dlg_app = app.clone();
                        app.dialog()
                            .message("Сервер Foundry ещё запущен. Остановить его и выйти?")
                            .title("Выход")
                            .kind(MessageDialogKind::Warning)
                            .buttons(MessageDialogButtons::OkCancelCustom("Остановить и выйти".into(), "Отмена".into()))
                            .parent(window)
                            .show(move |yes| {
                                if !yes {
                                    return;
                                }
                                let app = dlg_app.clone();
                                tauri::async_runtime::spawn(async move {
                                    app.state::<AppState>().exiting.store(true, Ordering::SeqCst);
                                    if let Err(e) = master::stop_foundry_blocking_task(app.clone()).await {
                                        log::error!("{e}");
                                    }
                                    app.exit(0);
                                });
                            });
                    } else {
                        master::stop_tunnel_sync(&app);
                        state.exiting.store(true, Ordering::SeqCst);
                    }
                }
                // Главное окно закрыто — закрываем всё приложение (и окно игры).
                WindowEvent::Destroyed => {
                    master::stop_tunnel_sync(window.app_handle());
                    window.app_handle().exit(0);
                }
                _ => {}
            },
            player::GAME_LABEL => {
                if let WindowEvent::Destroyed = event {
                    player::on_game_closed(window.app_handle());
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            // игрок
            player::get_config,
            player::check_invite,
            player::add_server,
            player::update_server,
            player::remove_server,
            player::select_server,
            player::connect,
            player::disconnect,
            player::open_master_game,
            player::player_status,
            player::start_prefetch,
            player::cancel_prefetch,
            player::cache_info,
            player::clear_cache,
            // мастер
            master::save_master_settings,
            master::detect_master_paths,
            master::check_node,
            master::list_worlds,
            master::foundry_status,
            master::start_foundry,
            master::stop_foundry,
            master::get_foundry_log,
            master::clear_foundry_log,
            master::rebuild_manifest,
            master::check_ffmpeg,
            master::media_stats,
            master::start_media_compress,
            master::cancel_media_compress,
            master::clear_media_optimized,
            master::backup_world_now,
            master::start_tunnel,
            master::stop_tunnel,
            master::tunnel_status,
            master::local_addresses,
            // автообновление
            updater::app_version,
            updater::check_update,
            updater::install_update,
            // модули
            mods::list_modules,
            mods::install_module,
            mods::check_module_updates,
            mods::update_module,
            mods::set_module_enabled,
            mods::remove_module,
            mods::export_module_set,
            mods::import_module_set,
        ])
        .run(tauri::generate_context!())
        .expect("ошибка запуска приложения");
}
