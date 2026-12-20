//! Режим «Игрок»: серверы, подключение через прокси, окно игры, предзагрузка, кеш.

use fc_proxy::{PrefetchOptions, PrefetchProgress, ProxyConfig, ProxyStats};
use serde::Serialize;
use tauri::{AppHandle, Manager, State, Url, WebviewUrl, WebviewWindowBuilder};
use tokio_util::sync::CancellationToken;

use crate::config::{self, parse_invite, AppConfig, Invite, ServerEntry};
use crate::state::{blocking, emit_main, err_text, join_err, lock, AppState, Throttle};

/// Метка окна игры.
pub const GAME_LABEL: &str = "game";

/// Исправления для страницы Foundry (пишет другой агент).
const FIXES_JS: &str = include_str!("fixes.js");

/// Найти сервер или вернуть понятную ошибку.
fn find_server(cfg: &AppConfig, id: &str) -> Result<ServerEntry, String> {
    cfg.server(id).cloned().ok_or_else(|| "Сервер не найден (возможно, его уже удалили)".to_string())
}

fn server_invite(s: &ServerEntry) -> Result<Invite, String> {
    parse_invite(&s.invite_url).map_err(|e| format!("Ссылка сервера «{}»: {e}", s.name))
}

// ---------- Настройки и список серверов ----------

#[tauri::command]
pub fn get_config(state: State<'_, AppState>) -> AppConfig {
    state.config()
}

#[tauri::command]
pub fn check_invite(url: String) -> Result<Invite, String> {
    parse_invite(&url)
}

fn clean_name(name: &str, invite: &Invite) -> String {
    let n = name.trim();
    if n.is_empty() {
        format!("{}:{}", invite.host, invite.port)
    } else {
        n.chars().take(80).collect()
    }
}

/// Результат умного добавления/обновления сервера.
#[derive(Debug, Clone, Serialize)]
pub struct SmartServerResult {
    pub entry: ServerEntry,
    /// `true`, если по `host_id` найден существующий сервер и его ссылка обновлена без потери кеша.
    pub updated_existing: bool,
}

#[tauri::command]
pub async fn add_server(state: State<'_, AppState>, name: String, invite_url: String) -> Result<SmartServerResult, String> {
    let invite = parse_invite(&invite_url)?;
    // Быстро пробуем прочитать манифест хоста (до 4 с), чтобы узнать host_id/world_id.
    let probed = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        fc_proxy::probe_manifest(&invite.origin),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten();
    let host_id = probed.as_ref().and_then(|m| m.host_id.clone());
    let world_id = probed.as_ref().and_then(|m| m.world_id.clone());

    // Проверяем, не совпадает ли host_id с уже добавленным сервером (например, сменилась ссылка Tuna).
    let matched_id = {
        let cfg = state.config();
        config::find_matching_server(&cfg.servers, host_id.as_deref(), world_id.as_deref()).map(|s| s.id.clone())
    };
    if let Some(mid) = matched_id {
        if !is_connected(&state, &mid).await && !is_prefetching(&state, &mid) {
            let entry = state.update_config(|cfg| {
                let s = cfg.servers.iter_mut().find(|s| s.id == mid).ok_or("Сервер не найден")?;
                s.invite_url = invite_url.trim().to_string();
                if !name.trim().is_empty() {
                    s.name = clean_name(&name, &invite);
                }
                if world_id.is_some() {
                    s.world_id = world_id.clone();
                }
                cfg.selected_server = Some(s.id.clone());
                Ok(s.clone())
            })?;
            return Ok(SmartServerResult { entry, updated_existing: true });
        }
    }

    let entry = state.update_config(|cfg| {
        let entry = ServerEntry {
            id: config::new_id(),
            name: clean_name(&name, &invite),
            invite_url: invite_url.trim().to_string(),
            proxy_port: cfg.next_proxy_port(),
            host_id,
            world_id,
        };
        cfg.servers.push(entry.clone());
        cfg.selected_server = Some(entry.id.clone());
        Ok(entry)
    })?;
    Ok(SmartServerResult { entry, updated_existing: false })
}

