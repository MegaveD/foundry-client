//! Настройки приложения (JSON в `app_config_dir`) и разбор ссылок-приглашений.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Порт Foundry по умолчанию.
pub const DEFAULT_FOUNDRY_PORT: u16 = 30000;
/// С этого порта раздаются постоянные локальные порты прокси (у каждого
/// сервера свой, чтобы localStorage и настройки клиента Foundry сохранялись
/// между подключениями: origin в WebView включает порт).
pub const FIRST_PROXY_PORT: u16 = 41230;

/// Сервер, к которому подключается игрок.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerEntry {
    pub id: String,
    pub name: String,
    pub invite_url: String,
    /// Постоянный порт локального прокси (0 — выбрать любой свободный).
    #[serde(default)]
    pub proxy_port: u16,
}

/// Настройки режима мастера.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MasterSettings {
    pub install_dir: String,
    pub data_path: String,
    /// Пусто — искать node в PATH.
    pub node_path: String,
    pub port: u16,
    /// Мир для автозапуска; пусто — без автозапуска.
    pub world: String,
    /// Раздавать игрокам манифест ассетов для предзагрузки.
    pub share_manifest: bool,
    /// Ручная ссылка для игроков (Tuna, белый IP и т. п.); пусто — не задана.
    pub public_invite_url: String,
    /// Путь к ffmpeg.exe для сжатия аудио; пусто — искать в PATH.
    pub ffmpeg_path: String,
    /// Битрейт Opus при сжатии аудио (кбит/с).
    pub audio_bitrate_kbps: u32,
}

impl Default for MasterSettings {
    fn default() -> Self {
        Self {
            install_dir: String::new(),
            data_path: String::new(),
            node_path: String::new(),
            port: DEFAULT_FOUNDRY_PORT,
            world: String::new(),
            share_manifest: true,
            public_invite_url: String::new(),
            ffmpeg_path: String::new(),
            audio_bitrate_kbps: fc_master::media::DEFAULT_BITRATE_KBPS,
        }
    }
}

/// Все настройки приложения.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    pub servers: Vec<ServerEntry>,
    pub selected_server: Option<String>,
    pub master: MasterSettings,
    /// Лимит скорости предзагрузки, Мбит/с (0 — без лимита).
    pub prefetch_limit_mbps: f64,
    /// GitHub-репозиторий для автообновления (`владелец/репо`); пусто — по умолчанию.
    pub update_repo: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            selected_server: None,
            master: MasterSettings::default(),
            prefetch_limit_mbps: 0.0,
            update_repo: String::new(),
        }
    }
}

impl AppConfig {
    /// Прочитать настройки. Нет файла — настройки по умолчанию. Испорченный
    /// файл не теряем: переименовываем в `.bak` и начинаем с чистых.
    pub fn load(path: &Path) -> AppConfig {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return AppConfig::default(),
        };
        match serde_json::from_str::<AppConfig>(&text) {
            Ok(mut cfg) => {
                cfg.normalize();
                cfg
            }
            Err(e) => {
                log::warn!("настройки повреждены ({e}), сохраняю копию в .bak");
                let _ = std::fs::rename(path, path.with_extension("json.bak"));
                AppConfig::default()
            }
        }
    }

    /// Записать атомарно (через временный файл).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Не удалось создать папку настроек {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| format!("Ошибка сохранения настроек: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("Не удалось записать настройки {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("Не удалось записать настройки {}: {e}", path.display()))?;
        Ok(())
    }

    /// Исправить то, что могло прийти из старого или ручного файла.
    pub fn normalize(&mut self) {
        if self.master.port == 0 {
            self.master.port = DEFAULT_FOUNDRY_PORT;
        }
        self.master.public_invite_url = self.master.public_invite_url.trim().to_string();
        if self.master.audio_bitrate_kbps == 0 {
            self.master.audio_bitrate_kbps = fc_master::media::DEFAULT_BITRATE_KBPS;
        } else {
            self.master.audio_bitrate_kbps = self.master.audio_bitrate_kbps.clamp(32, 192);
        }
        self.update_repo = self.update_repo.trim().to_string();
        if !self.prefetch_limit_mbps.is_finite() || self.prefetch_limit_mbps < 0.0 {
            self.prefetch_limit_mbps = 0.0;
        }
        // Порты прокси: у каждого сервера свой и неповторяющийся.
        let mut used = std::collections::HashSet::new();
        for i in 0..self.servers.len() {
            let p = self.servers[i].proxy_port;
            if p == 0 || !used.insert(p) {
                let np = self.next_proxy_port_excluding(&used);
                self.servers[i].proxy_port = np;
                used.insert(np);
            }
        }
        if let Some(sel) = &self.selected_server {
            if !self.servers.iter().any(|s| &s.id == sel) {
                self.selected_server = None;
            }
        }
    }

    fn next_proxy_port_excluding(&self, used: &std::collections::HashSet<u16>) -> u16 {
        let mut p = FIRST_PROXY_PORT;
        while used.contains(&p) || self.servers.iter().any(|s| s.proxy_port == p) {
            p = p.saturating_add(1);
            if p == u16::MAX {
                return 0;
            }
        }
        p
    }

    /// Свободный постоянный порт прокси для нового сервера.
    pub fn next_proxy_port(&self) -> u16 {
        self.next_proxy_port_excluding(&Default::default())
    }

    pub fn server(&self, id: &str) -> Option<&ServerEntry> {
        self.servers.iter().find(|s| s.id == id)
    }
}

