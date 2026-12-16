use super::{attach_file, one_line, tail_lines, ProbeAttach, LATEST_SCAN_BYTES};
use crate::agents::transcript::{home_dir, TranscriptWatch};
use crate::agents::{Observation, SessionUpdate};
use crate::metrics::{AgentMetrics, ContextUsage, MetricsSource, TokenUsage};
use crate::session::{Activity, SessionState};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_CONTEXT_LIMIT: u64 = 256_000;

#[derive(Deserialize)]
struct KimiState {
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    title: String,
    #[serde(default, rename = "updatedAt")]
    updated_at: u64,
}

struct KimiSession {
    cwd: String,
    updated_at: u64,
    modified: SystemTime,
    wire: PathBuf,
}

pub fn candidates(since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = home_dir().map(|home| home.join(".kimi-code").join("sessions")) else {
        return Vec::new();
    };
    find_candidates(&root, since, cwd)
}

fn find_candidates(root: &Path, since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    let mut sessions = Vec::new();
    collect_sessions(root, 3, &mut sessions);
    let cwd = cwd
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let cwd = cwd.trim_end_matches(['\\', '/']);
    let since = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);
    let since_ms = since
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let mut matched: Vec<KimiSession> = sessions
        .into_iter()
        .filter(|session| {
            normalize_path(&session.cwd).eq_ignore_ascii_case(cwd)
                && (session.modified >= since || session.updated_at >= since_ms)
        })
        .collect();
    matched.sort_by_key(|session| std::cmp::Reverse((session.updated_at, session.modified)));
    matched.into_iter().map(|session| session.wire).collect()
}

fn collect_sessions(dir: &Path, depth: usize, out: &mut Vec<KimiSession>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_sessions(&path, depth - 1, out);
            continue;
        }
        if path.file_name().and_then(|name| name.to_str()) != Some("state.json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(state) = serde_json::from_str::<KimiState>(&raw) else {
            continue;
        };
        let Some(session_dir) = path.parent() else {
            continue;
        };
        let wire = session_dir.join("agents").join("main").join("wire.jsonl");
        let Ok(metadata) = std::fs::metadata(&wire) else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        out.push(KimiSession {
            cwd: state.cwd,
            updated_at: state.updated_at,
            modified,
            wire,
        });
    }
}

pub fn attach_path(path: &Path) -> Option<ProbeAttach> {
    let mut attached = attach_file(path.to_path_buf(), build_update)?;
    if let Some(tail_update) = build_update(&tail_lines(path, LATEST_SCAN_BYTES)) {
        attached.update = Some(tail_update);
    }
    apply_state(&attached.watch.path, &mut attached.update);
    Some(attached)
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
        metrics.updated_at = Some(watch.last_modified);
    }
    apply_state(&watch.path, &mut update);
    update.filter(|update| {
        update.observation.is_some() || update.metrics.is_some() || update.quota.is_some()
    })
}

fn build_update(lines: &[String]) -> Option<SessionUpdate> {
    let observation = lines.iter().rev().find_map(|line| parse_observation(line));
    let metrics = parse_metrics(lines);
    if observation.is_none() && metrics.is_none() {
        return None;
    }
    Some(SessionUpdate {
        observation,
        metrics,
        quota: None,
    })
}

