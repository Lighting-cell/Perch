use crate::metrics::{AccountQuota, AgentMetrics};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

pub type SessionId = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellKind {
    #[default]
    Cmd,
    PowerShell,
}

impl ShellKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cmd => "cmd",
            Self::PowerShell => "PowerShell",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Cmd => Self::PowerShell,
            Self::PowerShell => Self::Cmd,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentKind {
    ClaudeCode,
    Codex,
    KimiCode,
    Qoder,
    Other { label: String },
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConnectionKind {
    #[default]
    Local,
    Ssh,
    Wsl,
    Docker,
    Remote,
}

impl ConnectionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "本地",
            Self::Ssh => "SSH",
            Self::Wsl => "WSL",
            Self::Docker => "Docker",
            Self::Remote => "远程",
        }
    }

    pub fn is_remote(self) -> bool {
        !matches!(self, Self::Local)
    }
}

impl AgentKind {
    pub fn launcher(&self) -> Option<&'static str> {
        Some(match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude",
            Self::KimiCode => "kimi",
            Self::Qoder => "qodercli",
            Self::Other { label } => match label.as_str() {
                "MiniMax Code" => "mcode",
                "Gemini" => "gemini",
                "Qwen" => "qwen",
                "OpenCode" => "opencode",
                "Aider" => "aider",
                "Cursor" => "cursor-agent",
                "Goose" => "goose",
                "Amp" => "amp",
                "Cline" => "cline",
                "Crush" => "crush",
                _ => return None,
            },
            Self::Unknown => return None,
        })
    }

    pub fn label(&self) -> &str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::KimiCode => "Kimi Code",
            Self::Qoder => "Qoder",
            Self::Other { label } => label.as_str(),
            Self::Unknown => "未知",
        }
    }

    pub fn short_label(&self) -> &str {
        match self {
            Self::ClaudeCode => "Claude",
            Self::Codex => "Codex",
            Self::KimiCode => "Kimi",
            Self::Qoder => "Qoder",
            Self::Other { label } => label.as_str(),
            Self::Unknown => "未知",
        }
    }

    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Running,
    WaitingInput,
    Idle,
    Completed,
    Exited { code: Option<i32> },
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::WaitingInput => "等待输入",
            Self::Idle => "空闲",
            Self::Completed => "完成",
            Self::Exited { .. } => "已退出",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Exited { .. })
    }
}

#[derive(Clone, Debug)]
pub struct SessionSpec {
    pub shell: ShellKind,
    pub command: String,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Activity {
    pub summary: String,
    pub tool: Option<String>,
    pub last_at: Option<SystemTime>,
}

pub struct Session {
    pub id: SessionId,
    pub spec: SessionSpec,
    pub title: String,
    pub state: SessionState,
    pub agent: AgentKind,
    pub agent_active: bool,
    pub was_agent: bool,
    pub resume_command: Option<String>,
    pub restoring_agent: bool,
    pub agent_launch_pending_until: Option<Instant>,
    pub connection: ConnectionKind,
    pub pid: Option<u32>,
    pub agent_pid: Option<u32>,
    pub agent_cwd: Option<PathBuf>,
    pub shell_cwd: Option<PathBuf>,
    pub chat_id: Option<u32>,
    pub created: Instant,
    pub started_wall: SystemTime,
    pub ended: Option<Instant>,
    pub last_output: Option<Instant>,
    pub activity: Activity,
    pub metrics: AgentMetrics,
    pub quota: Option<AccountQuota>,
    pub pending_running_until: Option<Instant>,
    pub pending_waiting: Option<Instant>,
    pub custom_title: Option<String>,
    pub note: Option<String>,
    pub waiting_alert: bool,
}

impl Session {
    pub fn new(id: SessionId, spec: SessionSpec, pid: Option<u32>) -> Self {
        let title = if spec.command.trim().is_empty() {
            spec.cwd
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| spec.shell.label().to_string())
        } else {
            spec.command.clone()
        };
        Self {
            id,
            title,
            spec,
            state: SessionState::Idle,
            agent: AgentKind::Unknown,
            agent_active: false,
            was_agent: false,
            resume_command: None,
            restoring_agent: false,
            agent_launch_pending_until: None,
            connection: ConnectionKind::Local,
            pid,
            agent_pid: None,
            agent_cwd: None,
            shell_cwd: None,
            chat_id: None,
            created: Instant::now(),
            started_wall: SystemTime::now(),
            ended: None,
            last_output: None,
            activity: Activity::default(),
            metrics: AgentMetrics::default(),
            quota: None,
            pending_running_until: None,
            pending_waiting: None,
            custom_title: None,
            note: None,
            waiting_alert: false,
        }
    }

    pub fn duration(&self) -> Duration {
        self.ended
            .unwrap_or_else(Instant::now)
            .duration_since(self.created)
    }

    pub fn effective_cwd(&self) -> &std::path::Path {
        self.agent_cwd
            .as_deref()
            .or(self.shell_cwd.as_deref())
            .unwrap_or(&self.spec.cwd)
    }

    pub fn set_agent_cwd(&mut self, cwd: PathBuf) {
        if self.spec.command.trim().is_empty() {
            if let Some(name) = folder_name(&cwd) {
                self.title = name;
            }
        }
        self.agent_cwd = Some(cwd);
    }

    pub fn set_shell_cwd(&mut self, cwd: PathBuf) {
        if self.spec.command.trim().is_empty() && self.agent_cwd.is_none() {
            if let Some(name) = folder_name(&cwd) {
                self.title = name;
            }
        }
        self.shell_cwd = Some(cwd);
    }

    pub fn note_agent_submitted(&mut self, now: Instant) {
        if self.agent_active && self.agent.is_known() && !self.state.is_terminal() {
            self.state = SessionState::Running;
            self.waiting_alert = false;
            self.pending_waiting = None;
            self.pending_running_until = Some(now + Duration::from_secs(5));
        }
    }

    pub fn mark_exited(&mut self, code: Option<i32>) {
        if self.state.is_terminal() {
            if code.is_some() {
                self.state = SessionState::Exited { code };
            }
        } else {
            self.state = SessionState::Exited { code };
            self.ended = Some(Instant::now());
        }
    }
}

fn folder_name(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}
