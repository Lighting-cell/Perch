use super::process::{normalize_cwd, ProcRow};
use crate::config::ProviderPattern;
use crate::session::{AgentKind, ConnectionKind};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub struct AgentMatch {
    pub kind: AgentKind,
    pub pid: u32,
    pub score: u8,
    pub evidence: String,
    pub cwd: Option<PathBuf>,
    pub started_at: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionMatch {
    pub kind: ConnectionKind,
    pub pid: u32,
    pub evidence: String,
}

/// Finds an active remote/virtual shell below the Perch-owned shell.  This is
/// deliberately independent of Agent detection: an Agent may be running over
/// SSH, and a plain shell may enter SSH/WSL/Docker without an Agent.
pub fn detect_connection_with(rows: &[ProcRow], shell_pid: u32) -> Option<ConnectionMatch> {
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(parent) = row.ppid {
            children.entry(parent).or_default().push(index);
        }
    }
    let mut queue = VecDeque::from([(shell_pid, 0u8)]);
    let mut seen = HashSet::new();
    let mut best: Option<(ConnectionMatch, u8)> = None;
    while let Some((pid, depth)) = queue.pop_front() {
        if depth >= 6 || !seen.insert(pid) {
            continue;
        }
        let Some(kids) = children.get(&pid) else {
            continue;
        };
        for &index in kids {
            let row = &rows[index];
            let child_depth = depth + 1;
            if let Some((kind, evidence)) = connection_signature(row) {
                let replace = best
                    .as_ref()
                    .is_none_or(|(_, previous_depth)| child_depth < *previous_depth);
                if replace {
                    best = Some((
                        ConnectionMatch {
                            kind,
                            pid: row.pid,
                            evidence,
                        },
                        child_depth,
                    ));
                }
            }
            queue.push_back((row.pid, child_depth));
        }
    }
    best.map(|(connection, _)| connection)
}

fn connection_signature(row: &ProcRow) -> Option<(ConnectionKind, String)> {
    let base = row.exe.trim_end_matches(".exe");
    let cmd = &row.cmdline;
    if matches!(base, "ssh" | "plink" | "tsh" | "mosh" | "telnet" | "sftp") {
        return Some((ConnectionKind::Ssh, format!("exe={}", row.exe)));
    }
    if base == "wsl" || base.starts_with("wsl-") {
        return Some((ConnectionKind::Wsl, format!("exe={}", row.exe)));
    }
    if base == "docker" && cmdline_has_token(cmd, "exec") {
        return Some((
            ConnectionKind::Docker,
            format!("exe={} cmdline=exec", row.exe),
        ));
    }
    if base == "kubectl" && cmdline_has_token(cmd, "exec") {
        return Some((
            ConnectionKind::Remote,
            format!("exe={} cmdline=exec", row.exe),
        ));
    }
    if cmdline_has_token(cmd, "enter-pssession")
        || cmdline_has_token(cmd, "new-pssession")
        || cmdline_has_token(cmd, "invoke-command")
    {
        return Some((ConnectionKind::Remote, format!("cmdline={}", cmd)));
    }
    None
}

pub fn detect_agent_with(
    rows: &[ProcRow],
    shell_pid: u32,
    providers: &[ProviderPattern],
) -> Option<AgentMatch> {
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(parent) = row.ppid {
            children.entry(parent).or_default().push(index);
        }
    }

    let mut queue = VecDeque::new();
    queue.push_back((shell_pid, 0u8));
    let mut seen = HashSet::new();
    let mut best: Option<(AgentMatch, u8)> = None;

    while let Some((pid, depth)) = queue.pop_front() {
        if depth >= 5 || !seen.insert(pid) {
            continue;
        }
        let Some(kids) = children.get(&pid) else {
            continue;
        };
        for &index in kids {
            let row = &rows[index];
            if is_infrastructure(&row.exe) {
                continue;
            }
            let child_depth = depth + 1;
            if let Some((kind, score, evidence)) =
                signature(row).or_else(|| configured_signature(row, providers))
            {
                let better = match &best {
                    None => true,
                    Some((current, current_depth)) => {
                        score > current.score
                            || (score == current.score && child_depth < *current_depth)
                    }
                };
                if better {
                    best = Some((
                        AgentMatch {
                            kind,
                            pid: row.pid,
                            score,
                            evidence,
                            cwd: row.cwd.as_deref().map(normalize_cwd),
                            started_at: row.started_at,
                        },
                        child_depth,
                    ));
                }
            }
            queue.push_back((row.pid, child_depth));
        }
    }

    best.map(|(agent, _)| agent)
}

fn is_infrastructure(exe: &str) -> bool {
    exe == "conhost.exe"
        || exe == "openconsole.exe"
        || exe == "winpty-agent.exe"
        || exe.starts_with("conhost")
}

