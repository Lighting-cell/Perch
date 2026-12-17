use crate::metrics::AccountQuota;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatsEntry {
    pub at: u64,
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub context_percent: Option<f32>,
    #[serde(default)]
    pub token_input: Option<u64>,
    #[serde(default)]
    pub token_output: Option<u64>,
    #[serde(default)]
    pub token_cached: Option<u64>,
    #[serde(default)]
    pub tokens_total: Option<u64>,
    #[serde(default)]
    pub quota: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallEntry {
    pub at: u64,
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session_name: Option<String>,
    pub tool: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandEntry {
    #[serde(default)]
    pub tracked: bool,
    pub at: u64,
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub shell: String,
    #[serde(default)]
    pub cwd: String,
    pub command: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatsStore {
    #[serde(default)]
    pub entries: Vec<StatsEntry>,
    #[serde(default)]
    pub tools: Vec<ToolCallEntry>,
    #[serde(default)]
    pub commands: Vec<CommandEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatsSummary {
    pub agent: String,
    pub model: Option<String>,
    pub samples: usize,
    pub latest_tokens: Option<u64>,
    pub peak_tokens: Option<u64>,
    pub latest_input: Option<u64>,
    pub latest_output: Option<u64>,
    pub latest_cached: Option<u64>,
    pub latest_context: Option<f32>,
    pub latest_quota: Option<String>,
    pub last_at: u64,
}

impl StatsStore {
    pub fn record(&mut self, entry: StatsEntry) {
        self.entries.push(entry);
        if self.entries.len() > 1000 {
            let overflow = self.entries.len() - 1000;
            self.entries.drain(..overflow);
        }
    }

    pub fn record_tool(&mut self, entry: ToolCallEntry) {
        self.tools.push(entry);
        if self.tools.len() > 500 {
            let overflow = self.tools.len() - 500;
            self.tools.drain(..overflow);
        }
    }

    pub fn record_command(&mut self, entry: CommandEntry) {
        if entry.command.trim().is_empty() {
            return;
        }
        self.commands.push(entry);
        if self.commands.len() > 500 {
            let overflow = self.commands.len() - 500;
            self.commands.drain(..overflow);
        }
    }

    pub fn summaries(&self) -> Vec<StatsSummary> {
        let mut result: Vec<StatsSummary> = Vec::new();
        for entry in &self.entries {
            if let Some(summary) = result
                .iter_mut()
                .find(|summary| summary.agent == entry.agent && summary.model == entry.model)
            {
                summary.samples += 1;
                if let Some(tokens) = entry.tokens_total {
                    summary.latest_tokens = Some(tokens);
                    summary.peak_tokens =
                        Some(summary.peak_tokens.map_or(tokens, |peak| peak.max(tokens)));
                }
                if let Some(input) = entry.token_input {
                    summary.latest_input = Some(input);
                }
                if let Some(output) = entry.token_output {
                    summary.latest_output = Some(output);
                }
                if let Some(cached) = entry.token_cached {
                    summary.latest_cached = Some(cached);
                }
                if let Some(context) = entry.context_percent {
                    summary.latest_context = Some(context);
                }
                if entry.quota.is_some() {
                    summary.latest_quota = entry.quota.clone();
                }
                summary.last_at = entry.at;
            } else {
                result.push(StatsSummary {
                    agent: entry.agent.clone(),
                    model: entry.model.clone(),
                    samples: 1,
                    latest_tokens: entry.tokens_total,
                    peak_tokens: entry.tokens_total,
                    latest_input: entry.token_input,
                    latest_output: entry.token_output,
                    latest_cached: entry.token_cached,
                    latest_context: entry.context_percent,
                    latest_quota: entry.quota.clone(),
                    last_at: entry.at,
                });
            }
        }
        result.sort_by_key(|summary| std::cmp::Reverse(summary.last_at));
        result
    }
}

pub fn quota_summary(quota: &AccountQuota) -> Option<String> {
    if let Some(balance) = &quota.balance {
        if balance.unlimited {
            return Some("unlimited".to_string());
        }
        return Some(format!("{:.2} {}", balance.remaining, balance.currency));
    }
    if quota.windows.is_empty() {
        return None;
    }
    Some(
        quota
            .windows
            .iter()
            .map(|window| format!("{} {:.0}% left", window.label, window.remaining_percent()))
            .collect::<Vec<_>>()
            .join(" · "),
    )
}

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn store_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Perch").join("stats.json"))
}

static STATS_READ_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn merge_stats(mut old: StatsStore, new: &StatsStore) -> StatsStore {
    for entry in &new.entries {
        if !old.entries.contains(entry) {
            old.entries.push(entry.clone());
        }
    }
    for tool in &new.tools {
        if !old.tools.contains(tool) {
            old.tools.push(tool.clone());
        }
    }
    for command in &new.commands {
        if !old.commands.contains(command) {
            old.commands.push(command.clone());
        }
    }
    if old.entries.len() > 1000 {
        let overflow = old.entries.len() - 1000;
        old.entries.drain(..overflow);
    }
    if old.tools.len() > 500 {
        let overflow = old.tools.len() - 500;
        old.tools.drain(..overflow);
    }
    if old.commands.len() > 500 {
        let overflow = old.commands.len() - 500;
        old.commands.drain(..overflow);
    }
    old
}

fn write_atomic(path: &std::path::Path, store: &StatsStore) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(raw) = serde_json::to_string(store) else {
        return false;
    };
    let temp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("stats")
    ));
    if std::fs::write(&temp, raw).is_err() {
        return false;
    }
    if std::fs::rename(&temp, path).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&temp);
        false
    }
}

