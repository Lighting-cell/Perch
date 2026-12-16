use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

#[derive(Clone, Debug)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub exe: String,
    pub cmdline: String,
    pub started_at: SystemTime,
    pub cwd: Option<PathBuf>,
}

pub fn normalize_cwd(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let trimmed = if stripped.len() > 3 {
        stripped.trim_end_matches(['\\', '/'])
    } else {
        stripped
    };
    PathBuf::from(trimmed)
}

pub struct ProcessTable {
    system: System,
}

impl ProcessTable {
    pub fn new() -> Self {
        let mut system = System::new();
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind());
        Self { system }
    }

    pub fn refresh(&mut self, roots: &[u32]) -> Vec<ProcRow> {
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );

        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (pid, process) in self.system.processes() {
            if let Some(parent) = process.parent() {
                children
                    .entry(parent.as_u32())
                    .or_default()
                    .push(pid.as_u32());
            }
        }
        let mut include: HashSet<u32> = roots.iter().copied().collect();
        let mut queue: Vec<u32> = roots.to_vec();
        while let Some(pid) = queue.pop() {
            if let Some(kids) = children.get(&pid) {
                for kid in kids {
                    if include.insert(*kid) {
                        queue.push(*kid);
                    }
                }
            }
        }
        if include.is_empty() {
            return Vec::new();
        }
        let pids: Vec<Pid> = include.iter().map(|pid| Pid::from_u32(*pid)).collect();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            false,
            refresh_kind(),
        );

        let mut rows = Vec::with_capacity(include.len());
        for (pid, process) in self.system.processes() {
            if !include.contains(&pid.as_u32()) {
                continue;
            }
            let exe = process
                .exe()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| process.name().to_string_lossy().to_ascii_lowercase());
            let cmdline = process
                .cmd()
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            let start = process.start_time();
            let started_at = if start > 0 {
                UNIX_EPOCH
                    .checked_add(Duration::from_secs(start))
                    .unwrap_or(UNIX_EPOCH)
            } else {
                SystemTime::now()
                    .checked_sub(Duration::from_secs(process.run_time()))
                    .unwrap_or(UNIX_EPOCH)
            };
            rows.push(ProcRow {
                pid: pid.as_u32(),
                ppid: process.parent().map(Pid::as_u32),
                exe,
                cmdline,
                started_at,
                cwd: process.cwd().map(normalize_cwd),
            });
        }
        rows
    }
}

fn refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_exe(UpdateKind::Always)
        .with_cwd(UpdateKind::Always)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn reads_real_process_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let expected = normalize_cwd(&std::fs::canonicalize(dir.path()).unwrap());
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(&expected)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut table = ProcessTable::new();
        let mut found = None;
        for _ in 0..40 {
            let rows = table.refresh(&[pid]);
            if let Some(cwd) = rows
                .iter()
                .find(|row| row.pid == pid)
                .and_then(|row| row.cwd.as_ref())
            {
                found = Some(cwd.clone());
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found.as_deref(), Some(expected.as_path()));
    }
}
