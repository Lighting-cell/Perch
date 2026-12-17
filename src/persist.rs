use crate::session::ShellKind;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSession {
    pub shell: ShellKind,
    pub command: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub chat_id: Option<u32>,
    /// Agent was active or had been attached when this shell was last saved.
    /// Automatic restore uses this to avoid replaying a stale Agent screen into
    /// a fresh shell.  The explicit recent-directory action may still resume it.
    #[serde(default)]
    pub was_agent: bool,
    #[serde(default)]
    pub resume_command: Option<String>,
    /// Absent in older snapshots, which did not distinguish active and exited Agents.
    #[serde(default)]
    pub agent_active: Option<bool>,
    #[serde(default)]
    pub agent_launcher: Option<String>,
}

impl StoredSession {
    pub fn startup_command(&self) -> &str {
        if self.agent_active.unwrap_or(self.was_agent) {
            self.resume_command
                .as_deref()
                .filter(|command| crate::agents::watcher::exact_resume_command(command))
                .or(self.agent_launcher.as_deref())
                .unwrap_or(&self.command)
        } else {
            &self.command
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStore {
    #[serde(default)]
    pub sessions: Vec<StoredSession>,
    #[serde(default)]
    pub recent_cwds: Vec<PathBuf>,
}

fn store_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Perch").join("sessions.json"))
}

const PENDING_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PendingKind {
    Replace,
    Delta,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingFile {
    version: u32,
    kind: PendingKind,
    #[serde(default)]
    base: Option<SessionStore>,
    target: SessionStore,
    #[serde(default)]
    inherited: SessionStore,
    #[serde(default)]
    tombstones: Vec<StoredSession>,
}

#[derive(Default)]
struct RunState {
    path: Option<PathBuf>,
    visible_base: SessionStore,
    main_seen: Option<SessionStore>,
    disk_base: Option<SessionStore>,
    removals: Vec<StoredSession>,
    owned_path: Option<PathBuf>,
    owned_digest: u64,
}

fn run_state() -> &'static std::sync::Mutex<RunState> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<RunState>> = std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(RunState::default()))
}

pub struct LoadedStore {
    pub store: SessionStore,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum SaveOutcome {
    Committed(SessionStore),
    Pending,
    Failed,
}

enum PendingRead {
    Missing,
    Current(PendingFile),
    Legacy(SessionStore),
    Invalid,
    Unsupported,
    Unreadable,
}

fn pending_paths(path: &Path) -> (PathBuf, PathBuf) {
    (
        path.with_extension("json.new"),
        path.with_extension("json.new2"),
    )
}

fn read_pending(path: &Path) -> PendingRead {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return PendingRead::Missing,
        Err(_) => return PendingRead::Unreadable,
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => return PendingRead::Invalid,
    };
    let object = match value.as_object() {
        Some(object) => object,
        None => return PendingRead::Invalid,
    };
    if object.contains_key("version") || object.contains_key("kind") {
        let version = object.get("version").and_then(serde_json::Value::as_u64);
        if version != Some(PENDING_VERSION as u64) {
            return PendingRead::Unsupported;
        }
        return match serde_json::from_value::<PendingFile>(value) {
            Ok(file) if file.base.is_some() || file.kind == PendingKind::Delta => {
                PendingRead::Current(file)
            }
            _ => PendingRead::Invalid,
        };
    }
    match serde_json::from_value::<SessionStore>(value) {
        Ok(store) => PendingRead::Legacy(store),
        Err(_) => PendingRead::Invalid,
    }
}

fn merge_recent(old: &mut Vec<PathBuf>, new: &[PathBuf]) {
    for cwd in new {
        if !old.contains(cwd) {
            old.push(cwd.clone());
        }
    }
}

pub(crate) fn same_identity(left: &StoredSession, right: &StoredSession) -> bool {
    match (left.chat_id, right.chat_id) {
        (Some(left), Some(right)) => left == right,
        _ => left == right,
    }
}

fn merge_stores(mut old: SessionStore, new: &SessionStore) -> SessionStore {
    for session in &new.sessions {
        if let Some(existing) = old
            .sessions
            .iter_mut()
            .find(|existing| same_identity(existing, session))
        {
            *existing = session.clone();
        } else {
            old.sessions.push(session.clone());
        }
    }
    merge_recent(&mut old.recent_cwds, &new.recent_cwds);
    old
}

fn apply_delta(mut base: SessionStore, file: &PendingFile) -> SessionStore {
    if !file.tombstones.is_empty() {
        base.sessions.retain(|session| {
            !file
                .tombstones
                .iter()
                .any(|removed| same_identity(session, removed))
        });
    }
    base = merge_stores(base, &file.inherited);
    merge_stores(base, &file.target)
}

struct ThreeWay {
    store: SessionStore,
    conflicts: bool,
}

fn conflict_copy(record: &StoredSession) -> StoredSession {
    let mut copy = record.clone();
    copy.chat_id = None;
    let title = copy.custom_title.take().unwrap_or_default();
    copy.custom_title = Some(format!("{title} (conflict)"));
    copy
}

fn three_way_merge(base: &SessionStore, main: &SessionStore, target: &SessionStore) -> ThreeWay {
    if main == base {
        return ThreeWay {
            store: target.clone(),
            conflicts: false,
        };
    }
    if main == target {
        return ThreeWay {
            store: main.clone(),
            conflicts: false,
        };
    }
    let mut result = SessionStore {
        sessions: Vec::new(),
        recent_cwds: Vec::new(),
    };
    let mut conflicts = false;
    let find = |store: &SessionStore, record: &StoredSession| -> Option<StoredSession> {
        store
            .sessions
            .iter()
            .find(|candidate| same_identity(candidate, record))
            .cloned()
    };
    let mut handled_main: Vec<StoredSession> = Vec::new();
    for target_record in &target.sessions {
        let base_record = target_record
            .chat_id
            .and_then(|_| find(base, target_record));
        let main_record = find(main, target_record);
        match (base_record, main_record) {
            (None, None) => result.sessions.push(target_record.clone()),
            (None, Some(main_record)) => {
                if main_record == *target_record {
                    result.sessions.push(target_record.clone());
                } else {
                    result.sessions.push(target_record.clone());
                    result.sessions.push(conflict_copy(&main_record));
                    conflicts = true;
                }
                handled_main.push(main_record);
            }
            (Some(base_record), None) => {
                if *target_record != base_record {
                    result.sessions.push(target_record.clone());
                    conflicts = true;
                }
            }
            (Some(base_record), Some(main_record)) => {
                let main_changed = main_record != base_record;
                let target_changed = *target_record != base_record;
                if target_changed {
                    if !main_changed || main_record == *target_record {
                        result.sessions.push(target_record.clone());
                    } else {
                        result.sessions.push(target_record.clone());
                        result.sessions.push(conflict_copy(&main_record));
                        conflicts = true;
                    }
                } else if main_changed {
                    result.sessions.push(main_record.clone());
                } else {
                    result.sessions.push(target_record.clone());
                }
                handled_main.push(main_record);
            }
        }
    }
    for base_record in &base.sessions {
        if base_record.chat_id.is_none() {
            continue;
        }
        if target
            .sessions
            .iter()
            .any(|record| same_identity(record, base_record))
        {
            continue;
        }
        if let Some(main_record) = find(main, base_record) {
            if main_record != *base_record {
                result.sessions.push(main_record);
                conflicts = true;
            }
        }
    }
    for main_record in &main.sessions {
        let in_base = base
            .sessions
            .iter()
            .any(|record| same_identity(record, main_record));
        let in_target = target
            .sessions
            .iter()
            .any(|record| same_identity(record, main_record));
        if !in_base
            && !in_target
            && !handled_main.contains(main_record)
            && !result.sessions.contains(main_record)
        {
            result.sessions.push(main_record.clone());
        }
    }
    for record in &target.sessions {
        if record.chat_id.is_none() && !result.sessions.contains(record) {
            result.sessions.push(record.clone());
        }
    }
    for record in &main.sessions {
        if record.chat_id.is_none()
            && !base.sessions.contains(record)
            && !target.sessions.contains(record)
            && !result.sessions.contains(record)
        {
            result.sessions.push(record.clone());
            conflicts = true;
        }
    }
    result.recent_cwds = target.recent_cwds.clone();
    for cwd in &main.recent_cwds {
        if !base.recent_cwds.contains(cwd) && !result.recent_cwds.contains(cwd) {
            result.recent_cwds.push(cwd.clone());
        }
    }
    ThreeWay {
        store: result,
        conflicts,
    }
}

fn digest_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn file_digest(path: &Path) -> Option<u64> {
    std::fs::read(path).ok().map(|bytes| digest_bytes(&bytes))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Option<u64> {
    let parent = path.parent()?;
    if std::fs::create_dir_all(parent).is_err() {
        return None;
    }
    let raw = serde_json::to_string_pretty(value).ok()?;
    let temp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("store")
    ));
    if std::fs::write(&temp, &raw).is_err() {
        return None;
    }
    if std::fs::rename(&temp, path).is_ok() {
        Some(digest_bytes(raw.as_bytes()))
    } else {
        let _ = std::fs::remove_file(&temp);
        None
    }
}

fn write_atomic(path: &Path, store: &SessionStore) -> bool {
    write_json_atomic(path, store).is_some()
}

fn write_pending(path: &Path, file: &PendingFile) -> Option<u64> {
    write_json_atomic(path, file)
}

fn remove_layer_files(layers: &[PendingLayer]) {
    for layer in layers {
        let _ = std::fs::remove_file(&layer.path);
    }
}

struct PendingLayer {
    path: PathBuf,
    content: PendingLayerContent,
}

enum PendingLayerContent {
    Replace {
        base: SessionStore,
        target: SessionStore,
    },
    Delta(PendingFile),
    Legacy(SessionStore),
}

fn pending_layers(primary: &Path, alt: &Path) -> (Vec<PendingLayer>, bool) {
    let mut layers = Vec::new();
    let mut unknown = false;
    for path in [primary, alt] {
        match read_pending(path) {
            PendingRead::Missing => {}
            PendingRead::Current(file) => match file.kind {
                PendingKind::Replace => {
                    if let Some(base) = file.base.clone() {
                        layers.push(PendingLayer {
                            path: path.to_path_buf(),
                            content: PendingLayerContent::Replace {
                                base,
                                target: file.target,
                            },
                        });
                    } else {
                        layers.push(PendingLayer {
                            path: path.to_path_buf(),
                            content: PendingLayerContent::Delta(file),
                        });
                    }
                }
                PendingKind::Delta => layers.push(PendingLayer {
                    path: path.to_path_buf(),
                    content: PendingLayerContent::Delta(file),
                }),
            },
            PendingRead::Legacy(store) => layers.push(PendingLayer {
                path: path.to_path_buf(),
                content: PendingLayerContent::Legacy(store),
            }),
            PendingRead::Invalid | PendingRead::Unsupported | PendingRead::Unreadable => {
                unknown = true;
                break;
            }
        }
    }
    (layers, unknown)
}

fn apply_layers_to_store(mut store: SessionStore, layers: &[PendingLayer]) -> ThreeWay {
    let mut conflicts = false;
    for layer in layers {
        match &layer.content {
            PendingLayerContent::Replace { base, target } => {
                let merged = three_way_merge(base, &store, target);
                conflicts |= merged.conflicts;
                store = merged.store;
            }
            PendingLayerContent::Delta(file) => {
                store = apply_delta(store, file);
            }
            PendingLayerContent::Legacy(raw) => {
                store = merge_stores(store, raw);
            }
        }
    }
    ThreeWay { store, conflicts }
}

fn effective_tombstones(state: &RunState, snapshot: &SessionStore) -> Vec<StoredSession> {
    let mut tombstones: Vec<StoredSession> = Vec::new();
    for removed in &state.removals {
        if !tombstones
            .iter()
            .any(|existing| same_identity(existing, removed))
        {
            tombstones.push(removed.clone());
        }
    }
    if let Some(main_seen) = &state.main_seen {
        for stored in &main_seen.sessions {
            if !snapshot
                .sessions
                .iter()
                .any(|candidate| same_identity(candidate, stored))
                && !tombstones
                    .iter()
                    .any(|existing| same_identity(existing, stored))
            {
                tombstones.push(stored.clone());
            }
        }
    }
    tombstones.retain(|removed| {
        !snapshot
            .sessions
            .iter()
            .any(|candidate| same_identity(candidate, removed))
    });
    tombstones
}

fn write_pending_slot(
    primary: &Path,
    alt: &Path,
    state: &mut RunState,
    file: &PendingFile,
) -> bool {
    let paths = [primary.to_path_buf(), alt.to_path_buf()];
    let occupied: Vec<bool> = paths
        .iter()
        .map(|path| !matches!(read_pending(path), PendingRead::Missing))
        .collect();
    let highest = occupied.iter().rposition(|value| *value);
    for (index, path) in paths.iter().enumerate() {
        if !occupied[index] && highest.is_none_or(|high| index > high) {
            if let Some(digest) = write_pending(path, file) {
                state.owned_path = Some(path.clone());
                state.owned_digest = digest;
                return true;
            }
            return false;
        }
    }
    if let Some(owned) = state.owned_path.clone() {
        if let Some(index) = paths.iter().position(|path| *path == owned) {
            if occupied[index]
                && highest == Some(index)
                && file_digest(&owned) == Some(state.owned_digest)
            {
                if let Some(digest) = write_pending(&owned, file) {
                    state.owned_digest = digest;
                    return true;
                }
            }
        }
    }
    false
}

pub fn load() -> LoadedStore {
    let Some(path) = store_path() else {
        return LoadedStore {
            store: SessionStore::default(),
            error: None,
        };
    };
    let (primary, alt) = pending_paths(&path);
    let mut state = run_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *state = RunState {
        path: Some(path.clone()),
        ..RunState::default()
    };
    let (layers, unknown) = pending_layers(&primary, &alt);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let applied = apply_layers_to_store(SessionStore::default(), &layers);
            if layers.is_empty() {
                return LoadedStore {
                    store: SessionStore::default(),
                    error: unknown.then(|| "读取待恢复会话记录失败".to_string()),
                };
            }
            if write_atomic(&path, &applied.store) {
                remove_layer_files(&layers);
                state.visible_base = applied.store.clone();
                state.main_seen = Some(applied.store.clone());
                state.disk_base = Some(applied.store.clone());
                return LoadedStore {
                    store: applied.store,
                    error: applied
                        .conflicts
                        .then(|| "会话记录合并存在冲突副本".to_string()),
                };
            }
            state.visible_base = applied.store.clone();
            return LoadedStore {
                store: applied.store,
                error: Some("会话记录待恢复文件写回失败，已保留待重试".to_string()),
            };
        }
        Err(err) => {
            let recovered = apply_layers_to_store(SessionStore::default(), &layers);
            state.visible_base = recovered.store.clone();
            return LoadedStore {
                store: recovered.store,
                error: Some(format!("读取会话记录失败: {err}")),
            };
        }
    };
    match serde_json::from_str::<SessionStore>(&raw) {
        Ok(main_store) => {
            let applied = apply_layers_to_store(main_store.clone(), &layers);
            state.disk_base = Some(main_store.clone());
            state.main_seen = Some(main_store.clone());
            state.visible_base = applied.store.clone();
            if !layers.is_empty() && applied.store != main_store {
                if write_atomic(&path, &applied.store) {
                    remove_layer_files(&layers);
                    state.disk_base = Some(applied.store.clone());
                    state.main_seen = Some(applied.store.clone());
                    return LoadedStore {
                        store: applied.store,
                        error: applied
                            .conflicts
                            .then(|| "会话记录合并存在冲突副本".to_string()),
                    };
                }
                return LoadedStore {
                    store: applied.store,
                    error: Some("会话记录待恢复文件写回失败，已保留待重试".to_string()),
                };
            }
            if unknown {
                return LoadedStore {
                    store: applied.store,
                    error: Some("待恢复会话记录暂时无法读取，将在稍后重试".to_string()),
                };
            }
            if !layers.is_empty() {
                remove_layer_files(&layers);
            }
            LoadedStore {
                store: applied.store,
                error: applied
                    .conflicts
                    .then(|| "会话记录合并存在冲突副本".to_string()),
            }
        }
        Err(err) => {
            let corrupt = path.with_extension("json.corrupt");
            if std::fs::rename(&path, &corrupt).is_err() && std::fs::write(&corrupt, &raw).is_ok() {
                let _ = std::fs::remove_file(&path);
            }
            let message = format!("会话记录损坏，已备份为 sessions.json.corrupt: {err}");
            let applied = apply_layers_to_store(SessionStore::default(), &layers);
            state.visible_base = applied.store.clone();
            if !layers.is_empty() && write_atomic(&path, &applied.store) {
                remove_layer_files(&layers);
                state.disk_base = Some(applied.store.clone());
                state.main_seen = Some(applied.store.clone());
                return LoadedStore {
                    store: applied.store,
                    error: Some(format!("{message}；已从待恢复文件恢复")),
                };
            }
            LoadedStore {
                store: applied.store,
                error: Some(message),
            }
        }
    }
}

