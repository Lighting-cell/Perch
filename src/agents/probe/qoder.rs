use super::{
    attach_file, matching_project_dirs, one_line, one_line_full, read_header_lines,
    recent_in_project_dirs, tail_lines, ProbeAttach, LATEST_SCAN_BYTES,
};
use crate::agents::transcript::{home_dir, TranscriptWatch};
use crate::agents::{Observation, SessionUpdate};
use crate::metrics::{AgentMetrics, ContextUsage, MetricsSource, TokenUsage};
use crate::session::{Activity, SessionState};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn candidates(since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let roots = [
        home.join(".qoder").join("projects"),
        home.join(".qoder-cn").join("projects"),
    ];
    let dirs: Vec<PathBuf> = roots
        .iter()
        .flat_map(|root| matching_project_dirs(root, cwd))
        .collect();
    recent_in_project_dirs(&dirs, since, 1)
}

pub fn attach_path(path: &Path) -> Option<ProbeAttach> {
    let is_cn = is_cn_path(path);
    let mut attached = attach_file(path.to_path_buf(), move |lines| build_update(lines, is_cn))?;
    if let Some(tail_update) = build_update(&tail_lines(path, LATEST_SCAN_BYTES), is_cn) {
        attached.update = Some(tail_update);
    }
    merge_header(&attached.watch.path, is_cn, &mut attached.update);
    merge_log_usage(&attached.watch.path, &mut attached.update);
    Some(attached)
}

pub(crate) fn is_cn_path(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == ".qoder-cn")
}

pub fn poll(watch: &mut TranscriptWatch) -> Option<SessionUpdate> {
    let lines = watch.read_new_lines().unwrap_or_default();
    let is_cn = is_cn_path(&watch.path);
    let mut holder = if lines.is_empty() {
        None
    } else {
        build_update(&lines, is_cn)
    };
    let waiting = holder
        .as_ref()
        .and_then(|update| update.observation.as_ref())
        .is_some_and(|observation| observation.state == SessionState::WaitingInput);
    if waiting || lines.is_empty() {
        merge_log_usage(&watch.path, &mut holder);
    }
    let mut update = holder?;
    if let Some(observation) = update.observation.as_mut() {
        observation.activity.last_at = Some(watch.last_modified);
    }
    if let Some(metrics) = update.metrics.as_mut() {
        if metrics.updated_at.is_none() {
            metrics.updated_at = Some(watch.last_modified);
        }
    }
    Some(update)
}

