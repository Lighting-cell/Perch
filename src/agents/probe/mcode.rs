use super::{attach_file, one_line, read_header_lines, tail_lines, ProbeAttach, LATEST_SCAN_BYTES};
use crate::agents::process::normalize_cwd;
use crate::agents::transcript::{home_dir, TranscriptWatch};
use crate::agents::{Observation, SessionUpdate};
use crate::metrics::{AgentMetrics, ContextUsage, MetricsSource, TokenUsage};
use crate::session::{Activity, SessionState};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DEFAULT_CONTEXT_LIMIT: u64 = 400_000;

pub fn candidates(since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = home_dir().map(|home| home.join(".minimax").join("v2").join("sessions"))
    else {
        return Vec::new();
    };
    let since = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);
    let cwd = normalize_cwd(cwd);
    let cwd_text = cwd.to_string_lossy().into_owned();
    collect_messages(&root, since)
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| {
            session_cwd(path)
                .map(|path_cwd| path_cwd.to_string_lossy().eq_ignore_ascii_case(&cwd_text))
                .unwrap_or(false)
        })
        .collect()
}

pub fn attach_path(path: &Path) -> Option<ProbeAttach> {
    let mut attached = attach_file(path.to_path_buf(), build_update)?;
    if let Some(tail_update) = build_update(&tail_lines(path, LATEST_SCAN_BYTES)) {
        attached.update = Some(tail_update);
    }
    merge_header(&attached.watch.path, &mut attached.update);
    Some(attached)
}

fn merge_header(path: &Path, update: &mut Option<SessionUpdate>) {
    let header = read_header_lines(path, 256 * 1024);
    let Some(name) = parse_session_name(&header) else {
        return;
    };
    let update = update.get_or_insert_with(SessionUpdate::default);
    let metrics = update.metrics.get_or_insert_with(|| AgentMetrics {
        provider: Some("MiniMax Code".to_string()),
        api_provider: Some("MiniMax".to_string()),
        model: None,
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: None,
        context_limit: None,
        tokens: Default::default(),
        source: MetricsSource::SessionFile,
        updated_at: None,
    });
    if metrics.session_name.is_none() {
        metrics.session_name = Some(name);
        metrics.session_name_source = MetricsSource::SessionFile;
    }
}

pub fn poll(watch: &mut TranscriptWatch) -> Option<SessionUpdate> {
    let lines = watch.read_new_lines().unwrap_or_default();
    let mut update = build_update(&lines)?;
    if let Some(metrics) = update.metrics.as_mut() {
        metrics.updated_at = Some(watch.last_modified);
    }
    Some(update)
}

fn build_update(lines: &[String]) -> Option<SessionUpdate> {
    let observation = lines.iter().rev().find_map(|line| parse_observation(line));
    let session_name = parse_session_name(lines);
    let metrics = lines
        .iter()
        .rev()
        .find_map(|line| parse_metrics_line(line))
        .map(|mut metrics| {
            if metrics.session_name.is_none() {
                metrics.session_name = session_name.clone();
                if metrics.session_name.is_some() {
                    metrics.session_name_source = MetricsSource::SessionFile;
                }
            }
            metrics
        })
        .or_else(|| {
            session_name.map(|name| AgentMetrics {
                provider: Some("MiniMax Code".to_string()),
                api_provider: Some("MiniMax".to_string()),
                model: None,
                session_name: Some(name),
                session_name_source: MetricsSource::SessionFile,
                context: None,
                context_limit: None,
                tokens: Default::default(),
                source: MetricsSource::SessionFile,
                updated_at: None,
            })
        });
    if observation.is_none() && metrics.is_none() {
        return None;
    }
    Some(SessionUpdate {
        observation,
        metrics,
        quota: None,
    })
}

fn parse_session_name(lines: &[String]) -> Option<String> {
    for line in lines {
        let value: Value = serde_json::from_str(line).ok()?;
        let message = value.get("message")?;
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = message.get("content")?;
        let text = match content {
            Value::String(text) => Some(text.as_str()),
            Value::Array(items) => items.iter().find_map(|item| {
                (item.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| item.get("text").and_then(Value::as_str))
                    .flatten()
            }),
            _ => None,
        }?;
        if let Some(title) = extract_prompt_title(text) {
            return Some(title);
        }
    }
    None
}

