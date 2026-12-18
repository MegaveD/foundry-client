//! Автообновление portable-приложения `foundry-client.exe` через GitHub Releases.
//!
//! Как устроена замена запущенного exe на Windows без .bat-скриптов:
//! 1. Новый файл скачивается рядом как `foundry-client.exe.new` (проверяются
//!    заголовок MZ и опциональный SHA-256 из `foundry-client.exe.sha256`).
//! 2. Текущий запущенный exe переименовывается в `foundry-client.exe.old`
//!    (Windows разрешает переименовать запущенный exe, хотя не даёт его удалить).
//! 3. `foundry-client.exe.new` переименовывается на место `foundry-client.exe`.
//! 4. Запускается новый процесс, старый завершается. При следующем старте
//!    `cleanup_old_exe()` тихо убирает оставшийся `.old`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State};
use tokio::io::AsyncWriteExt;

use crate::state::{emit_main, AppState, BusyGuard, Throttle};

/// Репозитории обновлений по умолчанию, по порядку. Приложение обращается к GitHub
/// без входа в аккаунт, поэтому закрытый репозиторий для него «не существует» (404).
/// Первый — публичный, только с готовыми exe; второй — репозиторий с кодом.
pub const DEFAULT_UPDATE_REPOS: [&str; 2] = ["MegaveD/foundry-client-releases", "MegaveD/foundry-client"];

/// Текущая версия приложения из Cargo.toml.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Имя файла в релизе GitHub.
const EXE_ASSET_NAME: &str = "foundry-client.exe";
const SHA_ASSET_NAME: &str = "foundry-client.exe.sha256";

fn old_exe_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

fn new_exe_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".new");
    PathBuf::from(os)
}

/// Убрать оставшийся после прошлого обновления `.old` (если есть).
pub fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = old_exe_path(&exe);
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
}

/// Где искать обновления: репозиторий из настроек или список по умолчанию.
pub fn resolve_repos(configured: &str) -> Result<Vec<String>, String> {
    if configured.trim().trim_matches('/').is_empty() {
        return Ok(DEFAULT_UPDATE_REPOS.iter().map(|r| r.to_string()).collect());
    }
    Ok(vec![check_repo(configured)?])
}

/// Проверить вид `владелец/репо`.
fn check_repo(configured: &str) -> Result<String, String> {
    let repo = configured.trim().trim_matches('/');
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if !valid(owner) || !valid(name) || parts.next().is_some() {
        return Err(format!("Неверный репозиторий обновлений «{repo}» (нужен вид владелец/репозиторий)"));
    }
    Ok(format!("{owner}/{name}"))
}

/// Сравнение версий вида `0.2.0` / `v0.2.1` (новее ли `latest`, чем `current`).
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    fn parse(v: &str) -> Option<([u64; 3], bool)> {
        let s = v.trim().trim_start_matches(['v', 'V']);
        let (core, pre) = match s.split_once('-') {
            Some((c, _)) => (c, true),
            None => (s, false),
        };
        let mut nums = [0u64; 3];
        let mut count = 0usize;
        for part in core.split('.') {
            if count >= 3 {
                return None;
            }
            nums[count] = part.parse::<u64>().ok()?;
            count += 1;
        }
        if count == 0 {
            return None;
        }
        Some((nums, pre))
    }
    let (Some((l, l_pre)), Some((c, c_pre))) = (parse(latest), parse(current)) else {
        return false;
    };
    if l != c {
        return l > c;
    }
    // Релиз 0.2.0 новее пререлиза 0.2.0-rc1.
    !l_pre && c_pre
}

/// Вытащить 64-символьный SHA-256 hex из текста `.sha256`.
pub fn parse_sha256_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let token = line.split_whitespace().next().unwrap_or("").trim();
        if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(token.to_ascii_lowercase());
        }
    }
    None
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(format!("foundry-client/{APP_VERSION}"))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Ошибка HTTP-клиента: {e}"))
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Информация о доступном обновлении.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub notes: String,
    pub release_url: String,
    pub download_url: Option<String>,
    pub sha256_url: Option<String>,
    pub size: u64,
    pub repo: String,
    pub message: Option<String>,
}

#[derive(Clone, Serialize)]
struct UpdateProgress {
    done: u64,
    total: Option<u64>,
}

#[tauri::command]
pub fn app_version() -> String {
    APP_VERSION.to_string()
}

