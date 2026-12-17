use super::{
    attach_file, matching_project_dirs, one_line, one_line_full, read_header_lines,
    recent_in_project_dirs, tail_lines, ProbeAttach, LATEST_SCAN_BYTES,
};
use crate::agents::transcript::{home_dir, TranscriptWatch};
use crate::agents::{Observation, SessionUpdate};
use crate::metrics::{
    default_context_limit, parse_status_json, AgentMetrics, ContextUsage, MetricsSource, TokenUsage,
};
use crate::session::{Activity, SessionState};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn candidates(since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let Some(base) = home_dir().map(|home| home.join(".claude").join("projects")) else {
        return Vec::new();
    };
    let dirs = matching_project_dirs(&base, cwd);
    recent_in_project_dirs(&dirs, since, 1)
}

pub fn attach_path(path: &Path) -> Option<ProbeAttach> {
    let mut attached = attach_file(path.to_path_buf(), build_update)?;
    if let Some(tail_update) = build_update(&tail_lines(path, LATEST_SCAN_BYTES)) {
        attached.update = Some(tail_update);
    }
    merge_header(&attached.watch.path, &mut attached.update);
    merge_sidecar(&attached.watch, &mut attached.update);
    merge_latest_quota(&mut attached.watch, &mut attached.update);
    Some(attached)
}

fn merge_header(path: &std::path::Path, update: &mut Option<SessionUpdate>) {
    let header = read_header_lines(path, 256 * 1024);
    let Some(session_name) = header.iter().rev().find_map(|line| parse_ai_title(line)) else {
        return;
    };
    let update = update.get_or_insert_with(SessionUpdate::default);
    let metrics = update.metrics.get_or_insert_with(|| AgentMetrics {
        provider: Some("Claude".to_string()),
        api_provider: Some("Anthropic".to_string()),
        model: None,
        session_name: None,
        session_name_source: MetricsSource::SessionFile,
        context: None,
        context_limit: None,
        tokens: Default::default(),
        source: MetricsSource::SessionFile,
        updated_at: None,
    });
    metrics.session_name = Some(session_name);
    metrics.session_name_source = MetricsSource::SessionFile;
}

pub fn poll(watch: &mut TranscriptWatch) -> Option<SessionUpdate> {
    let lines = watch.read_new_lines().unwrap_or_default();
    let mut update = build_update(&lines);
    if let Some(observation) = update
        .as_mut()
        .and_then(|update| update.observation.as_mut())
    {
        observation.activity.last_at = Some(watch.last_modified);
    }
    if let Some(metrics) = update.as_mut().and_then(|update| update.metrics.as_mut()) {
        if metrics.updated_at.is_none() {
            metrics.updated_at = Some(watch.last_modified);
        }
    }
    merge_sidecar(watch, &mut update);
    merge_latest_quota(watch, &mut update);
    update.filter(|update| {
        update.observation.is_some() || update.metrics.is_some() || update.quota.is_some()
    })
}

enum OwnerLookup {
    Known((String, Option<String>)),
    Unknown,
    NoSidecar,
}

fn current_quota_owner(watch: &mut TranscriptWatch, update: &Option<SessionUpdate>) -> OwnerLookup {
    if let Some(quota) = update.as_ref().and_then(|update| update.quota.as_ref()) {
        let owner = (
            quota.provider.to_ascii_lowercase(),
            quota
                .account
                .as_ref()
                .map(|account| account.to_ascii_lowercase()),
        );
        watch.quota_owner = Some(owner.clone());
        return OwnerLookup::Known(owner);
    }
    let Some(path) = sidecar_path(watch) else {
        return OwnerLookup::NoSidecar;
    };
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                return watch
                    .quota_owner
                    .clone()
                    .map(OwnerLookup::Known)
                    .unwrap_or(OwnerLookup::Unknown);
            };
            if let Some(provider) = value.get("provider").and_then(Value::as_str) {
                let account = value.get("account").and_then(Value::as_str);
                let owner = (
                    provider.to_ascii_lowercase(),
                    account.map(str::to_ascii_lowercase),
                );
                watch.quota_owner = Some(owner.clone());
                OwnerLookup::Known(owner)
            } else {
                watch
                    .quota_owner
                    .clone()
                    .map(OwnerLookup::Known)
                    .unwrap_or(OwnerLookup::Unknown)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => watch
            .quota_owner
            .clone()
            .map(OwnerLookup::Known)
            .unwrap_or(OwnerLookup::NoSidecar),
        Err(_) => watch
            .quota_owner
            .clone()
            .map(OwnerLookup::Known)
            .unwrap_or(OwnerLookup::Unknown),
    }
}

