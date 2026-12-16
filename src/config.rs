use crate::session::ShellKind;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize)]
pub struct ProviderPattern {
    pub label: String,
    #[serde(default)]
    pub process: Vec<String>,
}

fn default_auth_header() -> String {
    "Authorization".to_string()
}

fn default_auth_prefix() -> String {
    "Bearer ".to_string()
}

fn default_quota_interval() -> u64 {
    60
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuotaProviderConfig {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub url: String,
    #[serde(default)]
    pub auth_env: Option<String>,
    #[serde(default = "default_auth_header")]
    pub auth_header: String,
    #[serde(default = "default_auth_prefix")]
    pub auth_prefix: String,
    #[serde(default = "default_quota_interval")]
    pub interval_secs: u64,
    pub remaining: String,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub unlimited: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MouseMode {
    Native,
    #[default]
    Perch,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    #[default]
    Dark,
    #[serde(rename = "high-contrast")]
    HighContrast,
    Light,
}

fn default_key_new_session() -> String {
    "n".to_string()
}
fn default_key_delete() -> String {
    "d".to_string()
}
fn default_key_cleanup() -> String {
    "x".to_string()
}
fn default_key_focus() -> String {
    "f6".to_string()
}
fn default_key_quit() -> String {
    "q".to_string()
}
fn default_key_collapse() -> String {
    "c".to_string()
}
fn default_key_rename() -> String {
    "r".to_string()
}
fn default_key_note() -> String {
    "m".to_string()
}
fn default_key_recent_open() -> String {
    "o".to_string()
}
fn default_key_search() -> String {
    "ctrl+f".to_string()
}
fn default_key_copy_all() -> String {
    "ctrl+shift+a".to_string()
}
fn default_key_stats() -> String {
    "s".to_string()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub default_shell: ShellKind,
    pub scrollback_lines: usize,
    pub default_cwd: Option<PathBuf>,
    pub providers: Vec<ProviderPattern>,
    pub quota_providers: Vec<QuotaProviderConfig>,
    pub mouse_mode: MouseMode,
    pub theme: ThemeKind,
    pub notify_waiting: bool,
    pub notify_flash: bool,
    pub restore_sessions: bool,
    pub key_new_session: String,
    pub key_delete: String,
    pub key_cleanup: String,
    pub key_focus: String,
    pub key_quit: String,
    pub key_collapse: String,
    pub key_rename: String,
    pub key_note: String,
    pub key_recent_open: String,
    pub key_search: String,
    pub key_copy_all: String,
    pub key_stats: String,
    pub update_check: bool,
    pub update_url: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_shell: ShellKind::Cmd,
            scrollback_lines: 10_000,
            default_cwd: None,
            providers: Vec::new(),
            quota_providers: Vec::new(),
            mouse_mode: MouseMode::Perch,
            theme: ThemeKind::Dark,
            notify_waiting: true,
            notify_flash: true,
            restore_sessions: true,
            key_new_session: default_key_new_session(),
            key_delete: default_key_delete(),
            key_cleanup: default_key_cleanup(),
            key_focus: default_key_focus(),
            key_quit: default_key_quit(),
            key_collapse: default_key_collapse(),
            key_rename: default_key_rename(),
            key_note: default_key_note(),
            key_recent_open: default_key_recent_open(),
            key_search: default_key_search(),
            key_copy_all: default_key_copy_all(),
            key_stats: default_key_stats(),
            update_check: false,
            update_url: None,
        }
    }
}

fn deepseek_auto_provider() -> QuotaProviderConfig {
    QuotaProviderConfig {
        id: "deepseek".to_string(),
        label: Some("DeepSeek API".to_string()),
        url: "https://api.deepseek.com/user/balance".to_string(),
        auth_env: Some("DEEPSEEK_API_KEY".to_string()),
        auth_header: "Authorization".to_string(),
        auth_prefix: "Bearer ".to_string(),
        interval_secs: 15,
        remaining: "/balance_infos/0/total_balance".to_string(),
        currency: Some("/balance_infos/0/currency".to_string()),
        unlimited: None,
    }
}

fn auto_quota_providers() -> Vec<QuotaProviderConfig> {
    let mut providers = Vec::new();
    if std::env::var("DEEPSEEK_API_KEY").is_ok_and(|key| !key.trim().is_empty()) {
        providers.push(deepseek_auto_provider());
    }
    providers
}

impl Config {
    fn with_auto_quota_providers(mut self) -> Self {
        for provider in auto_quota_providers() {
            let already_configured = self.quota_providers.iter().any(|configured| {
                configured.id == provider.id
                    || configured.auth_env.as_deref() == provider.auth_env.as_deref()
            });
            if !already_configured {
                self.quota_providers.push(provider);
            }
        }
        self
    }

    pub fn file_path() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("PERCH_CONFIG") {
            return Some(PathBuf::from(path));
        }
        let appdata = std::env::var_os("APPDATA")?;
        Some(PathBuf::from(appdata).join("Perch").join("config.toml"))
    }

    pub fn load() -> (Self, Option<String>) {
        let Some(path) = Self::file_path() else {
            return (Self::default().with_auto_quota_providers(), None);
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return (Self::default().with_auto_quota_providers(), None);
            }
            Err(err) => {
                return (
                    Self::default().with_auto_quota_providers(),
                    Some(format!("读取配置失败: {err}")),
                );
            }
        };
        match basic_toml::from_str::<Self>(&raw) {
            Ok(mut cfg) => {
                cfg.scrollback_lines = cfg.scrollback_lines.clamp(10, 10_000);
                (cfg.with_auto_quota_providers(), None)
            }
            Err(err) => (
                Self::default().with_auto_quota_providers(),
                Some(format!("配置解析失败，已使用默认值: {err}")),
            ),
        }
    }

    pub fn resolved_cwd(&self) -> PathBuf {
        if let Some(cwd) = &self.default_cwd {
            if cwd.is_dir() {
                return cwd.clone();
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            return cwd;
        }
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_auto_provider_matches_balance_api() {
        let provider = deepseek_auto_provider();
        assert_eq!(provider.id, "deepseek");
        assert_eq!(provider.label.as_deref(), Some("DeepSeek API"));
        assert_eq!(provider.auth_env.as_deref(), Some("DEEPSEEK_API_KEY"));
        assert_eq!(provider.remaining, "/balance_infos/0/total_balance");
    }
}