/// Проверить наличие новой версии на GitHub Releases.
#[tauri::command]
pub async fn check_update(state: State<'_, AppState>) -> Result<UpdateInfo, String> {
    let repos = resolve_repos(&state.config().update_repo)?;
    let client = http_client()?;
    let mut found = None;
    for repo in &repos {
        let resp = client
            .get(format!("https://api.github.com/repos/{repo}/releases/latest"))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("Не удалось проверить обновления: {e}"))?;
        // 404 — нет репозитория, нет релизов или репозиторий закрытый: пробуем следующий.
        if resp.status() != reqwest::StatusCode::NOT_FOUND {
            found = Some((repo.clone(), resp));
            break;
        }
    }

    let Some((repo, resp)) = found else {
        let repo = repos[0].clone();
        return Ok(UpdateInfo {
            current_version: APP_VERSION.into(),
            latest_version: None,
            has_update: false,
            notes: String::new(),
            release_url: format!("https://github.com/{repo}/releases"),
            download_url: None,
            sha256_url: None,
            size: 0,
            repo,
            message: Some("Обновления недоступны: на GitHub нет открытых релизов (или репозиторий закрыт)".into()),
        });
    };
    if !resp.status().is_success() {
        return Err(format!("GitHub ответил кодом {} при проверке обновлений", resp.status()));
    }
    let rel: GhRelease = resp.json().await.map_err(|e| format!("Не удалось разобрать ответ GitHub: {e}"))?;
    let latest_clean = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let exe_asset = rel.assets.iter().find(|a| a.name.eq_ignore_ascii_case(EXE_ASSET_NAME));
    let sha_asset = rel.assets.iter().find(|a| a.name.eq_ignore_ascii_case(SHA_ASSET_NAME));
    let newer = is_newer_version(&latest_clean, APP_VERSION);
    let has_update = newer && exe_asset.is_some();
    let message = if newer && exe_asset.is_none() {
        Some(format!("Вышла версия {latest_clean}, но в релизе нет файла {EXE_ASSET_NAME}"))
    } else if !newer {
        Some(format!("У вас актуальная версия {APP_VERSION}"))
    } else {
        None
    };

    Ok(UpdateInfo {
        current_version: APP_VERSION.into(),
        latest_version: Some(latest_clean),
        has_update,
        notes: rel.body.trim().to_string(),
        release_url: rel.html_url,
        download_url: exe_asset.map(|a| a.browser_download_url.clone()),
        sha256_url: sha_asset.map(|a| a.browser_download_url.clone()),
        size: exe_asset.map(|a| a.size).unwrap_or(0),
        repo,
        message,
    })
}

/// Атомарно поменять текущий exe на новый (с откатом при ошибке).
fn swap_exe_files(current: &Path, new_file: &Path, old_file: &Path) -> Result<(), String> {
    if old_file.exists() {
        let _ = std::fs::remove_file(old_file);
    }
    std::fs::rename(current, old_file).map_err(|e| {
        format!(
            "Не удалось переименовать текущий exe ({e}). Возможно, приложение лежит в защищённой папке вроде Program Files"
        )
    })?;
    if let Err(e) = std::fs::rename(new_file, current) {
        let _ = std::fs::rename(old_file, current);
        return Err(format!("Не удалось заменить exe: {e}"));
    }
    Ok(())
}