fn merge_latest_quota(watch: &mut TranscriptWatch, update: &mut Option<SessionUpdate>) {
    let owner = match current_quota_owner(watch, update) {
        OwnerLookup::Known(owner) => Some(owner),
        OwnerLookup::NoSidecar => None,
        OwnerLookup::Unknown => return,
    };
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let directory = PathBuf::from(local).join("Perch").join("agent-status");
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("claude-")
            || path.extension().and_then(|ext| ext.to_str()) != Some("json")
        {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        files.push((modified, path));
    }
    let mut best = update.as_ref().and_then(|update| update.quota.clone());
    let mut best_time = best.as_ref().and_then(|quota| quota.updated_at);
    for (modified, path) in files {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(parsed) = parse_status_json(&value, MetricsSource::StatusFile) else {
            continue;
        };
        let Some(mut quota) = parsed.quota else {
            continue;
        };
        if quota.updated_at.is_none() {
            quota.updated_at = Some(modified);
        }
        if let Some((provider, account)) = owner.as_ref() {
            if !quota.provider.eq_ignore_ascii_case(provider) {
                continue;
            }
            match (account.as_deref(), quota.account.as_deref()) {
                (Some(expected), Some(candidate)) if expected.eq_ignore_ascii_case(candidate) => {}
                (None, None) => {}
                _ => continue,
            }
        }
        let candidate_time = quota.updated_at;
        let better = match (best_time, candidate_time) {
            (None, Some(_)) => true,
            (Some(best), Some(candidate)) => candidate > best,
            _ => false,
        };
        if best.is_none() || better {
            best_time = candidate_time;
            best = Some(quota);
        }
    }
    if let Some(quota) = best {
        let target = update.get_or_insert_with(SessionUpdate::default);
        target.quota = Some(quota);
    }
}

fn build_update(lines: &[String]) -> Option<SessionUpdate> {
    let observation = lines.iter().rev().find_map(|line| parse_line(line));
    let session_name = lines.iter().rev().find_map(|line| parse_ai_title(line));
    let mut metrics = lines.iter().rev().find_map(|line| parse_metrics_line(line));
    if let Some(metrics) = metrics.as_mut() {
        if session_name.is_some() {
            metrics.session_name = session_name;
            metrics.session_name_source = MetricsSource::SessionFile;
        }
    } else if session_name.is_some() {
        metrics = Some(AgentMetrics {
            provider: Some("Claude".to_string()),
            api_provider: Some("Anthropic".to_string()),
            model: None,
            session_name,
            session_name_source: MetricsSource::SessionFile,
            context: None,
            context_limit: None,
            tokens: Default::default(),
            source: MetricsSource::SessionFile,
            updated_at: None,
        });
    }
    if observation.is_none() && metrics.is_none() {
        return None;
    }
    Some(SessionUpdate {
        observation,
        metrics,
        quota: None,
    })
}

fn parse_ai_title(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str)? != "ai-title" {
        return None;
    }
    value
        .get("aiTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
}

pub fn parse_metrics_line(line: &str) -> Option<AgentMetrics> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if value.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let message = value.get("message")?;
    let model = message.get("model")?.as_str()?;
    if model == "<synthetic>" {
        return None;
    }
    let usage = message.get("usage")?;
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_create = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let context_used = input + cache_create + cache_read;
    let context = default_context_limit(model)
        .filter(|limit| *limit > 0)
        .map(|limit| ContextUsage {
            used: context_used,
            limit,
        });
    let context_limit = context.map(|context| context.limit);
    Some(AgentMetrics {
        provider: Some("Claude".to_string()),
        api_provider: Some("Anthropic".to_string()),
        model: Some(model.to_string()),
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context,
        context_limit,
        tokens: TokenUsage {
            input: Some(input),
            output: Some(output),
            cached: Some(cache_create + cache_read),
            total: Some(context_used + output),
        },
        source: MetricsSource::SessionFile,
        updated_at: None,
    })
}

