//! Менеджер модулей. Модули ставятся только по их собственным manifest-URL
//! (как это делает сам Foundry), ничего не перепаковываем.
//! Включённые модули лежат в `<data>/Data/modules/<id>`, отключённые —
//! в `<data>/Data/fc-disabled-modules/<id>` (Foundry их не видит).
//! Удаление — в Корзину Windows.
//!
//! Установка безопасная: архив скачивается и распаковывается во временную
//! папку `.fc-tmp-…` рядом с модулем, и только после проверки старая папка
//! меняется на новую. При любой ошибке старая версия остаётся на месте.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::foundry::{json_str, read_json_file};

/// Папка отключённых модулей внутри Data.
pub const DISABLED_DIR: &str = "fc-disabled-modules";
/// Префикс временных и резервных папок менеджера (пропускаются везде).
pub const TEMP_PREFIX: &str = ".fc-";
/// Текущий формат файла набора модулей.
pub const SET_FORMAT: u32 = 1;

/// Установленный модуль.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledModule {
    pub id: String,
    pub title: String,
    pub version: String,
    /// manifest-URL из module.json (может отсутствовать).
    pub manifest: Option<String>,
    /// Минимальная/проверенная версия Foundry из `compatibility`.
    pub compat_minimum: Option<String>,
    pub compat_verified: Option<String>,
    pub enabled: bool,
    pub path: PathBuf,
}

/// Доступное обновление.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInfo {
    pub id: String,
    pub installed: String,
    pub available: String,
}

/// Строка набора модулей (для экспорта/импорта).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleSetEntry {
    pub id: String,
    pub manifest: String,
    pub version: String,
    pub enabled: bool,
}

/// Набор модулей — файл, которым мастера обмениваются.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleSet {
    pub format: u32,
    pub modules: Vec<ModuleSetEntry>,
}

/// Результат импорта набора.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImportReport {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// Результат экспорта: набор и модули, которые в него не попали (нет manifest-URL).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportReport {
    pub set: ModuleSet,
    pub skipped_no_manifest: Vec<String>,
}

/// Результат проверки обновлений с ошибками по отдельным модулям.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateCheckReport {
    pub updates: Vec<UpdateInfo>,
    /// (id, текст ошибки) — модули, которые проверить не удалось.
    pub failed: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// Пути и чтение module.json

fn data_dir(data_path: &Path) -> PathBuf {
    data_path.join("Data")
}
fn enabled_dir(data_path: &Path) -> PathBuf {
    data_dir(data_path).join("modules")
}
fn disabled_dir(data_path: &Path) -> PathBuf {
    data_dir(data_path).join(DISABLED_DIR)
}

/// id годится как имя папки (без слэшей, `..`, двоеточий и т. п.).
fn check_id(id: &str) -> anyhow::Result<()> {
    let bad = id.is_empty()
        || id == "."
        || id == ".."
        || id.starts_with(TEMP_PREFIX)
        || id.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control());
    if bad {
        bail!("Недопустимый id модуля «{id}».");
    }
    Ok(())
}

/// Данные из module.json, которые нам нужны.
struct ModuleJson {
    id: String,
    title: String,
    version: String,
    manifest: Option<String>,
    download: Option<String>,
    compat_minimum: Option<String>,
    compat_verified: Option<String>,
}

fn parse_module_json(v: &serde_json::Value) -> anyhow::Result<ModuleJson> {
    if !v.is_object() {
        bail!("module.json не является объектом JSON.");
    }
    // В старых модулях вместо id было поле name.
    let id = json_str(v, "id")
        .or_else(|| json_str(v, "name"))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("В module.json нет поля id."))?;
    let compat = v.get("compatibility");
    let compat_field = |k: &str| compat.and_then(|c| json_str(c, k)).filter(|s| !s.is_empty());
    let url = |k: &str| json_str(v, k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Ok(ModuleJson {
        title: json_str(v, "title").filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone()),
        version: json_str(v, "version").unwrap_or_default(),
        manifest: url("manifest"),
        download: url("download"),
        compat_minimum: compat_field("minimum").or_else(|| json_str(v, "minimumCoreVersion")),
        compat_verified: compat_field("verified").or_else(|| json_str(v, "compatibleCoreVersion")),
        id,
    })
}