fn build_update(lines: &[String], is_cn: bool) -> Option<SessionUpdate> {
    let observation = lines.iter().rev().find_map(|line| parse_line(line));
    let context_limit = lines
        .iter()
        .rev()
        .find_map(|line| parse_context_limit(line));
    let session_name = lines.iter().rev().find_map(|line| parse_ai_title(line));
    let compaction = lines.iter().rev().find_map(|line| parse_compaction(line));
    let api_provider = Some(if is_cn { "Qoder CN" } else { "Qoder" }.to_string());
    let mut metrics = lines.iter().rev().find_map(|line| parse_metrics_line(line));
    if let Some(metrics) = metrics.as_mut() {
        metrics.api_provider = api_provider.clone();
        if metrics.context_limit.is_none() {
            metrics.context_limit = context_limit;
        }
        if metrics.context.is_none() {
            metrics.context = compaction;
        }
        if let Some(context) = metrics.context {
            metrics.context_limit = Some(context.limit);
        }
        if session_name.is_some() {
            metrics.session_name = session_name;
            metrics.session_name_source = MetricsSource::SessionFile;
        }
    } else if context_limit.is_some() || compaction.is_some() || session_name.is_some() {
        metrics = Some(AgentMetrics {
            provider: Some("Qoder".to_string()),
            api_provider,
            model: None,
            session_name,
            session_name_source: MetricsSource::SessionFile,
            context: compaction,
            context_limit: compaction.map(|context| context.limit).or(context_limit),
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

fn merge_log_usage(path: &Path, update: &mut Option<SessionUpdate>) {
    let Some(metrics) = log_usage_metrics(path) else {
        return;
    };
    let update = update.get_or_insert_with(SessionUpdate::default);
    let target = update.metrics.get_or_insert_with(|| AgentMetrics {
        provider: Some("Qoder".to_string()),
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
    target.tokens = metrics.tokens;
}

fn log_usage_metrics(path: &Path) -> Option<AgentMetrics> {
    let marker = if is_cn_path(path) {
        ".qoder-cn"
    } else {
        ".qoder"
    };
    let home = home_dir()?;
    let project = path.parent()?.file_name()?;
    let session = path.file_stem()?;
    let dir = home
        .join(marker)
        .join("logs")
        .join("sessions")
        .join(project)
        .join(session)
        .join("segments");
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path();
        if candidate.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if newest.as_ref().is_none_or(|(best, _)| modified > *best) {
            newest = Some((modified, candidate));
        }
    }
    let (_, file_path) = newest?;
    let mut file = std::fs::File::open(file_path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(256 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let text = String::from_utf8_lossy(&tail);
    text.lines().rev().find_map(parse_log_token_line)
}

fn parse_log_token_line(line: &str) -> Option<AgentMetrics> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str)? != "turn.finished" {
        return None;
    }
    let data = value.get("data")?;
    let number = |key: &str| data.get(key).and_then(Value::as_u64).unwrap_or(0);
    let input = number("input_tokens");
    let output = number("output_tokens");
    let cache_read = number("cache_read_input_tokens");
    let cache_create = number("cache_creation_input_tokens");
    if input == 0 && output == 0 && cache_read == 0 && cache_create == 0 {
        return None;
    }
    Some(AgentMetrics {
        provider: Some("Qoder".to_string()),
        api_provider: None,
        model: None,
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: None,
        context_limit: None,
        tokens: TokenUsage {
            input: Some(input),
            output: Some(output),
            cached: Some(cache_read + cache_create),
            total: Some(input + output + cache_read + cache_create),
        },
        source: MetricsSource::SessionFile,
        updated_at: None,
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

fn parse_compaction(line: &str) -> Option<ContextUsage> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str)? != "system"
        || value.get("subtype").and_then(Value::as_str)? != "compact_boundary"
    {
        return None;
    }
    let number = |key: &str| {
        value.get(key).and_then(Value::as_u64).or_else(|| {
            value
                .get("payload")
                .and_then(|payload| payload.get(key))
                .and_then(Value::as_u64)
        })
    };
    let used = number("input_tokens").or_else(|| number("preTokens"))?;
    let ratio = value
        .get("context_usage_ratio")
        .and_then(Value::as_f64)
        .or_else(|| {
            value
                .get("payload")
                .and_then(|payload| payload.get("context_usage_ratio"))
                .and_then(Value::as_f64)
        })
        .filter(|ratio| *ratio > 0.0)?;
    let limit = (used as f64 / ratio).round() as u64;
    if limit == 0 {
        return None;
    }
    Some(ContextUsage {
        used: used.min(limit),
        limit,
    })
}

fn parse_context_limit(line: &str) -> Option<u64> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str)? != "runtime-config" {
        return None;
    }
    value
        .get("contextWindow")
        .and_then(Value::as_u64)
        .filter(|limit| *limit > 0)
}

fn merge_header(path: &Path, is_cn: bool, update: &mut Option<SessionUpdate>) {
    let header = read_header_lines(path, 256 * 1024);
    let Some(header_update) = build_update(&header, is_cn) else {
        return;
    };
    let Some(header_metrics) = header_update.metrics else {
        return;
    };
    match update {
        Some(update) => match update.metrics.as_mut() {
            Some(metrics) => {
                if metrics.api_provider.is_none() {
                    metrics.api_provider = header_metrics.api_provider;
                }
                if metrics.model.is_none() {
                    metrics.model = header_metrics.model;
                }
                if metrics.session_name.is_none() {
                    metrics.session_name = header_metrics.session_name;
                    metrics.session_name_source = header_metrics.session_name_source;
                }
                if metrics.context_limit.is_none() {
                    metrics.context_limit = header_metrics.context_limit;
                }
            }
            None => update.metrics = Some(header_metrics),
        },
        None => {
            *update = Some(SessionUpdate {
                observation: None,
                metrics: Some(header_metrics),
                quota: None,
            });
        }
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
    let text = if let Some(name) = &summary.tool_name {
        match &summary.tool_detail {
            Some(detail) if !detail.is_empty() => format!("{name}: {detail}"),
            _ => name.clone(),
        }
    } else {
        summary.text.unwrap_or_else(|| "Qoder 正在处理".to_string())
    };

    Some(Observation {
        state,
        activity: Activity {
            summary: if summary.tool_name.is_some() {
                one_line_full(&text)
            } else {
                one_line(&text, 80)
            },
            tool: summary.tool_name,
            last_at: None,
        },
        confidence: if waiting { 80 } else { 60 },
        evidence: format!("qoder:assistant:{}", stop_reason.unwrap_or("streaming")),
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
        evidence: "qoder:user".to_string(),
    })
}

pub fn parse_metrics_line(line: &str) -> Option<AgentMetrics> {
    let value: Value = serde_json::from_str(line).ok()?;
    let record_type = value.get("type")?.as_str()?;
    let (model, context_limit) = match record_type {
        "assistant" => (
            value
                .get("message")
                .and_then(|message| message.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string),
            None,
        ),
        "runtime-config" => (
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            value
                .get("contextWindow")
                .and_then(Value::as_u64)
                .filter(|limit| *limit > 0),
        ),
        _ => return None,
    };
    if model.is_none() && context_limit.is_none() {
        return None;
    }
    Some(AgentMetrics {
        provider: Some("Qoder".to_string()),
        api_provider: None,
        model,
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: None,
        context_limit,
        tokens: Default::default(),
        source: MetricsSource::SessionFile,
        updated_at: None,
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
        Value::String(text) => summary.text = Some(text.clone()),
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
                    Some("tool_result") => summary.tool_result = true,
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
    fn end_turn_waits_for_input() {
        let line = r#"{"type":"assistant","message":{"model":"deepseek/deepseek-flash-pg","stop_reason":"end_turn","content":[{"type":"text","text":"Done"}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::WaitingInput);
    }

    #[test]
    fn tool_use_is_running() {
        let line = r#"{"type":"assistant","message":{"model":"deepseek/deepseek-flash-pg","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#;
        let observation = parse_line(line).unwrap();
        assert_eq!(observation.state, SessionState::Running);
        assert_eq!(observation.activity.tool.as_deref(), Some("Bash"));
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
    fn assistant_carries_model() {
        let line = r#"{"type":"assistant","message":{"model":"deepseek/deepseek-flash-pg","stop_reason":"end_turn","content":[]}}"#;
        let metrics = parse_metrics_line(line).unwrap();
        assert_eq!(metrics.provider.as_deref(), Some("Qoder"));
        assert_eq!(metrics.model.as_deref(), Some("deepseek/deepseek-flash-pg"));
    }

    #[test]
    fn compaction_boundary_yields_context_usage() {
        let line = r#"{"type":"system","subtype":"compact_boundary","input_tokens":931717,"output_tokens":9975,"context_usage_ratio":0.931717}"#;
        let context = parse_compaction(line).unwrap();
        assert_eq!(context.used, 931_717);
        assert_eq!(context.limit, 1_000_000);
    }

    #[test]
    fn parses_qoder_log_turn_tokens() {
        let line = r#"{"type":"turn.finished","data":{"reason":"end_turn","input_tokens":1000,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":10}}"#;
        let metrics = parse_log_token_line(line).unwrap();
        assert_eq!(metrics.tokens.input, Some(1000));
        assert_eq!(metrics.tokens.output, Some(50));
        assert_eq!(metrics.tokens.cached, Some(210));
        assert_eq!(metrics.tokens.total, Some(1260));
        assert!(parse_log_token_line(
            r#"{"type":"turn.finished","data":{"input_tokens":0,"output_tokens":0}}"#
        )
        .is_none());
    }

    #[test]
    fn ai_title_becomes_session_name() {
        let lines = vec![
            r#"{"type":"runtime-config","model":"deepseek/deepseek-flash-pg","contextWindow":1000000}"#
                .to_string(),
            r#"{"type":"ai-title","sessionId":"s1","aiTitle":"修复登录页"}"#.to_string(),
        ];
        let update = build_update(&lines, true).unwrap();
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.session_name.as_deref(), Some("修复登录页"));
        assert_eq!(metrics.context_limit, Some(1_000_000));
    }

    #[test]
    fn runtime_config_carries_context_limit_and_survives_newer_assistant_line() {
        let lines = vec![
            r#"{"type":"runtime-config","model":"deepseek/deepseek-flash-pg","contextWindow":1000000}"#
                .to_string(),
            r#"{"type":"assistant","message":{"model":"deepseek/deepseek-flash-pg","stop_reason":"end_turn","content":[]}}"#
                .to_string(),
        ];
        let update = build_update(&lines, true).unwrap();
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.api_provider.as_deref(), Some("Qoder CN"));
        assert_eq!(metrics.context_limit, Some(1_000_000));
        assert!(metrics.context.is_none());
    }
}
