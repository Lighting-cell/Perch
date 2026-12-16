use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetricsSource {
    #[default]
    Unknown,
    SessionFile,
    StatusFile,
    Network,
    Screen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: u64,
    pub limit: u64,
}

impl ContextUsage {
    pub fn percent(&self) -> f32 {
        if self.limit == 0 {
            return 0.0;
        }
        (self.used as f64 * 100.0 / self.limit as f64).clamp(0.0, 100.0) as f32
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentMetrics {
    pub provider: Option<String>,
    pub api_provider: Option<String>,
    pub model: Option<String>,
    pub session_name: Option<String>,
    pub session_name_source: MetricsSource,
    pub context: Option<ContextUsage>,
    pub context_limit: Option<u64>,
    pub tokens: TokenUsage,
    pub source: MetricsSource,
    pub updated_at: Option<SystemTime>,
}

impl AgentMetrics {
    pub fn limit(&self) -> Option<u64> {
        self.context
            .map(|context| context.limit)
            .or(self.context_limit)
            .filter(|limit| *limit > 0)
    }

    pub fn merge_update(&mut self, update: AgentMetrics) {
        if update.provider.is_some() {
            self.provider = update.provider;
        }
        if update.api_provider.is_some() {
            self.api_provider = update.api_provider;
        }
        if update.model.is_some() {
            self.model = update.model;
        }
        if update.session_name.is_some() {
            let keep_screen_name = self.session_name.is_some()
                && self.session_name_source == MetricsSource::Screen
                && update.session_name_source != MetricsSource::Screen;
            if !keep_screen_name {
                self.session_name = update.session_name;
                self.session_name_source = update.session_name_source;
            }
        }
        if update.context.is_some() {
            self.context = update.context;
        }
        if update.context_limit.is_some() {
            self.context_limit = update.context_limit;
        }
        if update.tokens.input.is_some() {
            self.tokens.input = update.tokens.input;
        }
        if update.tokens.output.is_some() {
            self.tokens.output = update.tokens.output;
        }
        if update.tokens.cached.is_some() {
            self.tokens.cached = update.tokens.cached;
        }
        if update.tokens.total.is_some() {
            self.tokens.total = update.tokens.total;
        }
        if update.source != MetricsSource::Unknown {
            self.source = update.source;
        }
        if update.updated_at.is_some() {
            self.updated_at = update.updated_at;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Balance {
    pub remaining: f64,
    pub currency: String,
    pub unlimited: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaWindow {
    pub label: String,
    pub used_percent: f32,
    pub resets_at: Option<SystemTime>,
}

impl QuotaWindow {
    pub fn remaining_percent(&self) -> f32 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }

    pub fn resets_in(&self, now: SystemTime) -> Option<Duration> {
        self.resets_at
            .and_then(|at| at.duration_since(now).ok())
            .filter(|duration| !duration.is_zero())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccountQuota {
    pub provider: String,
    pub account: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub balance: Option<Balance>,
    pub updated_at: Option<SystemTime>,
    pub source: MetricsSource,
}

impl AccountQuota {
    pub fn key(&self) -> String {
        format!(
            "{}\u{0}{}",
            self.provider,
            self.account.as_deref().unwrap_or("")
        )
    }

    pub fn label(&self) -> String {
        match &self.account {
            Some(account) if !account.eq_ignore_ascii_case(&self.provider) => {
                format!("{} · {}", self.provider, account)
            }
            _ => self.provider.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ParsedStatus {
    pub metrics: Option<AgentMetrics>,
    pub quota: Option<AccountQuota>,
}

pub fn parse_codex_rate_limits(value: &Value, provider: &str) -> Option<AccountQuota> {
    let mut windows = Vec::new();
    if let Some(object) = value.as_object() {
        for (name, entry) in object {
            if name == "credits" {
                continue;
            }
            if let Some(window) = parse_window(name, entry) {
                windows.push(window);
            }
        }
    }
    let balance = parse_balance(value);
    if windows.is_empty() && balance.is_none() {
        return None;
    }
    Some(AccountQuota {
        provider: provider.to_string(),
        account: value
            .get("limit_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        windows,
        balance,
        updated_at: None,
        source: MetricsSource::SessionFile,
    })
}

fn parse_window(name: &str, value: &Value) -> Option<QuotaWindow> {
    let used = value
        .get("used_percent")
        .and_then(Value::as_f64)
        .or_else(|| {
            value
                .get("remaining_percent")
                .and_then(Value::as_f64)
                .map(|remaining| 100.0 - remaining)
        })? as f32;
    let minutes = value.get("window_minutes").and_then(Value::as_u64);
    let label = minutes
        .map(window_label)
        .unwrap_or_else(|| label_from_name(name));
    Some(QuotaWindow {
        label,
        used_percent: used.clamp(0.0, 100.0),
        resets_at: value.get("resets_at").and_then(parse_epoch),
    })
}

fn window_label(minutes: u64) -> String {
    if minutes.is_multiple_of(60 * 24) {
        format!("{}d", minutes / (60 * 24))
    } else if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

fn label_from_name(name: &str) -> String {
    match name {
        "five_hour" | "5h" | "primary" => "5h".to_string(),
        "seven_day" | "7d" | "secondary" => "7d".to_string(),
        other => other.to_string(),
    }
}

pub fn parse_status_json(value: &Value, source: MetricsSource) -> Option<ParsedStatus> {
    let provider = value
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    let api_provider = value
        .get("api_provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_name = value
        .get("session_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_name_source = if session_name.is_some() {
        source
    } else {
        MetricsSource::Unknown
    };
    let context_value = value.get("context").unwrap_or(&Value::Null);
    let context = parse_context(context_value);
    let context_limit = parse_context_limit(context_value);
    let tokens = parse_tokens(value.get("tokens").unwrap_or(&Value::Null));

    let metrics = if provider.is_some()
        || api_provider.is_some()
        || model.is_some()
        || session_name.is_some()
        || context.is_some()
        || context_limit.is_some()
        || tokens.total.is_some()
    {
        Some(AgentMetrics {
            provider: provider.clone(),
            api_provider,
            model,
            session_name,
            session_name_source,
            context,
            context_limit,
            tokens,
            source,
            updated_at: value.get("updated_at").and_then(parse_epoch),
        })
    } else {
        None
    };

    let mut windows = Vec::new();
    if let Some(items) = value.get("quota").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("window") => {
                    if let Some(window) = parse_window(
                        item.get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("window"),
                        item,
                    ) {
                        windows.push(window);
                    }
                }
                Some("balance") => {}
                _ => {
                    if let Some(window) = parse_window("window", item) {
                        windows.push(window);
                    }
                }
            }
        }
    }
    let balance = value
        .get("quota")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find_map(parse_balance))
        .or_else(|| parse_balance(value));
    let quota = if windows.is_empty() && balance.is_none() {
        None
    } else {
        Some(AccountQuota {
            provider: provider.unwrap_or_else(|| "Unknown".to_string()),
            account: value
                .get("account")
                .and_then(Value::as_str)
                .map(str::to_string),
            windows,
            balance,
            updated_at: value.get("updated_at").and_then(parse_epoch),
            source,
        })
    };

    Some(ParsedStatus { metrics, quota })
}

fn parse_context(value: &Value) -> Option<ContextUsage> {
    let used = value
        .get("used")
        .and_then(Value::as_u64)
        .or_else(|| value.get("used_tokens").and_then(Value::as_u64));
    let limit = parse_context_limit(value)?;
    if let Some(used) = used {
        return Some(ContextUsage { used, limit });
    }
    let percent = value.get("used_percent").and_then(Value::as_f64);
    percent.map(|percent| ContextUsage {
        used: (percent.clamp(0.0, 100.0) * limit as f64 / 100.0).round() as u64,
        limit,
    })
}

fn parse_context_limit(value: &Value) -> Option<u64> {
    value
        .get("limit")
        .and_then(Value::as_u64)
        .or_else(|| value.get("limit_tokens").and_then(Value::as_u64))
        .filter(|limit| *limit > 0)
}

fn parse_tokens(value: &Value) -> TokenUsage {
    TokenUsage {
        input: value.get("input").and_then(Value::as_u64),
        output: value.get("output").and_then(Value::as_u64),
        cached: value.get("cached").and_then(Value::as_u64),
        total: value.get("total").and_then(Value::as_u64),
    }
}

fn parse_balance(value: &Value) -> Option<Balance> {
    if let Some(object) = value.as_object() {
        let unlimited = object
            .get("unlimited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if unlimited {
            return Some(Balance {
                remaining: 0.0,
                currency: String::new(),
                unlimited: true,
            });
        }
        for key in ["remaining", "balance", "credits_remaining", "available"] {
            if let Some(remaining) = object.get(key).and_then(Value::as_f64) {
                return Some(Balance {
                    remaining,
                    currency: object
                        .get("currency")
                        .or_else(|| object.get("currency_code"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    unlimited: false,
                });
            }
        }
        for child in object.values() {
            if let Some(balance) = parse_balance(child) {
                return Some(balance);
            }
        }
    }
    None
}

pub fn parse_epoch(value: &Value) -> Option<SystemTime> {
    let raw = value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|value| u64::try_from(value).ok()))?;
    let seconds = if raw > 10_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

pub fn default_context_limit(model: &str) -> Option<u64> {
    let model = model.to_ascii_lowercase();
    if model.contains("[1m]") || model.contains("1m-context") {
        Some(1_000_000)
    } else if model.contains("claude") {
        Some(200_000)
    } else {
        None
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let value = format!("{:.1}", tokens as f64 / 1_000_000.0);
        format!("{}M", value.trim_end_matches(".0"))
    } else if tokens >= 1_000 {
        let value = format!("{:.1}", tokens as f64 / 1_000.0);
        format!("{}k", value.trim_end_matches(".0"))
    } else {
        tokens.to_string()
    }
}

pub fn format_reset(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 86_400 {
        format!("{}d{}h", seconds / 86_400, (seconds % 86_400) / 3600)
    } else if seconds >= 3_600 {
        format!("{}h{}m", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}m", seconds / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_codex_rate_limits() {
        let value = json!({
            "limit_id": "codex",
            "primary": { "used_percent": 5.0, "window_minutes": 300, "resets_at": 1797193697u64 },
            "secondary": { "used_percent": 29.0, "window_minutes": 10080, "resets_at": 1797678134u64 },
            "credits": { "unlimited": false }
        });
        let quota = parse_codex_rate_limits(&value, "Codex").unwrap();
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "5h");
        assert!((quota.windows[0].remaining_percent() - 95.0).abs() < 0.01);
        assert_eq!(quota.windows[1].label, "7d");
    }

    #[test]
    fn parses_generic_status_context_and_quota() {
        let value = json!({
            "provider": "AnyCLI",
            "model": "any-model",
            "context": { "used": 86_000, "limit": 200_000 },
            "quota": [
                { "type": "window", "label": "5h", "used_percent": 78, "resets_at": 1797193697u64 },
                { "type": "balance", "remaining": 12.4, "currency": "USD" }
            ],
            "updated_at": 1797190000u64
        });
        let parsed = parse_status_json(&value, MetricsSource::StatusFile).unwrap();
        let metrics = parsed.metrics.unwrap();
        assert_eq!(metrics.provider.as_deref(), Some("AnyCLI"));
        assert_eq!(metrics.context.unwrap().percent(), 43.0);
        let quota = parsed.quota.unwrap();
        assert_eq!(quota.windows.len(), 1);
        assert!((quota.balance.unwrap().remaining - 12.4).abs() < 0.01);
    }

    #[test]
    fn screen_session_name_takes_precedence() {
        let mut metrics = AgentMetrics {
            session_name: Some("old-thread".to_string()),
            session_name_source: MetricsSource::SessionFile,
            ..Default::default()
        };
        metrics.merge_update(AgentMetrics {
            session_name: Some("new-thread".to_string()),
            session_name_source: MetricsSource::Screen,
            ..Default::default()
        });
        assert_eq!(metrics.session_name.as_deref(), Some("new-thread"));

        metrics.merge_update(AgentMetrics {
            session_name: Some("stale-db-name".to_string()),
            session_name_source: MetricsSource::SessionFile,
            ..Default::default()
        });
        assert_eq!(metrics.session_name.as_deref(), Some("new-thread"));
    }

    #[test]
    fn formats_tokens() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(475_000), "475k");
        assert_eq!(format_tokens(1_000_000), "1M");
        assert_eq!(format_tokens(5_100_000), "5.1M");
    }
}