fn read_installed(dir: &Path, enabled: bool) -> anyhow::Result<InstalledModule> {
    let json = read_json_file(&dir.join("module.json"))
        .with_context(|| format!("Не удалось прочитать «{}»", dir.join("module.json").display()))?;
    let m = parse_module_json(&json)?;
    let folder = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    Ok(InstalledModule {
        // Foundry ищет модуль по имени папки — оно и есть id.
        id: folder,
        title: m.title,
        version: m.version,
        manifest: m.manifest,
        compat_minimum: m.compat_minimum,
        compat_verified: m.compat_verified,
        enabled,
        path: dir.to_path_buf(),
    })
}

fn scan_dir(dir: &Path, enabled: bool, out: &mut Vec<InstalledModule>) -> anyhow::Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(anyhow!("Не удалось прочитать папку «{}»: {e}", dir.display())),
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() || !path.join("module.json").is_file() {
            continue;
        }
        match read_installed(&path, enabled) {
            Ok(m) => out.push(m),
            Err(e) => log::warn!("пропущен модуль {}: {e:#}", path.display()),
        }
    }
    Ok(())
}

/// Список модулей (включённых и отключённых), отсортированный по title.
pub fn list_modules(data_path: &Path) -> anyhow::Result<Vec<InstalledModule>> {
    if !data_path.is_dir() {
        bail!("Папка данных «{}» не найдена.", data_path.display());
    }
    let mut out = Vec::new();
    scan_dir(&enabled_dir(data_path), true, &mut out)?;
    scan_dir(&disabled_dir(data_path), false, &mut out)?;
    out.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then(a.id.cmp(&b.id))
            .then(b.enabled.cmp(&a.enabled))
    });
    Ok(out)
}

/// Найти установленный модуль по id (сначала среди включённых).
fn find_module(data_path: &Path, id: &str) -> anyhow::Result<Option<InstalledModule>> {
    check_id(id)?;
    for (dir, enabled) in [(enabled_dir(data_path), true), (disabled_dir(data_path), false)] {
        let p = dir.join(id);
        if p.join("module.json").is_file() {
            return Ok(Some(read_installed(&p, enabled)?));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Версии и ссылки

/// Сравнить версии модулей: по числовым сегментам (`13.06` < `13.10`,
/// `v1.1.4` = `1.1.4`, недостающие сегменты = 0). Если где-то не число —
/// обычное сравнение строк.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn norm(s: &str) -> &str {
        s.trim().trim_start_matches(['v', 'V'])
    }
    fn nums(s: &str) -> Option<Vec<u64>> {
        s.split('.').map(|p| p.trim().parse::<u64>().ok()).collect()
    }
    let (a, b) = (norm(a), norm(b));
    match (nums(a), nums(b)) {
        (Some(x), Some(y)) => {
            let n = x.len().max(y.len());
            for i in 0..n {
                let (p, q) = (x.get(i).copied().unwrap_or(0), y.get(i).copied().unwrap_or(0));
                match p.cmp(&q) {
                    Ordering::Equal => continue,
                    o => return o,
                }
            }
            Ordering::Equal
        }
        _ => a.cmp(b),
    }
}

/// Поправить ссылку для скачивания: Dropbox `dl=0` → `dl=1` (иначе он отдаёт
/// HTML-страницу вместо файла).
pub fn fix_download_url(url: &str) -> String {
    let url = url.trim();
    let Ok(mut u) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let is_dropbox = u.host_str().map(|h| h == "dropbox.com" || h.ends_with(".dropbox.com")).unwrap_or(false);
    if !is_dropbox {
        return url.to_string();
    }
    let pairs: Vec<(String, String)> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let has_dl = pairs.iter().any(|(k, _)| k == "dl");
    {
        let mut q = u.query_pairs_mut();
        q.clear();
        for (k, v) in &pairs {
            if k == "dl" {
                q.append_pair("dl", "1");
            } else {
                q.append_pair(k, v);
            }
        }
        if !has_dl {
            q.append_pair("dl", "1");
        }
    }
    u.to_string()
}

// ---------------------------------------------------------------------------
// Сеть

fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("foundry-client")
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| anyhow!("Не удалось подготовить загрузку: {e}"))
}