pub enum StatsSaveOutcome {
    Committed(StatsStore),
    Pending,
    Failed,
}

pub fn load() -> StatsStore {
    use std::sync::atomic::Ordering;
    let Some(path) = store_path() else {
        return StatsStore::default();
    };
    let pending = path.with_extension("json.new");
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<StatsStore>(&raw) {
            Ok(mut store) => {
                STATS_READ_FAILED.store(false, Ordering::SeqCst);
                if let Ok(praw) = std::fs::read_to_string(&pending) {
                    if let Ok(pending_store) = serde_json::from_str::<StatsStore>(&praw) {
                        store = merge_stats(store, &pending_store);
                        if write_atomic(&path, &store) {
                            let _ = std::fs::remove_file(&pending);
                        }
                    }
                }
                store
            }
            Err(_) => {
                STATS_READ_FAILED.store(false, Ordering::SeqCst);
                StatsStore::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            STATS_READ_FAILED.store(false, Ordering::SeqCst);
            StatsStore::default()
        }
        Err(_) => {
            STATS_READ_FAILED.store(true, Ordering::SeqCst);
            let pending_store = std::fs::read_to_string(&pending)
                .ok()
                .and_then(|raw| serde_json::from_str::<StatsStore>(&raw).ok());
            pending_store.unwrap_or_default()
        }
    }
}

fn read_pending_store(path: &std::path::Path) -> Option<StatsStore> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_outcome(store: &StatsStore) -> StatsSaveOutcome {
    use std::sync::atomic::Ordering;
    let Some(path) = store_path() else {
        return StatsSaveOutcome::Committed(store.clone());
    };
    let pending = path.with_extension("json.new");
    if STATS_READ_FAILED.load(Ordering::SeqCst) {
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<StatsStore>(&raw) {
                Ok(main_store) => {
                    let base = match read_pending_store(&pending) {
                        Some(pending_store) => merge_stats(main_store, &pending_store),
                        None => main_store,
                    };
                    let merged = merge_stats(base, store);
                    if write_atomic(&path, &merged) {
                        let _ = std::fs::remove_file(&pending);
                        STATS_READ_FAILED.store(false, Ordering::SeqCst);
                        return StatsSaveOutcome::Committed(merged);
                    }
                    return if write_atomic(&pending, &merged) {
                        StatsSaveOutcome::Pending
                    } else {
                        StatsSaveOutcome::Failed
                    };
                }
                Err(_) => {
                    STATS_READ_FAILED.store(false, Ordering::SeqCst);
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                STATS_READ_FAILED.store(false, Ordering::SeqCst);
            }
            Err(_) => {
                let base = read_pending_store(&pending).unwrap_or_default();
                let merged = merge_stats(base, store);
                return if write_atomic(&pending, &merged) {
                    StatsSaveOutcome::Pending
                } else {
                    StatsSaveOutcome::Failed
                };
            }
        }
    }
    if write_atomic(&path, store) {
        let _ = std::fs::remove_file(&pending);
        StatsSaveOutcome::Committed(store.clone())
    } else {
        let base = read_pending_store(&pending).unwrap_or_default();
        let merged = merge_stats(base, store);
        if write_atomic(&pending, &merged) {
            StatsSaveOutcome::Pending
        } else {
            StatsSaveOutcome::Failed
        }
    }
}