/// Скачать обновление, проверить (MZ + опционально SHA-256), подменить exe и перезапуститься.
#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    state: State<'_, AppState>,
    download_url: String,
    sha256_url: Option<String>,
) -> Result<(), String> {
    if state.foundry_active() {
        return Err("Сначала остановите сервер Foundry на вкладке «Мастер»".into());
    }
    let _busy = BusyGuard::take(&state.update_busy, "Обновление уже загружается")?;

    let url = download_url.trim();
    if !url.starts_with("https://") {
        return Err("Разрешена загрузка обновлений только по HTTPS".into());
    }

    let current_exe = std::env::current_exe().map_err(|e| format!("Не удалось определить путь к exe: {e}"))?;
    let new_path = new_exe_path(&current_exe);
    let old_path = old_exe_path(&current_exe);

    let client = reqwest::Client::builder()
        .user_agent(format!("foundry-client/{APP_VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Ошибка HTTP-клиента: {e}"))?;

    // Если к релизу приложен .sha256 — сначала скачиваем ожидаемый хеш.
    let expected_sha = if let Some(surl) = sha256_url.as_deref().filter(|s| s.starts_with("https://")) {
        let r = client.get(surl).send().await.map_err(|e| format!("Не удалось скачать SHA-256: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("Не удалось скачать контрольную сумму ({})", r.status()));
        }
        let text = r.text().await.map_err(|e| format!("Ошибка чтения SHA-256: {e}"))?;
        Some(parse_sha256_text(&text).ok_or("Файл контрольной суммы .sha256 повреждён")?)
    } else {
        None
    };

    let resp = client.get(url).send().await.map_err(|e| format!("Не удалось скачать обновление: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Сервер ответил кодом {} при скачивании обновления", resp.status()));
    }
    let total = resp.content_length();
    let mut file = tokio::fs::File::create(&new_path).await.map_err(|e| {
        format!(
            "Нет прав на запись рядом с программой ({e}). Перенесите foundry-client.exe в обычную папку (например на Рабочий стол или в Документы)"
        )
    })?;

    let mut stream = resp.bytes_stream();
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut head = [0u8; 2];
    let mut head_len = 0usize;
    let throttle = Throttle::new(150);
    emit_main(&app, "update-progress", UpdateProgress { done: 0, total });

    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&new_path);
                return Err(format!("Обрыв загрузки обновления: {e}"));
            }
        };
        if head_len < 2 {
            let take = (2 - head_len).min(bytes.len());
            head[head_len..head_len + take].copy_from_slice(&bytes[..take]);
            head_len += take;
        }
        hasher.update(&bytes);
        if let Err(e) = file.write_all(&bytes).await {
            drop(file);
            let _ = std::fs::remove_file(&new_path);
            return Err(format!("Ошибка записи обновления на диск: {e}"));
        }
        done += bytes.len() as u64;
        if throttle.ready(false) {
            emit_main(&app, "update-progress", UpdateProgress { done, total });
        }
    }
    file.flush().await.map_err(|e| format!("Ошибка сохранения файла: {e}"))?;
    drop(file);
    emit_main(&app, "update-progress", UpdateProgress { done, total });

    if done < 100_000 || &head != b"MZ" {
        let _ = std::fs::remove_file(&new_path);
        return Err("Скачанный файл не является корректным Windows-приложением (.exe)".into());
    }
    if let Some(want) = expected_sha {
        let got = hex::encode(hasher.finalize());
        if got != want {
            let _ = std::fs::remove_file(&new_path);
            return Err(format!("Контрольная сумма SHA-256 не совпала (ожидалось {want}, получено {got})"));
        }
    }

    swap_exe_files(&current_exe, &new_path, &old_path)?;

    // Запускаем обновлённую версию и выходим.
    Command::new(&current_exe)
        .spawn()
        .map_err(|e| format!("Обновление записано, но не удалось перезапустить приложение: {e}"))?;
    state.exiting.store(true, std::sync::atomic::Ordering::SeqCst);
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer_version("0.2.0", "0.1.0"));
        assert!(is_newer_version("v0.1.10", "0.1.2"));
        assert!(is_newer_version("1.0.0", "0.9.9"));
        assert!(is_newer_version("0.2.0", "0.2.0-rc1"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.0.9", "0.1.0"));
        assert!(!is_newer_version("0.2.0-rc1", "0.2.0"));
        assert!(!is_newer_version("не-версия", "0.1.0"));
    }

    #[test]
    fn sha256_parsing() {
        let h = "a".repeat(64);
        assert_eq!(parse_sha256_text(&format!("{h}  foundry-client.exe\n")), Some(h.clone()));
        assert_eq!(parse_sha256_text(&h.to_uppercase()), Some(h));
        assert_eq!(parse_sha256_text("короткий"), None);
    }

    #[test]
    fn repo_validation() {
        assert_eq!(resolve_repos("").unwrap(), DEFAULT_UPDATE_REPOS);
        assert_eq!(resolve_repos(" user/my-repo ").unwrap(), ["user/my-repo"]);
        assert!(resolve_repos("только-одно").is_err());
        assert!(resolve_repos("a/b/c").is_err());
        for r in DEFAULT_UPDATE_REPOS {
            assert!(check_repo(r).is_ok());
        }
    }

    #[test]
    fn exe_swap_works() {
        let dir = std::env::temp_dir().join(format!("fc-upd-test-{}", crate::config::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("app.exe");
        let nw = new_exe_path(&cur);
        let old = old_exe_path(&cur);
        std::fs::write(&cur, b"old-binary").unwrap();
        std::fs::write(&nw, b"new-binary").unwrap();

        swap_exe_files(&cur, &nw, &old).unwrap();
        assert_eq!(std::fs::read(&cur).unwrap(), b"new-binary");
        assert_eq!(std::fs::read(&old).unwrap(), b"old-binary");
        assert!(!nw.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