fn signature(row: &ProcRow) -> Option<(AgentKind, u8, String)> {
    let base = row.exe.trim_end_matches(".exe");
    let cmd = &row.cmdline;
    let claude_token = cmd.contains("claude-code")
        || cmd.contains("@anthropic-ai/claude")
        || cmd.contains("claude-code/cli");
    let codex_token = cmd.contains("codex");
    let kimi_token = cmd.contains("kimi");

    if base == "claude" || base.starts_with("claude") {
        return Some((AgentKind::ClaudeCode, 100, format!("exe={}", row.exe)));
    }
    if base == "codex" || base.starts_with("codex") {
        return Some((AgentKind::Codex, 100, format!("exe={}", row.exe)));
    }
    if base == "kimi" || base.starts_with("kimi") {
        return Some((AgentKind::KimiCode, 95, format!("exe={}", row.exe)));
    }

    if matches!(base, "node" | "bun" | "deno") {
        if claude_token {
            return Some((
                AgentKind::ClaudeCode,
                92,
                format!("exe={} cmdline=claude-code", row.exe),
            ));
        }
        if codex_token {
            return Some((
                AgentKind::Codex,
                82,
                format!("exe={} cmdline=codex", row.exe),
            ));
        }
        if kimi_token {
            return Some((
                AgentKind::KimiCode,
                82,
                format!("exe={} cmdline=kimi", row.exe),
            ));
        }
    }

    if matches!(base, "python" | "python3" | "pythonw" | "py") && kimi_token {
        return Some((
            AgentKind::KimiCode,
            88,
            format!("exe={} cmdline=kimi", row.exe),
        ));
    }

    let qoder_token = cmdline_has_token(cmd, "qoder")
        || cmdline_has_token(cmd, "qodercli")
        || cmdline_has_token(cmd, "qoderclicn")
        || cmdline_has_token(cmd, "qodercn");
    if base.starts_with("qoder") || base == "qodercn" {
        return Some((AgentKind::Qoder, 98, format!("exe={}", row.exe)));
    }
    if matches!(
        base,
        "node" | "bun" | "deno" | "python" | "python3" | "pythonw" | "py"
    ) && qoder_token
    {
        return Some((
            AgentKind::Qoder,
            92,
            format!("exe={} cmdline=qoder", row.exe),
        ));
    }

    for (pattern, label) in OTHER_AGENTS {
        if base == *pattern || base.starts_with(&format!("{pattern}-")) {
            return Some((
                AgentKind::Other {
                    label: (*label).to_string(),
                },
                70,
                format!("exe={}", row.exe),
            ));
        }
    }

    if matches!(
        base,
        "node" | "bun" | "deno" | "python" | "python3" | "pythonw" | "py"
    ) {
        for (pattern, label) in OTHER_AGENTS {
            if cmdline_has_token(cmd, pattern) {
                return Some((
                    AgentKind::Other {
                        label: (*label).to_string(),
                    },
                    68,
                    format!("exe={} cmdline={}", row.exe, pattern),
                ));
            }
        }
    }

    None
}

fn cmdline_has_token(cmdline: &str, token: &str) -> bool {
    cmdline
        .split(|character: char| {
            !character.is_ascii_alphanumeric() && character != '-' && character != '_'
        })
        .any(|part| part.eq_ignore_ascii_case(token))
}

fn configured_signature(
    row: &ProcRow,
    providers: &[ProviderPattern],
) -> Option<(AgentKind, u8, String)> {
    let base = row.exe.trim_end_matches(".exe");
    for provider in providers {
        for pattern in &provider.process {
            let pattern = pattern.trim().trim_end_matches(".exe").to_ascii_lowercase();
            if pattern.is_empty() {
                continue;
            }
            if base == pattern || row.cmdline.contains(&pattern) {
                return Some((
                    AgentKind::Other {
                        label: provider.label.clone(),
                    },
                    75,
                    format!("configured={pattern}"),
                ));
            }
        }
    }
    None
}