fn net_error(what: &str, url: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_timeout() {
        anyhow!("{what}: сервер не ответил вовремя ({url}). Проверьте интернет и попробуйте ещё раз.")
    } else if e.is_connect() {
        anyhow!("{what}: не удалось подключиться ({url}). Проверьте интернет и ссылку.")
    } else if let Some(s) = e.status() {
        anyhow!("{what}: сервер ответил ошибкой {s} ({url}). Возможно, ссылка устарела.")
    } else {
        anyhow!("{what}: ошибка загрузки ({url}): {e}")
    }
}

async fn fetch_manifest(client: &reqwest::Client, url: &str) -> anyhow::Result<ModuleJson> {
    let url = fix_download_url(url);
    let what = "Не удалось скачать module.json";
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| net_error(what, &url, e))?;
    let bytes = resp.bytes().await.map_err(|e| net_error(what, &url, e))?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let json: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| anyhow!("По ссылке {url} не module.json (не похоже на JSON). Проверьте ссылку на манифест."))?;
    parse_module_json(&json).map_err(|e| anyhow!("Манифест по ссылке {url}: {e}"))
}

async fn download_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
) -> anyhow::Result<()> {
    let url = fix_download_url(url);
    let what = "Не удалось скачать архив модуля";
    let resp = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| net_error(what, &url, e))?;
    let total = resp.content_length();
    let mut file = std::fs::File::create(dest)
        .with_context(|| format!("Не удалось создать файл «{}»", dest.display()))?;
    let mut done = 0u64;
    on_progress(0, total);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| net_error(what, &url, e))?;
        file.write_all(&chunk).context("Не удалось записать архив на диск (места достаточно?)")?;
        done += chunk.len() as u64;
        on_progress(done, total);
    }
    file.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Распаковка

/// Безопасный относительный путь внутри архива (защита от zip-slip).
fn safe_entry_path(name: &str) -> anyhow::Result<PathBuf> {
    let norm = name.replace('\\', "/");
    if norm.starts_with('/') || norm.contains(':') {
        bail!("В архиве недопустимый путь «{name}» (абсолютный). Архив повреждён или опасен — установка отменена.");
    }
    let mut out = PathBuf::new();
    for comp in Path::new(&norm).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => bail!("В архиве недопустимый путь «{name}» (выход за пределы папки). Архив повреждён или опасен — установка отменена."),
        }
    }
    Ok(out)
}

fn extract_zip(zip_path: &Path, dest: &Path) -> anyhow::Result<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| anyhow!("Скачанный файл не является zip-архивом или повреждён ({e}). Старая версия модуля сохранена."))?;
    std::fs::create_dir_all(dest)?;
    // Сначала проверяем все пути, чтобы не распаковать ничего из опасного архива.
    let mut paths = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|e| anyhow!("Архив повреждён: {e}"))?;
        paths.push(safe_entry_path(entry.name())?);
    }
    for (i, rel) in paths.into_iter().enumerate() {
        let mut entry = archive.by_index(i).map_err(|e| anyhow!("Архив повреждён: {e}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::File::create(&out)
            .with_context(|| format!("Не удалось создать «{}»", out.display()))?;
        std::io::copy(&mut entry, &mut f)
            .map_err(|e| anyhow!("Архив повреждён, не удалось распаковать «{}»: {e}", rel.display()))?;
    }
    Ok(())
}

/// Папка с module.json в распакованном архиве: корень или единственная папка
/// верхнего уровня.
fn find_module_root(unpacked: &Path) -> anyhow::Result<PathBuf> {
    if unpacked.join("module.json").is_file() {
        return Ok(unpacked.to_path_buf());
    }
    let dirs: Vec<PathBuf> = std::fs::read_dir(unpacked)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().map(|n| n != "__MACOSX").unwrap_or(false))
        .collect();
    if dirs.len() == 1 && dirs[0].join("module.json").is_file() {
        return Ok(dirs[0].clone());
    }
    bail!("В архиве не найден module.json — это не модуль Foundry. Установка отменена.")
}

// ---------------------------------------------------------------------------
// Замена папки

fn unique_suffix() -> String {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{n}", std::process::id())
}

