//! App settings, persisted as JSON in the app config directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AppMode {
    Observe,
    Shadow,
    Active,
}

impl From<AppMode> for krinolm_core::config::RoutingMode {
    fn from(m: AppMode) -> Self {
        use krinolm_core::config::RoutingMode as R;
        match m {
            AppMode::Observe => R::Observe,
            AppMode::Shadow => R::Shadow,
            AppMode::Active => R::Active,
        }
    }
}

/// Terminal used to launch Claude Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    Ghostty,
    /// macOS Terminal.app
    Terminal,
    Iterm2,
}

/// Window appearance. `System` follows macOS (light or dark).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    /// The theme to force on the window; `None` follows the system.
    pub fn theme(self) -> Option<tauri::Theme> {
        match self {
            Appearance::System => None,
            Appearance::Light => Some(tauri::Theme::Light),
            Appearance::Dark => Some(tauri::Theme::Dark),
        }
    }
}

/// Which model a launched Claude Code session asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchModel {
    /// `router/<default_profile>` from the router config (active mode).
    DefaultProfile,
    /// A specific router profile (active mode).
    Profile { name: String },
    /// No `--model`: Claude Code uses its own model, the router applies the
    /// default profile to it.
    ClientModel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct AppSettings {
    /// Address the proxy listens on (loopback only).
    pub listen: String,
    pub upstream: String,
    pub db_path: String,
    pub config_path: String,
    pub mode: AppMode,
    pub log_prompts: bool,
    /// Start the proxy when the app starts.
    pub autostart_proxy: bool,
    pub terminal: TerminalKind,
    /// Folders Claude Code was launched in, most recent first.
    pub recent_dirs: Vec<String>,
    /// Model choice used by the launcher (and the tray menu).
    pub launch_model: LaunchModel,
    /// Upstream attempts per request in active mode (original + fallbacks).
    pub max_attempts: u32,
    /// Largest request body the proxy accepts, in MiB.
    pub max_request_mb: u32,
    /// Ask before quitting while Claude Code sessions are using the proxy.
    pub confirm_quit: bool,
    /// Git repository to import router.yaml from and export it to.
    pub git: crate::gitsync::GitSource,
    /// Light, dark or follow the system. Applied at once, not via save_settings.
    pub appearance: Appearance,
}

pub fn krinolm_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".krinolm")
}

impl Default for AppSettings {
    fn default() -> Self {
        let home = krinolm_home();
        Self {
            listen: "127.0.0.1:8787".into(),
            upstream: "https://api.anthropic.com".into(),
            db_path: home.join("log.db").to_string_lossy().into_owned(),
            config_path: home.join("router.yaml").to_string_lossy().into_owned(),
            mode: AppMode::Shadow,
            log_prompts: false,
            autostart_proxy: true,
            terminal: TerminalKind::Ghostty,
            recent_dirs: Vec::new(),
            launch_model: LaunchModel::DefaultProfile,
            max_attempts: 3,
            max_request_mb: 64,
            confirm_quit: true,
            git: crate::gitsync::GitSource {
                url: String::new(),
                branch: "main".into(),
                path: "router.yaml".into(),
            },
            appearance: Appearance::System,
        }
    }
}

impl AppSettings {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Checks values the proxy depends on. Returns a message for the UI.
    pub fn validate(&self) -> Result<(), String> {
        let addr: std::net::SocketAddr = self.listen.parse().map_err(|_| {
            format!(
                "'{}' is not a valid address (e.g. 127.0.0.1:8787)",
                self.listen
            )
        })?;
        if !addr.ip().is_loopback() {
            return Err("the proxy only listens on a loopback address (127.0.0.1 or ::1)".into());
        }
        if !(self.upstream.starts_with("https://") || self.upstream.starts_with("http://")) {
            return Err("upstream must be an http(s) URL".into());
        }
        if !(1..=5).contains(&self.max_attempts) {
            return Err("attempts per request must be between 1 and 5".into());
        }
        if !(1..=1024).contains(&self.max_request_mb) {
            return Err("maximum request size must be between 1 and 1024 MiB".into());
        }
        self.git.validate()?;
        if self.db_path.trim().is_empty() || self.config_path.trim().is_empty() {
            return Err("database and config paths cannot be empty".into());
        }
        Ok(())
    }
}

/// Writes the example config the first time, so the app works out of the box.
pub fn ensure_config(path: &Path) -> anyhow::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, include_str!("../../../../router.example.yaml"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advanced_limits_are_checked_and_old_files_get_defaults() {
        let s = AppSettings {
            max_attempts: 0,
            ..AppSettings::default()
        };
        assert!(s.validate().unwrap_err().contains("attempts"));
        let s = AppSettings {
            max_request_mb: 4096,
            ..AppSettings::default()
        };
        assert!(s.validate().unwrap_err().contains("size"));
        // A settings file written before these fields existed.
        let old: AppSettings = serde_json::from_str(r#"{"mode":"active"}"#).unwrap();
        assert_eq!((old.max_attempts, old.max_request_mb), (3, 64));
        assert!(old.confirm_quit);
        assert_eq!(
            (old.git.branch.as_str(), old.git.path.as_str()),
            ("main", "router.yaml")
        );
        assert!(!old.git.is_configured());
        assert_eq!(old.appearance, Appearance::System);
        assert_eq!(Appearance::System.theme(), None);
        assert_eq!(Appearance::Dark.theme(), Some(tauri::Theme::Dark));
    }

    #[test]
    fn defaults_are_valid_and_round_trip() {
        let s = AppSettings::default();
        s.validate().unwrap();
        let dir = std::env::temp_dir().join(format!("krinolm-app-{}", std::process::id()));
        let p = dir.join("settings.json");
        s.save(&p).unwrap();
        assert_eq!(AppSettings::load(&p), s);
    }

    #[test]
    fn rejects_remote_listen_and_partial_files_get_defaults() {
        let s = AppSettings {
            listen: "0.0.0.0:8787".into(),
            ..Default::default()
        };
        assert!(s.validate().unwrap_err().contains("loopback"));
        let partial: AppSettings = serde_json::from_str(r#"{"mode":"active"}"#).unwrap();
        assert_eq!(partial.mode, AppMode::Active);
        assert_eq!(partial.listen, "127.0.0.1:8787");
    }

    #[test]
    fn example_config_is_embedded_and_valid() {
        let dir = std::env::temp_dir().join(format!("krinolm-cfg-{}", std::process::id()));
        let p = dir.join("router.yaml");
        let _ = std::fs::remove_file(&p);
        assert!(ensure_config(&p).unwrap());
        assert!(
            !ensure_config(&p).unwrap(),
            "never overwrites an existing config"
        );
        krinolm_core::router_config::RouterConfig::load(&p).unwrap();
    }
}