#[allow(dead_code)]
pub fn save_committed(store: &StatsStore) -> Option<StatsStore> {
    match save_outcome(store) {
        StatsSaveOutcome::Committed(saved) => Some(saved),
        StatsSaveOutcome::Pending | StatsSaveOutcome::Failed => None,
    }
}

#[allow(dead_code)]
pub fn save(store: &StatsStore) -> bool {
    save_committed(store).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(agent: &str, at: u64, total: u64) -> StatsEntry {
        StatsEntry {
            at,
            agent: agent.to_string(),
            model: Some("gpt".to_string()),
            session_name: None,
            context_percent: Some(10.0),
            token_input: Some(total / 2),
            token_output: Some(10),
            token_cached: Some(total / 4),
            tokens_total: Some(total),
            quota: None,
        }
    }

    #[test]
    fn groups_stats_by_agent_and_model() {
        let mut store = StatsStore::default();
        store.record(entry("Codex", 10, 100));
        let mut second = entry("Codex", 20, 200);
        second.context_percent = Some(20.0);
        second.quota = Some("5h 90% left".to_string());
        store.record(second);
        store.record(StatsEntry {
            at: 30,
            agent: "Qoder".to_string(),
            model: None,
            session_name: None,
            context_percent: None,
            token_input: None,
            token_output: None,
            token_cached: None,
            tokens_total: None,
            quota: None,
        });
        let summaries = store.summaries();
        assert_eq!(summaries.len(), 2);
        let codex = summaries
            .iter()
            .find(|summary| summary.agent == "Codex")
            .unwrap();
        assert_eq!(codex.samples, 2);
        assert_eq!(codex.latest_tokens, Some(200));
        assert_eq!(codex.peak_tokens, Some(200));
        assert_eq!(codex.latest_input, Some(100));
        assert_eq!(codex.latest_output, Some(10));
        assert_eq!(codex.latest_cached, Some(50));
        assert_eq!(codex.latest_context, Some(20.0));
        assert_eq!(codex.latest_quota.as_deref(), Some("5h 90% left"));
    }

    #[test]
    fn records_tool_calls_and_trims_history() {
        let mut store = StatsStore::default();
        for index in 0..510 {
            store.record_tool(ToolCallEntry {
                at: index,
                agent: "Codex".to_string(),
                model: None,
                session_name: None,
                tool: "shell".to_string(),
                detail: format!("cmd {index}"),
            });
        }
        assert_eq!(store.tools.len(), 500);
        assert_eq!(store.tools.first().unwrap().at, 10);
        assert_eq!(store.tools.last().unwrap().detail, "cmd 509");
    }

    #[test]
    fn records_shell_commands_and_trims_history() {
        let mut store = StatsStore::default();
        store.record_command(CommandEntry {
            tracked: true,
            at: 1,
            session_name: Some("build".into()),
            shell: "PowerShell".into(),
            cwd: "D:/work/project".into(),
            command: "cargo test".into(),
        });
        store.record_command(CommandEntry {
            tracked: true,
            at: 2,
            session_name: None,
            shell: "cmd".into(),
            cwd: ".".into(),
            command: "   ".into(),
        });
        assert_eq!(store.commands.len(), 1);
        assert_eq!(store.commands[0].cwd, "D:/work/project");
        for index in 0..510 {
            store.record_command(CommandEntry {
                tracked: true,
                at: index + 10,
                session_name: None,
                shell: "cmd".into(),
                cwd: ".".into(),
                command: format!("echo {index}"),
            });
        }
        assert_eq!(store.commands.len(), 500);
        assert_eq!(store.commands.first().unwrap().command, "echo 10");
    }
}