/// Переименование с повторами: на Windows антивирус или индексатор иногда
/// ненадолго держат свежие файлы.
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..10 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Err(e);
                }
                last = Some(e);
                std::thread::sleep(Duration::from_millis(100 * (attempt + 1)));
            }
        }
    }
    Err(last.unwrap())
}

/// Поставить `new_dir` на место `target`. Старая версия сохраняется до конца.
fn replace_dir(new_dir: &Path, target: &Path, backup: &Path) -> anyhow::Result<()> {
    let had_old = target.exists();
    if had_old {
        rename_retry(target, backup).map_err(|e| {
            anyhow!(
                "Не удалось заменить папку модуля «{}»: {e}. Возможно, файлы открыты другой программой (закройте Foundry и проводник с этой папкой).",
                target.display()
            )
        })?;
    }
    if let Err(e) = rename_retry(new_dir, target) {
        if had_old {
            let _ = rename_retry(backup, target);
        }
        bail!("Не удалось поставить новую версию модуля в «{}»: {e}. Старая версия сохранена.", target.display());
    }
    if had_old {
        if let Err(e) = std::fs::remove_dir_all(backup) {
            log::warn!("не удалось удалить резервную папку {}: {e}", backup.display());
        }
    }
    Ok(())
}

/// Удаляет временную папку при выходе (в том числе при ошибке).
struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            if let Err(e) = std::fs::remove_dir_all(&self.0) {
                log::warn!("не удалось удалить временную папку {}: {e}", self.0.display());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Установка и обновление

/// Установить (или переустановить поверх) модуль по manifest-URL:
/// скачать module.json → взять `download` → скачать zip → распаковать во
/// временную папку рядом → проверить module.json внутри (id совпадает) →
/// заменить папку модуля. При ошибке старая версия остаётся на месте.
/// `on_progress(скачано, всего)` — для полосы прогресса.
/// Если модуль был отключён, новая версия тоже ставится в отключённые.
pub async fn install_from_manifest(
    data_path: &Path,
    manifest_url: &str,
    on_progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static,
) -> anyhow::Result<InstalledModule> {
    let manifest_url = manifest_url.trim();
    if manifest_url.is_empty() {
        bail!("Не указана ссылка на манифест модуля.");
    }
    if reqwest::Url::parse(manifest_url).is_err() {
        bail!("«{manifest_url}» — это не ссылка. Нужна ссылка на module.json (manifest URL).");
    }
    if !data_path.is_dir() {
        bail!("Папка данных «{}» не найдена.", data_path.display());
    }
    let client = http_client()?;
    let remote = fetch_manifest(&client, manifest_url).await?;
    check_id(&remote.id)?;
    let download = remote
        .download
        .clone()
        .ok_or_else(|| anyhow!("В манифесте модуля «{}» нет ссылки download — скачать нечего.", remote.id))?;

    let existing = find_module(data_path, &remote.id)?;
    let enabled = existing.as_ref().map(|m| m.enabled).unwrap_or(true);
    let parent = if enabled { enabled_dir(data_path) } else { disabled_dir(data_path) };
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("Не удалось создать папку «{}»", parent.display()))?;
    let target = parent.join(&remote.id);
    let suffix = unique_suffix();
    let staging = parent.join(format!("{TEMP_PREFIX}tmp-{}-{suffix}", remote.id));
    let backup = parent.join(format!("{TEMP_PREFIX}old-{}-{suffix}", remote.id));
    std::fs::create_dir_all(&staging)
        .with_context(|| format!("Не удалось создать временную папку «{}»", staging.display()))?;
    let _guard = TempDirGuard(staging.clone());

    let zip_path = staging.join("download.zip");
    download_to_file(&client, &download, &zip_path, &on_progress).await?;

    let unpacked = staging.join("unpacked");
    let expected_id = remote.id.clone();
    let target2 = target.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        extract_zip(&zip_path, &unpacked)?;
        let root = find_module_root(&unpacked)?;
        let json = read_json_file(&root.join("module.json"))
            .map_err(|e| anyhow!("module.json в архиве не читается: {e}"))?;
        let inner = parse_module_json(&json)?;
        if inner.id != expected_id {
            bail!(
                "В архиве модуль «{}», а в манифесте «{}». Установка отменена — ссылка, видимо, указывает не на тот модуль.",
                inner.id,
                expected_id
            );
        }
        replace_dir(&root, &target2, &backup)
    })
    .await
    .map_err(|e| anyhow!("Сбой при распаковке: {e}"))??;

    read_installed(&target, enabled)
}

