use super::{
    attach_file, one_line, one_line_full, read_header_lines, tail_lines, ProbeAttach,
    LATEST_SCAN_BYTES,
};
use crate::agents::codex_threads::codex_thread_name;
use crate::agents::transcript::{home_dir, TranscriptWatch};
use crate::agents::{Observation, SessionUpdate};
use crate::metrics::{
    parse_codex_rate_limits, AccountQuota, AgentMetrics, ContextUsage, MetricsSource, TokenUsage,
};
use crate::session::{Activity, SessionState};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub fn candidates(since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let Some(base) = home_dir().map(|home| home.join(".codex").join("sessions")) else {
        return Vec::new();
    };
    let since = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);
    codex_candidates_for_cwd(&base, cwd, 4)
        .into_iter()
        .filter(|(modified, _)| *modified >= since)
        .map(|(_, path)| path)
        .collect()
}

pub fn attach_path(path: &Path, since: SystemTime, cwd: &Path) -> Option<ProbeAttach> {
    let base = home_dir()?.join(".codex").join("sessions");
    let mut attached = attach_file(path.to_path_buf(), build_update)?;
    if let Some(tail_update) = build_update(&tail_lines(path, LATEST_SCAN_BYTES)) {
        attached.update = Some(tail_update);
    }
    merge_header(&attached.watch.path, &mut attached.update);
    merge_latest_token_snapshot(
        &attached.watch.path,
        attached.watch.last_modified,
        &mut attached.update,
    );
    let update = attached.update.get_or_insert_with(SessionUpdate::default);
    apply_thread_name(&attached.watch.path, update);
    apply_snapshot(&base, cwd, &attached.watch.path, since, update);
    merge_global_quota(&base, &mut attached.update);
    Some(attached)
}

fn merge_latest_token_snapshot(
    path: &Path,
    modified: SystemTime,
    update: &mut Option<SessionUpdate>,
) {
    let mut metrics_found = None;
    let mut quota_found = None;
    for line in tail_lines(path, LATEST_SCAN_BYTES).iter().rev() {
        if !line.contains("\"token_count\"") {
            continue;
        }
        let Some((metrics, quota)) = parse_token_count_parts(line) else {
            continue;
        };
        if metrics_found.is_none() {
            if let Some(mut metrics) = metrics {
                metrics.updated_at = Some(modified);
                metrics_found = Some(metrics);
            }
        }
        if quota_found.is_none() {
            if let Some(mut quota) = quota {
                quota.updated_at = Some(modified);
                quota_found = Some(quota);
            }
        }
        if metrics_found.is_some() && quota_found.is_some() {
            break;
        }
    }
    if metrics_found.is_none() && quota_found.is_none() {
        return;
    }
    let target = update.get_or_insert_with(SessionUpdate::default);
    if let Some(metrics) = metrics_found {
        if let Some(existing) = target.metrics.as_mut() {
            existing.merge_update(metrics);
        } else {
            target.metrics = Some(metrics);
        }
    }
    if let Some(quota) = quota_found {
        let newer = target
            .quota
            .as_ref()
            .and_then(|current| current.updated_at)
            .is_none_or(|current| modified >= current);
        if newer {
            target.quota = Some(quota);
        }
    }
}

struct QuotaCacheEntry {
    at: Instant,
    key: String,
    quota: Option<AccountQuota>,
}

static QUOTA_CACHE: OnceLock<Mutex<Option<QuotaCacheEntry>>> = OnceLock::new();

#[cfg(test)]
fn latest_quota_in_file(path: &Path, modified: SystemTime) -> Option<AccountQuota> {
    latest_quota_in_file_matching(path, modified, None)
}