/// Сервер подключён (запущен прокси или открыто окно игры).
async fn is_connected(state: &AppState, id: &str) -> bool {
    lock(&state.game_server).as_deref() == Some(id) || state.proxies.lock().await.contains_key(id)
}

fn is_prefetching(state: &AppState, id: &str) -> bool {
    lock(&state.prefetch).contains_key(id)
}

#[tauri::command]
pub async fn update_server(
    state: State<'_, AppState>,
    id: String,
    name: String,
    invite_url: String,
) -> Result<ServerEntry, String> {
    let invite = parse_invite(&invite_url)?;
    let old = find_server(&state.config(), &id)?;
    let link_changed = parse_invite(&old.invite_url).map(|i| i.origin != invite.origin).unwrap_or(true);
    if link_changed && (is_connected(&state, &id).await || is_prefetching(&state, &id)) {
        return Err("Нельзя менять адрес сервера, пока он подключён или идёт загрузка. Сначала отключитесь".into());
    }
    state.update_config(|cfg| {
        let s = cfg.servers.iter_mut().find(|s| s.id == id).ok_or("Сервер не найден")?;
        s.name = clean_name(&name, &invite);
        s.invite_url = invite_url.trim().to_string();
        Ok(s.clone())
    })
}

#[tauri::command]
pub async fn remove_server(state: State<'_, AppState>, id: String) -> Result<(), String> {
    if is_connected(&state, &id).await || is_prefetching(&state, &id) {
        return Err("Сервер подключён или идёт загрузка. Сначала отключитесь".into());
    }
    state.update_config(|cfg| {
        cfg.servers.retain(|s| s.id != id);
        if cfg.selected_server.as_deref() == Some(id.as_str()) {
            cfg.selected_server = cfg.servers.first().map(|s| s.id.clone());
        }
        Ok(())
    })?;
    // Кеш удалённого сервера больше не нужен.
    let dir = config::cache_dir(&state.cache_root, &id);
    blocking(move || {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("Сервер удалён, но кеш удалить не удалось ({}): {e}", dir.display()))?;
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn select_server(state: State<'_, AppState>, id: Option<String>) -> Result<(), String> {
    state.update_config(|cfg| {
        cfg.selected_server = id;
        Ok(())
    })
}

// ---------- Подключение ----------

/// Открыть адрес во внешнем браузере (только http/https).
fn open_external(url: &Url) {
    if url.scheme() == "http" || url.scheme() == "https" {
        let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url.as_str()]).spawn();
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

#[tauri::command]
pub async fn connect(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<(), String> {
    let server = find_server(&state.config(), &id)?;
    let invite = server_invite(&server)?;

    // Окно игры уже открыто?
    if let Some(win) = app.get_webview_window(GAME_LABEL) {
        let current = lock(&state.game_server).clone();
        if current.as_deref() == Some(id.as_str()) {
            let _ = win.unminimize();
            let _ = win.set_focus();
            return Ok(());
        }
        let other = current
            .and_then(|cid| {
                if cid == MASTER_GAME_ID {
                    Some("ваш сервер (мастер)".to_string())
                } else {
                    state.config().server(&cid).map(|s| s.name.clone())
                }
            })
            .unwrap_or_else(|| "другой сервер".into());
        return Err(format!("Сейчас открыта игра: «{other}». Закройте окно игры, чтобы подключиться к другому серверу"));
    }

    // Прокси: один на сервер, повторно используем уже запущенный.
    let local_origin = {
        let mut proxies = state.proxies.lock().await;
        if let Some(p) = proxies.get(&id) {
            p.local_origin()
        } else {
            let cache = config::cache_dir(&state.cache_root, &id);
            let local_host = config::server_local_host(&server.id);
            let mut cfg = ProxyConfig::new(invite.origin.clone(), cache.clone());
            cfg.listen_port = server.proxy_port;
            cfg.local_host = Some(local_host.clone());
            let handle = match fc_proxy::start_proxy(cfg).await {
                Ok(h) => h,
                Err(first) => {
                    // Постоянный порт занят — берём любой свободный.
                    log::warn!("порт {} занят: {first:#}", server.proxy_port);
                    let mut cfg = ProxyConfig::new(invite.origin.clone(), cache);
                    cfg.listen_port = 0;
                    cfg.local_host = Some(local_host);
                    fc_proxy::start_proxy(cfg).await.map_err(|e| format!("Не удалось запустить локальный прокси: {}", err_text(e)))?
                }
            };
            let origin = handle.local_origin();
            proxies.insert(id.clone(), handle);
            origin
        }
    };

    // Если у сервера ещё нет host_id — тихо подхватываем из манифеста в фоне для будущей смены ссылок Tuna.
    if server.host_id.is_none() {
        let origin_for_probe = invite.origin.clone();
        let sid = id.clone();
        let app_probe = app.clone();
        tauri::async_runtime::spawn(async move {
            let Ok(Ok(Some(m))) =
                tokio::time::timeout(std::time::Duration::from_secs(4), fc_proxy::probe_manifest(&origin_for_probe)).await
            else {
                return;
            };
            if m.host_id.is_none() && m.world_id.is_none() {
                return;
            }
            let st = app_probe.state::<AppState>();
            let _ = st.update_config(|cfg| {
                if let Some(s) = cfg.servers.iter_mut().find(|s| s.id == sid) {
                    if s.host_id.is_none() {
                        s.host_id = m.host_id;
                    }
                    if s.world_id.is_none() {
                        s.world_id = m.world_id;
                    }
                }
                Ok(())
            });
        });
    }

    let url = Url::parse(&format!("{local_origin}{}", invite.path)).map_err(|e| format!("Неверный адрес страницы игры: {e}"))?;
    let local = Url::parse(&local_origin).map_err(|e| format!("Неверный адрес прокси: {e}"))?;
    let upstream = Url::parse(&invite.origin).map_err(|e| format!("Неверный адрес сервера: {e}"))?;

    match build_game_window(&app, format!("{} — Foundry VTT", server.name), url, local, Some(upstream)) {
        Ok(()) => {
            *lock(&state.game_server) = Some(id);
            Ok(())
        }
        Err(e) => {
            // Окно не открылось — прокси не нужен.
            if let Some(p) = state.proxies.lock().await.remove(&id) {
                p.shutdown().await;
            }
            Err(e)
        }
    }
}

/// Id окна игры, открытого мастером на своём сервере (без прокси).
pub const MASTER_GAME_ID: &str = "__master__";

/// Мастер: открыть свой запущенный Foundry в окне приложения.
/// Без прокси и кеша — файлы и так лежат на этом ПК.
#[tauri::command]
pub async fn open_master_game(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let running = lock(&state.foundry).as_mut().map_or(false, |p| p.is_running());
    if !running {
        return Err("Сначала запустите сервер Foundry кнопкой «Запустить»".into());
    }
    let port = *lock(&state.foundry_port);

    if let Some(win) = app.get_webview_window(GAME_LABEL) {
        if lock(&state.game_server).as_deref() == Some(MASTER_GAME_ID) {
            let _ = win.unminimize();
            let _ = win.set_focus();
            return Ok(());
        }
        return Err("Сейчас открыта игра на другом сервере. Закройте окно игры, чтобы войти на свой".into());
    }

    let local = Url::parse(&format!("http://localhost:{port}")).map_err(|e| format!("Неверный адрес сервера: {e}"))?;
    // Корень: Foundry сам откроет вход в мир (/join) или выбор мира (/setup), если мир не запущен.
    let url = local.clone();
    build_game_window(&app, "Мастер — Foundry VTT".into(), url, local, None)?;
    *lock(&state.game_server) = Some(MASTER_GAME_ID.into());
    Ok(())
}

/// Окно игры. `local` — адрес, открытый в окне; `upstream` — прямой адрес хоста,
/// ссылки на который перенаправляются на `local` (у мастера его нет).
fn build_game_window(app: &AppHandle, title: String, url: Url, local: Url, upstream: Option<Url>) -> Result<(), String> {
    let nav_local = local.clone();
    let nav_upstream = upstream;
    let nav_app = app.clone();
    let popup_local = local;

    let built = WebviewWindowBuilder::new(app, GAME_LABEL, WebviewUrl::External(url))
        .title(title)
        .inner_size(1600.0, 1000.0)
        .min_inner_size(800.0, 600.0)
        .maximized(true)
        .initialization_script(FIXES_JS)
        .additional_browser_args(crate::BROWSER_ARGS)
        // Перетаскивание (токены, предметы, файлы на карту) обрабатывает сама Foundry.
        // Встроенный обработчик Tauri на Windows перехватывает drop, и токены не ставятся.
        .disable_drag_drop_handler()
        .on_navigation(move |u| {
            if same_origin(u, &nav_local) || u.scheme() == "about" || u.scheme() == "data" || u.scheme() == "blob" {
                return true;
            }
            if nav_upstream.as_ref().map_or(false, |up| same_origin(u, up)) {
                // Прямая ссылка на хост — открываем ту же страницу через прокси.
                let mut redirected = u.clone();
                // Хост может быть по https (туннель), прокси всегда по http.
                let _ = redirected.set_scheme(nav_local.scheme());
                let _ = redirected.set_host(nav_local.host_str());
                let _ = redirected.set_port(nav_local.port());
                let app = nav_app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Some(w) = app.get_webview_window(GAME_LABEL) {
                        let _ = w.navigate(redirected);
                    }
                });
                return false;
            }
            // Сторонние сайты — во внешнем браузере; внутренние адреса приложения — никогда.
            if u.host_str().map_or(false, |h| h.ends_with(".localhost")) {
                return false;
            }
            open_external(u);
            false
        })
        .on_new_window(move |u, _features| {
            if same_origin(&u, &popup_local) {
                tauri::webview::NewWindowResponse::Allow
            } else {
                if !u.host_str().map_or(false, |h| h.ends_with(".localhost")) {
                    open_external(&u);
                }
                tauri::webview::NewWindowResponse::Deny
            }
        })
        .build();

    built.map(|_| ()).map_err(|e| format!("Не удалось открыть окно игры: {e}"))
}

/// Закрыть окно игры (прокси остановится в обработчике закрытия окна).
#[tauri::command]
pub async fn disconnect(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<(), String> {
    if lock(&state.game_server).as_deref() == Some(id.as_str()) {
        if let Some(w) = app.get_webview_window(GAME_LABEL) {
            let _ = w.destroy();
            return Ok(());
        }
    }
    stop_proxy(&app, &id).await;
    Ok(())
}

/// Остановить прокси сервера (вызывается и при закрытии окна игры).
pub async fn stop_proxy(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    let handle = state.proxies.lock().await.remove(id);
    if let Some(h) = handle {
        h.shutdown().await;
    }
}

/// Окно игры закрыто.
pub fn on_game_closed(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let id = lock(&app.state::<AppState>().game_server).take();
        if let Some(id) = id {
            stop_proxy(&app, &id).await;
            emit_main(&app, "game-closed", id);
        }
    });
}

