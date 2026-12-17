use super::detect::{detect_agent_with, detect_connection_with, ConnectionMatch};
use super::probe::{claude, codex, kimi, mcode, qoder, ProbeAttach};
use super::process::{normalize_cwd, ProcRow, ProcessTable};
use super::transcript::TranscriptWatch;
use super::{Observation, SessionUpdate};
use crate::config::ProviderPattern;
use crate::diagnostics;
use crate::metrics::{parse_status_json, AccountQuota, AgentMetrics, MetricsSource};
use crate::session::{AgentKind, ConnectionKind, SessionId, SessionState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

const ATTACH_RETRY: Duration = Duration::from_millis(500);
const REATTACH_INTERVAL: Duration = Duration::from_secs(1);

pub enum WatchCommand {
    Track {
        id: SessionId,
        shell_pid: u32,
        started_at: SystemTime,
        cwd: std::path::PathBuf,
        expected_resume: Option<String>,
    },
    Untrack(SessionId),
    Reattach(SessionId),
    Stop,
}

pub enum WatchEvent {
    Agent {
        id: SessionId,
        agent: AgentKind,
        pid: u32,
        evidence: String,
        cwd: Option<PathBuf>,
    },
    AgentCwd {
        id: SessionId,
        cwd: PathBuf,
    },
    ResumeCommand {
        id: SessionId,
        command: String,
    },
    Connection {
        id: SessionId,
        kind: Option<ConnectionKind>,
        pid: Option<u32>,
        evidence: String,
    },
    AgentExited {
        id: SessionId,
    },
    ShellCwd {
        id: SessionId,
        cwd: PathBuf,
    },
    Observation {
        id: SessionId,
        observation: Observation,
    },
    Metrics {
        id: SessionId,
        metrics: Option<Box<AgentMetrics>>,
        quota: Option<AccountQuota>,
    },
    ResetMetrics {
        id: SessionId,
    },
}

#[derive(Clone, Copy, Debug)]
enum ProbeKind {
    Claude,
    Codex,
    Kimi,
    Qoder,
    MiniMaxCode,
}

struct WatchState {
    shell_pid: u32,
    started_at: SystemTime,
    cwd: PathBuf,
    agent_started_at: SystemTime,
    agent_cwd: Option<PathBuf>,
    agent: Option<super::detect::AgentMatch>,
    connection: Option<ConnectionMatch>,
    probe: Option<ProbeKind>,
    expected_resume: Option<String>,
    transcript: Option<TranscriptWatch>,
    attached_birth_cutoff: Option<SystemTime>,
    allow_new_birth: bool,
    reattach_from: Option<PathBuf>,
    last_observation: Option<Observation>,
    last_metrics: Option<AgentMetrics>,
    last_quota: Option<AccountQuota>,
    completed_reported: bool,
    attach_failure_logged: bool,
    last_attach: Instant,
    last_reattach: Instant,
}

impl WatchState {
    fn probe_cwd(&self) -> &Path {
        self.agent_cwd.as_deref().unwrap_or(&self.cwd)
    }

    fn probe_since(&self) -> SystemTime {
        self.agent_started_at
    }

    fn reset_transcript_for_cwd(&mut self, id: SessionId, events: &Sender<WatchEvent>) {
        self.transcript = None;
        self.attached_birth_cutoff = None;
        self.allow_new_birth = false;
        self.reattach_from = None;
        self.last_observation = None;
        self.last_metrics = None;
        self.last_quota = None;
        self.attach_failure_logged = false;
        self.last_attach = Instant::now()
            .checked_sub(Duration::from_secs(10))
            .unwrap_or_else(Instant::now);
        self.last_reattach = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        let _ = events.send(WatchEvent::ResetMetrics { id });
    }
}

pub fn spawn_watcher(
    commands: Receiver<WatchCommand>,
    events: Sender<WatchEvent>,
    process_poll: Duration,
    transcript_poll: Duration,
    providers: Vec<ProviderPattern>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("perch-watcher".to_string())
        .stack_size(256 * 1024)
        .spawn(move || run(commands, events, process_poll, transcript_poll, providers))
}

fn run(
    commands: Receiver<WatchCommand>,
    events: Sender<WatchEvent>,
    process_poll: Duration,
    transcript_poll: Duration,
    providers: Vec<ProviderPattern>,
) {
    let mut process = ProcessTable::new();
    let mut states: HashMap<SessionId, WatchState> = HashMap::new();
    let mut owners: HashMap<String, SessionId> = HashMap::new();
    let mut last_process = Instant::now()
        .checked_sub(process_poll)
        .unwrap_or_else(Instant::now);
    let mut last_transcript = Instant::now()
        .checked_sub(transcript_poll)
        .unwrap_or_else(Instant::now);

    loop {
        match commands.recv_timeout(Duration::from_millis(100)) {
            Ok(WatchCommand::Track {
                id,
                shell_pid,
                started_at,
                cwd,
                expected_resume,
            }) => {
                states.insert(
                    id,
                    WatchState {
                        shell_pid,
                        started_at,
                        cwd,
                        agent_started_at: started_at,
                        agent_cwd: None,
                        agent: None,
                        connection: None,
                        probe: None,
                        expected_resume,
                        transcript: None,
                        attached_birth_cutoff: None,
                        allow_new_birth: false,
                        reattach_from: None,
                        last_observation: None,
                        last_metrics: None,
                        last_quota: None,
                        completed_reported: false,
                        attach_failure_logged: false,
                        last_attach: Instant::now()
                            .checked_sub(Duration::from_secs(10))
                            .unwrap_or_else(Instant::now),
                        last_reattach: Instant::now()
                            .checked_sub(Duration::from_secs(2))
                            .unwrap_or_else(Instant::now),
                    },
                );
            }
            Ok(WatchCommand::Untrack(id)) => {
                states.remove(&id);
                owners.retain(|_, owner| *owner != id);
            }
            Ok(WatchCommand::Reattach(id)) => {
                if let Some(state) = states.get_mut(&id) {
                    diagnostics::log(format!("reattach requested: session={id}"));
                    if let Some(path) = state.transcript.as_ref().map(|watch| watch.path.clone()) {
                        state.reattach_from = Some(path);
                    }
                    state.transcript = None;
                    state.expected_resume = None;
                    state.allow_new_birth = true;
                    state.attach_failure_logged = false;
                    state.last_metrics = None;
                    state.last_quota = None;
                    state.last_observation = None;
                    state.last_attach = Instant::now()
                        .checked_sub(Duration::from_secs(10))
                        .unwrap_or_else(Instant::now);
                }
            }
            Ok(WatchCommand::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        if states.is_empty() {
            continue;
        }

        if last_process.elapsed() >= process_poll {
            last_process = Instant::now();
            let roots: Vec<u32> = states
                .values()
                .flat_map(|state| {
                    std::iter::once(state.shell_pid).chain(state.agent.as_ref().map(|a| a.pid))
                })
                .collect();
            let rows = process.refresh(&roots);
            poll_processes(&rows, &mut states, &mut owners, &events, &providers);
        }

        if last_transcript.elapsed() >= transcript_poll {
            last_transcript = Instant::now();
            poll_transcripts(&mut states, &mut owners, &events);
            poll_status_files(&mut states, &events);
        }
    }
}

fn poll_processes(
    rows: &[ProcRow],
    states: &mut HashMap<SessionId, WatchState>,
    owners: &mut HashMap<String, SessionId>,
    events: &Sender<WatchEvent>,
    providers: &[ProviderPattern],
) {
    for (id, state) in states.iter_mut() {
        let connection = detect_connection_with(rows, state.shell_pid);
        let connection_identity =
            |match_: Option<&ConnectionMatch>| match_.map(|match_| (match_.kind, match_.pid));
        if connection_identity(state.connection.as_ref())
            != connection_identity(connection.as_ref())
        {
            let _ = events.send(WatchEvent::Connection {
                id: *id,
                kind: connection.as_ref().map(|match_| match_.kind),
                pid: connection.as_ref().map(|match_| match_.pid),
                evidence: connection
                    .as_ref()
                    .map(|match_| match_.evidence.clone())
                    .unwrap_or_default(),
            });
            state.connection = connection;
        }
        if let Some(row) = rows.iter().find(|row| row.pid == state.shell_pid) {
            if let Some(cwd) = row.cwd.as_deref().map(normalize_cwd) {
                if !same_path(&state.cwd, &cwd) {
                    state.cwd = cwd.clone();
                    let _ = events.send(WatchEvent::ShellCwd { id: *id, cwd });
                }
            }
        }

        if state.agent.is_none() {
            if let Some(detected) = detect_agent_with(rows, state.shell_pid, providers) {
                let kind = detected.kind.clone();
                let pid = detected.pid;
                let evidence = detected.evidence.clone();
                let cwd = detected.cwd.clone();
                let started_at = detected.started_at;
                state.probe = match kind {
                    AgentKind::ClaudeCode => Some(ProbeKind::Claude),
                    AgentKind::Codex => Some(ProbeKind::Codex),
                    AgentKind::KimiCode => Some(ProbeKind::Kimi),
                    AgentKind::Qoder => Some(ProbeKind::Qoder),
                    AgentKind::Other { ref label }
                        if label.eq_ignore_ascii_case("MiniMax Code") =>
                    {
                        Some(ProbeKind::MiniMaxCode)
                    }
                    AgentKind::Other { .. } | AgentKind::Unknown => None,
                };
                state.agent = Some(detected);
                state.agent_cwd = cwd.clone();
                state.agent_started_at = started_at;
                state.transcript = None;
                state.attached_birth_cutoff = None;
                state.allow_new_birth = false;
                state.last_observation = None;
                state.last_metrics = None;
                state.last_quota = None;
                state.completed_reported = false;
                state.last_attach = Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(Instant::now);
                state.last_reattach = Instant::now()
                    .checked_sub(Duration::from_secs(2))
                    .unwrap_or_else(Instant::now);
                if let Some(cwd) = &cwd {
                    diagnostics::log(format!(
                        "agent cwd detected: session={id} kind={kind:?} path={}",
                        cwd.display()
                    ));
                }
                let _ = events.send(WatchEvent::Agent {
                    id: *id,
                    agent: kind,
                    pid,
                    evidence,
                    cwd,
                });
            }
            continue;
        }

        let Some(agent_pid) = state.agent.as_ref().map(|agent| agent.pid) else {
            continue;
        };
        if let Some(row) = rows.iter().find(|row| row.pid == agent_pid) {
            if let Some(cwd) = row.cwd.as_deref().map(normalize_cwd) {
                let changed = state
                    .agent_cwd
                    .as_deref()
                    .is_none_or(|previous| !same_path(previous, &cwd));
                if changed {
                    diagnostics::log(format!(
                        "agent cwd changed: session={id} path={}",
                        cwd.display()
                    ));
                    state.agent_cwd = Some(cwd.clone());
                    owners.retain(|_, owner| *owner != *id);
                    state.reset_transcript_for_cwd(*id, events);
                    let _ = events.send(WatchEvent::AgentCwd { id: *id, cwd });
                }
            }
            continue;
        }
        if !state.completed_reported {
            state.completed_reported = true;
            let activity = state
                .last_observation
                .as_ref()
                .map(|observation| observation.activity.clone())
                .unwrap_or_default();
            let _ = events.send(WatchEvent::Observation {
                id: *id,
                observation: Observation {
                    state: SessionState::Completed,
                    activity,
                    confidence: 80,
                    evidence: "process: agent pid gone".to_string(),
                },
            });
        }
        let _ = events.send(WatchEvent::AgentExited { id: *id });
        owners.retain(|_, owner| *owner != *id);
        state.agent = None;
        state.agent_cwd = None;
        state.probe = None;
        state.expected_resume = None;
        state.transcript = None;
        state.attached_birth_cutoff = None;
        state.allow_new_birth = false;
        state.agent_started_at = state.started_at;
    }
}

fn poll_transcripts(
    states: &mut HashMap<SessionId, WatchState>,
    owners: &mut HashMap<String, SessionId>,
    events: &Sender<WatchEvent>,
) {
    for (id, state) in states.iter_mut() {
        let Some(kind) = state.probe else {
            continue;
        };

        if state.transcript.is_some() && state.last_reattach.elapsed() >= REATTACH_INTERVAL {
            state.last_reattach = Instant::now();
            let since = state.probe_since();
            let cwd = state.probe_cwd().to_path_buf();
            let candidates = probe_candidates(kind, since, &cwd);
            if let Some(path) = select_candidate(&candidates, *id, state, owners) {
                let current = state.transcript.as_ref().map(|watch| path_key(&watch.path));
                let target = path_key(&path);
                if current.as_deref() != Some(target.as_str()) {
                    diagnostics::log(format!(
                        "transcript switched: session={id} kind={kind:?} path={}",
                        path.display()
                    ));
                    state.last_metrics = None;
                    state.last_observation = None;
                    state.last_quota = None;
                    let _ = events.send(WatchEvent::ResetMetrics { id: *id });
                    owners.retain(|_, owner| *owner != *id);
                    owners.insert(target, *id);
                    state.transcript = None;
                    state.attached_birth_cutoff = Some(SystemTime::now());
                    state.allow_new_birth = false;
                    state.attach_failure_logged = false;
                    state.last_attach = Instant::now()
                        .checked_sub(Duration::from_secs(10))
                        .unwrap_or_else(Instant::now);
                }
            }
        }

        if state.transcript.is_none() {
            if state.last_attach.elapsed() < ATTACH_RETRY {
                continue;
            }
            state.last_attach = Instant::now();
            let since = state.probe_since();
            let cwd = state.probe_cwd().to_path_buf();
            let candidates = if let Some(expected) = &state.expected_resume {
                probe_candidates(kind, SystemTime::UNIX_EPOCH, &cwd)
                    .into_iter()
                    .filter(|path| resume_command(kind, path).as_ref() == Some(expected))
                    .collect()
            } else {
                probe_candidates(kind, since, &cwd)
            };
            let Some(path) = select_candidate(&candidates, *id, state, owners) else {
                if !state.attach_failure_logged {
                    state.attach_failure_logged = true;
                    diagnostics::log(format!(
                        "transcript attach pending: session={id} kind={kind:?}"
                    ));
                }
                continue;
            };
            let attached = attach_probe(kind, &path, since, &cwd);
            if let Some(ProbeAttach { watch, update }) = attached {
                let has_observation = update
                    .as_ref()
                    .is_some_and(|update| update.observation.is_some());
                let has_metrics = update
                    .as_ref()
                    .is_some_and(|update| update.metrics.is_some() || update.quota.is_some());
                diagnostics::log(format!(
                    "transcript attached: session={id} kind={kind:?} path={} observation={has_observation} metrics={has_metrics}",
                    watch.path.display()
                ));
                state.attach_failure_logged = false;
                state.attached_birth_cutoff = Some(SystemTime::now());
                state.allow_new_birth = false;
                owners.retain(|_, owner| *owner != *id);
                owners.insert(path_key(&watch.path), *id);
                if state
                    .reattach_from
                    .take()
                    .is_some_and(|old| old != watch.path)
                {
                    let _ = events.send(WatchEvent::ResetMetrics { id: *id });
                }
                if let Some(mut update) = update {
                    if let Some(observation) = update.observation.as_mut() {
                        observation.activity.last_at = Some(watch.last_modified);
                    }
                    if let Some(metrics) = update.metrics.as_mut() {
                        if metrics.updated_at.is_none() {
                            metrics.updated_at = Some(watch.last_modified);
                        }
                    }
                    send_update(*id, update, state, events);
                }
                if let Some(command) = resume_command(kind, &watch.path) {
                    let _ = events.send(WatchEvent::ResumeCommand { id: *id, command });
                }
                state.transcript = Some(watch);
                state.expected_resume = None;
            } else if !state.attach_failure_logged {
                state.attach_failure_logged = true;
                diagnostics::log(format!(
                    "transcript attach pending: session={id} kind={kind:?}"
                ));
            }
            continue;
        }

        if state
            .transcript
            .as_ref()
            .is_some_and(|watch| !watch.path.exists())
        {
            state.transcript = None;
            state.last_attach = Instant::now();
            state.last_metrics = None;
            state.last_quota = None;
            state.last_observation = None;
            state.attach_failure_logged = false;
            owners.retain(|_, owner| *owner != *id);
            let _ = events.send(WatchEvent::ResetMetrics { id: *id });
            continue;
        }

        let watch = state.transcript.as_mut().expect("transcript checked");
        let update = poll_probe(kind, watch);
        let Some(mut update) = update else {
            continue;
        };
        if let Some(observation) = update.observation.as_mut() {
            observation.activity.last_at = Some(watch.last_modified);
        }
        if let Some(metrics) = update.metrics.as_mut() {
            if metrics.updated_at.is_none() {
                metrics.updated_at = Some(watch.last_modified);
            }
        }
        send_update(*id, update, state, events);
    }
}

fn probe_candidates(kind: ProbeKind, since: SystemTime, cwd: &Path) -> Vec<PathBuf> {
    match kind {
        ProbeKind::Claude => claude::candidates(since, cwd),
        ProbeKind::Codex => codex::candidates(since, cwd),
        ProbeKind::Kimi => kimi::candidates(since, cwd),
        ProbeKind::Qoder => qoder::candidates(since, cwd),
        ProbeKind::MiniMaxCode => mcode::candidates(since, cwd),
    }
}

fn resume_command(kind: ProbeKind, path: &Path) -> Option<String> {
    let (prefix, id) = match kind {
        ProbeKind::Codex => ("codex resume", codex_resume_id(path)?),
        ProbeKind::Claude => ("claude --resume", path.file_stem()?.to_str()?.to_owned()),
        ProbeKind::Kimi => (
            "kimi --session",
            path.ancestors().nth(3)?.file_name()?.to_str()?.to_owned(),
        ),
        ProbeKind::Qoder => (
            if qoder::is_cn_path(path) {
                "qoderclicn --resume"
            } else {
                "qodercli --resume"
            },
            path.file_stem()?.to_str()?.to_owned(),
        ),
        ProbeKind::MiniMaxCode => (
            "mcode --session",
            path.parent()?.file_name()?.to_str()?.to_owned(),
        ),
    };
    valid_resume_id(&id).then(|| format!("{prefix} {id}"))
}

fn valid_resume_id(id: &str) -> bool {
    id.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) fn exact_resume_command(command: &str) -> bool {
    let Some((prefix, id)) = command.rsplit_once(' ') else {
        return false;
    };
    matches!(
        prefix,
        "codex resume"
            | "claude --resume"
            | "kimi --session"
            | "qodercli --resume"
            | "qoderclicn --resume"
            | "mcode --session"
    ) && valid_resume_id(id)
}

fn codex_resume_id(path: &Path) -> Option<String> {
    if let Ok(file) = std::fs::File::open(path) {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(file).lines().take(32).flatten() {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if value.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
                continue;
            }
            let Some(payload) = value.get("payload") else {
                continue;
            };
            for key in ["session_id", "id"] {
                if let Some(id) = payload
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    return Some(id.to_string());
                }
            }
        }
    }

    let stem = path.file_stem()?.to_string_lossy();
    if stem.is_empty() {
        return None;
    }
    let groups: Vec<&str> = stem.split('-').collect();
    if groups.len() >= 5 {
        let tail = &groups[groups.len() - 5..];
        let valid = [8, 4, 4, 4, 12]
            .into_iter()
            .zip(tail)
            .all(|(length, group)| {
                group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        if valid {
            return Some(tail.join("-"));
        }
    }
    Some(stem.into_owned())
}

fn attach_probe(
    kind: ProbeKind,
    path: &Path,
    since: SystemTime,
    cwd: &Path,
) -> Option<ProbeAttach> {
    match kind {
        ProbeKind::Claude => claude::attach_path(path),
        ProbeKind::Codex => codex::attach_path(path, since, cwd),
        ProbeKind::Kimi => kimi::attach_path(path),
        ProbeKind::Qoder => qoder::attach_path(path),
        ProbeKind::MiniMaxCode => mcode::attach_path(path),
    }
}

fn poll_probe(kind: ProbeKind, watch: &mut TranscriptWatch) -> Option<SessionUpdate> {
    match kind {
        ProbeKind::Claude => claude::poll(watch),
        ProbeKind::Codex => codex::poll(watch),
        ProbeKind::Kimi => kimi::poll(watch),
        ProbeKind::Qoder => qoder::poll(watch),
        ProbeKind::MiniMaxCode => mcode::poll(watch),
    }
}

fn select_candidate(
    candidates: &[PathBuf],
    id: SessionId,
    state: &WatchState,
    owners: &HashMap<String, SessionId>,
) -> Option<PathBuf> {
    let current = state.transcript.as_ref().map(|watch| path_key(&watch.path));
    for path in candidates {
        let key = path_key(path);
        if owners.get(&key).is_some_and(|owner| *owner != id) {
            continue;
        }
        if current.as_deref() == Some(key.as_str()) {
            return Some(path.clone());
        }
        if !state.allow_new_birth {
            if let Some(cutoff) = state.attached_birth_cutoff {
                if file_birth(path).is_some_and(|birth| birth > cutoff) {
                    continue;
                }
            }
        }
        return Some(path.clone());
    }
    None
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn file_birth(path: &Path) -> Option<SystemTime> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata.created().or_else(|_| metadata.modified()).ok()
}

fn send_update(
    id: SessionId,
    update: SessionUpdate,
    state: &mut WatchState,
    events: &Sender<WatchEvent>,
) {
    if let Some(observation) = update.observation {
        let changed = state.last_observation.as_ref().is_none_or(|previous| {
            previous.state != observation.state
                || previous.activity.summary != observation.activity.summary
                || previous.activity.tool != observation.activity.tool
        });
        if changed {
            state.last_observation = Some(observation.clone());
            let _ = events.send(WatchEvent::Observation { id, observation });
        }
    }
    if update.metrics.is_some() || update.quota.is_some() {
        let metrics = update
            .metrics
            .map(|metrics| merge_metrics(state.last_metrics.clone(), metrics))
            .or_else(|| state.last_metrics.clone());
        let changed = state.last_metrics != metrics || state.last_quota != update.quota;
        if changed {
            state.last_metrics = metrics.clone();
            state.last_quota = update.quota.clone();
            let _ = events.send(WatchEvent::Metrics {
                id,
                metrics: metrics.map(Box::new),
                quota: update.quota,
            });
        }
    }
}

fn merge_metrics(previous: Option<AgentMetrics>, update: AgentMetrics) -> AgentMetrics {
    let mut merged = previous.unwrap_or_default();
    merged.merge_update(update);
    merged
}

fn same_path(left: &Path, right: &Path) -> bool {
    let right = right.to_string_lossy();
    left.to_string_lossy().eq_ignore_ascii_case(right.as_ref())
}

struct StatusCandidate {
    agent_pid: Option<u32>,
    shell_pid: Option<u32>,
    modified: SystemTime,
    value: serde_json::Value,
}

fn poll_status_files(states: &mut HashMap<SessionId, WatchState>, events: &Sender<WatchEvent>) {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let directory = std::path::PathBuf::from(local)
        .join("Perch")
        .join("agent-status");
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        // Claude 的 statusline 侧车文件由 claude probe 直接读取，避免按 PID 误匹配。
        if name.starts_with("claude-") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let agent_pid = value
            .get("agent_pid")
            .and_then(serde_json::Value::as_u64)
            .map(|pid| pid as u32)
            .or_else(|| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<u32>().ok())
            });
        let shell_pid = value
            .get("shell_pid")
            .and_then(serde_json::Value::as_u64)
            .map(|pid| pid as u32);
        if agent_pid.is_none() && shell_pid.is_none() {
            continue;
        }
        candidates.push(StatusCandidate {
            agent_pid,
            shell_pid,
            modified: entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            value,
        });
    }
    if candidates.is_empty() {
        return;
    }

    for (id, state) in states.iter_mut() {
        let Some(agent_pid) = state.agent.as_ref().map(|agent| agent.pid) else {
            continue;
        };
        let started_at = state
            .agent
            .as_ref()
            .map(|agent| agent.started_at)
            .unwrap_or(state.agent_started_at);
        let floor = started_at
            .checked_sub(Duration::from_secs(2))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let exact = candidates
            .iter()
            .filter(|candidate| {
                candidate.modified >= floor && candidate.agent_pid == Some(agent_pid)
            })
            .max_by_key(|candidate| candidate.modified);
        let candidate = exact.or_else(|| {
            candidates
                .iter()
                .filter(|candidate| {
                    candidate.modified >= floor
                        && candidate.agent_pid.is_none()
                        && candidate.shell_pid == Some(state.shell_pid)
                })
                .max_by_key(|candidate| candidate.modified)
        });
        let Some(candidate) = candidate else {
            continue;
        };
        let Some(parsed) = parse_status_json(&candidate.value, MetricsSource::StatusFile) else {
            continue;
        };
        let update = SessionUpdate {
            observation: None,
            metrics: parsed.metrics,
            quota: parsed.quota,
        };
        send_update(*id, update, state, events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(
        transcript: Option<PathBuf>,
        cutoff: Option<SystemTime>,
        allow_new_birth: bool,
    ) -> WatchState {
        WatchState {
            shell_pid: 1,
            started_at: SystemTime::now(),
            cwd: PathBuf::from("."),
            agent_started_at: SystemTime::now(),
            agent_cwd: None,
            agent: None,
            connection: None,
            probe: None,
            expected_resume: None,
            transcript: transcript.map(|path| TranscriptWatch {
                path,
                offset: 0,
                partial: Vec::new(),
                last_modified: SystemTime::now(),
                file_identity: None,
                prefix_tail: Vec::new(),
                quota_owner: None,
            }),
            attached_birth_cutoff: cutoff,
            allow_new_birth,
            reattach_from: None,
            last_observation: None,
            last_metrics: None,
            last_quota: None,
            completed_reported: false,
            attach_failure_logged: false,
            last_attach: Instant::now(),
            last_reattach: Instant::now(),
        }
    }

    #[test]
    fn candidate_selection_respects_claims_and_birth_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jsonl");
        let b = dir.path().join("b.jsonl");
        std::fs::write(&a, "{}\n").unwrap();
        std::fs::write(&b, "{}\n").unwrap();
        let candidates = vec![b.clone(), a.clone()];
        let mut owners = HashMap::new();
        owners.insert(path_key(&b), 2);
        let chosen = select_candidate(&candidates, 1, &state(None, None, false), &owners);
        assert_eq!(chosen, Some(a.clone()));

        let old_cutoff = Some(SystemTime::now() - Duration::from_secs(10));
        assert_eq!(
            select_candidate(&candidates, 1, &state(None, old_cutoff, false), &owners),
            None
        );
        assert_eq!(
            select_candidate(&candidates, 1, &state(None, old_cutoff, true), &owners),
            Some(a.clone())
        );
        assert_eq!(
            select_candidate(
                &candidates,
                1,
                &state(Some(a.clone()), old_cutoff, false),
                &owners
            ),
            Some(a)
        );
    }

    #[test]
    fn resume_command_uses_codex_session_meta_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("rollout-2026-12-17T17-00-24-01a2833b-317a-7453-bc7e-3de31930764d.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"session_meta","payload":{"session_id":"01a2833b-317a-7453-bc7e-3de31930764d"}}
"#,
        )
        .unwrap();
        assert_eq!(
            resume_command(ProbeKind::Codex, &path).as_deref(),
            Some("codex resume 01a2833b-317a-7453-bc7e-3de31930764d")
        );
    }

    #[test]
    fn restore_uses_each_adapters_native_session_identifier() {
        for (kind, path, expected) in [
            (
                ProbeKind::Claude,
                ".claude/projects/work/chat-1.jsonl",
                "claude --resume chat-1",
            ),
            (
                ProbeKind::Kimi,
                ".kimi-code/sessions/work/chat-2/agents/main/wire.jsonl",
                "kimi --session chat-2",
            ),
            (
                ProbeKind::Qoder,
                ".qoder/projects/work/chat-3.jsonl",
                "qodercli --resume chat-3",
            ),
            (
                ProbeKind::Qoder,
                ".qoder-cn/projects/work/chat-4.jsonl",
                "qoderclicn --resume chat-4",
            ),
            (
                ProbeKind::MiniMaxCode,
                ".minimax/v2/sessions/2026/12/17/chat-5/messages.jsonl",
                "mcode --session chat-5",
            ),
        ] {
            assert_eq!(
                resume_command(kind, Path::new(path)).as_deref(),
                Some(expected)
            );
            assert!(exact_resume_command(expected));
        }
        assert!(!exact_resume_command("qodercli --resume"));
        assert!(!exact_resume_command("mcode --session a&b"));
    }

    #[test]
    fn revisit_agent_replacement() {
        const FLAG: &str = "PERCH_CASE_STATUS_125";
        if std::env::var_os(FLAG).is_none() {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("Perch/agent-status");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("prior.json"),
                r#"{"agent_pid":111,"shell_pid":1,"model":"old-agent"}"#,
            )
            .unwrap();
            let r = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agents::watcher::tests::revisit_agent_replacement",
                ])
                .env(FLAG, "1")
                .env("LOCALAPPDATA", root.path())
                .output()
                .unwrap();
            assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stdout));
            return;
        }
        let mut s = state(None, None, false);
        s.agent = Some(crate::agents::detect::AgentMatch {
            kind: AgentKind::Codex,
            pid: 222,
            score: 100,
            evidence: "fixture".into(),
            cwd: None,
            started_at: SystemTime::now(),
        });
        let mut states = HashMap::from([(1, s)]);
        let (tx, rx) = std::sync::mpsc::channel();
        poll_status_files(&mut states, &tx);
        let model = rx.try_iter().find_map(|ev| match ev {
            WatchEvent::Metrics { metrics, .. } => metrics.and_then(|m| m.model),
            _ => None,
        });
        assert_eq!(model, None);
    }

    fn review_isolate(name: &str) -> Option<tempfile::TempDir> {
        const KEY: &str = "PERCH_V125_REVIEW_CHILD";
        if std::env::var(KEY).ok().as_deref() == Some(name) {
            let home = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
            assert!(home.starts_with(std::env::temp_dir()));
            assert_eq!(
                home,
                PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
            );
            return Some(tempfile::tempdir_in(home).unwrap());
        }
        let root = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("agents::watcher::tests::{name}")])
            .env(KEY, name)
            .env("LOCALAPPDATA", root.path())
            .env("USERPROFILE", root.path())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && log.contains("1 passed"), "{log}");
        None
    }
    #[test]
    fn revisit_claude_timestamp() {
        let Some(root) = review_isolate("revisit_claude_timestamp") else {
            return;
        };
        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1700000000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("claude-abc.json"),
            r#"{"provider":"Claude","model":"fresh","updated_at":1700000600}"#,
        )
        .unwrap();
        let mut s = state(Some(path), None, false);
        s.probe = Some(ProbeKind::Claude);
        let mut states = HashMap::from([(1, s)]);
        let (tx, rx) = std::sync::mpsc::channel();
        poll_transcripts(&mut states, &mut HashMap::new(), &tx);
        let m = rx
            .try_iter()
            .find_map(|e| match e {
                WatchEvent::Metrics { metrics, .. } => metrics,
                _ => None,
            })
            .unwrap();
        assert_eq!(m.model.as_deref(), Some("fresh"));
        assert_eq!(m.updated_at, Some(time + Duration::from_secs(600)));
    }
    #[test]
    fn revisit_claude_accounts() {
        let Some(root) = review_isolate("revisit_claude_accounts") else {
            return;
        };
        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, account, epoch) in [("abc", "A", 1700000000), ("def", "B", 1700000600)] {
            let p = dir.join(format!("claude-{name}.json"));
            std::fs::write(&p,serde_json::json!({"provider":"Claude","account":account,"updated_at":epoch,"quota":[{"type":"window","used_percent":50}]}).to_string()).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(epoch as u64))
                .unwrap();
        }
        let (mut watch, _) = TranscriptWatch::attach(path).unwrap();
        let q = claude::poll(&mut watch).unwrap().quota.unwrap();
        assert_eq!(q.account.as_deref(), Some("A"));
    }
    #[test]
    fn revisit_codex_idle() {
        let Some(root) = review_isolate("revisit_codex_idle") else {
            return;
        };
        let dir = root.path().parent().unwrap().join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-fixture.jsonl");
        let make = |pct: u8| {
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":80}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":pct,"window_minutes":300}}}}).to_string()+"\n"
        };
        std::fs::write(&path, make(11)).unwrap();
        let stamp = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let (mut watch, _) = TranscriptWatch::attach(path.clone()).unwrap();
        let first = codex::poll(&mut watch).unwrap().quota.unwrap();
        assert_eq!(first.windows[0].used_percent, 11.0);
        std::fs::write(&path, make(11) + &make(78)).unwrap();
        let next = codex::poll(&mut watch).unwrap().quota.unwrap();
        assert_eq!(next.windows[0].used_percent, 78.);
        if let Some(q) = codex::poll(&mut watch).and_then(|u| u.quota) {
            assert_eq!(q.windows[0].used_percent, 78.);
        }
    }

    #[test]
    fn revisit_qoder_delayed_log() {
        let Some(root) = review_isolate("revisit_qoder_delayed_log") else {
            return;
        };
        let home = root.path().parent().unwrap();
        let project = home.join(".qoder/projects/mock");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let (mut watch, _) = TranscriptWatch::attach(path.clone()).unwrap();
        let line = r#"{"type":"assistant","message":{"model":"deepseek/deepseek-flash-pg","stop_reason":"end_turn","content":[{"type":"text","text":"Done"}]}}"#;
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let u = qoder::poll(&mut watch).unwrap();
        assert_eq!(u.observation.unwrap().state, SessionState::WaitingInput);
        let dir = home.join(".qoder/logs/sessions/mock/abc/segments");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("1.jsonl"),
            r#"{"type":"turn.finished","data":{"input_tokens":1000,"output_tokens":50}}"#,
        )
        .unwrap();
        let attached = qoder::attach_path(&path)
            .unwrap()
            .update
            .unwrap()
            .metrics
            .unwrap();
        assert_eq!(attached.tokens.total, Some(1050));
        let live = qoder::poll(&mut watch)
            .and_then(|u| u.metrics)
            .and_then(|m| m.tokens.total);
        assert_eq!(live, Some(1050));
    }
    #[test]
    fn revisit_session_read_lock() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("revisit_session_read_lock") else {
            return;
        };
        let dir = root.path().parent().unwrap().join("Perch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let old = serde_json::to_vec(&crate::persist::SessionStore {
            sessions: vec![crate::persist::StoredSession {
                shell: crate::session::ShellKind::Cmd,
                command: String::new(),
                cwd: root.path().to_owned(),
                custom_title: Some("old-title".into()),
                note: Some("previous note".into()),
                chat_id: Some(42),
                was_agent: false,
                resume_command: None,
                agent_active: None,
                agent_launcher: None,
            }],
            recent_cwds: vec![PathBuf::from("D:/old-project")],
        })
        .unwrap();
        std::fs::write(&path, &old).unwrap();
        assert_eq!(crate::persist::load().store.sessions.len(), 1);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        drop(lock);
        let mut a = crate::app::App::new(crate::config::Config::default(), loaded.error);
        a.load_persistent(&loaded.store, Default::default());
        a.on_spawned(crate::session::Session::new(
            1,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                cwd: root.path().to_owned(),
                command: String::new(),
            },
            None,
        ));
        a.flush_store_if_dirty();
        assert!(
            crate::persist::load()
                .store
                .sessions
                .iter()
                .any(|s| s.chat_id == Some(42))
                || std::fs::read_dir(dir)
                    .unwrap()
                    .flatten()
                    .any(|f| std::fs::read(f.path()).ok().as_deref() == Some(old.as_slice())),
            "previous store was overwritten after transient read failure"
        );
    }

    fn locked_store(root: &tempfile::TempDir) -> (crate::app::App, PathBuf, std::fs::File) {
        use std::os::windows::fs::OpenOptionsExt;
        let home = root.path().parent().unwrap();
        let path = home.join("Perch/sessions.json");
        let old = crate::persist::SessionStore {
            sessions: vec![crate::persist::StoredSession {
                shell: crate::session::ShellKind::Cmd,
                command: "echo old".into(),
                cwd: root.path().to_path_buf(),
                custom_title: Some("original".into()),
                note: Some("note".into()),
                chat_id: Some(10),
                was_agent: false,
                resume_command: None,
                agent_active: None,
                agent_launcher: None,
            }],
            recent_cwds: vec![],
        };
        assert!(crate::persist::save(&old));
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let mut a = crate::app::App::new(crate::config::Config::default(), loaded.error);
        a.load_persistent(&loaded.store, Default::default());
        let mut s = crate::session::Session::new(
            1,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                command: "echo fresh".into(),
                cwd: root.path().to_owned(),
            },
            None,
        );
        s.chat_id = Some(20);
        a.on_spawned(s);
        (a, path, lock)
    }
    fn saved_ids() -> Vec<u32> {
        let mut ids: Vec<_> = crate::persist::load()
            .store
            .sessions
            .iter()
            .filter_map(|s| s.chat_id)
            .collect();
        ids.sort();
        ids
    }
    #[test]
    fn check126_second_flush() {
        let Some(root) = review_isolate("check126_second_flush") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        drop(lock);
        a.flush_store_if_dirty();
        let first: crate::persist::SessionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(first.sessions.len(), 2);
        a.sessions[0].note = Some("edit".into());
        a.store_dirty = true;
        a.flush_store_if_dirty();
        assert_eq!(saved_ids(), vec![10, 20]);
    }
    #[test]
    fn check126_pending_deleted() {
        let Some(root) = review_isolate("check126_pending_deleted") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        assert!(path.with_extension("json.new").exists());
        a.remove_session(1);
        a.flush_store_if_dirty();
        drop(lock);
        assert_eq!(saved_ids(), vec![10]);
    }
    #[test]
    fn check126_pending_renamed() {
        let Some(root) = review_isolate("check126_pending_renamed") else {
            return;
        };
        let (mut a, _, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        a.sessions[0].custom_title = Some("new name".into());
        a.store_dirty = true;
        a.flush_store_if_dirty();
        drop(lock);
        let recovered = crate::persist::load().store;
        let titles: Vec<_> = recovered
            .sessions
            .iter()
            .filter(|s| s.chat_id == Some(20))
            .map(|s| s.custom_title.as_deref())
            .collect();
        assert_eq!(titles, vec![Some("new name")]);
    }
    #[test]
    fn check126_pending_failed_commit() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check126_pending_failed_commit") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        let no_replace = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert_eq!(saved_ids(), vec![10, 20]);
        drop(no_replace);
        assert_eq!(saved_ids(), vec![10, 20]);
    }
    #[test]
    fn check126_pending_only() {
        let Some(root) = review_isolate("check126_pending_only") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        std::fs::rename(&path, path.with_extension("json.old")).unwrap();
        assert_eq!(saved_ids(), vec![20]);
    }
    #[test]
    fn check126_pending_control() {
        let Some(root) = review_isolate("check126_pending_control") else {
            return;
        };
        let (mut a, _, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        assert_eq!(saved_ids(), vec![10, 20]);
        assert_eq!(saved_ids(), vec![10, 20]);
    }

    #[test]
    fn check126_claude_missing_window() {
        let Some(root) = review_isolate("check126_claude_missing_window") else {
            return;
        };
        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("claude-abc.json"),
            r#"{"provider":"Claude","model":"test","account":"A","updated_at":1700000000}"#,
        )
        .unwrap();
        std::fs::write(dir.join("claude-def.json"),r#"{"provider":"Claude","account":"B","updated_at":1700000600,"quota":[{"type":"window","used_percent":50}]}"#).unwrap();
        let (mut watch, _) = TranscriptWatch::attach(path).unwrap();
        let u = claude::poll(&mut watch).unwrap();
        assert_eq!(u.metrics.unwrap().model.as_deref(), Some("test"));
        assert_ne!(u.quota.and_then(|q| q.account).as_deref(), Some("B"));
    }
    fn status_result(root: &tempfile::TempDir, entries: &[(&str, &str, u64)]) -> Option<String> {
        let mut s = state(None, None, false);
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1700000000);
        s.agent_started_at = started;
        s.started_at = started;
        s.agent = Some(crate::agents::detect::AgentMatch {
            kind: AgentKind::Codex,
            pid: 222,
            score: 100,
            evidence: "fixture".into(),
            cwd: None,
            started_at: started,
        });
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, raw, ts) in entries {
            let path = dir.join(name);
            std::fs::write(&path, raw).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(*ts))
                .unwrap();
        }
        let mut states = HashMap::from([(1, s)]);
        let (tx, rx) = std::sync::mpsc::channel();
        poll_status_files(&mut states, &tx);
        rx.try_iter().find_map(|ev| match ev {
            WatchEvent::Metrics { metrics, .. } => metrics.and_then(|m| m.model),
            _ => None,
        })
    }
    #[test]
    fn check126_status_priority() {
        let Some(root) = review_isolate("check126_status_priority") else {
            return;
        };
        assert_eq!(
            status_result(
                &root,
                &[
                    (
                        "222.json",
                        r#"{"agent_pid":222,"model":"exact"}"#,
                        1700000020
                    ),
                    (
                        "fallback.json",
                        r#"{"shell_pid":1,"model":"fallback"}"#,
                        1700000030
                    )
                ]
            )
            .as_deref(),
            Some("exact")
        );
    }
    #[test]
    fn check126_reused_pid() {
        let Some(root) = review_isolate("check126_reused_pid") else {
            return;
        };
        assert_eq!(
            status_result(
                &root,
                &[(
                    "222.json",
                    r#"{"agent_pid":222,"model":"prior"}"#,
                    1699913600
                )]
            ),
            None
        );
    }
    #[test]
    fn check126_pid_control() {
        let Some(root) = review_isolate("check126_pid_control") else {
            return;
        };
        assert_eq!(
            status_result(
                &root,
                &[
                    (
                        "222.json",
                        r#"{"agent_pid":222,"model":"exact"}"#,
                        1700000020
                    ),
                    (
                        "111.json",
                        r#"{"agent_pid":111,"shell_pid":1,"model":"other"}"#,
                        1700000030
                    )
                ]
            )
            .as_deref(),
            Some("exact")
        );
    }

    #[test]
    fn check127_second_boot_locked() {
        let Some(root) = review_isolate("check127_second_boot_locked") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        assert!(path.with_extension("json.new").exists());
        drop(a);
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let mut b = crate::app::App::new(crate::config::Config::default(), loaded.error);
        b.load_persistent(&loaded.store, Default::default());
        let mut s = crate::session::Session::new(
            1,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                command: "echo more".into(),
                cwd: root.path().to_owned(),
            },
            None,
        );
        s.chat_id = Some(30);
        b.on_spawned(s);
        b.flush_store_if_dirty();
        drop(lock);
        assert_eq!(saved_ids(), vec![10, 20, 30]);
    }

    #[test]
    fn check127_locked_pending() {
        let Some(root) = review_isolate("check127_locked_pending") else {
            return;
        };
        use std::os::windows::fs::OpenOptionsExt;
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        let pending = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path.with_extension("json.new"))
            .unwrap();
        let loaded = crate::persist::load();
        drop(pending);
        let mut current = loaded.store;
        current.sessions[0].note = Some("edit".into());
        assert!(crate::persist::save(&current));
        assert_eq!(saved_ids(), vec![10, 20]);
    }

    #[test]
    fn check127_corrupt_primary() {
        let Some(root) = review_isolate("check127_corrupt_primary") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        std::fs::write(&path, b"{").unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let mut current = loaded.store;
        current.recent_cwds.push(root.path().to_owned());
        assert!(crate::persist::save(&current));
        assert_eq!(saved_ids(), vec![20]);
    }

    #[test]
    fn check127_late_lock() {
        let Some(root) = review_isolate("check127_late_lock") else {
            return;
        };
        use std::os::windows::fs::OpenOptionsExt;
        let (_, path, lock) = locked_store(&root);
        drop(lock);
        let mut current = crate::persist::load().store;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        current.sessions[0].note = Some("new note".into());
        assert!(!crate::persist::save(&current));
        drop(lock);
        assert_eq!(
            crate::persist::load().store.sessions[0].note.as_deref(),
            Some("new note")
        );
    }

    #[test]
    fn check127_failed_commit_close() {
        let Some(root) = review_isolate("check127_failed_commit_close") else {
            return;
        };
        use std::os::windows::fs::OpenOptionsExt;
        let (mut a, path, lock) = locked_store(&root);
        a.flush_store_if_dirty();
        drop(lock);
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let mut current = loaded.store;
        assert_eq!(current.sessions.len(), 2);
        current.sessions.retain(|s| s.chat_id != Some(10));
        drop(handle);
        assert!(crate::persist::save(&current));
        assert_eq!(saved_ids(), vec![20]);
    }

    #[test]
    fn check127_stats_lock() {
        let Some(root) = review_isolate("check127_stats_lock") else {
            return;
        };
        use std::os::windows::fs::OpenOptionsExt;
        let path = root.path().parent().unwrap().join("Perch/stats.json");
        let entry = |at: u64| {
            serde_json::from_value(serde_json::json!({"at":at,"agent":"Codex","tokens_total":at}))
                .unwrap()
        };
        let mut old = crate::stats::StatsStore::default();
        old.record(entry(1));
        assert!(crate::stats::save(&old));
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let mut s = crate::stats::load();
        drop(lock);
        s.record(entry(2));
        assert!(crate::stats::save(&s));
        assert_eq!(
            crate::stats::load()
                .entries
                .iter()
                .map(|e| e.at)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn check127_normal_close() {
        let Some(root) = review_isolate("check127_normal_close") else {
            return;
        };
        let (_, _, lock) = locked_store(&root);
        drop(lock);
        let mut stored = crate::persist::load().store;
        stored.sessions.clear();
        assert!(crate::persist::save(&stored));
        assert!(saved_ids().is_empty());
    }

    #[test]
    fn check127_codex_idle() {
        let Some(root) = review_isolate("check127_codex_idle") else {
            return;
        };

        let dir = root.path().parent().unwrap().join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let make = |group: &str, pct: u8| {
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":80}},"rate_limits":{"limit_id":group,"primary":{"used_percent":pct,"window_minutes":300}}}}).to_string()+"\n"
        };
        let path = dir.join("rollout-a.jsonl");
        std::fs::write(&path, b"").unwrap();
        let (mut w, _) = TranscriptWatch::attach(path.clone()).unwrap();
        std::fs::write(&path, make("group-a", 10)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(30))
            .unwrap();
        std::fs::write(dir.join("rollout-b.jsonl"), make("group-b", 80)).unwrap();
        let first = codex::poll(&mut w).unwrap().quota.unwrap();
        assert_eq!(first.account.as_deref(), Some("group-a"));
        let mut a = crate::app::App::new(crate::config::Config::default(), None);
        a.sessions.push(crate::session::Session::new(
            1,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                command: "codex".into(),
                cwd: root.path().to_owned(),
            },
            None,
        ));
        a.apply_session_quota(1, first);
        if let Some(q) = codex::poll(&mut w).and_then(|u| u.quota) {
            a.apply_session_quota(1, q);
        }
        assert_eq!(
            a.sessions[0].quota.as_ref().unwrap().account.as_deref(),
            Some("group-a")
        );
    }

    #[test]
    fn check127_codex_usage() {
        let Some(root) = review_isolate("check127_codex_usage") else {
            return;
        };

        let dir = root.path().parent().unwrap().join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let make = |group: &str, pct: u8| {
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":80}},"rate_limits":{"limit_id":group,"primary":{"used_percent":pct,"window_minutes":300}}}}).to_string()+"\n"
        };
        let path = dir.join("rollout-a.jsonl");
        std::fs::write(&path, b"").unwrap();
        let (mut w, _) = TranscriptWatch::attach(path.clone()).unwrap();
        std::fs::write(&path, make("group-a", 10)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(30))
            .unwrap();
        std::fs::write(dir.join("rollout-b.jsonl"), make("group-b", 80)).unwrap();
        let first = codex::poll(&mut w).unwrap().quota.unwrap();
        assert_eq!(first.account.as_deref(), Some("group-a"));
        let mut a = crate::app::App::new(crate::config::Config::default(), None);
        a.sessions.push(crate::session::Session::new(
            1,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                command: "codex".into(),
                cwd: root.path().to_owned(),
            },
            None,
        ));
        a.apply_session_quota(1, first);
        std::fs::write(&path,make("group-a",10)+&serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":120}}}}).to_string()+"\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(20))
            .unwrap();
        if let Some(q) = codex::poll(&mut w).and_then(|u| u.quota) {
            a.apply_session_quota(1, q);
        }
        assert_eq!(
            a.sessions[0].quota.as_ref().unwrap().account.as_deref(),
            Some("group-a")
        );
    }

    #[test]
    fn check127_claude_unreadable() {
        let Some(root) = review_isolate("check127_claude_unreadable") else {
            return;
        };

        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        let add = |name: &str, account: &str, epoch: u64, mtime: u64| {
            let p = dir.join(format!("claude-{name}.json"));
            std::fs::write(&p,serde_json::json!({"provider":"Claude","account":account,"updated_at":epoch,"quota":[{"type":"window","used_percent":50}]}).to_string()).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime))
                .unwrap();
        };
        add("abc", "A", 1700000000, 1700000000);
        let (mut w, _) = TranscriptWatch::attach(path).unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        add("other", "B", 1700000100, 1700000100);
        assert_eq!(
            claude::poll(&mut w)
                .unwrap()
                .quota
                .unwrap()
                .account
                .as_deref(),
            Some("A")
        );
        let _guard = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("claude-abc.json"))
            .unwrap();
        assert_ne!(
            claude::poll(&mut w)
                .and_then(|u| u.quota)
                .and_then(|q| q.account)
                .as_deref(),
            Some("B")
        );
    }

    #[test]
    fn check127_claude_priority() {
        let Some(root) = review_isolate("check127_claude_priority") else {
            return;
        };

        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"").unwrap();
        let dir = root.path().parent().unwrap().join("Perch/agent-status");
        std::fs::create_dir_all(&dir).unwrap();
        let add = |name: &str, account: &str, epoch: u64, mtime: u64| {
            let p = dir.join(format!("claude-{name}.json"));
            std::fs::write(&p,serde_json::json!({"provider":"Claude","account":account,"updated_at":epoch,"quota":[{"type":"window","used_percent":50}]}).to_string()).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime))
                .unwrap();
        };
        add("abc", "A", 1700000000, 1700000000);
        let (mut w, _) = TranscriptWatch::attach(path).unwrap();
        add("fresh", "A", 1700000300, 1700000100);
        add("late", "A", 1700000200, 1700000200);
        let q = claude::poll(&mut w).unwrap().quota.unwrap();
        assert_eq!(
            q.updated_at
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1700000300
        );
    }

    #[test]
    fn check127_same_file_rewrite() {
        let Some(root) = review_isolate("check127_same_file_rewrite") else {
            return;
        };
        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"old\n").unwrap();
        let (mut w, _) = TranscriptWatch::attach(path.clone()).unwrap();
        std::fs::write(&path, b"new\n").unwrap();
        assert_eq!(w.read_new_lines().unwrap(), vec!["new"]);
    }

    #[test]
    fn check127_same_file_partial() {
        let Some(root) = review_isolate("check127_same_file_partial") else {
            return;
        };
        let path = root.path().join("abc.jsonl");
        std::fs::write(&path, b"abc").unwrap();
        let (mut w, _) = TranscriptWatch::attach(path.clone()).unwrap();
        assert!(w.read_new_lines().unwrap().is_empty());
        std::fs::write(&path, b"new record\n").unwrap();
        assert_eq!(w.read_new_lines().unwrap(), vec!["new record"]);
    }

    #[test]
    fn check127_recent_history() {
        let Some(root) = review_isolate("check127_recent_history") else {
            return;
        };
        let (mut a, path, lock) = locked_store(&root);
        drop(lock);
        let old = root.path().join("old");
        std::fs::create_dir(&old).unwrap();
        let mut main: crate::persist::SessionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        main.recent_cwds.push(old.clone());
        std::fs::write(&path, serde_json::to_vec(&main).unwrap()).unwrap();
        a.flush_store_if_dirty();
        let first: crate::persist::SessionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(first.recent_cwds.contains(&old));
        a.store_dirty = true;
        a.flush_store_if_dirty();
        assert!(
            crate::persist::load().store.recent_cwds.contains(&old),
            "older recent cwd vanished on second flush"
        );
    }

    fn stored_for(id: Option<u32>, note: &str) -> crate::persist::StoredSession {
        crate::persist::StoredSession {
            shell: crate::session::ShellKind::Cmd,
            command: format!("echo {}", id.unwrap_or(0)),
            cwd: "D:/stress".into(),
            custom_title: None,
            note: Some(note.to_string()),
            chat_id: id,
            was_agent: false,
            resume_command: None,
            agent_active: None,
            agent_launcher: None,
        }
    }

    #[test]
    fn check130_late_lock_close_100() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check130_late_lock_close_100") else {
            return;
        };
        let path = root.path().parent().unwrap().join("Perch/sessions.json");
        let mut store = crate::persist::SessionStore {
            sessions: (0..100)
                .map(|id| stored_for(Some(id), &format!("note {id}")))
                .collect(),
            recent_cwds: vec![],
        };
        assert!(matches!(
            crate::persist::save_merged(&store),
            crate::persist::SaveOutcome::Committed(_)
        ));
        for round in 0..100u32 {
            let mut before = crate::persist::load().store;
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            let closed = before.sessions.remove(round as usize);
            before.sessions[0].note = Some(format!("edit {round}"));
            before.sessions.push(stored_for(Some(1000 + round), "new"));
            assert!(matches!(
                crate::persist::save_merged(&before),
                crate::persist::SaveOutcome::Pending
            ));
            drop(lock);
            let loaded = crate::persist::load();
            assert!(loaded.error.is_none(), "round {round}: {:?}", loaded.error);
            assert_eq!(loaded.store.sessions, before.sessions, "round {round}");
            assert!(!loaded.store.sessions.contains(&closed));
            store = loaded.store;
        }
        assert_eq!(store.sessions.len(), 100);
    }

    #[test]
    fn check130_close_last_legacy_and_offline() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check130_close_last_legacy_and_offline") else {
            return;
        };
        let path = root.path().parent().unwrap().join("Perch/sessions.json");
        let legacy = stored_for(None, "legacy");
        let offline = stored_for(Some(7), "offline");
        let main = crate::persist::SessionStore {
            sessions: vec![legacy.clone(), offline.clone()],
            recent_cwds: vec![std::path::PathBuf::from("Z:/offline")],
        };
        assert!(matches!(
            crate::persist::save_merged(&main),
            crate::persist::SaveOutcome::Committed(_)
        ));
        let mut loaded = crate::persist::load();
        assert_eq!(loaded.store, main);
        loaded.store.sessions[0].custom_title = Some("edited legacy".into());
        assert!(matches!(
            crate::persist::save_merged(&loaded.store),
            crate::persist::SaveOutcome::Committed(_)
        ));
        assert_eq!(crate::persist::load().store, loaded.store);

        let mut before = crate::persist::load().store;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        before.sessions.clear();
        assert!(matches!(
            crate::persist::save_merged(&before),
            crate::persist::SaveOutcome::Pending
        ));
        drop(lock);
        let after = crate::persist::load();
        assert!(after.error.is_none());
        assert!(after.store.sessions.is_empty());
        assert!(!path.with_extension("json.new").exists());
    }

    #[test]
    fn check130_both_files_locked() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check130_both_files_locked") else {
            return;
        };
        let path = root.path().parent().unwrap().join("Perch/sessions.json");
        let pending = path.with_extension("json.new");
        let main = crate::persist::SessionStore {
            sessions: vec![stored_for(Some(10), "main")],
            recent_cwds: vec![],
        };
        assert!(matches!(
            crate::persist::save_merged(&main),
            crate::persist::SaveOutcome::Committed(_)
        ));
        let main_lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let mut first = loaded.store;
        first.sessions.push(stored_for(Some(20), "pending"));
        assert!(matches!(
            crate::persist::save_merged(&first),
            crate::persist::SaveOutcome::Pending
        ));
        let pending_lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&pending)
            .unwrap();
        let both = crate::persist::load();
        assert!(both.error.is_some());
        let mut second = both.store;
        second.sessions.push(stored_for(Some(30), "alternate"));
        assert!(matches!(
            crate::persist::save_merged(&second),
            crate::persist::SaveOutcome::Pending
        ));
        drop(pending_lock);
        drop(main_lock);
        let loaded = crate::persist::load();
        assert!(loaded.error.is_none(), "{:?}", loaded.error);
        let mut ids: Vec<_> = loaded
            .store
            .sessions
            .iter()
            .filter_map(|session| session.chat_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec![10, 20, 30]);
        assert!(!pending.exists());
        assert!(!path.with_extension("json.new2").exists());
    }

    #[test]
    fn check130_external_main_update() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check130_external_main_update") else {
            return;
        };
        let path = root.path().parent().unwrap().join("Perch/sessions.json");
        let base = crate::persist::SessionStore {
            sessions: vec![
                stored_for(Some(1), "a"),
                stored_for(Some(2), "b"),
                stored_for(Some(3), "c"),
            ],
            recent_cwds: vec![],
        };
        assert!(matches!(
            crate::persist::save_merged(&base),
            crate::persist::SaveOutcome::Committed(_)
        ));
        let _ = crate::persist::load();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let mut target = base.clone();
        target.sessions.retain(|session| session.chat_id != Some(1));
        target.sessions[0].note = Some("target edit".into());
        target.sessions.push(stored_for(Some(4), "target new"));
        assert!(matches!(
            crate::persist::save_merged(&target),
            crate::persist::SaveOutcome::Pending
        ));
        drop(lock);
        let mut external = base.clone();
        external.sessions[1].note = Some("external edit".into());
        external.sessions.push(stored_for(Some(5), "external new"));
        std::fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        let store = loaded.store;
        assert!(!store.sessions.iter().any(|s| s.chat_id == Some(1)));
        assert!(store
            .sessions
            .iter()
            .any(|s| s.chat_id == Some(2) && s.note.as_deref() == Some("target edit")));
        assert!(store.sessions.iter().any(|s| s.chat_id == Some(4)));
        assert!(store.sessions.iter().any(|s| s.chat_id == Some(5)));
        assert!(store
            .sessions
            .iter()
            .any(|s| s.chat_id.is_none() && s.custom_title.is_some()));
    }

    #[test]
    fn check130_legacy_and_unknown_pending() {
        let Some(root) = review_isolate("check130_legacy_and_unknown_pending") else {
            return;
        };
        let path = root.path().parent().unwrap().join("Perch/sessions.json");
        let pending = path.with_extension("json.new");
        let main = crate::persist::SessionStore {
            sessions: vec![stored_for(Some(10), "main")],
            recent_cwds: vec![],
        };
        assert!(matches!(
            crate::persist::save_merged(&main),
            crate::persist::SaveOutcome::Committed(_)
        ));
        let legacy = crate::persist::SessionStore {
            sessions: vec![stored_for(Some(20), "legacy")],
            recent_cwds: vec![],
        };
        std::fs::write(&pending, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_none());
        let mut ids: Vec<_> = loaded
            .store
            .sessions
            .iter()
            .filter_map(|s| s.chat_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec![10, 20]);
        assert!(!pending.exists());

        let unknown = br#"{"version":999,"kind":"replace","sessions":[],"recent_cwds":[]}"#;
        std::fs::write(&pending, unknown).unwrap();
        let loaded = crate::persist::load();
        assert!(loaded.error.is_some());
        assert_eq!(loaded.store.sessions.len(), 2);
        assert_eq!(std::fs::read(&pending).unwrap(), unknown);
        let _ = std::fs::remove_file(&pending);
    }

    fn fault_store(ids: &[u32]) -> crate::persist::SessionStore {
        crate::persist::SessionStore {
            sessions: ids
                .iter()
                .map(|id| stored_for(Some(*id), &format!("n{id}")))
                .collect(),
            recent_cwds: vec![],
        }
    }

    fn fault_ids(store: crate::persist::SessionStore) -> Vec<u32> {
        store
            .sessions
            .into_iter()
            .filter_map(|s| s.chat_id)
            .collect()
    }

    #[test]
    fn check131_dual_unlock_before_first_flush_100() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check131_dual_unlock_before_first_flush_100") else {
            return;
        };
        let dir = root.path().parent().unwrap().join("Perch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let pending = dir.join("sessions.json.new");
        let alt = dir.join("sessions.json.new2");
        let lock = |p: &std::path::Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(p)
                .unwrap()
        };
        for round in 0..100 {
            for file in [&pending, &alt] {
                let _ = std::fs::remove_file(file);
            }
            std::fs::write(&path, serde_json::to_vec(&fault_store(&[10])).unwrap()).unwrap();
            assert_eq!(fault_ids(crate::persist::load().store), vec![10]);
            let main_guard = lock(&path);
            assert!(matches!(
                crate::persist::save_merged(&fault_store(&[10, 20])),
                crate::persist::SaveOutcome::Pending
            ));
            drop(main_guard);
            let both = [lock(&path), lock(&pending)];
            assert!(crate::persist::load().store.sessions.is_empty());
            drop(both);
            assert!(matches!(
                crate::persist::save_merged(&fault_store(&[30])),
                crate::persist::SaveOutcome::Committed(_)
            ));
            assert_eq!(
                fault_ids(crate::persist::load().store),
                vec![10, 20, 30],
                "round {round}"
            );
            assert_eq!(
                fault_ids(crate::persist::load().store),
                vec![10, 20, 30],
                "round {round} reload"
            );
        }
    }

    #[test]
    fn check131_delete_while_pending_locked_100() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check131_delete_while_pending_locked_100") else {
            return;
        };
        let dir = root.path().parent().unwrap().join("Perch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let pending = dir.join("sessions.json.new");
        let alt = dir.join("sessions.json.new2");
        let lock = |p: &std::path::Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(p)
                .unwrap()
        };
        for round in 0..100 {
            for file in [&pending, &alt] {
                let _ = std::fs::remove_file(file);
            }
            std::fs::write(&path, serde_json::to_vec(&fault_store(&[10])).unwrap()).unwrap();
            assert_eq!(fault_ids(crate::persist::load().store), vec![10]);
            let main_guard = lock(&path);
            assert!(matches!(
                crate::persist::save_merged(&fault_store(&[10, 20])),
                crate::persist::SaveOutcome::Pending
            ));
            drop(main_guard);
            let pending_guard = lock(&pending);
            let mut current = crate::persist::load().store;
            assert_eq!(fault_ids(current.clone()), vec![10]);
            let closed = current.sessions.remove(0);
            crate::persist::note_removed(&closed);
            current.sessions.push(stored_for(Some(30), "n30"));
            assert!(matches!(
                crate::persist::save_merged(&current),
                crate::persist::SaveOutcome::Pending
            ));
            drop(pending_guard);
            assert_eq!(
                fault_ids(crate::persist::load().store),
                vec![20, 30],
                "round {round}"
            );
            assert_eq!(
                fault_ids(crate::persist::load().store),
                vec![20, 30],
                "round {round} reload"
            );
        }
    }

    #[test]
    fn check131_unknown_backup_protected_100() {
        let Some(root) = review_isolate("check131_unknown_backup_protected_100") else {
            return;
        };
        let dir = root.path().parent().unwrap().join("Perch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let pending = dir.join("sessions.json.new");
        let alt = dir.join("sessions.json.new2");
        let future = br#"{"version":99,"kind":"delta","target":{"sessions":[]}}"#;
        let invalid = b"{";
        for round in 0..100 {
            for file in [&pending, &alt] {
                let _ = std::fs::remove_file(file);
            }
            std::fs::write(&path, serde_json::to_vec(&fault_store(&[10])).unwrap()).unwrap();
            assert_eq!(fault_ids(crate::persist::load().store), vec![10]);
            match round % 3 {
                0 => {
                    std::fs::write(&alt, future).unwrap();
                    assert!(crate::persist::load().error.is_some());
                    assert!(matches!(
                        crate::persist::save_merged(&fault_store(&[10, 30])),
                        crate::persist::SaveOutcome::Failed
                    ));
                    assert_eq!(std::fs::read(&alt).unwrap(), future);
                    assert!(!pending.exists());
                }
                1 => {
                    std::fs::write(&pending, invalid).unwrap();
                    assert!(crate::persist::load().error.is_some());
                    assert!(matches!(
                        crate::persist::save_merged(&fault_store(&[10, 30])),
                        crate::persist::SaveOutcome::Pending
                    ));
                    assert_eq!(std::fs::read(&pending).unwrap(), invalid);
                    assert!(alt.exists());
                    let loaded = crate::persist::load();
                    assert!(loaded.error.is_some());
                    assert_eq!(fault_ids(loaded.store), vec![10]);
                    let _ = std::fs::remove_file(&pending);
                    let recovered = crate::persist::load();
                    assert!(recovered.error.is_none());
                    assert_eq!(fault_ids(recovered.store), vec![10, 30]);
                }
                _ => {
                    std::fs::write(&pending, invalid).unwrap();
                    std::fs::write(&alt, future).unwrap();
                    assert!(crate::persist::load().error.is_some());
                    assert!(matches!(
                        crate::persist::save_merged(&fault_store(&[10, 30])),
                        crate::persist::SaveOutcome::Failed
                    ));
                    assert_eq!(std::fs::read(&pending).unwrap(), invalid);
                    assert_eq!(std::fs::read(&alt).unwrap(), future);
                }
            }
        }
    }

    #[test]
    fn check131_stats_repeated_flush_100() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(root) = review_isolate("check131_stats_repeated_flush_100") else {
            return;
        };
        let dir = root.path().parent().unwrap().join("Perch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stats.json");
        let pending = dir.join("stats.json.new");
        let entry = |i: u64| -> crate::stats::StatsEntry {
            serde_json::from_value(serde_json::json!({"at":i,"agent":"Codex","tokens_total":i}))
                .unwrap()
        };
        for round in 0..100 {
            let _ = std::fs::remove_file(&pending);
            let mut old = crate::stats::StatsStore::default();
            old.record(entry(1));
            std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
            let guard = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            let mut app = crate::app::App::new(crate::config::Config::default(), None);
            app.load_persistent(&Default::default(), crate::stats::load());
            drop(guard);
            let mut expected = vec![1u64];
            for value in [2u64, 3] {
                app.stats.record(entry(value));
                expected.push(value);
                app.stats_dirty = true;
                app.flush_stats_if_dirty();
                let on_disk: crate::stats::StatsStore =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                let disk_values: Vec<u64> = on_disk.entries.iter().map(|e| e.at).collect();
                let memory_values: Vec<u64> = app.stats.entries.iter().map(|e| e.at).collect();
                assert_eq!(disk_values, expected, "round {round} disk");
                assert_eq!(memory_values, expected, "round {round} memory");
            }
            app.stats_dirty = true;
            app.flush_stats_if_dirty();
            let on_disk: crate::stats::StatsStore =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                on_disk.entries.iter().map(|e| e.at).collect::<Vec<_>>(),
                vec![1, 2, 3],
                "round {round} repeat save"
            );
            assert!(!app.stats_dirty);
        }
    }
}