fn parse_observation(line: &str) -> Option<Observation> {
    let value: Value = serde_json::from_str(line).ok()?;
    let kind = value.get("type")?.as_str()?;
    let (state, summary, tool, evidence) = match kind {
        "turn.prompt" => (
            SessionState::Running,
            "用户输入".to_string(),
            None,
            "kimi:turn.prompt".to_string(),
        ),
        "turn.ended" => {
            let reason = value.get("reason").and_then(Value::as_str).unwrap_or("");
            let waiting = matches!(
                reason,
                "completed" | "end_turn" | "stop" | "cancelled" | "canceled" | "interrupted"
            );
            (
                if waiting {
                    SessionState::WaitingInput
                } else {
                    SessionState::Running
                },
                if waiting {
                    "回复完成".to_string()
                } else {
                    "Kimi 正在处理".to_string()
                },
                None,
                format!("kimi:turn.ended:{reason}"),
            )
        }
        "context.append_loop_event" => {
            let event = value.get("event")?;
            match event.get("type")?.as_str()? {
                "step.begin" => (
                    SessionState::Running,
                    "Kimi 正在处理".to_string(),
                    None,
                    "kimi:step.begin".to_string(),
                ),
                "step.end" => {
                    let reason = event
                        .get("finishReason")
                        .or_else(|| event.get("reason"))
                        .and_then(Value::as_str);
                    let waiting = matches!(
                        reason,
                        Some("end_turn" | "stop" | "completed" | "stop_sequence")
                    );
                    (
                        if waiting {
                            SessionState::WaitingInput
                        } else {
                            SessionState::Running
                        },
                        if waiting {
                            "回复完成".to_string()
                        } else {
                            "Kimi 正在处理".to_string()
                        },
                        None,
                        format!("kimi:step.end:{}", reason.unwrap_or("streaming")),
                    )
                }
                "content.part" => (
                    SessionState::Running,
                    "Kimi 正在输出".to_string(),
                    None,
                    "kimi:content.part".to_string(),
                ),
                _ => return None,
            }
        }
        "context.append_message" => {
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let text = message
                .get("content")
                .and_then(text_from_content)
                .unwrap_or_else(|| "用户输入".to_string());
            (
                SessionState::Running,
                one_line(&text, 80),
                None,
                "kimi:user".to_string(),
            )
        }
        _ => return None,
    };
    Some(Observation {
        state,
        activity: Activity {
            summary,
            tool,
            last_at: None,
        },
        confidence: 70,
        evidence,
    })
}

fn text_from_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => items.iter().find_map(|item| {
            (item.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| item.get("text").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
        }),
        _ => None,
    }
}

struct KimiUsage {
    input: u64,
    output: u64,
    cached: u64,
    total: u64,
    context_used: u64,
}

fn parse_usage(value: &Value) -> Option<KimiUsage> {
    let number = |key: &str| value.get(key).and_then(Value::as_u64);
    let input_other = number("inputOther")?;
    let output = number("output").unwrap_or(0);
    let cache_read = number("inputCacheRead").unwrap_or(0);
    let cache_create = number("inputCacheCreation").unwrap_or(0);
    let context_used = input_other + cache_read + cache_create;
    Some(KimiUsage {
        input: input_other + cache_create,
        output,
        cached: cache_read + cache_create,
        total: context_used + output,
        context_used,
    })
}