#[derive(Serialize, Clone)]
pub struct ProxyInfo {
    pub server_id: String,
    pub local_origin: String,
    pub stats: ProxyStats,
}

#[derive(Serialize, Clone)]
pub struct PlayerStatus {
    pub game_server: Option<String>,
    pub proxies: Vec<ProxyInfo>,
    pub prefetching: Vec<String>,
}

/// Состояние для интерфейса (опрашивается раз в 2 с).
#[tauri::command]
pub async fn player_status(state: State<'_, AppState>) -> Result<PlayerStatus, String> {
    let proxies = state
        .proxies
        .lock()
        .await
        .iter()
        .map(|(id, p)| ProxyInfo { server_id: id.clone(), local_origin: p.local_origin(), stats: p.stats() })
        .collect();
    Ok(PlayerStatus {
        game_server: lock(&state.game_server).clone(),
        proxies,
        prefetching: lock(&state.prefetch).keys().cloned().collect(),
    })
}

// ---------- Предзагрузка ----------

#[derive(Serialize, Clone)]
struct PrefetchEvent {
    server_id: String,
    progress: PrefetchProgress,
}

#[derive(Serialize, Clone)]
struct PrefetchDone {
    server_id: String,
    ok: bool,
    error: Option<String>,
    progress: Option<PrefetchProgress>,
}