fn extract_prompt_title(text: &str) -> Option<String> {
    let tail = match text.rfind("</system-reminder>") {
        Some(index) => &text[index + "</system-reminder>".len()..],
        None => text,
    };
    let line = tail.lines().map(str::trim).find(|line| !line.is_empty())?;
    let compact = one_line(line, 40);
    (!compact.is_empty()).then_some(compact)
}

fn session_cwd(path: &Path) -> Option<PathBuf> {
    let llm_call = path.parent()?.join("llm-call.json");
    let raw = std::fs::read_to_string(llm_call).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let prompt = value.get("systemPrompt")?.as_str()?;
    cwd_from_system_prompt(prompt)
}

fn cwd_from_system_prompt(prompt: &str) -> Option<PathBuf> {
    for line in prompt.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("- Primary working directory:") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(normalize_cwd(Path::new(value)));
            }
        }
    }
    None
}

fn parse_observation(line: &str) -> Option<Observation> {
    let value: Value = serde_json::from_str(line).ok()?;
    let message = value.get("message")?;
    let role = message.get("role").and_then(Value::as_str)?;
    let (state, summary) = match role {
        "user" => (SessionState::Running, "用户输入"),
        "assistant" => {
            let stop = message.get("stopReason").and_then(Value::as_str);
            let waiting = matches!(
                stop,
                Some("end_turn" | "stop" | "completed" | "stop_sequence")
            );
            if waiting {
                (SessionState::WaitingInput, "回复完成")
            } else {
                (SessionState::Running, "Agent 正在处理")
            }
        }
        _ => return None,
    };
    Some(Observation {
        state,
        activity: Activity {
            summary: summary.to_string(),
            tool: None,
            last_at: None,
        },
        confidence: 70,
        evidence: "mcode:message".to_string(),
    })
}

pub fn parse_metrics_line(line: &str) -> Option<AgentMetrics> {
    let value: Value = serde_json::from_str(line).ok()?;
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str)? != "assistant" {
        return None;
    }
    let usage = message.get("usage")?;
    let model = message.get("model").and_then(Value::as_str);
    let input = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
    let cache_write = usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
    let total = usage
        .get("totalTokens")
        .and_then(Value::as_u64)
        .unwrap_or(input + cache_read + cache_write + output);
    let context_used = input + cache_read + cache_write;
    let limit = context_limit(model);
    Some(AgentMetrics {
        provider: Some("MiniMax Code".to_string()),
        api_provider: Some("MiniMax".to_string()),
        model: model.map(str::to_string),
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context: Some(ContextUsage {
            used: context_used.min(limit),
            limit,
        }),
        context_limit: Some(limit),
        tokens: TokenUsage {
            input: Some(input),
            output: Some(output),
            cached: Some(cache_read + cache_write),
            total: Some(total),
        },
        source: MetricsSource::SessionFile,
        updated_at: None,
    })
}

fn context_limit(model: Option<&str>) -> u64 {
    let Some(home) = home_dir() else {
        return DEFAULT_CONTEXT_LIMIT;
    };
    let Ok(config) = std::fs::read_to_string(home.join(".minimax").join("config.yaml")) else {
        return DEFAULT_CONTEXT_LIMIT;
    };
    context_limit_from_yaml(&config, model).unwrap_or(DEFAULT_CONTEXT_LIMIT)
}

fn context_limit_from_yaml(config: &str, model: Option<&str>) -> Option<u64> {
    if let Some(model) = model {
        if let Some(limit) = model_context_limit(config, model) {
            return Some(limit);
        }
    }
    config.lines().find_map(|line| {
        line.trim()
            .strip_prefix("defaultModelContextWindow:")
            .and_then(|value| value.trim().parse().ok())
    })
}