fn parse_metrics(lines: &[String]) -> Option<AgentMetrics> {
    let mut model = None;
    let mut usage_model = None;
    let mut alias = None;
    let mut usage = None;
    for line in lines.iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("llm.request") => {
                if model.is_none() {
                    model = value
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if alias.is_none() {
                    alias = value
                        .get("modelAlias")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            Some("profile.bind") => {
                if alias.is_none() {
                    alias = value
                        .get("modelAlias")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            Some("usage.record") => {
                if usage.is_none() {
                    usage = value.get("usage").and_then(parse_usage);
                }
                if usage_model.is_none() {
                    usage_model = value
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            Some("context.append_loop_event") if usage.is_none() => {
                let event = value.get("event");
                if event
                    .and_then(|event| event.get("type"))
                    .and_then(Value::as_str)
                    == Some("step.end")
                {
                    usage = event
                        .and_then(|event| event.get("usage"))
                        .and_then(parse_usage);
                }
            }
            _ => {}
        }
        if model.is_some() && alias.is_some() && usage.is_some() {
            break;
        }
    }
    let model = model.or(usage_model);
    if model.is_none() && alias.is_none() && usage.is_none() {
        return None;
    }
    let context_limit = context_limit(alias.as_deref(), model.as_deref());
    let context = usage.as_ref().map(|usage| ContextUsage {
        used: usage.context_used.min(context_limit),
        limit: context_limit,
    });
    let tokens = usage
        .as_ref()
        .map(|usage| TokenUsage {
            input: Some(usage.input),
            output: Some(usage.output),
            cached: Some(usage.cached),
            total: Some(usage.total),
        })
        .unwrap_or_default();
    Some(AgentMetrics {
        provider: Some("Kimi Code".to_string()),
        api_provider: None,
        model: model.or(alias),
        session_name: None,
        session_name_source: MetricsSource::Unknown,
        context,
        context_limit: Some(context_limit),
        tokens,
        source: MetricsSource::SessionFile,
        updated_at: None,
    })
}

fn context_limit(alias: Option<&str>, model: Option<&str>) -> u64 {
    let Some(home) = home_dir() else {
        return DEFAULT_CONTEXT_LIMIT;
    };
    let Ok(config) = std::fs::read_to_string(home.join(".kimi-code").join("config.toml")) else {
        return DEFAULT_CONTEXT_LIMIT;
    };
    alias
        .and_then(|alias| model_limit_from_config(&config, alias))
        .or_else(|| model.and_then(|model| model_limit_from_config(&config, model)))
        .unwrap_or(DEFAULT_CONTEXT_LIMIT)
}

fn model_limit_from_config(config: &str, key: &str) -> Option<u64> {
    let key = key.to_ascii_lowercase();
    let quoted = format!("[models.\"{key}\"]");
    let bare = format!("[models.{key}]");
    let mut in_section = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let lower = line.to_ascii_lowercase();
            in_section = lower == quoted || lower == bare;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(value) = line.strip_prefix("max_context_size") {
            let value = value.trim_start().strip_prefix('=')?.trim();
            if let Ok(limit) = value.parse::<u64>() {
                if limit > 0 {
                    return Some(limit);
                }
            }
        }
    }
    None
}

fn apply_state(wire: &Path, update: &mut Option<SessionUpdate>) {
    let Some(path) = state_path(wire) else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(state) = serde_json::from_str::<KimiState>(&raw) else {
        return;
    };
    let title = state.title.trim();
    if title.is_empty() {
        return;
    }
    let update = update.get_or_insert_with(SessionUpdate::default);
    let metrics = update.metrics.get_or_insert_with(|| AgentMetrics {
        provider: Some("Kimi Code".to_string()),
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
    metrics.session_name = Some(title.to_string());
    metrics.session_name_source = MetricsSource::SessionFile;
}

fn state_path(wire: &Path) -> Option<PathBuf> {
    let mut dir = wire.parent();
    while let Some(current) = dir {
        let candidate = current.join("state.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = current.parent();
    }
    None
}

fn normalize_path(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('/', "\\")
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_wire() -> Vec<String> {
        vec![
            r#"{"type":"profile.bind","modelAlias":"minimax/minimax-m4","profileName":"agent"}"#.to_string(),
            r#"{"type":"turn.prompt","input":"hi","origin":{"kind":"user"}}"#.to_string(),
            r#"{"type":"llm.request","provider":"openai","model":"MiniMax-M4","modelAlias":"minimax/minimax-m4"}"#.to_string(),
            r#"{"type":"usage.record","model":"minimax/minimax-m4","usage":{"inputOther":20041,"output":36,"inputCacheRead":2560,"inputCacheCreation":0}}"#.to_string(),
            r#"{"type":"context.append_loop_event","event":{"type":"step.end","finishReason":"end_turn","usage":{"inputOther":20041,"output":36,"inputCacheRead":2560,"inputCacheCreation":0}}}"#.to_string(),
            r#"{"type":"turn.ended","turnId":0,"reason":"completed","time":1797222468017}"#.to_string(),
        ]
    }

    #[test]
    fn parses_kimi_usage_model_and_completion() {
        let update = build_update(&sample_wire()).unwrap();
        assert_eq!(
            update.observation.unwrap().state,
            SessionState::WaitingInput
        );
        let metrics = update.metrics.unwrap();
        assert_eq!(metrics.provider.as_deref(), Some("Kimi Code"));
        assert_eq!(metrics.model.as_deref(), Some("MiniMax-M4"));
        let context = metrics.context.unwrap();
        assert_eq!(context.used, 22_601);
        assert!(context.limit >= 256_000);
        assert_eq!(metrics.tokens.input, Some(20_041));
        assert_eq!(metrics.tokens.output, Some(36));
        assert_eq!(metrics.tokens.total, Some(22_637));
    }

    #[test]
    fn parses_model_context_limit_from_config() {
        let config = "[models.\"minimax/minimax-m4\"]\nmodel = \"MiniMax-M4\"\nmax_context_size = 1000000\n[models.other]\nmax_context_size = 100\n";
        assert_eq!(
            model_limit_from_config(config, "minimax/minimax-m4"),
            Some(1_000_000)
        );
        assert_eq!(model_limit_from_config(config, "other"), Some(100));
        assert_eq!(model_limit_from_config(config, "missing"), None);
    }

    #[test]
    fn finds_kimi_session_by_cwd_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("wd_perch").join("session_1");
        std::fs::create_dir_all(session.join("agents").join("main")).unwrap();
        std::fs::write(
            session.join("state.json"),
            r#"{"cwd":"D:/demo/projects/Perch","title":"修复登录页","updatedAt":4102444800000}"#,
        )
        .unwrap();
        let wire = session.join("agents").join("main").join("wire.jsonl");
        std::fs::write(&wire, sample_wire().join("\n")).unwrap();
        let found = find_candidates(
            dir.path(),
            SystemTime::UNIX_EPOCH,
            Path::new(r"D:\demo\projects\Perch"),
        );
        assert_eq!(found, vec![wire.clone()]);
        let attached = attach_path(&wire).unwrap();
        let metrics = attached.update.unwrap().metrics.unwrap();
        assert_eq!(metrics.session_name.as_deref(), Some("修复登录页"));
    }

    #[test]
    fn reads_real_kimi_session_when_configured() {
        let Ok(cwd) = std::env::var("PERCH_KIMI_CWD") else {
            return;
        };
        let cwd = PathBuf::from(cwd);
        let path = candidates(SystemTime::UNIX_EPOCH, &cwd)
            .into_iter()
            .next()
            .expect("no Kimi session for cwd");
        let attached = attach_path(&path).unwrap();
        let update = attached.update.expect("empty Kimi update");
        let metrics = update.metrics.expect("no Kimi metrics");
        assert!(
            metrics.model.is_some(),
            "no Kimi model in {}",
            path.display()
        );
        assert!(
            metrics.session_name.is_some(),
            "no Kimi title in {}",
            path.display()
        );
        eprintln!(
            "kimi: model={:?} name={:?} context={:?}",
            metrics.model, metrics.session_name, metrics.context
        );
    }

    #[test]
    fn skips_recent_but_other_cwd_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("wd_other").join("session_2");
        std::fs::create_dir_all(session.join("agents").join("main")).unwrap();
        std::fs::write(
            session.join("state.json"),
            r#"{"cwd":"D:/other","title":"other","updatedAt":4102444800000}"#,
        )
        .unwrap();
        std::fs::write(
            session.join("agents").join("main").join("wire.jsonl"),
            "{}\n",
        )
        .unwrap();
        let found = find_candidates(
            dir.path(),
            SystemTime::UNIX_EPOCH,
            Path::new(r"D:\demo\projects\Perch"),
        );
        assert!(found.is_empty());
    }
}