const OTHER_AGENTS: &[(&str, &str)] = &[
    ("gemini", "Gemini"),
    ("qwen", "Qwen"),
    ("opencode", "OpenCode"),
    ("aider", "Aider"),
    ("cursor-agent", "Cursor"),
    ("goose", "Goose"),
    ("amp", "Amp"),
    ("cline", "Cline"),
    ("crush", "Crush"),
    ("mcode", "MiniMax Code"),
    ("mcode-tools", "MiniMax Code"),
    ("minimax-code", "MiniMax Code"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: Option<u32>, exe: &str, cmdline: &str) -> ProcRow {
        ProcRow {
            pid,
            ppid,
            exe: exe.to_string(),
            cmdline: cmdline.to_string(),
            started_at: SystemTime::UNIX_EPOCH,
            cwd: None,
        }
    }

    #[test]
    fn detects_agent_started_from_shell_with_its_own_cwd() {
        let mut agent = row(101, Some(100), "codex.exe", "codex.exe");
        agent.cwd = Some(PathBuf::from(r"D:\work\project"));
        let rows = vec![row(100, None, "powershell.exe", "powershell.exe"), agent];
        let detected = detect_agent_with(&rows, 100, &[]).unwrap();
        assert_eq!(detected.kind, AgentKind::Codex);
        assert_eq!(
            detected.cwd.as_deref(),
            Some(std::path::Path::new(r"D:\work\project"))
        );
    }

    #[test]
    fn detects_ssh_and_virtual_shell_connections() {
        let rows = vec![
            row(100, None, "powershell.exe", "powershell.exe"),
            row(101, Some(100), "ssh.exe", "ssh user@example.com"),
        ];
        let connection = detect_connection_with(&rows, 100).unwrap();
        assert_eq!(connection.kind, ConnectionKind::Ssh);
        assert_eq!(connection.pid, 101);

        let rows = vec![
            row(100, None, "cmd.exe", "cmd.exe"),
            row(102, Some(100), "wsl.exe", "wsl.exe -d Ubuntu"),
        ];
        assert_eq!(
            detect_connection_with(&rows, 100).unwrap().kind,
            ConnectionKind::Wsl
        );
    }

    #[test]
    fn detects_claude_under_node() {
        let rows = vec![
            row(100, None, "cmd.exe", "cmd.exe /k claude"),
            row(101, Some(100), "conhost.exe", "conhost.exe 0x4"),
            row(
                102,
                Some(100),
                "node.exe",
                "node.exe c:\\npm\\claude-code\\cli.js",
            ),
        ];
        let agent = detect_agent_with(&rows, 100, &[]).unwrap();
        assert_eq!(agent.kind, AgentKind::ClaudeCode);
        assert_eq!(agent.pid, 102);
    }

    #[test]
    fn ignores_ordinary_long_running_shell_commands() {
        let rows = vec![
            row(100, None, "cmd.exe", "cmd.exe /k"),
            row(101, Some(100), "node.exe", "node.exe server.js"),
            row(102, Some(100), "python.exe", "python.exe build.py"),
        ];
        assert!(detect_agent_with(&rows, 100, &[]).is_none());
    }

    #[test]
    fn detects_configured_and_builtin_other_agents() {
        let rows = [
            row(100, None, "cmd.exe", "cmd.exe"),
            row(101, Some(100), "myagent.exe", "myagent.exe"),
            row(102, Some(100), "gemini.exe", "gemini.exe"),
        ];
        let providers = vec![ProviderPattern {
            label: "MyAgent".to_string(),
            process: vec!["myagent".to_string()],
        }];
        let my = detect_agent_with(&rows[..2], 100, &providers).unwrap();
        assert_eq!(
            my.kind,
            AgentKind::Other {
                label: "MyAgent".to_string()
            }
        );
        let gemini = detect_agent_with(&rows[..3], 100, &[]).unwrap();
        assert!(matches!(gemini.kind, AgentKind::Other { .. }));
    }

    #[test]
    fn detects_qoder_under_node() {
        let rows = vec![
            row(100, None, "cmd.exe", "cmd.exe"),
            row(
                101,
                Some(100),
                "node.exe",
                "node.exe c:\\qoder\\qoderclicn.js",
            ),
        ];
        let agent = detect_agent_with(&rows, 100, &[]).unwrap();
        assert_eq!(agent.kind, AgentKind::Qoder);
        assert_eq!(agent.pid, 101);
    }

    #[test]
    fn detects_minimax_mcode_under_node() {
        let rows = vec![
            row(100, None, "cmd.exe", "cmd.exe"),
            row(101, Some(100), "node.exe", "node.exe c:\\minimax\\mcode.js"),
        ];
        let agent = detect_agent_with(&rows, 100, &[]).unwrap();
        assert_eq!(
            agent.kind,
            AgentKind::Other {
                label: "MiniMax Code".to_string()
            }
        );
    }

    #[test]
    fn prefers_exe_signature_over_node_heuristic() {
        let rows = vec![
            row(100, None, "powershell.exe", "powershell.exe"),
            row(101, Some(100), "codex.exe", "codex.exe"),
            row(102, Some(100), "node.exe", "node.exe claude-code"),
        ];
        let agent = detect_agent_with(&rows, 100, &[]).unwrap();
        assert_eq!(agent.kind, AgentKind::Codex);
        assert_eq!(agent.pid, 101);
    }
}