fn sidecar_path(watch: &TranscriptWatch) -> Option<PathBuf> {
    let session_id = watch.path.file_stem()?.to_str()?;
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join("Perch")
            .join("agent-status")
            .join(format!("claude-{session_id}.json")),
    )
}

fn merge_sidecar(watch: &TranscriptWatch, update: &mut Option<SessionUpdate>) {
    let Some(path) = sidecar_path(watch) else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(mut parsed) = parse_status_json(&value, MetricsSource::StatusFile) else {
        return;
    };
    let modified = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok();
    if let Some(metrics) = parsed.metrics.as_mut() {
        if metrics.updated_at.is_none() {
            metrics.updated_at = modified;
        }
    }
    if let Some(quota) = parsed.quota.as_mut() {
        if quota.updated_at.is_none() {
            quota.updated_at = modified;
        }
    }
    let update = update.get_or_insert_with(SessionUpdate::default);
    if let Some(overlay) = parsed.metrics {
        if let Some(metrics) = update.metrics.as_mut() {
            if overlay.provider.is_some() {
                metrics.provider = overlay.provider;
            }
            if overlay.api_provider.is_some() {
                metrics.api_provider = overlay.api_provider;
            }
            if overlay.model.is_some() {
                metrics.model = overlay.model;
            }
            if overlay.session_name.is_some() {
                metrics.session_name = overlay.session_name;
                metrics.session_name_source = overlay.session_name_source;
            }
            if overlay.context.is_some() {
                metrics.context = overlay.context;
            }
            if overlay.context_limit.is_some() {
                metrics.context_limit = overlay.context_limit;
            }
            if overlay.tokens.total.is_some() {
                metrics.tokens = overlay.tokens;
            }
            if overlay.updated_at.is_some() {
                metrics.updated_at = overlay.updated_at;
            }
        } else {
            update.metrics = Some(overlay);
        }
    }
    if let Some(quota) = parsed.quota {
        update.quota = Some(quota);
    }
}

pub fn parse_line(line: &str) -> Option<Observation> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    match value.get("type")?.as_str()? {
        "assistant" => parse_assistant(&value),
        "user" => parse_user(&value),
        _ => None,
    }
}

fn parse_assistant(value: &Value) -> Option<Observation> {
    let message = value.get("message")?;
    let content = message.get("content")?;
    let stop_reason = message.get("stop_reason").and_then(Value::as_str);
    let summary = summarize_content(content);

    let waiting = summary.tool_name.is_none()
        && matches!(stop_reason, Some("end_turn") | Some("stop_sequence"));
    let state = if waiting {
        SessionState::WaitingInput
    } else {
        SessionState::Running
    };

    let activity_summary = if let Some(name) = &summary.tool_name {
        match &summary.tool_detail {
            Some(detail) if !detail.is_empty() => format!("{name}: {detail}"),
            _ => name.clone(),
        }
    } else {
        summary
            .text
            .unwrap_or_else(|| "Claude 正在处理".to_string())
    };

    Some(Observation {
        state,
        activity: Activity {
            summary: if summary.tool_name.is_some() {
                one_line_full(&activity_summary)
            } else {
                one_line(&activity_summary, 80)
            },
            tool: summary.tool_name,
            last_at: None,
        },
        confidence: if waiting { 85 } else { 65 },
        evidence: format!("claude:assistant:{}", stop_reason.unwrap_or("streaming")),
    })
}