fn latest_quota_in_file_matching(
    path: &Path,
    modified: SystemTime,
    account: Option<&str>,
) -> Option<AccountQuota> {
    for line in tail_lines(path, LATEST_SCAN_BYTES).iter().rev() {
        if !line.contains("\"token_count\"") {
            continue;
        }
        let Some((_, Some(mut quota))) = parse_token_count_parts(line) else {
            continue;
        };
        if let Some(account) = account {
            let matches = quota
                .account
                .as_deref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(account));
            if !matches {
                continue;
            }
        }
        quota.updated_at = Some(modified);
        return Some(quota);
    }
    None
}

fn quota_cache_key(root: &Path, account: Option<&str>) -> String {
    format!(
        "{}|{}",
        root.to_string_lossy().to_lowercase(),
        account
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "*".to_string())
    )
}

fn latest_global_quota(root: &Path, account: Option<&str>) -> Option<AccountQuota> {
    let key = quota_cache_key(root, account);
    if let Ok(guard) = QUOTA_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.key == key && entry.at.elapsed() < Duration::from_millis(900) {
                return entry.quota.clone();
            }
        }
    }
    let mut found = None;
    for path in recent_codex_files(root, 4, 64) {
        let modified = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if let Some(quota) = latest_quota_in_file_matching(&path, modified, account) {
            found = Some(quota);
            break;
        }
    }
    if let Ok(mut guard) = QUOTA_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(QuotaCacheEntry {
            at: Instant::now(),
            key,
            quota: found.clone(),
        });
    }
    found
}

fn set_quota_cache(root: &Path, account: Option<&str>, quota: Option<AccountQuota>) {
    if let Ok(mut guard) = QUOTA_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some(QuotaCacheEntry {
            at: Instant::now(),
            key: quota_cache_key(root, account),
            quota,
        });
    }
}

fn merge_global_quota(root: &Path, update: &mut Option<SessionUpdate>) {
    let account = update
        .as_ref()
        .and_then(|update| update.quota.as_ref())
        .and_then(|quota| quota.account.clone());
    merge_global_quota_for(root, account.as_deref(), update);
}

fn merge_global_quota_for(
    root: &Path,
    preferred_account: Option<&str>,
    update: &mut Option<SessionUpdate>,
) {
    let current = update.as_ref().and_then(|update| update.quota.clone());
    if let Some(current) = current {
        let account_owned = current
            .account
            .clone()
            .or_else(|| preferred_account.map(str::to_string));
        let account = account_owned.as_deref();
        let global = latest_global_quota(root, account);
        let newer_than_global =
            global
                .as_ref()
                .is_none_or(|global| match (current.updated_at, global.updated_at) {
                    (Some(current_at), Some(global_at)) => current_at >= global_at,
                    (Some(_), None) => true,
                    _ => false,
                });
        if newer_than_global {
            set_quota_cache(root, account, Some(current));
            return;
        }
        if let Some(global) = global {
            let target = update.get_or_insert_with(SessionUpdate::default);
            target.quota = Some(global);
        }
        return;
    }
    let Some(global) = latest_global_quota(root, preferred_account) else {
        return;
    };
    let target = update.get_or_insert_with(SessionUpdate::default);
    target.quota = Some(global);
}

