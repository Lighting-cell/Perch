pub mod codex_threads;
pub mod detect;
pub mod probe;
pub mod process;
pub mod transcript;
pub mod watcher;

use crate::metrics::{AccountQuota, AgentMetrics};
use crate::session::{Activity, SessionState};

#[derive(Clone, Debug)]
pub struct Observation {
    pub state: SessionState,
    pub activity: Activity,
    pub confidence: u8,
    pub evidence: String,
}

#[derive(Clone, Debug, Default)]
pub struct SessionUpdate {
    pub observation: Option<Observation>,
    pub metrics: Option<AgentMetrics>,
    pub quota: Option<AccountQuota>,
}