/// Проверить обновления у всех модулей с manifest-URL (сравнение версий).
/// Модули, которые не удалось проверить, пропускаются (см. [`check_updates_report`]).
pub async fn check_updates(data_path: &Path) -> anyhow::Result<Vec<UpdateInfo>> {
    Ok(check_updates_report(data_path).await?.updates)
}

/// То же, что [`check_updates`], но с ошибками по отдельным модулям.
pub async fn check_updates_report(data_path: &Path) -> anyhow::Result<UpdateCheckReport> {
    let modules = list_modules(data_path)?;
    let client = http_client()?;
    let tasks = modules.into_iter().filter_map(|m| m.manifest.clone().map(|url| (m, url))).map(|(m, url)| {
        let client = client.clone();
        async move {
            let r = fetch_manifest(&client, &url).await;
            (m, r)
        }
    });
    let results: Vec<_> = futures_util::stream::iter(tasks).buffer_unordered(8).collect().await;
    let mut report = UpdateCheckReport::default();
    for (m, r) in results {
        match r {
            Ok(remote) => {
                if !remote.version.is_empty() && compare_versions(&remote.version, &m.version) == Ordering::Greater {
                    report.updates.push(UpdateInfo { id: m.id, installed: m.version, available: remote.version });
                }
            }
            Err(e) => report.failed.push((m.id, format!("{e:#}"))),
        }
    }
    report.updates.sort_by(|a, b| a.id.cmp(&b.id));
    report.failed.sort();
    Ok(report)
}

/// Обновить модуль по его manifest-URL. Отключённый остаётся отключённым.
pub async fn update_module(data_path: &Path, id: &str) -> anyhow::Result<InstalledModule> {
    let m = find_module(data_path, id)?.ok_or_else(|| anyhow!("Модуль «{id}» не установлен."))?;
    let url = m
        .manifest
        .ok_or_else(|| anyhow!("У модуля «{id}» нет ссылки на манифест — обновить его автоматически нельзя."))?;
    install_from_manifest(data_path, &url, |_, _| {}).await
}

/// Включить/отключить (перенос папки). Нельзя, пока сервер Foundry запущен —
/// это проверяет вызывающая сторона.
pub fn set_enabled(data_path: &Path, id: &str, enabled: bool) -> anyhow::Result<()> {
    let m = find_module(data_path, id)?.ok_or_else(|| anyhow!("Модуль «{id}» не установлен."))?;
    if m.enabled == enabled {
        return Ok(());
    }
    let dst_parent = if enabled { enabled_dir(data_path) } else { disabled_dir(data_path) };
    std::fs::create_dir_all(&dst_parent)
        .with_context(|| format!("Не удалось создать папку «{}»", dst_parent.display()))?;
    let dst = dst_parent.join(id);
    if dst.exists() {
        bail!(
            "Модуль «{id}» лежит и среди включённых, и среди отключённых. Удалите лишнюю копию: «{}».",
            dst.display()
        );
    }
    rename_retry(&m.path, &dst).map_err(|e| {
        anyhow!("Не удалось перенести модуль «{id}»: {e}. Закройте Foundry и папку модуля в проводнике.")
    })
}

/// Удалить модуль в Корзину.
pub fn remove_module(data_path: &Path, id: &str) -> anyhow::Result<()> {
    let m = find_module(data_path, id)?.ok_or_else(|| anyhow!("Модуль «{id}» не установлен."))?;
    trash::delete(&m.path).map_err(|e| anyhow!("Не удалось переместить модуль «{id}» в Корзину: {e}"))
}

// ---------------------------------------------------------------------------
// Наборы

/// Текущий набор (только модули с manifest-URL; остальные пропускаются).
pub fn export_set(data_path: &Path) -> anyhow::Result<ModuleSet> {
    Ok(export_set_report(data_path)?.set)
}