fn codex_candidates_for_cwd(
    root: &Path,
    cwd: &Path,
    max_depth: usize,
) -> Vec<(SystemTime, PathBuf)> {
    let since = SystemTime::now()
        .checked_sub(Duration::from_secs(30 * 24 * 3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let cwd = crate::agents::process::normalize_cwd(cwd);
    let cwd = cwd.to_string_lossy();
    let mut candidates = Vec::new();
    collect_codex(root, &cwd, since, max_depth, &mut candidates);
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    candidates.truncate(20);
    candidates
}

fn collect_codex(
    dir: &Path,
    cwd: &str,
    since: SystemTime,
    depth: usize,
    candidates: &mut Vec<(SystemTime, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                collect_codex(&path, cwd, since, depth - 1, candidates);
            }
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < since {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut first_line = String::new();
        if BufReader::new(file).read_line(&mut first_line).is_err() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&first_line) else {
            continue;
        };
        let Some(file_cwd) = value
            .get("payload")
            .and_then(|payload| payload.get("cwd"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let file_cwd = crate::agents::process::normalize_cwd(Path::new(file_cwd));
        if file_cwd
            .to_string_lossy()
            .eq_ignore_ascii_case(cwd.as_ref())
        {
            candidates.push((modified, path));
        }
    }
}

pub fn poll(watch: &mut TranscriptWatch) -> Option<SessionUpdate> {
    let lines = watch.read_new_lines().unwrap_or_default();
    let mut update = build_update(&lines);
    if let Some(quota) = update.as_mut().and_then(|update| update.quota.as_mut()) {
        quota.updated_at = Some(watch.last_modified);
    }
    if !lines.is_empty() {
        let needs_snapshot =
            update.as_ref().is_none_or(|update| {
                update.metrics.as_ref().is_none_or(|metrics| {
                    metrics.context.is_none() && metrics.tokens.total.is_none()
                }) && update.quota.is_none()
            });
        if needs_snapshot {
            merge_latest_token_snapshot(&watch.path, watch.last_modified, &mut update);
        }
    }
    let preferred_group = update
        .as_ref()
        .and_then(|update| update.quota.as_ref())
        .and_then(|quota| quota.account.clone())
        .or_else(|| {
            watch
                .quota_owner
                .as_ref()
                .and_then(|(_, account)| account.clone())
        });
    if let Some(root) = home_dir().map(|home| home.join(".codex").join("sessions")) {
        merge_global_quota_for(&root, preferred_group.as_deref(), &mut update);
    }
    if let Some(account) = update
        .as_ref()
        .and_then(|update| update.quota.as_ref())
        .and_then(|quota| quota.account.clone())
    {
        watch.quota_owner = Some(("codex".to_string(), Some(account)));
    }
    let mut update = update?;
    apply_thread_name(&watch.path, &mut update);
    if let Some(observation) = update.observation.as_mut() {
        observation.activity.last_at = Some(watch.last_modified);
    }
    if let Some(metrics) = update.metrics.as_mut() {
        if metrics.context.is_some() || metrics.tokens.total.is_some() {
            metrics.updated_at = Some(watch.last_modified);
        }
    }
    Some(update)
}

fn build_update(lines: &[String]) -> Option<SessionUpdate> {
    let observation = lines.iter().rev().find_map(|line| parse_line(line));
    let meta = parse_meta_lines(lines);
    let mut metrics_found = None;
    let mut quota_found = None;
    for line in lines.iter().rev() {
        let Some((metrics, quota)) = parse_token_count_parts(line) else {
            continue;
        };
        if metrics_found.is_none() {
            metrics_found = metrics;
        }
        if quota_found.is_none() {
            quota_found = quota;
        }
        if metrics_found.is_some() && quota_found.is_some() {
            break;
        }
    }
    let metrics = match metrics_found {
        Some(mut metrics) => {
            apply_meta(&mut metrics, &meta);
            Some(metrics)
        }
        None => metrics_from_meta(&meta),
    };
    if observation.is_none() && metrics.is_none() && quota_found.is_none() {
        return None;
    }
    Some(SessionUpdate {
        observation,
        metrics,
        quota: quota_found,
    })
}

#[derive(Default)]
struct CodexMeta {
    api_provider: Option<String>,
    model: Option<String>,
}

fn parse_meta_lines(lines: &[String]) -> CodexMeta {
    let mut meta = CodexMeta::default();
    for line in lines {
        let Some(parsed) = parse_meta_line(line) else {
            continue;
        };
        if parsed.api_provider.is_some() {
            meta.api_provider = parsed.api_provider;
        }
        if parsed.model.is_some() {
            meta.model = parsed.model;
        }
    }
    meta
}

fn parse_meta_line(line: &str) -> Option<CodexMeta> {
    let value: Value = serde_json::from_str(line).ok()?;
    let payload = match value.get("type")?.as_str()? {
        "session_meta" | "turn_context" => value.get("payload")?,
        _ => return None,
    };
    let api_provider = payload
        .get("model_provider")
        .and_then(Value::as_str)
        .map(provider_label);
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    if api_provider.is_none() && model.is_none() {
        return None;
    }
    Some(CodexMeta {
        api_provider,
        model,
    })
}

fn provider_label(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "openai" => "OpenAI".to_string(),
        "azure" => "Azure OpenAI".to_string(),
        "anthropic" => "Anthropic".to_string(),
        "google" => "Google".to_string(),
        "ollama" => "Ollama".to_string(),
        _ => value.to_string(),
    }
}

fn apply_meta(metrics: &mut AgentMetrics, meta: &CodexMeta) {
    if meta.api_provider.is_some() {
        metrics.api_provider = meta.api_provider.clone();
    }
    if meta.model.is_some() {
        metrics.model = meta.model.clone();
    }
}

fn metrics_from_meta(meta: &CodexMeta) -> Option<AgentMetrics> {
    if meta.api_provider.is_none() && meta.model.is_none() {
        return None;
    }
    Some(AgentMetrics {
        provider: Some("Codex".to_string()),
        api_provider: meta.api_provider.clone(),
        model: meta.model.clone(),
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: None,
        context_limit: None,
        tokens: Default::default(),
        source: MetricsSource::SessionFile,
        updated_at: None,
    })
}

fn apply_thread_name(path: &Path, update: &mut SessionUpdate) {
    let Some(name) = codex_thread_name(path) else {
        return;
    };
    let metrics = update.metrics.get_or_insert_with(|| AgentMetrics {
        provider: Some("Codex".to_string()),
        api_provider: None,
        model: None,
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: None,
        context_limit: None,
        tokens: Default::default(),
        source: MetricsSource::SessionFile,
        updated_at: None,
    });
    metrics.session_name = Some(name);
    metrics.session_name_source = MetricsSource::SessionFile;
}

fn apply_snapshot(
    root: &Path,
    cwd: &Path,
    current: &Path,
    _since: SystemTime,
    update: &mut SessionUpdate,
) {
    let has_context = update
        .metrics
        .as_ref()
        .is_some_and(|metrics| metrics.context.is_some());
    if has_context && update.quota.is_some() {
        return;
    }

    // 1. 同 cwd 的历史 rollout：新会话尚未写入 token_count 时，先用同一账户的
    //    最近快照补齐 context / quota / model，并在 updated_at 标记数据时间；
    //    不复制 session_name，避免显示旧子会话名。
    for (modified, path) in codex_candidates_for_cwd(root, cwd, 4) {
        if path == current {
            continue;
        }
        let Ok((_, lines)) = TranscriptWatch::attach(path) else {
            continue;
        };
        let Some(snapshot) = build_update(&lines) else {
            continue;
        };
        let Some(snapshot_metrics) = snapshot.metrics else {
            continue;
        };
        if snapshot_metrics.context.is_none()
            && snapshot_metrics.tokens.total.is_none()
            && snapshot.quota.is_none()
        {
            continue;
        }
        let metrics = update.metrics.get_or_insert_with(|| AgentMetrics {
            provider: Some("Codex".to_string()),
            api_provider: None,
            model: None,
            session_name: None,
            session_name_source: MetricsSource::Unknown,
            context: None,
            context_limit: None,
            tokens: Default::default(),
            source: MetricsSource::SessionFile,
            updated_at: None,
        });
        let used_snapshot = metrics.context.is_none()
            && (snapshot_metrics.context.is_some() || snapshot_metrics.tokens.total.is_some());
        if metrics.context.is_none() {
            metrics.context = snapshot_metrics.context;
        }
        if metrics.context_limit.is_none() {
            metrics.context_limit = snapshot_metrics.context_limit;
        }
        if metrics.tokens.total.is_none() {
            metrics.tokens = snapshot_metrics.tokens;
        }
        if metrics.model.is_none() {
            metrics.model = snapshot_metrics.model;
        }
        if metrics.api_provider.is_none() {
            metrics.api_provider = snapshot_metrics.api_provider;
        }
        if metrics.updated_at.is_none() && used_snapshot {
            metrics.updated_at = Some(modified);
        }
        if update.quota.is_none() {
            update.quota = snapshot.quota.map(|mut quota| {
                if quota.updated_at.is_none() {
                    quota.updated_at = Some(modified);
                }
                quota
            });
        }
        let has_context = update
            .metrics
            .as_ref()
            .is_some_and(|metrics| metrics.context.is_some());
        if has_context && update.quota.is_some() {
            return;
        }
    }

    // 2. 新目录没有旧 rollout 时，额度属于账户级数据：从最近的其他 cwd
    //    Codex rollout 中补 quota，不复制 context/model。
    if update.quota.is_none() {
        for path in recent_codex_files(root, 4, 30) {
            if path == current {
                continue;
            }
            let Ok((_, lines)) = TranscriptWatch::attach(path.clone()) else {
                continue;
            };
            let Some(snapshot) = build_update(&lines) else {
                continue;
            };
            if let Some(mut quota) = snapshot.quota {
                if quota.updated_at.is_none() {
                    quota.updated_at = std::fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .ok();
                }
                update.quota = Some(quota);
                break;
            }
        }
    }
}

fn recent_codex_files(dir: &Path, depth: usize, limit: usize) -> Vec<PathBuf> {
    let since = SystemTime::now()
        .checked_sub(Duration::from_secs(30 * 24 * 3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    fn visit(dir: &Path, since: SystemTime, depth: usize, found: &mut Vec<(SystemTime, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth > 0 {
                    visit(&path, since, depth - 1, found);
                }
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
                continue;
            };
            if modified >= since {
                found.push((modified, path));
            }
        }
    }
    let mut found = Vec::new();
    visit(dir, since, depth, &mut found);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found
        .into_iter()
        .take(limit)
        .map(|(_, path)| path)
        .collect()
}

fn merge_header(path: &Path, update: &mut Option<SessionUpdate>) {
    let header = read_header_lines(path, 256 * 1024);
    let meta = parse_meta_lines(&header);
    if meta.api_provider.is_none() && meta.model.is_none() {
        return;
    }
    match update {
        Some(update) => match update.metrics.as_mut() {
            Some(metrics) => apply_meta(metrics, &meta),
            None => update.metrics = metrics_from_meta(&meta),
        },
        None => {
            *update = Some(SessionUpdate {
                observation: None,
                metrics: metrics_from_meta(&meta),
                quota: None,
            });
        }
    }
}

#[cfg(test)]
pub fn parse_metrics_line(line: &str) -> Option<(AgentMetrics, Option<AccountQuota>)> {
    let (metrics, quota) = parse_token_count_parts(line)?;
    Some((metrics?, quota))
}

fn parse_token_count_parts(line: &str) -> Option<(Option<AgentMetrics>, Option<AccountQuota>)> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = value.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let metrics = payload.get("info").and_then(|info| {
        if !info.is_object() {
            return None;
        }
        let last = info.get("last_token_usage");
        let total = info.get("total_token_usage");
        let limit = info.get("model_context_window").and_then(Value::as_u64);
        let context_used = last
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| {
                total
                    .and_then(|usage| usage.get("input_tokens"))
                    .and_then(Value::as_u64)
            });
        let context = match (context_used, limit.filter(|limit| *limit > 0)) {
            (Some(used), Some(limit)) => Some(ContextUsage { used, limit }),
            _ => None,
        };
        Some(AgentMetrics {
            provider: Some("Codex".to_string()),
            api_provider: None,
            model: None,
            session_name: None,
            session_name_source: MetricsSource::Unknown,
            context,
            context_limit: None,
            tokens: TokenUsage {
                input: total
                    .and_then(|usage| usage.get("input_tokens"))
                    .and_then(Value::as_u64),
                output: total
                    .and_then(|usage| usage.get("output_tokens"))
                    .and_then(Value::as_u64),
                cached: total
                    .and_then(|usage| usage.get("cached_input_tokens"))
                    .and_then(Value::as_u64),
                total: total
                    .and_then(|usage| usage.get("total_tokens"))
                    .and_then(Value::as_u64),
            },
            source: MetricsSource::SessionFile,
            updated_at: None,
        })
    });
    let quota = payload
        .get("rate_limits")
        .and_then(|limits| parse_codex_rate_limits(limits, "Codex"));
    if metrics.is_none() && quota.is_none() {
        return None;
    }
    Some((metrics, quota))
}

pub fn parse_line(line: &str) -> Option<Observation> {
    let value: Value = serde_json::from_str(line).ok()?;
    match value.get("type")?.as_str()? {
        "event_msg" => parse_event(value.get("payload")?),
        "response_item" => parse_response_item(value.get("payload")?),
        _ => None,
    }
}

fn parse_event(payload: &Value) -> Option<Observation> {
    let kind = payload.get("type")?.as_str()?;
    let (state, summary, confidence) = match kind {
        "task_started" => (SessionState::Running, "任务开始".to_string(), 60),
        "task_complete" => (
            SessionState::WaitingInput,
            payload
                .get("last_agent_message")
                .and_then(Value::as_str)
                .unwrap_or("任务完成")
                .to_string(),
            80,
        ),
        "agent_message" => (
            SessionState::Running,
            payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Agent 正在输出")
                .to_string(),
            65,
        ),
        "user_message" => (
            SessionState::Running,
            payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("用户输入")
                .to_string(),
            50,
        ),
        "turn_aborted" => (SessionState::Idle, "任务已中止".to_string(), 60),
        _ => return None,
    };
    Some(Observation {
        state,
        activity: Activity {
            summary: one_line(&summary, 80),
            tool: None,
            last_at: None,
        },
        confidence,
        evidence: format!("codex:event:{kind}"),
    })
}

fn parse_response_item(payload: &Value) -> Option<Observation> {
    let kind = payload.get("type")?.as_str()?;
    match kind {
        "function_call" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let arguments = payload
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            let summary = if arguments.is_empty() {
                name.clone()
            } else {
                format!("{name}: {arguments}")
            };
            Some(Observation {
                state: SessionState::Running,
                activity: Activity {
                    summary: one_line_full(&summary),
                    tool: Some(name),
                    last_at: None,
                },
                confidence: 60,
                evidence: "codex:function_call".to_string(),
            })
        }
        "function_call_output" => Some(Observation {
            state: SessionState::Running,
            activity: Activity {
                summary: "工具结果".to_string(),
                tool: None,
                last_at: None,
            },
            confidence: 50,
            evidence: "codex:function_call_output".to_string(),
        }),
        "message" => {
            let text = text_from_content(payload.get("content")?)
                .unwrap_or_else(|| "Codex 正在处理".to_string());
            Some(Observation {
                state: SessionState::Running,
                activity: Activity {
                    summary: one_line(&text, 80),
                    tool: None,
                    last_at: None,
                },
                confidence: 50,
                evidence: format!(
                    "codex:message:{}",
                    payload.get("role").and_then(Value::as_str).unwrap_or("?")
                ),
            })
        }
        _ => None,
    }
}

