//! Встроенный запуск туннеля (`tuna` или `cloudflared`) у мастера.
//!
//! Запускает дочерний процесс без окна консоли, читает stdout/stderr,
//! автоматически извлекает публичную `https://…` ссылку и завершает процесс
//! при остановке сервера или закрытии приложения.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::foundry::strip_ansi;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Поддерживаемый тип туннеля.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    Tuna,
    Cloudflared,
}

impl TunnelKind {
    pub fn from_str_lossy(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("cloudflared") {
            Self::Cloudflared
        } else {
            Self::Tuna
        }
    }

    pub fn default_bin(self) -> &'static str {
        match self {
            Self::Tuna => "tuna",
            Self::Cloudflared => "cloudflared",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tuna => "Tuna",
            Self::Cloudflared => "Cloudflare Tunnel",
        }
    }
}

/// Извлечь публичную `https://…` ссылку туннеля из строки вывода `tuna` или `cloudflared`.
pub fn extract_tunnel_url(raw_line: &str) -> Option<String> {
    let clean = strip_ansi(raw_line);
    let mut rest = clean.as_str();
    while let Some(idx) = rest.find("https://") {
        let cand_raw = &rest[idx..];
        let end = cand_raw
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | '|' | ',' | ';'))
            .unwrap_or(cand_raw.len());
        let cand = cand_raw[..end].trim_end_matches(['/', '.']);
        let after = &cand["https://".len()..];
        let host = after.split('/').next().unwrap_or("").to_ascii_lowercase();
        let is_tunnel = host.ends_with(".tuna.free")
            || host.ends_with(".tuna.am")
            || host.ends_with(".trycloudflare.com")
            || host.ends_with(".ngrok-free.app")
            || host.ends_with(".ngrok.io");
        if is_tunnel && host.contains('.') && !host.starts_with("www.") && !host.starts_with("api.") {
            return Some(cand.to_string());
        }
        rest = &cand_raw["https://".len()..];
    }
    None
}

/// Запущенный процесс туннеля.
pub struct TunnelProcess {
    child: Child,
    kind: TunnelKind,
    public_url: Arc<Mutex<Option<String>>>,
}

impl TunnelProcess {
    pub fn start<FLine, FUrl>(
        kind: TunnelKind,
        bin_path: Option<&Path>,
        port: u16,
        on_line: FLine,
        on_url: FUrl,
    ) -> anyhow::Result<Self>
    where
        FLine: Fn(String) + Send + Sync + 'static,
        FUrl: Fn(String) + Send + Sync + 'static,
    {
        let bin = bin_path.unwrap_or_else(|| Path::new(kind.default_bin()));
        let mut cmd = Command::new(bin);
        match kind {
            TunnelKind::Tuna => {
                cmd.args(["http", &port.to_string()]);
            }
            TunnelKind::Cloudflared => {
                cmd.args(["tunnel", "--url", &format!("http://127.0.0.1:{port}")]);
            }
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().with_context(|| {
            if let Some(p) = bin_path {
                format!("Не удалось запустить {} по пути «{}»", kind.label(), p.display())
            } else {
                format!(
                    "{} ({}) не найден в PATH. Установите его или укажите путь к .exe",
                    kind.label(),
                    kind.default_bin()
                )
            }
        })?;

        let public_url = Arc::new(Mutex::new(None));
        let on_line = Arc::new(on_line);
        let on_url = Arc::new(on_url);

        let spawn_reader = |pipe: Box<dyn std::io::Read + Send>,
                            url_slot: Arc<Mutex<Option<String>>>,
                            cb_line: Arc<FLine>,
                            cb_url: Arc<FUrl>| {
            std::thread::spawn(move || {
                let reader = BufReader::new(pipe);
                for line in reader.lines().map_while(Result::ok) {
                    let clean = strip_ansi(&line);
                    if let Some(found) = extract_tunnel_url(&clean) {
                        let mut g = url_slot.lock().unwrap_or_else(|e| e.into_inner());
                        if g.as_deref() != Some(found.as_str()) {
                            *g = Some(found.clone());
                            drop(g);
                            cb_url(found);
                        }
                    }
                    if !clean.trim().is_empty() {
                        cb_line(clean);
                    }
                }
            });
        };

        if let Some(out) = child.stdout.take() {
            spawn_reader(Box::new(out), public_url.clone(), on_line.clone(), on_url.clone());
        }
        if let Some(err) = child.stderr.take() {
            spawn_reader(Box::new(err), public_url.clone(), on_line, on_url);
        }

        // Короткая проверка, не упал ли процесс мгновенно.
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(Some(st)) = child.try_wait() {
            bail!("{} сразу завершился с кодом {}", kind.label(), st);
        }

        Ok(Self { child, kind, public_url })
    }

    pub fn kind(&self) -> TunnelKind {
        self.kind
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn public_url(&self) -> Option<String> {
        self.public_url.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TunnelProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tuna_and_cloudflared_urls() {
        assert_eq!(
            extract_tunnel_url("INFO  Forwarding \x1b[32mhttps://dark-raven-42.a.tuna.free\x1b[0m -> 127.0.0.1:30000"),
            Some("https://dark-raven-42.a.tuna.free".into())
        );
        assert_eq!(
            extract_tunnel_url("2026-12-20 INF |  https://gentle-wolf-99.trycloudflare.com  |"),
            Some("https://gentle-wolf-99.trycloudflare.com".into())
        );
        assert_eq!(
            extract_tunnel_url("Visit https://developers.cloudflare.com/cloudflare-one/ for docs"),
            None
        );
        assert_eq!(extract_tunnel_url("https://tuna.am/docs"), None);
    }
}