fn parse_user(value: &Value) -> Option<Observation> {
    let message = value.get("message")?;
    let content = message.get("content")?;
    let summary = summarize_content(content);
    let text = if summary.tool_result {
        "工具结果".to_string()
    } else {
        summary.text.unwrap_or_else(|| "用户输入".to_string())
    };
    Some(Observation {
        state: SessionState::Running,
        activity: Activity {
            summary: one_line(&text, 80),
            tool: None,
            last_at: None,
        },
        confidence: 50,
        evidence: "claude:user".to_string(),
    })
}

#[derive(Default)]
struct ContentSummary {
    text: Option<String>,
    tool_name: Option<String>,
    tool_detail: Option<String>,
    tool_result: bool,
}

fn summarize_content(content: &Value) -> ContentSummary {
    let mut summary = ContentSummary::default();
    match content {
        Value::String(text) => {
            summary.text = Some(text.clone());
        }
        Value::Array(items) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if summary.text.is_none() {
                            summary.text =
                                item.get("text").and_then(Value::as_str).map(str::to_string);
                        }
                    }
                    Some("tool_use") => {
                        if summary.tool_name.is_none() {
                            summary.tool_name =
                                item.get("name").and_then(Value::as_str).map(str::to_string);
                            summary.tool_detail = item.get("input").and_then(|input| {
                                input
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .or_else(|| input.get("file_path").and_then(Value::as_str))
                                    .or_else(|| input.get("path").and_then(Value::as_str))
                                    .map(str::to_string)
                            });
                        }
                    }
                    Some("tool_result") => {
                        summary.tool_result = true;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_turn_means_waiting_for_input() {
        let line = r#"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Implemented the fix."}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::WaitingInput);
        assert_eq!(observation.activity.summary, "Implemented the fix.");
    }

    #[test]
    fn tool_use_means_running() {
        let line = r#"{"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::Running);
        assert_eq!(observation.activity.tool.as_deref(), Some("Bash"));
        assert!(observation.activity.summary.contains("cargo test"));
    }

    #[test]
    fn tool_use_keeps_full_command_for_history() {
        let command = "echo ".to_string() + &"x".repeat(120);
        let line = serde_json::json!({
            "type": "assistant",
            "message": {
                "stop_reason": "tool_use",
                "content": [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]
            }
        })
        .to_string();
        let observation = parse_line(&line).unwrap();
        assert!(observation.activity.summary.contains(&command));
    }

    #[test]
    fn tool_result_keeps_running() {
        let line =
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::Running);
        assert_eq!(observation.activity.summary, "工具结果");
    }

    #[test]
    fn skips_sidechains() {
        let line = r#"{"type":"assistant","isSidechain":true,"message":{"stop_reason":"end_turn","content":[]}}"#;
        assert!(parse_line(line).is_none());
    }

    #[test]
    fn ai_title_becomes_session_name() {
        let lines =
            vec![r#"{"type":"ai-title","sessionId":"s1","aiTitle":"修复登录页"}"#.to_string()];
        let update = build_update(&lines).unwrap();
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.session_name.as_deref(), Some("修复登录页"));
        assert_eq!(metrics.session_name_source, MetricsSource::SessionFile);
    }

    #[test]
    fn reads_real_ai_title_when_configured() {
        let Ok(path) = std::env::var("PERCH_CLAUDE_SESSION") else {
            return;
        };
        let mut update = None;
        merge_header(std::path::Path::new(&path), &mut update);
        let name = update
            .and_then(|update| update.metrics)
            .and_then(|metrics| metrics.session_name);
        assert!(name.is_some(), "no ai-title in {path}");
        eprintln!("claude name: {name:?}");
    }

    #[test]
    fn usage_yields_context_metrics() {
        let line = r#"{"type":"assistant","message":{"model":"claude-sonnet-4-5","stop_reason":"end_turn","content":[],"usage":{"input_tokens":1000,"cache_creation_input_tokens":200,"cache_read_input_tokens":800,"output_tokens":50}}}"#;
        let metrics = parse_metrics_line(line).unwrap();
        let context = metrics.context.unwrap();
        assert_eq!(context.used, 2000);
        assert_eq!(context.limit, 200_000);
        assert!((context.percent() - 1.0).abs() < 0.01);
        assert_eq!(metrics.tokens.input, Some(1000));
    }
}