#[tauri::command]
pub fn start_prefetch(app: AppHandle, state: State<'_, AppState>, id: String, limit_mbps: f64) -> Result<(), String> {
    let server = find_server(&state.config(), &id)?;
    let invite = server_invite(&server)?;
    let limit = if limit_mbps.is_finite() && limit_mbps > 0.0 { limit_mbps } else { 0.0 };
    state.update_config(|cfg| {
        cfg.prefetch_limit_mbps = limit;
        Ok(())
    })?;

    let token = CancellationToken::new();
    {
        let mut map = lock(&state.prefetch);
        if map.contains_key(&id) {
            return Err("Загрузка для этого сервера уже идёт".into());
        }
        map.insert(id.clone(), token.clone());
    }

    let opts = PrefetchOptions {
        // Мбит/с → байт/с.
        max_bytes_per_sec: if limit > 0.0 { Some(((limit * 1_000_000.0 / 8.0) as u64).max(1)) } else { None },
        ..PrefetchOptions::default()
    };
    let cache = config::cache_dir(&state.cache_root, &id);
    let upstream = invite.origin.clone();

    tauri::async_runtime::spawn(async move {
        let ev_app = app.clone();
        let ev_id = id.clone();
        let throttle = Throttle::new(200); // не чаще 5 раз в секунду
        let on_progress = move |p: &PrefetchProgress| {
            if throttle.ready(p.finished) {
                emit_main(&ev_app, "prefetch-progress", PrefetchEvent { server_id: ev_id.clone(), progress: p.clone() });
            }
        };
        let task = tokio::spawn(async move { fc_proxy::prefetch(&upstream, &cache, opts, token, on_progress).await });
        let done = match task.await {
            Ok(Ok(p)) => PrefetchDone { server_id: id.clone(), ok: true, error: None, progress: Some(p) },
            Ok(Err(e)) => PrefetchDone { server_id: id.clone(), ok: false, error: Some(err_text(e)), progress: None },
            Err(e) => PrefetchDone { server_id: id.clone(), ok: false, error: Some(join_err(e)), progress: None },
        };
        lock(&app.state::<AppState>().prefetch).remove(&id);
        emit_main(&app, "prefetch-done", done);
    });
    Ok(())
}