fn text_from_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => items
            .iter()
            .find_map(|item| item.get("text").and_then(Value::as_str).map(str::to_string)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_complete_waits_for_input() {
        let line = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Done"}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::WaitingInput);
        assert_eq!(observation.activity.summary, "Done");
    }

    #[test]
    fn function_call_is_running() {
        let line = r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"cargo\",\"test\"]}"}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::Running);
        assert_eq!(observation.activity.tool.as_deref(), Some("shell"));
        assert!(observation.activity.summary.contains("cargo"));
    }

    #[test]
    fn function_call_keeps_full_arguments_for_history() {
        let argument = "x".repeat(120);
        let line = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "shell",
                "arguments": argument
            }
        })
        .to_string();
        let observation = parse_line(&line).unwrap();
        assert!(observation.activity.summary.contains(&argument));
    }

    #[test]
    fn assistant_message_is_running() {
        let line = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Working on it"}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::Running);
        assert_eq!(observation.activity.summary, "Working on it");
    }

    #[test]
    fn cwd_fallback_finds_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("2026").join("12").join("14");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join("rollout-test.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"D:\\\\demo\\\\projects\\\\Perch\"}}\n",
        )
        .unwrap();
        let found = codex_candidates_for_cwd(
            dir.path(),
            std::path::Path::new("D:\\demo\\projects\\Perch"),
            4,
        )
        .into_iter()
        .next()
        .map(|(_, path)| path);
        assert_eq!(found, Some(path));
    }

    #[test]
    fn snapshot_fills_missing_context_and_quota_for_new_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("2026").join("12").join("15");
        std::fs::create_dir_all(&day).unwrap();
        let cwd = std::path::Path::new("D:\\work\\proj");
        let old = day.join("rollout-old.jsonl");
        let current = day.join("rollout-current.jsonl");
        let meta = r#"{"type":"session_meta","payload":{"cwd":"D:\\work\\proj"}}"#;
        let token = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":50,"total_tokens":1050},"last_token_usage":{"input_tokens":200,"output_tokens":10},"model_context_window":400},"rate_limits":{"limit_id":"codex","primary":{"used_percent":5,"window_minutes":300,"resets_at":1797193697},"secondary":{"used_percent":29,"window_minutes":10080,"resets_at":1797678134}}}}"#;
        std::fs::write(&old, format!("{meta}\n{token}\n")).unwrap();
        std::fs::write(&current, format!("{meta}\n")).unwrap();
        let mut update = SessionUpdate::default();
        apply_snapshot(
            dir.path(),
            cwd,
            &current,
            SystemTime::now() + Duration::from_secs(3600),
            &mut update,
        );
        let metrics = update.metrics.expect("snapshot metrics");
        let context = metrics.context.expect("snapshot context");
        assert_eq!(context.used, 200);
        assert_eq!(context.limit, 400);
        assert_eq!(metrics.tokens.total, Some(1050));
        let quota = update.quota.expect("snapshot quota");
        assert_eq!(quota.windows.len(), 2);
    }

    #[test]
    fn session_meta_and_turn_context_yield_api_provider_and_model() {
        let lines = vec![
            r#"{"type":"session_meta","payload":{"model_provider":"openai"}}"#.to_string(),
            r#"{"type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#.to_string(),
        ];
        let update = build_update(&lines).unwrap();
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.provider.as_deref(), Some("Codex"));
        assert_eq!(metrics.api_provider.as_deref(), Some("OpenAI"));
        assert_eq!(metrics.model.as_deref(), Some("gpt-6.2-sol"));
        assert!(metrics.context.is_none());
    }

    #[test]
    fn loads_real_snapshot_when_configured() {
        let Ok(root) = std::env::var("PERCH_CODEX_SNAPSHOT_ROOT") else {
            return;
        };
        let Ok(cwd) = std::env::var("PERCH_CODEX_SNAPSHOT_CWD") else {
            return;
        };
        let Ok(current) = std::env::var("PERCH_CODEX_SNAPSHOT_CURRENT") else {
            return;
        };
        let mut update = SessionUpdate::default();
        apply_snapshot(
            Path::new(&root),
            Path::new(&cwd),
            Path::new(&current),
            SystemTime::UNIX_EPOCH,
            &mut update,
        );
        assert!(
            update
                .metrics
                .is_some_and(|metrics| metrics.context.is_some())
                || update.quota.is_some()
        );
    }

    #[test]
    fn token_count_yields_context_and_quota() {
        let line = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":50,"total_tokens":1050},"last_token_usage":{"input_tokens":200,"output_tokens":10},"model_context_window":400},"rate_limits":{"limit_id":"codex","primary":{"used_percent":5,"window_minutes":300,"resets_at":1797193697},"secondary":{"used_percent":29,"window_minutes":10080,"resets_at":1797678134},"credits":{"unlimited":false}}}}"#;
        let (metrics, quota) = parse_metrics_line(line).unwrap();
        assert_eq!(metrics.context.unwrap().percent(), 50.0);
        assert_eq!(metrics.tokens.total, Some(1050));
        let quota = quota.unwrap();
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "5h");
        assert!((quota.windows[0].remaining_percent() - 95.0).abs() < 0.01);
    }

    #[test]
    fn latest_token_snapshot_scans_beyond_attach_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let meta = r#"{"type":"session_meta","payload":{"cwd":"D:\work\proj"}}"#;
        let old = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000},"model_context_window":400,"total_token_usage":{"total_tokens":1000}},"rate_limits":{"primary":{"used_percent":5,"window_minutes":300},"secondary":{"used_percent":10,"window_minutes":10080}}}}"#;
        let latest = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":200},"model_context_window":400,"total_token_usage":{"total_tokens":1050}},"rate_limits":{"primary":{"used_percent":25,"window_minutes":300},"secondary":{"used_percent":47,"window_minutes":10080}}}}"#;
        let filler = "x".repeat(300 * 1024);
        std::fs::write(&path, format!("{meta}\n{old}\n{latest}\n{filler}\n")).unwrap();
        let mut update = None;
        merge_latest_token_snapshot(&path, SystemTime::now(), &mut update);
        let update = update.expect("latest snapshot");
        let quota = update.quota.expect("quota");
        assert!((quota.windows[0].remaining_percent() - 75.0).abs() < 0.01);
        assert_eq!(update.metrics.unwrap().context.unwrap().used, 200);
    }

    fn review_quota_line(percent: u8) -> String {
        serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":80}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":percent,"window_minutes":300}}}}).to_string()
    }
    #[test]
    fn revisit_quota_missing_last() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rollout-demo.jsonl");
        let last = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":99}}}}"#;
        std::fs::write(&p, format!("{}\n{last}\n", review_quota_line(27))).unwrap();
        assert_eq!(
            latest_quota_in_file(&p, SystemTime::now()).map(|q| q.windows[0].used_percent),
            Some(27.0)
        );
    }
    #[test]
    fn revisit_quota_newest() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rollout-demo.jsonl");
        std::fs::write(
            &p,
            format!("{}\n{}\n", review_quota_line(27), review_quota_line(42)),
        )
        .unwrap();
        assert_eq!(
            latest_quota_in_file(&p, SystemTime::now()).map(|q| q.windows[0].used_percent),
            Some(42.0)
        );
    }
    #[test]
    fn revisit_usage_only() {
        let mut update=build_update(&[review_quota_line(17),r#"{"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":21,"window_minutes":300}}}}"#.into()]).unwrap();
        assert_eq!(update.quota.take().unwrap().windows[0].used_percent, 21.);
        assert_eq!(update.metrics.unwrap().tokens.total, Some(80));
    }

    #[test]
    fn check126_limits() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rollout-fresh.jsonl");
        std::fs::write(
            &p,
            review_quota_line(32).replace("\"codex\"", "\"group-b\""),
        )
        .unwrap();
        let mut update = build_update(&[review_quota_line(14).replace("\"codex\"", "\"group-a\"")]);
        let current = update.as_mut().unwrap().quota.as_mut().unwrap();
        assert_eq!(current.account.as_deref(), Some("group-a"));
        current.updated_at = Some(SystemTime::now() - Duration::from_secs(20));
        merge_global_quota(d.path(), &mut update);
        assert_eq!(
            update.unwrap().quota.unwrap().account.as_deref(),
            Some("group-a")
        );
    }
}