/// Разобранная ссылка-приглашение.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Invite {
    /// `http://<хост>:<порт>` — апстрим для прокси.
    pub origin: String,
    pub host: String,
    pub port: u16,
    /// Страница, которую открыть (с query), по умолчанию `/join`.
    pub path: String,
    /// Адрес Radmin VPN (26.x.x.x).
    pub radmin: bool,
}

/// Разобрать ссылку-приглашение Foundry.
/// Принимает `http://1.2.3.4:30000/join`, `1.2.3.4:30000`, `26.12.34.56:30000/game`,
/// `1.2.3.4` (порт 30000), а также https-ссылки туннелей (`https://имя.tuna.free/join`, порт 443).
pub fn parse_invite(input: &str) -> Result<Invite, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Вставьте ссылку-приглашение, например http://26.12.34.56:30000/join".into());
    }
    let lower = s.to_ascii_lowercase();
    let https = lower.starts_with("https://");
    let rest = if https {
        &s["https://".len()..]
    } else if lower.starts_with("http://") {
        &s["http://".len()..]
    } else if let Some(pos) = s.find("://") {
        return Err(format!("Неподдерживаемый протокол «{}». Нужна ссылка вида http://IP:30000/join", &s[..pos]));
    } else {
        s
    };

    // Делим на «хост:порт» и путь.
    let split = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
    let (authority, path_part) = rest.split_at(split);
    if authority.contains('@') {
        return Err("В ссылке не должно быть логина или пароля (символ @)".into());
    }
    if authority.is_empty() {
        return Err("В ссылке нет адреса сервера. Пример: http://26.12.34.56:30000/join".into());
    }

    let (host, port_str) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6: [::1]:30000
        let end = stripped.find(']').ok_or_else(|| "Неверный IPv6-адрес в ссылке".to_string())?;
        let h = &stripped[..end];
        let after = &stripped[end + 1..];
        let p = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':').ok_or_else(|| "Неверный адрес в ссылке".to_string())?)
        };
        h.parse::<std::net::Ipv6Addr>().map_err(|_| format!("Неверный IPv6-адрес «{h}»"))?;
        (format!("[{}]", h.to_ascii_lowercase()), p)
    } else {
        let (h, p) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if h.is_empty() {
            return Err("В ссылке нет адреса сервера. Пример: http://26.12.34.56:30000/join".into());
        }
        if !h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
            return Err(format!("Неверный адрес сервера «{h}»"));
        }
        (h.to_ascii_lowercase(), p)
    };

    let port = match port_str {
        None | Some("") if https => 443,
        None | Some("") => DEFAULT_FOUNDRY_PORT,
        Some(p) => match p.parse::<u16>() {
            Ok(0) | Err(_) => return Err(format!("Неверный порт «{p}». Обычно у Foundry порт 30000")),
            Ok(n) => n,
        },
    };

    let mut path = path_part.split('#').next().unwrap_or("").to_string();
    if path.starts_with('?') {
        path = format!("/join{path}");
    }
    if path.is_empty() || path == "/" {
        path = "/join".into();
    }
    if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("В пути ссылки есть пробелы. Проверьте, что ссылка скопирована целиком".into());
    }

    let radmin = host.starts_with("26.") && host.parse::<std::net::Ipv4Addr>().is_ok();
    let origin = match (https, port) {
        (true, 443) => format!("https://{host}"),
        (true, _) => format!("https://{host}:{port}"),
        (false, _) => format!("http://{host}:{port}"),
    };
    Ok(Invite { origin, host, port, path, radmin })
}

/// Новый id сервера.
pub fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("s{:x}", nanos)
}