#[tauri::command]
pub fn cancel_prefetch(state: State<'_, AppState>, id: String) {
    if let Some(t) = lock(&state.prefetch).get(&id) {
        t.cancel();
    }
}

// ---------- Кеш ----------

#[derive(Serialize, Clone)]
pub struct CacheInfo {
    pub bytes: u64,
    pub files: u64,
}

#[tauri::command]
pub async fn cache_info(state: State<'_, AppState>, id: String) -> Result<CacheInfo, String> {
    let dir = config::cache_dir(&state.cache_root, &id);
    blocking(move || {
        if !dir.exists() {
            return Ok(CacheInfo { bytes: 0, files: 0 });
        }
        let (bytes, files) = fc_proxy::cache_size(&dir);
        Ok(CacheInfo { bytes, files })
    })
    .await
}

#[tauri::command]
pub async fn clear_cache(state: State<'_, AppState>, id: String) -> Result<(), String> {
    if is_connected(&state, &id).await {
        return Err("Сначала отключитесь от сервера (закройте окно игры)".into());
    }
    if is_prefetching(&state, &id) {
        return Err("Сначала отмените загрузку".into());
    }
    let dir = config::cache_dir(&state.cache_root, &id);
    blocking(move || {
        if !dir.exists() {
            return Ok(());
        }
        fc_proxy::clear_cache(&dir).map_err(|e| format!("Не удалось очистить кеш: {}", err_text(e)))
    })
    .await
}