pub fn note_removed(record: &StoredSession) {
    let Some(path) = store_path() else {
        return;
    };
    let mut state = run_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.path.as_deref() != Some(path.as_path()) {
        return;
    }
    if !state
        .removals
        .iter()
        .any(|existing| same_identity(existing, record))
    {
        state.removals.push(record.clone());
    }
}

pub fn save_merged(store: &SessionStore) -> SaveOutcome {
    let Some(path) = store_path() else {
        return SaveOutcome::Committed(store.clone());
    };
    let (primary, alt) = pending_paths(&path);
    let mut state = run_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.path.as_deref() != Some(path.as_path()) {
        *state = RunState {
            path: Some(path.clone()),
            ..RunState::default()
        };
    }
    let (layers, unknown) = pending_layers(&primary, &alt);
    let clean_fast = !unknown
        && layers.is_empty()
        && state.disk_base.is_some()
        && state.main_seen.as_ref() == state.disk_base.as_ref()
        && state.visible_base == *state.disk_base.as_ref().unwrap();
    if clean_fast {
        if write_atomic(&path, store) {
            state.disk_base = Some(store.clone());
            state.main_seen = Some(store.clone());
            state.visible_base = store.clone();
            state.removals.clear();
            state.owned_path = None;
            return SaveOutcome::Committed(store.clone());
        }
        let file = PendingFile {
            version: PENDING_VERSION,
            kind: PendingKind::Replace,
            base: state.disk_base.clone(),
            target: store.clone(),
            inherited: SessionStore::default(),
            tombstones: Vec::new(),
        };
        return if write_pending_slot(&primary, &alt, &mut state, &file) {
            SaveOutcome::Pending
        } else {
            SaveOutcome::Failed
        };
    }
    if unknown {
        let tombstones = effective_tombstones(&state, store);
        let file = PendingFile {
            version: PENDING_VERSION,
            kind: PendingKind::Delta,
            base: None,
            target: store.clone(),
            inherited: SessionStore::default(),
            tombstones,
        };
        return if write_pending_slot(&primary, &alt, &mut state, &file) {
            SaveOutcome::Pending
        } else {
            SaveOutcome::Failed
        };
    }
    let main_result = std::fs::read_to_string(&path);
    let main_store = match &main_result {
        Ok(raw) => match serde_json::from_str::<SessionStore>(raw) {
            Ok(main_store) => Some(main_store),
            Err(_) => {
                let tombstones = effective_tombstones(&state, store);
                let file = PendingFile {
                    version: PENDING_VERSION,
                    kind: PendingKind::Delta,
                    base: None,
                    target: store.clone(),
                    inherited: SessionStore::default(),
                    tombstones,
                };
                return if write_pending_slot(&primary, &alt, &mut state, &file) {
                    SaveOutcome::Pending
                } else {
                    SaveOutcome::Failed
                };
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(SessionStore::default()),
        Err(_) => None,
    };
    let Some(main_store) = main_store else {
        if state.disk_base.is_some()
            && layers.len() == 1
            && matches!(layers[0].content, PendingLayerContent::Replace { .. })
            && state.owned_path.as_deref() == Some(layers[0].path.as_path())
            && file_digest(&layers[0].path) == Some(state.owned_digest)
        {
            let file = PendingFile {
                version: PENDING_VERSION,
                kind: PendingKind::Replace,
                base: state.disk_base.clone(),
                target: store.clone(),
                inherited: SessionStore::default(),
                tombstones: Vec::new(),
            };
            if let Some(digest) = write_pending(&layers[0].path, &file) {
                state.owned_digest = digest;
                return SaveOutcome::Pending;
            }
            return SaveOutcome::Failed;
        }
        let tombstones = effective_tombstones(&state, store);
        let file = PendingFile {
            version: PENDING_VERSION,
            kind: PendingKind::Delta,
            base: None,
            target: store.clone(),
            inherited: SessionStore::default(),
            tombstones,
        };
        return if write_pending_slot(&primary, &alt, &mut state, &file) {
            SaveOutcome::Pending
        } else {
            SaveOutcome::Failed
        };
    };
    let recovered = apply_layers_to_store(main_store.clone(), &layers).store;
    let tombstones = effective_tombstones(&state, store);
    let mut desired = recovered;
    desired.sessions.retain(|session| {
        !tombstones
            .iter()
            .any(|removed| same_identity(session, removed))
    });
    let desired = merge_stores(desired, store);
    if write_atomic(&path, &desired) {
        remove_layer_files(&layers);
        state.disk_base = Some(desired.clone());
        state.main_seen = Some(desired.clone());
        state.visible_base = desired.clone();
        state.removals.clear();
        state.owned_path = None;
        return SaveOutcome::Committed(desired);
    }
    let file = PendingFile {
        version: PENDING_VERSION,
        kind: PendingKind::Delta,
        base: None,
        target: store.clone(),
        inherited: SessionStore::default(),
        tombstones,
    };
    if write_pending_slot(&primary, &alt, &mut state, &file) {
        SaveOutcome::Pending
    } else {
        SaveOutcome::Failed
    }
}

#[cfg(test)]
pub fn save(store: &SessionStore) -> bool {
    matches!(save_merged(store), SaveOutcome::Committed(_))
}