/// Папка кеша сервера.
pub fn cache_dir(cache_root: &Path, server_id: &str) -> PathBuf {
    // id создаём сами, но на всякий случай чистим от разделителей.
    let safe: String = server_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    cache_root.join(if safe.is_empty() { "default".to_string() } else { safe })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Invite {
        parse_invite(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn full_link() {
        let i = ok("http://1.2.3.4:30000/join");
        assert_eq!(i.origin, "http://1.2.3.4:30000");
        assert_eq!(i.path, "/join");
        assert!(!i.radmin);
    }

    #[test]
    fn without_scheme_and_path() {
        let i = ok("1.2.3.4:30000");
        assert_eq!(i.origin, "http://1.2.3.4:30000");
        assert_eq!(i.path, "/join");
    }

    #[test]
    fn radmin_game_path() {
        let i = ok("26.12.34.56:30000/game");
        assert_eq!(i.origin, "http://26.12.34.56:30000");
        assert_eq!(i.path, "/game");
        assert!(i.radmin);
    }

    #[test]
    fn default_port() {
        assert_eq!(ok("1.2.3.4").origin, "http://1.2.3.4:30000");
        assert_eq!(ok("http://1.2.3.4/").origin, "http://1.2.3.4:30000");
        assert_eq!(ok("1.2.3.4:/join").origin, "http://1.2.3.4:30000");
    }

    #[test]
    fn whitespace_case_and_trailing_slash() {
        let i = ok("  HTTP://Example.COM:30001/  \n");
        assert_eq!(i.origin, "http://example.com:30001");
        assert_eq!(i.path, "/join");
    }

    #[test]
    fn keeps_query_drops_fragment() {
        assert_eq!(ok("1.2.3.4:30000/join?x=1#top").path, "/join?x=1");
        assert_eq!(ok("1.2.3.4:30000?x=1").path, "/join?x=1");
    }

    #[test]
    fn https_tunnel() {
        let i = ok("https://example-name-1234.a.tuna.free/join");
        assert_eq!(i.origin, "https://example-name-1234.a.tuna.free");
        assert_eq!(i.port, 443);
        assert_eq!(i.path, "/join");
        assert!(!i.radmin);
        assert_eq!(ok("https://1.2.3.4:30000/game").origin, "https://1.2.3.4:30000");
    }

    #[test]
    fn ipv6() {
        let i = ok("http://[::1]:30000/join");
        assert_eq!(i.origin, "http://[::1]:30000");
    }

    #[test]
    fn errors() {
        assert!(parse_invite("").is_err());
        assert!(parse_invite("ftp://1.2.3.4").is_err());
        assert!(parse_invite("1.2.3.4:99999").unwrap_err().contains("порт"));
        assert!(parse_invite("1.2.3.4:0").is_err());
        assert!(parse_invite("1.2.3.4:abc").is_err());
        assert!(parse_invite("http://:30000/join").is_err());
        assert!(parse_invite("http://user:pass@1.2.3.4:30000").is_err());
        assert!(parse_invite("1.2.3.4 5:30000").is_err());
    }

    #[test]
    fn config_roundtrip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("fc-cfg-test-{}", new_id()));
        let path = dir.join("config.json");
        // Нет файла — значения по умолчанию.
        let cfg = AppConfig::load(&path);
        assert_eq!(cfg.master.port, 30000);
        assert!(cfg.master.share_manifest);
        assert_eq!(cfg.master.public_invite_url, "");
        assert_eq!(cfg.prefetch_limit_mbps, 0.0);

        let mut cfg = AppConfig::default();
        cfg.servers.push(ServerEntry { id: "a".into(), name: "Стол".into(), invite_url: "1.2.3.4".into(), proxy_port: 0 });
        cfg.servers.push(ServerEntry { id: "b".into(), name: "Второй".into(), invite_url: "1.2.3.5".into(), proxy_port: 0 });
        cfg.master.public_invite_url = "  https://demo.a.tuna.free/join \n".into();
        cfg.normalize();
        assert_eq!(cfg.master.public_invite_url, "https://demo.a.tuna.free/join");
        assert_eq!(cfg.servers[0].proxy_port, FIRST_PROXY_PORT);
        assert_eq!(cfg.servers[1].proxy_port, FIRST_PROXY_PORT + 1);
        assert_eq!(cfg.next_proxy_port(), FIRST_PROXY_PORT + 2);
        cfg.master.data_path = r"D:\FoundryData".into();
        cfg.selected_server = Some("b".into());
        cfg.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, cfg);

        // Частичный файл: недостающие поля берутся по умолчанию.
        std::fs::write(&path, r#"{"master":{"data_path":"X"}, "selected_server":"нет"}"#).unwrap();
        let partial = AppConfig::load(&path);
        assert_eq!(partial.master.data_path, "X");
        assert_eq!(partial.master.port, 30000);
        assert!(partial.master.share_manifest);
        assert_eq!(partial.master.public_invite_url, "");
        assert_eq!(partial.selected_server, None);

        // Испорченный файл — по умолчанию и копия .bak.
        std::fs::write(&path, "{не json").unwrap();
        let broken = AppConfig::load(&path);
        assert_eq!(broken, AppConfig::default());
        assert!(path.with_extension("json.bak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_dir_is_sanitized() {
        let root = Path::new("C:/cache");
        assert_eq!(cache_dir(root, "s1a"), root.join("s1a"));
        assert_eq!(cache_dir(root, "../x"), root.join("x"));
    }
}