fn model_context_limit(config: &str, model: &str) -> Option<u64> {
    let lines: Vec<_> = config.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        if !line.contains(model) {
            continue;
        }
        for next in lines.iter().skip(index + 1).take(12) {
            let next = next.trim();
            if let Some(value) = next.strip_prefix("context:") {
                if let Ok(limit) = value.trim().parse() {
                    return Some(limit);
                }
            }
        }
    }
    None
}

fn collect_messages(root: &Path, since: SystemTime) -> Vec<(SystemTime, PathBuf)> {
    let since = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);
    let mut found = Vec::new();
    visit_messages(root, since, 5, &mut found);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found
}

fn visit_messages(
    dir: &Path,
    since: SystemTime,
    depth: usize,
    found: &mut Vec<(SystemTime, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                visit_messages(&path, since, depth - 1, found);
            }
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()) != Some("messages.jsonl") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if modified < since {
            continue;
        }
        found.push((modified, path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimax_usage() {
        let line = r#"{"message_id":"m","turn_id":"t","message":{"role":"assistant","model":"MiniMax-M4","usage":{"input":18329,"output":132,"cacheRead":3292,"cacheWrite":0,"totalTokens":21753}}}"#;
        let metrics = parse_metrics_line(line).unwrap();
        assert_eq!(metrics.model.as_deref(), Some("MiniMax-M4"));
        let context = metrics.context.unwrap();
        assert_eq!(context.used, 21_621);
        assert_eq!(context.limit, DEFAULT_CONTEXT_LIMIT);
        assert_eq!(metrics.tokens.total, Some(21_753));
    }

    #[test]
    fn completion_sets_waiting_state() {
        let line = r#"{"message":{"role":"assistant","model":"MiniMax-M4","stopReason":"end_turn","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2}}}"#;
        let update = build_update(&[line.to_string()]).unwrap();
        assert_eq!(
            update.observation.unwrap().state,
            SessionState::WaitingInput
        );
    }

    #[test]
    fn reads_default_context_window() {
        let yaml = "provider:\n  models:\n    MiniMax-M4:\n      limit:\n        context: 400000\ndefaultModelContextWindow: 400000\n";
        assert_eq!(
            context_limit_from_yaml(yaml, Some("MiniMax-M4")),
            Some(400_000)
        );
    }

    #[test]
    fn extracts_cwd_and_title_from_session_files() {
        let prompt = "system\n\n# Environment\nSession environment details:\n- Primary working directory: D:\\demo\\projects\\Perch\n- Platform: win32";
        assert_eq!(
            cwd_from_system_prompt(prompt),
            Some(PathBuf::from(r"D:\demo\projects\Perch"))
        );
        let line = r#"{"message":{"role":"user","content":[{"type":"text","text":"PTC is enabled.\n<system-reminder>noise</system-reminder>\n\n修复登录页"}]}}"#;
        let update = build_update(&[line.to_string()]).unwrap();
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.session_name.as_deref(), Some("修复登录页"));
    }

    #[test]
    fn matches_real_mcode_cwd_when_configured() {
        let (Ok(root), Ok(cwd)) = (
            std::env::var("PERCH_MCODE_ROOT"),
            std::env::var("PERCH_MCODE_CWD"),
        ) else {
            return;
        };
        let path = collect_messages(Path::new(&root), SystemTime::UNIX_EPOCH)
            .into_iter()
            .next()
            .map(|(_, path)| path)
            .unwrap();
        let found = session_cwd(&path).expect("no mcode cwd");
        assert!(found.to_string_lossy().eq_ignore_ascii_case(&cwd));
        eprintln!("mcode cwd: {}", found.display());
    }

    #[test]
    fn finds_real_mcode_usage_when_configured() {
        let Ok(root) = std::env::var("PERCH_MCODE_ROOT") else {
            return;
        };
        let path = collect_messages(Path::new(&root), SystemTime::UNIX_EPOCH)
            .into_iter()
            .next()
            .map(|(_, path)| path)
            .unwrap();
        let (_, lines) = TranscriptWatch::attach(path).unwrap();
        assert!(lines.iter().any(|line| parse_metrics_line(line).is_some()));
    }
}