/// То же, что [`export_set`], плюс список модулей без manifest-URL.
pub fn export_set_report(data_path: &Path) -> anyhow::Result<ExportReport> {
    let mut modules = Vec::new();
    let mut skipped = Vec::new();
    for m in list_modules(data_path)? {
        match m.manifest {
            Some(manifest) => modules.push(ModuleSetEntry { id: m.id, manifest, version: m.version, enabled: m.enabled }),
            None => skipped.push(m.id),
        }
    }
    modules.sort_by(|a, b| a.id.cmp(&b.id));
    skipped.sort();
    Ok(ExportReport { set: ModuleSet { format: SET_FORMAT, modules }, skipped_no_manifest: skipped })
}

/// Поставить недостающие модули из набора (уже установленные с той же версией — пропустить).
/// Установленный модуль новее, чем в наборе, тоже пропускается. Для только что
/// поставленных модулей включение берётся из набора; у уже стоявших не меняется.
/// `on_progress(id)` вызывается перед каждым модулем.
pub async fn import_set(
    data_path: &Path,
    set: &ModuleSet,
    on_progress: impl Fn(&str) + Send + Sync + 'static,
) -> anyhow::Result<ImportReport> {
    if set.format != SET_FORMAT {
        bail!("Неизвестный формат набора модулей ({}). Обновите приложение.", set.format);
    }
    if !data_path.is_dir() {
        bail!("Папка данных «{}» не найдена.", data_path.display());
    }
    let mut report = ImportReport::default();
    let mut seen = HashSet::new();
    for entry in &set.modules {
        if !seen.insert(entry.id.clone()) {
            continue;
        }
        on_progress(&entry.id);
        if let Err(e) = check_id(&entry.id) {
            report.failed.push((entry.id.clone(), e.to_string()));
            continue;
        }
        if entry.manifest.trim().is_empty() {
            report.failed.push((entry.id.clone(), "В наборе нет ссылки на манифест — модуль нужно поставить вручную.".into()));
            continue;
        }
        match find_module(data_path, &entry.id) {
            Ok(Some(m)) if compare_versions(&m.version, &entry.version) != Ordering::Less => {
                report.skipped.push(entry.id.clone());
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                report.failed.push((entry.id.clone(), format!("{e:#}")));
                continue;
            }
        }
        let was_installed = matches!(find_module(data_path, &entry.id), Ok(Some(_)));
        match install_from_manifest(data_path, &entry.manifest, |_, _| {}).await {
            Ok(m) => {
                if m.id != entry.id {
                    report.failed.push((
                        entry.id.clone(),
                        format!("По ссылке оказался другой модуль «{}».", m.id),
                    ));
                    continue;
                }
                if !was_installed && !entry.enabled {
                    if let Err(e) = set_enabled(data_path, &m.id, false) {
                        report.failed.push((entry.id.clone(), format!("Установлен, но не отключён: {e:#}")));
                        continue;
                    }
                }
                report.installed.push(entry.id.clone());
            }
            Err(e) => report.failed.push((entry.id.clone(), format!("{e:#}"))),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(compare_versions("13.06", "13.10"), Ordering::Less);
        assert_eq!(compare_versions("v1.1.4", "1.1.4"), Ordering::Equal);
        assert_eq!(compare_versions("5.5.5.5", "5.5.5"), Ordering::Greater);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("2.10.0", "2.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0-beta", "1.0-alpha"), Ordering::Greater);
    }

    #[test]
    fn dropbox_links() {
        let u = fix_download_url("https://www.dropbox.com/scl/fi/abc/m.zip?rlkey=xyz&st=1&dl=0");
        assert_eq!(u, "https://www.dropbox.com/scl/fi/abc/m.zip?rlkey=xyz&st=1&dl=1");
        let u = fix_download_url("https://www.dropbox.com/s/abc/module.json");
        assert!(u.ends_with("?dl=1"), "{u}");
        let g = "https://github.com/a/b/releases/latest/download/module.json?dl=0";
        assert_eq!(fix_download_url(g), g);
    }

    #[test]
    fn zip_slip_paths() {
        assert!(safe_entry_path("../evil.txt").is_err());
        assert!(safe_entry_path("a/../../evil.txt").is_err());
        assert!(safe_entry_path("/etc/passwd").is_err());
        assert!(safe_entry_path("C:/Windows/evil.dll").is_err());
        assert!(safe_entry_path("..\\evil.txt").is_err());
        assert_eq!(safe_entry_path("./a/b.js").unwrap(), PathBuf::from("a").join("b.js"));
    }
}
