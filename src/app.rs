use crate::agents::Observation;
use crate::config::Config;
use crate::keys;
use crate::metrics::{AccountQuota, AgentMetrics};
use crate::persist::{self, SessionStore, StoredSession};
use crate::session::{
    AgentKind, ConnectionKind, Session, SessionId, SessionSpec, SessionState, ShellKind,
};
use crate::stats::{self, CommandEntry, StatsEntry, StatsStore, ToolCallEntry};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    List,
    Terminal,
    NewSession,
}

pub struct NewSessionForm {
    pub command: String,
    pub shell: ShellKind,
    pub cwd_options: Vec<PathBuf>,
    pub cwd_index: usize,
}

impl NewSessionForm {
    fn new(shell: ShellKind, cwd_options: Vec<PathBuf>) -> Self {
        Self {
            command: String::new(),
            shell,
            cwd_options: if cwd_options.is_empty() {
                vec![PathBuf::from(".")]
            } else {
                cwd_options
            },
            cwd_index: 0,
        }
    }

    pub fn cwd(&self) -> &PathBuf {
        &self.cwd_options[self.cwd_index.min(self.cwd_options.len() - 1)]
    }

    fn cycle_cwd(&mut self, delta: i32) {
        let len = self.cwd_options.len() as i32;
        if len <= 1 {
            return;
        }
        self.cwd_index = ((self.cwd_index as i32 + delta).rem_euclid(len)) as usize;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    Rename,
    Note,
}

#[derive(Clone, Debug)]
pub struct EditState {
    pub session: SessionId,
    pub kind: EditKind,
    pub buffer: String,
}

#[derive(Clone, Debug)]
pub struct SearchLine {
    pub text: String,
    pub columns: Vec<(usize, usize)>,
}

impl SearchLine {
    #[cfg(test)]
    pub fn plain(text: String) -> Self {
        let columns = (0..text.chars().count())
            .map(|index| (index, index))
            .collect();
        Self { text, columns }
    }
}

#[derive(Clone, Debug)]
pub struct SearchMatch {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct SearchState {
    pub session: SessionId,
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub current: usize,
    pub lines: Vec<SearchLine>,
    pub content_version: Option<u64>,
    pub columns: u16,
    snapshot_dirty: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct StatsFingerprint {
    agent: String,
    model: Option<String>,
    session_name: Option<String>,
    tokens_input: Option<u64>,
    tokens_output: Option<u64>,
    tokens_cached: Option<u64>,
    tokens_total: Option<u64>,
    context_percent: Option<f32>,
    quota: Option<String>,
}

pub enum Action {
    Spawn(SessionSpec),
    SpawnRestored(SessionSpec, Option<u32>, bool),
    Key(KeyEvent),
    Paste(String),
    Scroll { id: SessionId, delta: i32 },
    SearchJump { id: SessionId, line: usize },
    Kill(SessionId),
    Cleanup(Vec<SessionId>),
    Quit,
}

#[derive(Clone, Copy, Debug)]
pub struct Selection {
    pub session: SessionId,
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl Selection {
    pub fn range(&self) -> ((u16, u16), (u16, u16)) {
        if (self.start.0, self.start.1) <= (self.end.0, self.end.1) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn contains(&self, row: u16, col: u16) -> bool {
        let ((start_row, start_col), (end_row, end_col)) = self.range();
        if row < start_row || row > end_row {
            return false;
        }
        if start_row == end_row {
            return col >= start_col && col <= end_col;
        }
        if row == start_row {
            return col >= start_col;
        }
        if row == end_row {
            return col <= end_col;
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

#[derive(Clone, Debug)]
pub struct WorkspaceItem {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub parent: bool,
}

pub struct WorkspaceState {
    pub root: PathBuf,
    pub current: PathBuf,
    pub items: Vec<WorkspaceItem>,
    last_refresh: Option<Instant>,
}

#[derive(Clone, Debug)]
pub struct WorkspaceDrag {
    pub index: usize,
    pub path: PathBuf,
    pub moved: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HorizontalRail {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub thumb_width: u16,
    pub max_offset: usize,
    pub offset: usize,
}

impl HorizontalRail {
    pub fn thumb_geometry(self, cell_width: i32) -> (i32, i32, i32) {
        let start = i32::from(self.x) * cell_width;
        let travel = i32::from(self.width - self.thumb_width) * cell_width;
        let left = if self.max_offset == 0 {
            0
        } else {
            ((self.offset.min(self.max_offset) as i64 * i64::from(travel)
                + self.max_offset as i64 / 2)
                / self.max_offset as i64) as i32
        };
        (
            start + left,
            i32::from(self.thumb_width) * cell_width,
            travel,
        )
    }
}

#[derive(Default)]
struct CommandDraft {
    text: Vec<char>,
    cursor: usize,
    uncertain: bool,
}

impl CommandDraft {
    fn insert(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += 1;
    }
}

impl WorkspaceState {
    fn new(root: PathBuf) -> Self {
        Self {
            current: root.clone(),
            root,
            items: Vec::new(),
            last_refresh: None,
        }
    }
}

pub struct App {
    pub sessions: Vec<Session>,
    pub selected: usize,
    pub focus: Focus,
    pub form: NewSessionForm,
    pub status: String,
    pub should_quit: bool,
    pub config: Config,
    pub accounts: Vec<AccountQuota>,
    pub selection: Option<Selection>,
    pub anim_frame: u8,
    pub recent_cwds: Vec<PathBuf>,
    pub store_dirty: bool,
    pub collapsed_projects: HashSet<String>,
    pub edit: Option<EditState>,
    pub search: Option<SearchState>,
    pub show_stats: bool,
    pub show_shell_history: bool,
    pub stats_scroll: usize,
    pub stats_max_scroll: std::cell::Cell<usize>,
    pub list_hit_rows: std::cell::RefCell<Vec<(u16, Option<usize>)>>,
    pub ime_anchor: std::cell::Cell<Option<(u16, u16)>>,
    pub ime_anchor_hidden: std::cell::Cell<bool>,
    pub(crate) frame_cursor: std::cell::Cell<Option<(u16, u16)>>,
    pub workspace: WorkspaceState,
    pub workspace_selected: Option<PathBuf>,
    pub workspace_scroll: std::cell::Cell<usize>,
    pub workspace_scroll_x: std::cell::Cell<usize>,
    pub workspace_page_rows: std::cell::Cell<usize>,
    pub workspace_hit_rows: std::cell::RefCell<Vec<(u16, Option<usize>)>>,
    pub workspace_scrollbar: std::cell::Cell<Option<(u16, u16, u16)>>,
    pub workspace_content_bounds: std::cell::Cell<Option<(u16, u16)>>,
    pub list_scroll_x: std::cell::Cell<usize>,
    pub list_rail: std::cell::Cell<Option<HorizontalRail>>,
    pub workspace_rail: std::cell::Cell<Option<HorizontalRail>>,
    horizontal_drag: Option<(bool, i32)>,
    pub workspace_drag: Option<WorkspaceDrag>,
    form_submitting: bool,
    pub stats: StatsStore,
    pub stats_dirty: bool,
    pub stats_pending_written: bool,
    stats_last: HashMap<SessionId, (Instant, StatsFingerprint)>,
    last_tools: HashMap<SessionId, (String, String)>,
    command_buffers: HashMap<SessionId, CommandDraft>,
    pending_notifications: Vec<SessionId>,
    pub update_notice: Option<String>,
    retained_sessions: Vec<StoredSession>,
    pub persist_pending_written: bool,
    #[cfg(test)]
    pub search_match_runs: usize,
    #[cfg(test)]
    pub search_snapshot_updates: usize,
}

impl App {
    pub fn new(config: Config, warning: Option<String>) -> Self {
        let shell = config.default_shell;
        let cwd_options = vec![config.resolved_cwd()];
        Self {
            sessions: Vec::new(),
            selected: 0,
            focus: Focus::List,
            form: NewSessionForm::new(shell, cwd_options),
            status: warning.unwrap_or_default(),
            should_quit: false,
            config,
            accounts: Vec::new(),
            selection: None,
            anim_frame: 0,
            recent_cwds: Vec::new(),
            store_dirty: false,
            collapsed_projects: HashSet::new(),
            edit: None,
            search: None,
            show_stats: false,
            show_shell_history: false,
            stats_scroll: 0,
            stats_max_scroll: std::cell::Cell::new(0),
            list_hit_rows: std::cell::RefCell::new(Vec::new()),
            ime_anchor: std::cell::Cell::new(None),
            ime_anchor_hidden: std::cell::Cell::new(false),
            frame_cursor: std::cell::Cell::new(None),
            workspace: WorkspaceState::new(PathBuf::new()),
            workspace_selected: None,
            workspace_scroll: std::cell::Cell::new(0),
            workspace_scroll_x: std::cell::Cell::new(0),
            workspace_page_rows: std::cell::Cell::new(0),
            workspace_hit_rows: std::cell::RefCell::new(Vec::new()),
            workspace_scrollbar: std::cell::Cell::new(None),
            workspace_content_bounds: std::cell::Cell::new(None),
            list_scroll_x: std::cell::Cell::new(0),
            list_rail: std::cell::Cell::new(None),
            workspace_rail: std::cell::Cell::new(None),
            horizontal_drag: None,
            workspace_drag: None,
            form_submitting: false,
            stats: StatsStore::default(),
            stats_dirty: false,
            stats_pending_written: false,
            stats_last: HashMap::new(),
            last_tools: HashMap::new(),
            command_buffers: HashMap::new(),
            pending_notifications: Vec::new(),
            update_notice: None,
            retained_sessions: Vec::new(),
            persist_pending_written: false,
            #[cfg(test)]
            search_match_runs: 0,
            #[cfg(test)]
            search_snapshot_updates: 0,
        }
    }

    pub fn load_persistent(&mut self, store: &SessionStore, stats_store: StatsStore) {
        self.recent_cwds = store.recent_cwds.clone();
        self.stats = stats_store;
    }

    pub fn selected_id(&self) -> Option<SessionId> {
        self.sessions.get(self.selected).map(|session| session.id)
    }

    pub fn workspace_path(&self) -> PathBuf {
        self.selected_session()
            .map(|session| session.effective_cwd().to_path_buf())
            .unwrap_or_else(|| self.config.resolved_cwd())
    }

    pub fn sync_workspace(&mut self) -> bool {
        let root = self.workspace_path();
        let changed_root = self.workspace.root != root;
        let mut changed = false;
        if changed_root {
            self.workspace = WorkspaceState::new(root);
            self.workspace_selected = None;
            self.workspace_scroll.set(0);
            self.workspace_scroll_x.set(0);
            self.workspace_drag = None;
            changed = true;
        } else if !self.workspace.current.is_dir() {
            self.workspace.current = self.workspace.root.clone();
            self.workspace_selected = None;
            self.workspace_scroll.set(0);
            self.workspace_scroll_x.set(0);
            self.workspace_drag = None;
            changed = true;
        }
        let due = changed
            || self
                .workspace
                .last_refresh
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if due {
            self.reload_workspace();
            changed = true;
        }
        changed
    }

    fn reload_workspace(&mut self) {
        self.workspace.last_refresh = Some(Instant::now());
        self.workspace_hit_rows.borrow_mut().clear();
        let current = self.workspace.current.clone();
        let root = self.workspace.root.clone();
        let mut items = Vec::new();
        if current != root {
            if let Some(parent) = current.parent() {
                if parent.starts_with(&root) {
                    items.push(WorkspaceItem {
                        name: "..".to_string(),
                        path: parent.to_path_buf(),
                        is_dir: true,
                        parent: true,
                    });
                }
            }
        }
        let mut entries: Vec<WorkspaceItem> = Vec::new();
        if let Ok(read) = std::fs::read_dir(&current) {
            for entry in read.flatten() {
                let path = entry.path();
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let is_dir = metadata.is_dir();
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                entries.push(WorkspaceItem {
                    name,
                    path,
                    is_dir,
                    parent: false,
                });
            }
        }
        entries.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        items.extend(entries);
        self.workspace.items = items;
        if self.workspace_selected.as_ref().is_some_and(|selected| {
            !self
                .workspace
                .items
                .iter()
                .any(|item| &item.path == selected)
        }) {
            self.workspace_selected = None;
        }
        let rows = self.workspace_page_rows.get().max(1);
        let max_scroll = self.workspace.items.len().saturating_sub(rows);
        self.workspace_scroll
            .set(self.workspace_scroll.get().min(max_scroll));
    }

    pub fn scroll_workspace(&mut self, delta: i32) {
        let rows = self.workspace_page_rows.get().max(1);
        let max_scroll = self.workspace.items.len().saturating_sub(rows);
        let next = self.workspace_scroll.get() as i32 + delta;
        self.workspace_scroll
            .set(next.clamp(0, max_scroll as i32) as usize);
    }

    pub fn scroll_workspace_horizontal(&mut self, delta: i32) {
        let next = self.workspace_scroll_x.get() as i32 + delta;
        self.workspace_scroll_x.set(next.max(0) as usize);
    }

    pub fn scroll_list_horizontal(&mut self, delta: i32) {
        let next = self.list_scroll_x.get() as i32 + delta;
        self.list_scroll_x.set(next.max(0) as usize);
    }

    pub fn horizontal_drag_active(&self) -> bool {
        self.horizontal_drag.is_some()
    }

    pub fn cancel_pointer_drag(&mut self) {
        self.horizontal_drag = None;
        self.workspace_drag = None;
    }

    pub fn horizontal_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        pixel: Option<(i32, i32)>,
    ) -> bool {
        use crossterm::event::{MouseButton::Left, MouseEventKind::*};
        let (pointer, cell_width) = pixel.unwrap_or((i32::from(mouse.column), 1));
        if mouse.kind == Down(Left) {
            self.horizontal_drag = None;
            for (workspace, rail) in [
                (false, self.list_rail.get()),
                (true, self.workspace_rail.get()),
            ] {
                let Some(rail) = rail else { continue };
                let column = mouse.column.saturating_sub(rail.x);
                if mouse.row != rail.y || mouse.column < rail.x || column >= rail.width {
                    continue;
                }
                let (thumb_left, thumb_width, _) = rail.thumb_geometry(cell_width);
                let grab = if (thumb_left..thumb_left + thumb_width).contains(&pointer) {
                    self.horizontal_drag = Some((workspace, pointer - thumb_left));
                    return true;
                } else {
                    thumb_width / 2
                };
                self.horizontal_drag = Some((workspace, grab));
                break;
            }
        } else if !matches!(mouse.kind, Drag(Left) | Up(Left)) {
            return false;
        }
        let Some((workspace, grab)) = self.horizontal_drag else {
            return false;
        };
        let (rail, offset) = if workspace {
            (self.workspace_rail.get(), &self.workspace_scroll_x)
        } else {
            (self.list_rail.get(), &self.list_scroll_x)
        };
        if let Some(rail) = rail {
            let (_, _, travel) = rail.thumb_geometry(cell_width);
            if travel > 0 {
                let left = (pointer - i32::from(rail.x) * cell_width - grab).clamp(0, travel);
                offset.set(
                    ((i64::from(left) * rail.max_offset as i64 + i64::from(travel) / 2)
                        / i64::from(travel)) as usize,
                );
            }
        }
        if mouse.kind == Up(Left) {
            self.horizontal_drag = None;
        }
        true
    }

    pub fn begin_workspace_drag(&mut self, index: usize) -> bool {
        let Some(item) = self.workspace.items.get(index) else {
            return false;
        };
        if !item.path.exists() {
            return false;
        }
        self.workspace_drag = Some(WorkspaceDrag {
            index,
            path: item.path.clone(),
            moved: false,
        });
        true
    }

    pub fn mark_workspace_dragged(&mut self) {
        if let Some(drag) = self.workspace_drag.as_mut() {
            drag.moved = true;
        }
    }

    pub fn take_workspace_drop(&mut self) -> Option<PathBuf> {
        self.workspace_drag
            .take()
            .filter(|drag| drag.moved)
            .map(|drag| drag.path)
    }

    pub fn cancel_workspace_drag(&mut self) -> Option<usize> {
        self.workspace_drag.take().map(|drag| drag.index)
    }

    #[cfg(test)]
    pub fn workspace_target_at(&self, row: u16) -> Option<Option<usize>> {
        if self
            .workspace_scrollbar
            .get()
            .is_some_and(|(_, top, bottom)| row >= top && row < bottom)
        {
            return None;
        }
        self.workspace_hit_rows
            .borrow()
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, target)| *target)
    }

    pub fn workspace_target_at_position(&self, row: u16, column: u16) -> Option<Option<usize>> {
        if self
            .workspace_scrollbar
            .get()
            .is_some_and(|(bar_column, _, _)| column == bar_column)
        {
            return None;
        }
        if let Some((left, right)) = self.workspace_content_bounds.get() {
            if column < left || column >= right {
                return None;
            }
        }
        self.workspace_hit_rows
            .borrow()
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, target)| *target)
    }

    pub fn click_workspace_item(&mut self, index: usize) -> Result<Option<PathBuf>, String> {
        let Some(item) = self.workspace.items.get(index).cloned() else {
            return Ok(None);
        };
        if !item.path.exists() {
            self.workspace_selected = None;
            self.reload_workspace();
            return Ok(None);
        }
        if self.workspace_selected.as_deref() == Some(item.path.as_path()) {
            return self.activate_workspace_item(index);
        }
        self.workspace_selected = Some(item.path.clone());
        self.status = if item.is_dir {
            format!("已选中文件夹: {}（再次点击进入）", item.name)
        } else {
            format!("已选中文件: {}（再次点击用系统默认程序打开）", item.name)
        };
        Ok(None)
    }

    pub fn activate_workspace_item(&mut self, index: usize) -> Result<Option<PathBuf>, String> {
        let Some(item) = self.workspace.items.get(index).cloned() else {
            return Ok(None);
        };
        if !item.path.exists() {
            self.workspace_selected = None;
            self.reload_workspace();
            return Ok(None);
        }
        if item.is_dir {
            self.workspace.current = item.path.clone();
            self.workspace_selected = None;
            self.workspace_scroll.set(0);
            self.workspace_scroll_x.set(0);
            self.reload_workspace();
            self.status = format!("工作区: {}", self.workspace.current.display());
            return Ok(None);
        }
        if workspace_file_openable(&item.path) {
            self.workspace_selected = Some(item.path.clone());
            Ok(Some(item.path))
        } else {
            Err(format!(
                "该文件类型不支持在 Perch 中直接打开: {}",
                item.name
            ))
        }
    }

    pub fn selected_session(&self) -> Option<&Session> {
        self.sessions.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if self.show_stats {
            let shell_key = key.code == KeyCode::Char('h') && key.modifiers.is_empty();
            if key.code == KeyCode::Esc
                || (shell_key && self.show_shell_history)
                || (keys::matches(&self.config.key_stats, key) && !self.show_shell_history)
            {
                self.show_stats = false;
                self.stats_scroll = 0;
            } else if shell_key || keys::matches(&self.config.key_stats, key) {
                self.show_shell_history = shell_key;
                self.stats_scroll = 0;
            } else {
                let max = self.stats_max_scroll.get();
                match key.code {
                    KeyCode::Up => self.stats_scroll = self.stats_scroll.saturating_sub(1).min(max),
                    KeyCode::Down => self.stats_scroll = (self.stats_scroll + 1).min(max),
                    KeyCode::PageUp => {
                        self.stats_scroll = self.stats_scroll.saturating_sub(8).min(max)
                    }
                    KeyCode::PageDown => self.stats_scroll = (self.stats_scroll + 8).min(max),
                    KeyCode::Home => self.stats_scroll = 0,
                    KeyCode::End => self.stats_scroll = max,
                    _ => {}
                }
            }
            return Vec::new();
        }
        if self.search.is_some() {
            return self.handle_search_key(key);
        }
        if self.edit.is_some() {
            return self.handle_edit_key(key);
        }
        if self.focus == Focus::NewSession {
            return self.handle_new_session_key(key);
        }

        if let Some(index) = alt_digit(&key) {
            self.switch_to(index);
            return Vec::new();
        }
        if keys::matches(&self.config.key_focus, key) {
            self.toggle_focus();
            return Vec::new();
        }
        if self.focus == Focus::List && keys::matches(&self.config.key_new_session, key) {
            self.open_new_session();
            return Vec::new();
        }
        if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
            self.open_new_session();
            return Vec::new();
        }
        let shell_key = key.code == KeyCode::Char('h') && key.modifiers.is_empty();
        if self.focus == Focus::List && (shell_key || keys::matches(&self.config.key_stats, key)) {
            self.show_stats = true;
            self.show_shell_history = shell_key;
            self.stats_scroll = 0;
            return Vec::new();
        }

        match self.focus {
            Focus::List => self.handle_list_key(key),
            Focus::Terminal => self.handle_terminal_key(key),
            Focus::NewSession => Vec::new(),
        }
    }

    fn switch_to(&mut self, index: usize) {
        if index < self.sessions.len() {
            self.selected = index;
            if let Some(session) = self.sessions.get(index) {
                let key = Self::project_key(session);
                self.collapsed_projects.remove(&key);
            }
            self.focus = Focus::Terminal;
            self.clear_selected_alert();
            self.status = format!("切换到会话 {}", index + 1);
        } else {
            self.status = format!("没有第 {} 个会话", index + 1);
        }
    }

    fn clear_selected_alert(&mut self) {
        if let Some(session) = self.sessions.get_mut(self.selected) {
            session.waiting_alert = false;
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if keys::matches(&self.config.key_delete, key) {
            self.ensure_selected_visible();
            if let Some(id) = self.selected_id() {
                self.status = "正在删除会话...".to_string();
                return vec![Action::Kill(id)];
            }
            return Vec::new();
        }
        if keys::matches(&self.config.key_cleanup, key) {
            let ids = self.cleanup_exited();
            if !ids.is_empty() {
                self.status = format!("已清理 {} 个会话", ids.len());
                return vec![Action::Cleanup(ids)];
            }
            self.status = "没有可清理的已退出会话".to_string();
            return Vec::new();
        }
        if keys::matches(&self.config.key_quit, key) {
            self.should_quit = true;
            return vec![Action::Quit];
        }
        if keys::matches(&self.config.key_collapse, key) {
            self.toggle_project_collapse();
            return Vec::new();
        }
        if keys::matches(&self.config.key_rename, key) {
            self.open_edit(EditKind::Rename);
            return Vec::new();
        }
        if keys::matches(&self.config.key_note, key) {
            self.open_edit(EditKind::Note);
            return Vec::new();
        }
        if keys::matches(&self.config.key_recent_open, key) {
            return self.recent_open();
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if plain => {
                self.move_selection_visible(-1);
            }
            KeyCode::Down | KeyCode::Char('j') if plain => {
                self.move_selection_visible(1);
            }
            KeyCode::Left if plain => self.scroll_list_horizontal(-4),
            KeyCode::Right if plain => self.scroll_list_horizontal(4),
            KeyCode::Enter if self.selected_id().is_some() => {
                self.focus = Focus::Terminal;
                self.clear_selected_alert();
            }
            _ => {}
        }
        Vec::new()
    }

    fn recent_open(&mut self) -> Vec<Action> {
        let cwd = self
            .recent_cwds
            .iter()
            .find(|cwd| cwd.is_dir())
            .cloned()
            .unwrap_or_else(|| self.config.resolved_cwd());
        let resume = self
            .sessions
            .iter()
            .rev()
            .find(|session| {
                same_path(session.effective_cwd(), &cwd)
                    && session
                        .resume_command
                        .as_deref()
                        .is_some_and(|command| !command.trim().is_empty())
            })
            .and_then(|session| {
                session
                    .resume_command
                    .clone()
                    .map(|command| (session.spec.shell, command))
            })
            .or_else(|| {
                self.retained_sessions
                    .iter()
                    .rev()
                    .find(|session| {
                        same_path(&session.cwd, &cwd)
                            && session
                                .resume_command
                                .as_deref()
                                .is_some_and(|command| !command.trim().is_empty())
                    })
                    .and_then(|session| {
                        session
                            .resume_command
                            .clone()
                            .map(|command| (session.shell, command))
                    })
            });
        let command = resume
            .as_ref()
            .map(|(_, command)| command.clone())
            .unwrap_or_default();
        let shell = resume
            .map(|(shell, _)| shell)
            .unwrap_or(self.config.default_shell);
        self.status = if !command.is_empty() {
            format!("在最近目录恢复 Agent 子会话: {}", command)
        } else {
            format!("在最近目录打开会话: {}", cwd.display())
        };
        vec![Action::Spawn(SessionSpec {
            shell,
            command,
            cwd,
        })]
    }

    fn handle_terminal_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            match key.code {
                KeyCode::PageUp => {
                    if let Some(id) = self.selected_id() {
                        return vec![Action::Scroll { id, delta: 10 }];
                    }
                }
                KeyCode::PageDown => {
                    if let Some(id) = self.selected_id() {
                        return vec![Action::Scroll { id, delta: -10 }];
                    }
                }
                _ => {}
            }
        }

        if let Some(session) = self.sessions.get_mut(self.selected) {
            session.waiting_alert = false;
        }
        if key.code == KeyCode::Enter
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT)
        {
            if let Some(session) = self.sessions.get_mut(self.selected) {
                session.note_agent_submitted(Instant::now());
            }
        }

        vec![Action::Key(key)]
    }

    fn handle_new_session_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Esc => {
                self.focus = Focus::List;
                self.status.clear();
            }
            KeyCode::Enter => {
                let command = self.form.command.trim().to_string();
                let cwd = self.form.cwd().clone();
                self.status = "正在创建会话...".to_string();
                self.form_submitting = true;
                return vec![Action::Spawn(SessionSpec {
                    shell: self.form.shell,
                    command,
                    cwd,
                })];
            }
            KeyCode::Up => self.form.cycle_cwd(-1),
            KeyCode::Down => self.form.cycle_cwd(1),
            KeyCode::Tab | KeyCode::BackTab => {
                self.form.shell = self.form.shell.toggled();
            }
            KeyCode::Backspace => {
                self.form.command.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.form.command.clear();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.form.command.push(c);
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn handle_paste(&mut self, text: String) -> Vec<Action> {
        if self.show_stats {
            return Vec::new();
        }
        if let Some(search) = self.search.as_mut() {
            search
                .query
                .extend(text.chars().filter(|character| !character.is_control()));
            return self.rebuild_search(true);
        }
        if let Some(edit) = self.edit.as_mut() {
            let flattened = text.replace(['\r', '\n'], " ");
            edit.buffer.push_str(&flattened);
            return Vec::new();
        }
        match self.focus {
            Focus::NewSession => {
                let flattened = text.replace(['\r', '\n'], " ");
                self.form.command.push_str(&flattened);
                Vec::new()
            }
            Focus::Terminal => vec![Action::Paste(text)],
            Focus::List => Vec::new(),
        }
    }

    pub fn open_new_session(&mut self) {
        let mut options = vec![self.config.resolved_cwd()];
        for cwd in &self.recent_cwds {
            if cwd.is_dir() && !options.contains(cwd) {
                options.push(cwd.clone());
            }
        }
        self.form = NewSessionForm::new(self.config.default_shell, options);
        self.focus = Focus::NewSession;
        self.status =
            "Enter 创建（命令可留空）· Tab 切换 shell · ↑/↓ 最近目录 · Esc 取消".to_string();
    }

    fn toggle_focus(&mut self) {
        match self.focus {
            Focus::List => {
                if self.selected_id().is_some() {
                    self.focus = Focus::Terminal;
                    self.clear_selected_alert();
                }
            }
            Focus::Terminal => self.focus = Focus::List,
            Focus::NewSession => {}
        }
    }

    pub fn on_spawned(&mut self, session: Session) {
        self.list_hit_rows.borrow_mut().clear();
        self.status = format!("已创建会话 #{}: {}", session.id, session.title);
        self.search = None;
        let cwd = session.effective_cwd().to_path_buf();
        self.add_recent_cwd(cwd);
        let key = Self::project_key(&session);
        self.collapsed_projects.remove(&key);
        self.sessions.push(session);
        let submit = self.form_submitting;
        self.form_submitting = false;
        if self.focus == Focus::NewSession && !submit {
            self.selected = self.sessions.len() - 1;
        } else {
            self.selected = self.sessions.len() - 1;
            self.focus = Focus::Terminal;
            self.form = NewSessionForm::new(self.config.default_shell, self.cwd_options());
        }
        self.ensure_selected_visible();
        self.store_dirty = true;
    }

    fn cwd_options(&self) -> Vec<PathBuf> {
        let mut options = vec![self.config.resolved_cwd()];
        for cwd in &self.recent_cwds {
            if cwd.is_dir() && !options.contains(cwd) {
                options.push(cwd.clone());
            }
        }
        options
    }

    fn add_recent_cwd(&mut self, cwd: PathBuf) {
        self.recent_cwds
            .retain(|existing| !same_path(existing, &cwd));
        self.recent_cwds.insert(0, cwd);
        self.recent_cwds.truncate(10);
    }

    #[allow(dead_code)]
    pub fn open_search(&mut self, session: SessionId, lines: Vec<SearchLine>) {
        self.open_search_cached(session, lines, None, 0);
    }

    pub fn open_search_cached(
        &mut self,
        session: SessionId,
        lines: Vec<SearchLine>,
        version: Option<u64>,
        columns: u16,
    ) {
        self.search = Some(SearchState {
            session,
            query: String::new(),
            matches: Vec::new(),
            current: 0,
            lines,
            content_version: version,
            columns,
            snapshot_dirty: false,
        });
        self.status =
            "查找回滚内容：输入关键词高亮匹配 · Enter 下一个 · Shift+Enter 上一个 · Esc 关闭"
                .to_string();
    }

    pub fn search_cache_key(&self) -> Option<(SessionId, Option<u64>, u16)> {
        let search = self.search.as_ref()?;
        Some((search.session, search.content_version, search.columns))
    }

    pub fn update_search_snapshot(
        &mut self,
        version: u64,
        columns: u16,
        lines: Vec<SearchLine>,
    ) -> bool {
        let Some(search) = self.search.as_mut() else {
            return false;
        };
        if search.content_version == Some(version) && search.columns == columns {
            return false;
        }
        search.lines = lines;
        search.content_version = Some(version);
        search.columns = columns;
        search.snapshot_dirty = true;
        #[cfg(test)]
        {
            self.search_snapshot_updates += 1;
        }
        true
    }

    #[allow(dead_code)]
    pub fn refresh_search(&mut self, lines: Vec<SearchLine>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.lines = lines;
        search.content_version = None;
        search.columns = 0;
        search.snapshot_dirty = false;
        let matches = find_search_matches(&search.lines, &search.query);
        search.current = search.current.min(matches.len().saturating_sub(1));
        search.matches = matches;
    }

    fn rebuild_search(&mut self, reset_current: bool) -> Vec<Action> {
        if self.search.is_none() {
            return Vec::new();
        }
        #[cfg(test)]
        {
            self.search_match_runs += 1;
        }
        let Some(search) = self.search.as_mut() else {
            return Vec::new();
        };
        let matches = find_search_matches(&search.lines, &search.query);
        search.current = if reset_current || matches.is_empty() {
            0
        } else {
            search.current.min(matches.len() - 1)
        };
        search.matches = matches;
        search.snapshot_dirty = false;
        let id = search.session;
        let line = search
            .matches
            .get(search.current)
            .map(|matched| matched.line);
        line.map(|line| vec![Action::SearchJump { id, line }])
            .unwrap_or_default()
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if key.code == KeyCode::Esc {
            self.search = None;
            self.status.clear();
            return Vec::new();
        }
        match key.code {
            KeyCode::Backspace => {
                if let Some(search) = self.search.as_mut() {
                    search.query.pop();
                }
                return self.rebuild_search(true);
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(search) = self.search.as_mut() {
                    search.query.push(character);
                }
                return self.rebuild_search(true);
            }
            KeyCode::Enter | KeyCode::Down | KeyCode::Up => {
                let backward = key.code == KeyCode::Up
                    || (key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT));
                #[cfg(test)]
                if self
                    .search
                    .as_ref()
                    .is_some_and(|search| search.snapshot_dirty)
                {
                    self.search_match_runs += 1;
                }
                let Some(search) = self.search.as_mut() else {
                    return Vec::new();
                };
                if search.snapshot_dirty {
                    let matches = find_search_matches(&search.lines, &search.query);
                    search.current = search.current.min(matches.len().saturating_sub(1));
                    search.matches = matches;
                    search.snapshot_dirty = false;
                }
                if search.matches.is_empty() {
                    return Vec::new();
                }
                let len = search.matches.len();
                search.current = if backward {
                    (search.current + len - 1) % len
                } else {
                    (search.current + 1) % len
                };
                let id = search.session;
                let line = search.matches[search.current].line;
                return vec![Action::SearchJump { id, line }];
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn search_matches(&self, session: SessionId) -> Option<(&[SearchMatch], usize)> {
        let search = self.search.as_ref()?;
        (search.session == session).then_some((search.matches.as_slice(), search.current))
    }

    #[cfg(test)]
    pub fn search_highlight(&self, session: SessionId) -> Option<(usize, usize, usize)> {
        let (matches, current) = self.search_matches(session)?;
        let matched = matches.get(current)?;
        Some((matched.line, matched.start, matched.end))
    }

    pub fn search_summary(&self) -> Option<(String, usize, usize)> {
        let search = self.search.as_ref()?;
        Some((
            search.query.clone(),
            if search.matches.is_empty() {
                0
            } else {
                search.current + 1
            },
            search.matches.len(),
        ))
    }

    fn open_edit(&mut self, kind: EditKind) {
        let Some(session) = self.sessions.get(self.selected) else {
            return;
        };
        let buffer = match kind {
            EditKind::Rename => session.custom_title.clone().unwrap_or_default(),
            EditKind::Note => session.note.clone().unwrap_or_default(),
        };
        self.edit = Some(EditState {
            session: session.id,
            kind,
            buffer,
        });
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match key.code {
            KeyCode::Esc => {
                self.edit = None;
                self.status.clear();
            }
            KeyCode::Enter => {
                let Some(edit) = self.edit.take() else {
                    return Vec::new();
                };
                let value = edit.buffer.trim().to_string();
                let value = (!value.is_empty()).then_some(value);
                if let Some(session) = self
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == edit.session)
                {
                    match edit.kind {
                        EditKind::Rename => {
                            session.custom_title = value;
                            self.status = "已更新会话名称".to_string();
                        }
                        EditKind::Note => {
                            session.note = value;
                            self.status = "已更新会话备注".to_string();
                        }
                    }
                    self.store_dirty = true;
                }
            }
            KeyCode::Backspace => {
                if let Some(edit) = self.edit.as_mut() {
                    edit.buffer.pop();
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(edit) = self.edit.as_mut() {
                    edit.buffer.clear();
                }
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(edit) = self.edit.as_mut() {
                    edit.buffer.push(character);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn project_key(session: &Session) -> String {
        session
            .effective_cwd()
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    pub fn is_project_collapsed(&self, session: &Session) -> bool {
        self.collapsed_projects
            .contains(&Self::project_key(session))
    }

    fn toggle_project_collapse(&mut self) {
        self.list_hit_rows.borrow_mut().clear();
        let Some(session) = self.sessions.get(self.selected) else {
            return;
        };
        let key = Self::project_key(session);
        if self.collapsed_projects.remove(&key) {
            self.status = "已展开项目".to_string();
            return;
        }
        self.collapsed_projects.insert(key.clone());
        if let Some(index) = self.visible_session_order().first().copied() {
            self.selected = index;
            self.status = "已折叠项目".to_string();
        } else {
            self.collapsed_projects.remove(&key);
            self.status = "至少保留一个展开的项目".to_string();
        }
    }

    fn visible_session_order(&self) -> Vec<usize> {
        let mut projects: Vec<String> = Vec::new();
        for session in &self.sessions {
            let key = Self::project_key(session);
            if !projects.contains(&key) {
                projects.push(key);
            }
        }
        let mut order = Vec::new();
        for project in projects {
            let group: Vec<usize> = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| Self::project_key(session) == project)
                .map(|(index, _)| index)
                .collect();
            if group
                .first()
                .is_some_and(|index| self.is_project_collapsed(&self.sessions[*index]))
            {
                continue;
            }
            order.extend(group);
        }
        order
    }

    fn expand_selected_project_if_collapsed(&mut self) {
        if let Some(session) = self.sessions.get(self.selected) {
            let key = Self::project_key(session);
            self.collapsed_projects.remove(&key);
        }
    }

    fn ensure_selected_visible(&mut self) {
        if self.sessions.is_empty() {
            self.selected = 0;
            return;
        }
        let order = self.visible_session_order();
        if let Some(index) = order.first().copied() {
            if !order.contains(&self.selected) {
                self.selected = index;
            }
        } else if let Some(session) = self.sessions.get(self.selected) {
            let key = Self::project_key(session);
            self.collapsed_projects.remove(&key);
        }
    }

    fn move_selection_visible(&mut self, delta: i32) {
        if self.sessions.is_empty() {
            return;
        }
        let order = self.visible_session_order();
        let Some(position) = order.iter().position(|index| *index == self.selected) else {
            if let Some(index) = order.first().copied() {
                self.selected = index;
            }
            return;
        };
        let next = position as i32 + delta;
        if next >= 0 && next < order.len() as i32 {
            self.selected = order[next as usize];
        }
    }

    pub fn set_retained_sessions(&mut self, sessions: Vec<StoredSession>) {
        self.retained_sessions = sessions;
    }

    fn active_stored_sessions(&self) -> Vec<StoredSession> {
        self.sessions
            .iter()
            .filter(|session| !session.state.is_terminal())
            .map(session_to_stored)
            .collect()
    }

    pub fn store_snapshot(&self) -> SessionStore {
        let mut sessions = self.active_stored_sessions();
        if self.config.restore_sessions {
            for retained in &self.retained_sessions {
                if !sessions
                    .iter()
                    .any(|session| persist::same_identity(session, retained))
                {
                    sessions.push(retained.clone());
                }
            }
        }
        SessionStore {
            sessions,
            recent_cwds: self.recent_cwds.clone(),
        }
    }

    fn absorb_persisted(&mut self, saved: &SessionStore) {
        for cwd in &saved.recent_cwds {
            if !self.recent_cwds.contains(cwd) {
                self.recent_cwds.push(cwd.clone());
            }
        }
        if self.recent_cwds.len() > 10 {
            self.recent_cwds.truncate(10);
        }
        if !self.config.restore_sessions {
            self.retained_sessions.clear();
            return;
        }
        let active = self.active_stored_sessions();
        self.retained_sessions = saved
            .sessions
            .iter()
            .filter(|stored| {
                !active
                    .iter()
                    .any(|session| persist::same_identity(session, stored))
            })
            .cloned()
            .collect();
    }

    pub fn flush_store_if_dirty(&mut self) {
        if !self.store_dirty {
            return;
        }
        let snapshot = self.store_snapshot();
        match persist::save_merged(&snapshot) {
            persist::SaveOutcome::Committed(saved) => {
                self.absorb_persisted(&saved);
                self.store_dirty = false;
                self.persist_pending_written = false;
            }
            persist::SaveOutcome::Pending => {
                self.persist_pending_written = true;
            }
            persist::SaveOutcome::Failed => {
                self.persist_pending_written = false;
            }
        }
    }

    pub fn flush_stats_if_dirty(&mut self) {
        if !self.stats_dirty {
            return;
        }
        match stats::save_outcome(&self.stats) {
            stats::StatsSaveOutcome::Committed(saved) => {
                self.stats = saved;
                self.stats_dirty = false;
                self.stats_pending_written = false;
            }
            stats::StatsSaveOutcome::Pending => {
                self.stats_pending_written = true;
            }
            stats::StatsSaveOutcome::Failed => {
                self.stats_pending_written = false;
            }
        }
    }

    pub fn sample_stats(&mut self, now: Instant) {
        let mut entries = Vec::new();
        for session in &self.sessions {
            if session.state.is_terminal() {
                continue;
            }
            let agent = if session.agent_active && session.agent.is_known() {
                session.agent.short_label().to_string()
            } else if let Some(provider) = &session.metrics.provider {
                provider.clone()
            } else if session.agent.is_known() {
                session.agent.short_label().to_string()
            } else {
                continue;
            };
            let fingerprint = StatsFingerprint {
                agent,
                model: session.metrics.model.clone(),
                session_name: session
                    .custom_title
                    .clone()
                    .or_else(|| session.metrics.session_name.clone()),
                tokens_input: session.metrics.tokens.input,
                tokens_output: session.metrics.tokens.output,
                tokens_cached: session.metrics.tokens.cached,
                tokens_total: session.metrics.tokens.total,
                context_percent: session.metrics.context.map(|context| context.percent()),
                quota: session.quota.as_ref().and_then(stats::quota_summary),
            };
            if fingerprint.model.is_none()
                && fingerprint.tokens_total.is_none()
                && fingerprint.tokens_input.is_none()
                && fingerprint.tokens_output.is_none()
                && fingerprint.context_percent.is_none()
                && fingerprint.quota.is_none()
            {
                continue;
            }
            if let Some((last_at, last_fingerprint)) = self.stats_last.get(&session.id) {
                if *last_fingerprint == fingerprint {
                    continue;
                }
                if now.duration_since(*last_at) < Duration::from_secs(5) {
                    continue;
                }
            }
            entries.push((
                session.id,
                StatsEntry {
                    at: stats::now_epoch(),
                    agent: fingerprint.agent.clone(),
                    model: fingerprint.model.clone(),
                    session_name: fingerprint.session_name.clone(),
                    context_percent: fingerprint.context_percent,
                    token_input: fingerprint.tokens_input,
                    token_output: fingerprint.tokens_output,
                    token_cached: fingerprint.tokens_cached,
                    tokens_total: fingerprint.tokens_total,
                    quota: fingerprint.quota.clone(),
                },
                fingerprint,
            ));
        }
        for (id, entry, fingerprint) in entries {
            self.stats.record(entry);
            self.stats_dirty = true;
            self.stats_last.insert(id, (now, fingerprint));
        }
        let ids: HashSet<SessionId> = self.sessions.iter().map(|session| session.id).collect();
        self.stats_last.retain(|id, _| ids.contains(id));
        self.last_tools.retain(|id, _| ids.contains(id));
        self.command_buffers.retain(|id, _| ids.contains(id));
    }

    pub fn take_notifications(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.pending_notifications)
    }

    pub fn on_spawn_error(&mut self, error: String) {
        self.status = format!("创建失败: {error}");
        self.form_submitting = false;
        self.focus = Focus::NewSession;
    }

    pub fn note_output(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if !session.state.is_terminal() {
                session.last_output = Some(std::time::Instant::now());
            }
        }
    }

    pub fn list_target_at(&self, row: u16) -> Option<Option<usize>> {
        self.list_hit_rows
            .borrow()
            .iter()
            .find(|(y, _)| *y == row)
            .map(|(_, target)| *target)
    }

    pub fn apply_agent(
        &mut self,
        id: SessionId,
        agent: AgentKind,
        pid: u32,
        cwd: Option<std::path::PathBuf>,
    ) {
        let mut changed_cwd = false;
        let mut detected_cwd = None;
        let mut changed_agent = false;
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if session.state.is_terminal() {
                return;
            }
            changed_agent =
                session.agent != agent || !session.agent_active || session.agent_pid != Some(pid);
            if changed_agent && !session.restoring_agent {
                session.resume_command = None;
            }
            session.restoring_agent = false;
            session.agent_launch_pending_until = None;
            self.command_buffers.remove(&id);
            session.metrics = AgentMetrics::default();
            session.quota = None;
            session.activity = crate::session::Activity::default();
            session.pending_running_until = None;
            session.pending_waiting = None;
            session.waiting_alert = false;
            session.state = SessionState::WaitingInput;
            session.agent = agent;
            session.agent_active = true;
            session.was_agent = true;
            session.agent_pid = Some(pid);
            session.agent_cwd = None;
            if let Some(cwd) = cwd {
                if !session
                    .agent_cwd
                    .as_deref()
                    .is_some_and(|current| same_path(current, &cwd))
                {
                    session.set_agent_cwd(cwd.clone());
                    detected_cwd = Some(cwd);
                    changed_cwd = true;
                }
            }
        }
        if changed_cwd || changed_agent {
            if let Some(cwd) = detected_cwd {
                self.add_recent_cwd(cwd);
            }
            self.expand_selected_project_if_collapsed();
            self.store_dirty = true;
        }
    }

    pub fn apply_resume_command(&mut self, id: SessionId, command: String) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if session.resume_command.as_deref() != Some(command.as_str()) {
                session.resume_command = Some(command);
                self.store_dirty = true;
            }
        }
    }

    pub fn apply_connection(&mut self, id: SessionId, kind: Option<ConnectionKind>) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            let kind = kind.unwrap_or_default();
            if session.connection != kind {
                session.connection = kind;
                self.store_dirty = true;
            }
        }
    }

    pub fn apply_agent_cwd(&mut self, id: SessionId, cwd: std::path::PathBuf) {
        let mut changed = false;
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if !session.state.is_terminal()
                && !session
                    .agent_cwd
                    .as_deref()
                    .is_some_and(|current| same_path(current, &cwd))
            {
                session.set_agent_cwd(cwd.clone());
                changed = true;
            }
        }
        if changed {
            self.add_recent_cwd(cwd);
            self.expand_selected_project_if_collapsed();
            self.store_dirty = true;
        }
    }

    pub fn apply_agent_exited(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            session.agent_active = false;
            session.agent_launch_pending_until = None;
            session.agent_pid = None;
            session.agent_cwd = None;
            session.pending_running_until = None;
            session.pending_waiting = None;
            session.waiting_alert = false;
            if session.spec.command.trim().is_empty() {
                if let Some(cwd) = session.shell_cwd.clone() {
                    session.set_shell_cwd(cwd);
                }
            }
            if !session.state.is_terminal() {
                session.state = SessionState::Completed;
            }
        }
        self.last_tools.remove(&id);
        self.command_buffers.remove(&id);
        self.expand_selected_project_if_collapsed();
        self.store_dirty = true;
    }

    pub fn apply_shell_cwd(&mut self, id: SessionId, cwd: std::path::PathBuf) {
        let mut changed = false;
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if !session.state.is_terminal()
                && !session
                    .shell_cwd
                    .as_deref()
                    .is_some_and(|current| same_path(current, &cwd))
            {
                session.set_shell_cwd(cwd.clone());
                changed = true;
            }
        }
        if changed {
            self.add_recent_cwd(cwd);
            self.expand_selected_project_if_collapsed();
            self.store_dirty = true;
        }
    }

    pub fn note_submitted(&mut self, id: SessionId) {
        let now = std::time::Instant::now();
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            session.note_agent_submitted(now);
        }
    }

    pub fn record_key_input(&mut self, id: SessionId, key: KeyEvent) {
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        if session_is_agent(session) || session.connection.is_remote() {
            return;
        }
        if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::ALT) {
            self.commit_command_buffer(id);
            return;
        }
        let draft = self.command_buffers.entry(id).or_default();
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c) if plain => draft.insert(c),
            KeyCode::Backspace if plain && draft.cursor > 0 => {
                draft.cursor -= 1;
                draft.text.remove(draft.cursor);
            }
            KeyCode::Delete if plain && draft.cursor < draft.text.len() => {
                draft.text.remove(draft.cursor);
            }
            KeyCode::Left if plain => draft.cursor = draft.cursor.saturating_sub(1),
            KeyCode::Right if plain => draft.cursor = (draft.cursor + 1).min(draft.text.len()),
            KeyCode::Home if plain => draft.cursor = 0,
            KeyCode::End if plain => draft.cursor = draft.text.len(),
            KeyCode::Esc if session.spec.shell == ShellKind::Cmd => {
                *draft = CommandDraft::default()
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                *draft = CommandDraft::default()
            }
            KeyCode::Backspace | KeyCode::Delete if plain => {}
            // Completion, recall and shell-specific bindings can replace the line.
            KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Insert
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Esc => draft.uncertain = true,
            _ => {}
        }
    }

    pub fn invalidate_command_input(&mut self, id: SessionId) {
        self.command_buffers.entry(id).or_default().uncertain = true;
    }

    pub fn record_paste_input(&mut self, id: SessionId, text: &str, commit_lines: bool) {
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        if session_is_agent(session) || session.connection.is_remote() {
            return;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut parts = normalized.split('\n').peekable();
        while let Some(part) = parts.next() {
            let draft = self.command_buffers.entry(id).or_default();
            for ch in part.chars() {
                if ch.is_control() {
                    draft.uncertain = true;
                } else {
                    draft.insert(ch);
                }
            }
            if parts.peek().is_some() {
                if commit_lines {
                    self.commit_command_buffer(id);
                } else {
                    self.command_buffers.entry(id).or_default().insert('\n');
                }
            }
        }
    }

    fn commit_command_buffer(&mut self, id: SessionId) {
        let draft = self.command_buffers.remove(&id).unwrap_or_default();
        if draft.uncertain {
            return;
        }
        let command: String = draft.text.into_iter().collect();
        let command = command.trim().to_owned();
        if command.is_empty() {
            return;
        }
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        let session_name = session
            .custom_title
            .clone()
            .or_else(|| session.metrics.session_name.clone());
        let shell = session.spec.shell.label().to_string();
        let cwd = session.effective_cwd().display().to_string();
        let connection = connection_kind_from_command(&command);
        let launches_agent = command_starts_agent(&command);
        self.stats.record_command(CommandEntry {
            tracked: true,
            at: stats::now_epoch(),
            session_name,
            shell,
            cwd,
            command,
        });
        self.stats_dirty = true;
        if launches_agent {
            if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
                session.agent_launch_pending_until = Some(Instant::now() + Duration::from_secs(2));
            }
        }
        if let Some(connection) = connection {
            self.apply_connection(id, Some(connection));
        }
    }

    pub fn tick_timeouts(&mut self, now: std::time::Instant) {
        for session in &mut self.sessions {
            let Some(deadline) = session.pending_running_until else {
                continue;
            };
            if now < deadline {
                continue;
            }
            session.pending_running_until = None;
            if session.state == SessionState::Running
                && session.agent_active
                && session.agent.is_known()
            {
                session.pending_waiting = None;
                session.state = SessionState::WaitingInput;
            }
        }
    }

    pub fn apply_observation(&mut self, id: SessionId, observation: Observation) {
        let notify = self.config.notify_waiting;
        let observation_state = observation.state;
        let tool = observation.activity.tool.clone();
        let detail = observation.activity.summary.clone();
        let tool_snapshot = if tool.is_some() && observation_state == SessionState::Running {
            self.sessions
                .iter()
                .find(|session| session.id == id)
                .map(|session| {
                    (
                        session_agent_label(session),
                        session.metrics.model.clone(),
                        session
                            .custom_title
                            .clone()
                            .or_else(|| session.metrics.session_name.clone()),
                    )
                })
        } else {
            None
        };
        let mut became_waiting = false;
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if session.state.is_terminal() {
                return;
            }
            let previous = session.state;
            session.pending_running_until = None;
            let defer_waiting = observation.state == SessionState::WaitingInput
                && previous == SessionState::Running
                && session.agent_active;
            if defer_waiting {
                session.pending_waiting = Some(Instant::now());
                session.activity = observation.activity;
            } else {
                session.pending_waiting = None;
                if observation.state == SessionState::WaitingInput {
                    if previous != SessionState::WaitingInput && session.agent_active {
                        session.waiting_alert = true;
                        became_waiting = true;
                    }
                } else {
                    session.waiting_alert = false;
                }
                session.state = observation.state;
                session.activity = observation.activity;
            }
        }
        if became_waiting && notify {
            self.pending_notifications.push(id);
        }
        if observation_state == SessionState::Running {
            if let (Some(tool), Some((agent, model, session_name))) = (tool, tool_snapshot) {
                let key = (tool.clone(), detail.clone());
                if self.last_tools.get(&id) != Some(&key) {
                    self.stats.record_tool(ToolCallEntry {
                        at: stats::now_epoch(),
                        agent,
                        model,
                        session_name,
                        tool,
                        detail,
                    });
                    self.stats_dirty = true;
                    self.last_tools.insert(id, key);
                }
            }
        } else {
            self.last_tools.remove(&id);
        }
    }

    pub fn resolve_pending_waiting(&mut self, now: Instant) {
        let notify = self.config.notify_waiting;
        let mut ready = Vec::new();
        for session in &mut self.sessions {
            let Some(pending_at) = session.pending_waiting else {
                continue;
            };
            if !session.agent_active || session.state != SessionState::Running {
                session.pending_waiting = None;
                continue;
            }
            let waited = now.saturating_duration_since(pending_at);
            let quiet = session
                .last_output
                .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_millis(700));
            let force = waited >= Duration::from_secs(2);
            if (!quiet && !force) || (waited < Duration::from_millis(200) && !force) {
                continue;
            }
            session.pending_waiting = None;
            session.state = SessionState::WaitingInput;
            session.waiting_alert = true;
            ready.push(session.id);
        }
        if notify {
            self.pending_notifications.extend(ready);
        }
    }

    pub fn apply_metrics(
        &mut self,
        id: SessionId,
        metrics: AgentMetrics,
        quota: Option<AccountQuota>,
    ) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if !session.state.is_terminal() {
                session.metrics.merge_update(metrics);
                if let Some(quota) = quota {
                    set_quota_if_newer(&mut session.quota, quota);
                }
            }
        }
    }

    pub fn apply_session_quota(&mut self, id: SessionId, quota: AccountQuota) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            if !session.state.is_terminal() {
                set_quota_if_newer(&mut session.quota, quota);
            }
        }
    }

    pub fn apply_account_quota(&mut self, quota: AccountQuota) {
        self.upsert_account(quota);
    }

    fn upsert_account(&mut self, quota: AccountQuota) {
        let key = quota.key();
        if let Some(existing) = self
            .accounts
            .iter_mut()
            .find(|existing| existing.key() == key)
        {
            if quota_is_newer(&quota, existing) {
                *existing = quota;
            }
        } else {
            self.accounts.push(quota);
        }
    }

    pub fn begin_selection(&mut self, id: SessionId, row: u16, col: u16) {
        self.focus = Focus::Terminal;
        self.selection = Some(Selection {
            session: id,
            start: (row, col),
            end: (row, col),
        });
    }

    pub fn update_selection(&mut self, id: SessionId, row: u16, col: u16) {
        if let Some(selection) = self.selection.as_mut() {
            if selection.session == id {
                selection.end = (row, col);
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn reset_metrics(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            session.metrics = AgentMetrics::default();
            session.quota = None;
            session.pending_waiting = None;
            if session.state == SessionState::Running && session.agent_active {
                session.pending_running_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
            } else {
                session.pending_running_until = None;
            }
            session.waiting_alert = false;
        }
        self.last_tools.remove(&id);
        if self
            .selection
            .is_some_and(|selection| selection.session == id)
        {
            self.selection = None;
        }
    }

    pub fn mark_exited(&mut self, id: SessionId, code: Option<i32>) {
        if let Some(session) = self.sessions.iter().find(|session| session.id == id) {
            persist::note_removed(&session_to_stored(session));
        }
        if let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) {
            session.agent_active = false;
            session.agent_pid = None;
            session.agent_cwd = None;
            session.pending_running_until = None;
            session.pending_waiting = None;
            session.waiting_alert = false;
            session.mark_exited(code);
            if session.activity.summary.is_empty() {
                session.activity.summary = match code {
                    Some(code) => format!("shell 已退出（{code}）"),
                    None => "shell 已退出".to_string(),
                };
            }
        }
        self.pending_notifications.retain(|pending| *pending != id);
        self.last_tools.remove(&id);
        self.command_buffers.remove(&id);
        self.store_dirty = true;
    }

    pub fn remove_session(&mut self, id: SessionId) {
        self.list_hit_rows.borrow_mut().clear();
        let Some(index) = self.sessions.iter().position(|session| session.id == id) else {
            return;
        };
        let removed = session_to_stored(&self.sessions[index]);
        persist::note_removed(&removed);
        self.sessions.remove(index);
        self.last_tools.remove(&id);
        self.command_buffers.remove(&id);
        self.stats_last.remove(&id);
        if self
            .selection
            .is_some_and(|selection| selection.session == id)
        {
            self.selection = None;
        }
        if self.sessions.is_empty() {
            self.selected = 0;
            self.focus = Focus::List;
        } else if self.selected > index {
            self.selected -= 1;
        } else if self.selected >= self.sessions.len() {
            self.selected = self.sessions.len() - 1;
        }
        self.ensure_selected_visible();
        self.status = format!("已删除会话 #{id}");
        self.store_dirty = true;
    }

    pub fn cleanup_exited(&mut self) -> Vec<SessionId> {
        let selected_id = self.selected_id();
        let ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|session| session.state.is_terminal())
            .map(|session| session.id)
            .collect();
        if ids.is_empty() {
            return ids;
        }
        self.list_hit_rows.borrow_mut().clear();
        for session in &self.sessions {
            if session.state.is_terminal() {
                persist::note_removed(&session_to_stored(session));
            }
        }
        self.sessions.retain(|session| !session.state.is_terminal());
        if self.sessions.is_empty() {
            self.selected = 0;
            self.focus = Focus::List;
        } else if let Some(id) = selected_id {
            self.selected = self
                .sessions
                .iter()
                .position(|session| session.id == id)
                .unwrap_or(0);
        }
        self.ensure_selected_visible();
        self.store_dirty = true;
        ids
    }

    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = message.into();
    }
}

fn session_to_stored(session: &Session) -> StoredSession {
    let agent_active = session_is_agent(session);
    let known_agent_command = command_starts_agent(&session.spec.command);
    StoredSession {
        shell: session.spec.shell,
        command: if session.agent.is_known() && !agent_active && known_agent_command {
            String::new()
        } else {
            session.spec.command.clone()
        },
        cwd: session.effective_cwd().to_path_buf(),
        custom_title: session.custom_title.clone(),
        note: session.note.clone(),
        chat_id: session.chat_id,
        was_agent: session.was_agent || session.agent.is_known() || known_agent_command,
        resume_command: session.resume_command.clone(),
        agent_active: Some(agent_active),
        agent_launcher: session.agent.launcher().map(str::to_owned),
    }
}

fn command_starts_agent(command: &str) -> bool {
    let first = command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(['"', '\'']);
    let name = std::path::Path::new(first)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(first)
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "codex"
            | "claude"
            | "qoder"
            | "qodercli"
            | "qoderclicn"
            | "kimi"
            | "mcode"
            | "mcode-tools"
            | "minimax-code"
            | "gemini"
            | "qwen"
            | "opencode"
            | "aider"
            | "cursor-agent"
            | "goose"
            | "amp"
            | "cline"
            | "crush"
    )
}

fn connection_kind_from_command(command: &str) -> Option<ConnectionKind> {
    let lower = command.to_ascii_lowercase();
    let mut tokens = lower.split_whitespace();
    let first = tokens.next().unwrap_or_default().trim_matches(['"', '\'']);
    let name = std::path::Path::new(first)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(first)
        .trim_end_matches(".exe");
    if matches!(name, "ssh" | "plink" | "tsh" | "mosh" | "telnet" | "sftp") {
        return Some(ConnectionKind::Ssh);
    }
    if name == "wsl" || name.starts_with("wsl-") {
        return Some(ConnectionKind::Wsl);
    }
    if name == "docker" && tokens.any(|token| token.trim_matches(['"', '\'']) == "exec") {
        return Some(ConnectionKind::Docker);
    }
    if name == "kubectl" && tokens.any(|token| token.trim_matches(['"', '\'']) == "exec") {
        return Some(ConnectionKind::Remote);
    }
    if lower.split_whitespace().any(|token| {
        matches!(
            token.trim_matches(['"', '\'']),
            "enter-pssession" | "new-pssession" | "invoke-command"
        )
    }) {
        return Some(ConnectionKind::Remote);
    }
    None
}

pub(crate) fn session_is_agent(session: &Session) -> bool {
    session.agent_active
        || session.restoring_agent
        || session
            .agent_launch_pending_until
            .is_some_and(|until| Instant::now() < until)
        || (matches!(session.agent, AgentKind::Unknown)
            && command_starts_agent(&session.spec.command))
}

fn workspace_file_openable(path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "log"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "pdf"
            | "rtf"
            | "csv"
            | "json"
            | "xml"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "webp"
            | "svg"
            | "ico"
            | "mp3"
            | "wav"
            | "flac"
            | "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "zip"
            | "rar"
            | "7z"
            | "html"
            | "htm"
            | "py"
            | "rs"
            | "js"
            | "ts"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "java"
    )
}

fn same_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    let normalize = |path: &std::path::Path| {
        path.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    };
    normalize(left) == normalize(right)
}

fn quota_is_newer(candidate: &AccountQuota, current: &AccountQuota) -> bool {
    match (current.updated_at, candidate.updated_at) {
        (Some(current), Some(candidate)) => candidate >= current,
        (Some(_), None) => false,
        _ => true,
    }
}

fn set_quota_if_newer(target: &mut Option<AccountQuota>, quota: AccountQuota) {
    if target
        .as_ref()
        .is_none_or(|current| quota_is_newer(&quota, current))
    {
        *target = Some(quota);
    }
}

fn session_agent_label(session: &Session) -> String {
    if session.agent_active && session.agent.is_known() {
        session.agent.short_label().to_string()
    } else if let Some(provider) = &session.metrics.provider {
        provider.clone()
    } else if session.agent.is_known() {
        session.agent.short_label().to_string()
    } else {
        "Agent".to_string()
    }
}

fn find_search_matches(lines: &[SearchLine], query: &str) -> Vec<SearchMatch> {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (line_index, line) in lines.iter().enumerate() {
        let original: Vec<char> = line.text.chars().collect();
        let lowered: Vec<char> = line.text.to_lowercase().chars().collect();
        let hay: Vec<char> = if lowered.len() == original.len() {
            lowered
        } else {
            original
                .iter()
                .map(|character| character.to_ascii_lowercase())
                .collect()
        };
        if needle.len() > hay.len() {
            continue;
        }
        let mut index = 0;
        while index + needle.len() <= hay.len() {
            if hay[index..index + needle.len()] == needle[..] {
                let start = line
                    .columns
                    .get(index)
                    .map(|column| column.0)
                    .unwrap_or(index);
                let end = line
                    .columns
                    .get(index + needle.len() - 1)
                    .map(|column| column.1)
                    .unwrap_or(index + needle.len() - 1);
                matches.push(SearchMatch {
                    line: line_index,
                    start,
                    end,
                });
                index += needle.len().max(1);
            } else {
                index += 1;
            }
        }
    }
    matches
}

fn alt_digit(key: &KeyEvent) -> Option<usize> {
    if !key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    let KeyCode::Char(character) = key.code else {
        return None;
    };
    character
        .to_digit(10)
        .filter(|digit| (1..=9).contains(digit))
        .map(|digit| digit as usize - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::session::{Session, SessionSpec};
    use std::time::{Duration, Instant};

    fn app_with_sessions(count: usize) -> App {
        let mut app = App::new(Config::default(), None);
        for index in 0..count {
            let spec = SessionSpec {
                shell: ShellKind::Cmd,
                command: format!("cmd {}", index + 1),
                cwd: ".".into(),
            };
            app.sessions
                .push(Session::new(index as SessionId + 1, spec, None));
        }
        app
    }

    #[test]
    fn alt_digit_switches_to_terminal_focus() {
        let mut app = app_with_sessions(3);
        let actions = app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
        assert!(actions.is_empty());
        assert_eq!(app.selected, 1);
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.status, "切换到会话 2");
    }

    #[test]
    fn alt_digit_out_of_range_is_ignored() {
        let mut app = app_with_sessions(2);
        app.handle_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::ALT));
        assert_eq!(app.selected, 0);
        assert_eq!(app.focus, Focus::List);
        assert_eq!(app.status, "没有第 5 个会话");
    }

    #[test]
    fn alt_digit_does_not_override_new_session_dialog() {
        let mut app = app_with_sessions(3);
        app.open_new_session();
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert_eq!(app.selected, 0);
        assert_eq!(app.focus, Focus::NewSession);
    }

    #[test]
    fn plain_shell_is_idle_until_agent_input_is_submitted() {
        let mut app = app_with_sessions(1);
        assert_eq!(app.sessions[0].state, SessionState::Idle);
        app.apply_agent(1, AgentKind::Codex, 123, None);
        assert!(app.sessions[0].agent_active);
        assert_eq!(app.sessions[0].state, SessionState::WaitingInput);
        app.focus = Focus::Terminal;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].state, SessionState::Running);
    }

    #[test]
    fn exited_agent_does_not_reenter_running_on_enter() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 123, None);
        app.apply_agent_exited(1);
        assert!(!app.sessions[0].agent_active);
        assert_eq!(app.sessions[0].state, SessionState::Completed);
        app.focus = Focus::Terminal;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].state, SessionState::Completed);
    }

    #[test]
    fn new_agent_instance_clears_previous_metrics_and_quota() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.sessions[0].metrics.session_name = Some("old".to_string());
        app.sessions[0].quota = Some(AccountQuota {
            provider: "Codex".to_string(),
            account: None,
            windows: Vec::new(),
            balance: None,
            updated_at: None,
            source: crate::metrics::MetricsSource::SessionFile,
        });
        app.apply_agent_exited(1);
        app.apply_agent(1, AgentKind::Codex, 200, None);
        assert!(app.sessions[0].metrics.session_name.is_none());
        assert!(app.sessions[0].quota.is_none());
        assert_eq!(app.sessions[0].state, SessionState::WaitingInput);
    }

    #[test]
    fn unconfirmed_enter_times_out_and_observation_confirms_running() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Qoder, 100, None);
        app.focus = Focus::Terminal;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].state, SessionState::Running);
        let future = Instant::now() + Duration::from_secs(6);
        app.tick_timeouts(future);
        assert_eq!(app.sessions[0].state, SessionState::WaitingInput);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.apply_observation(
            1,
            Observation {
                state: SessionState::Running,
                activity: Default::default(),
                confidence: 80,
                evidence: "test".to_string(),
            },
        );
        app.tick_timeouts(Instant::now() + Duration::from_secs(10));
        assert_eq!(app.sessions[0].state, SessionState::Running);
    }

    #[test]
    fn shell_cwd_and_session_quota_are_scoped() {
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: String::new(),
            cwd: "D:\\".into(),
        };
        app.sessions.push(Session::new(1, spec.clone(), None));
        app.sessions.push(Session::new(2, spec, None));
        app.apply_shell_cwd(1, "D:\\work\\project".into());
        assert_eq!(
            app.sessions[0].effective_cwd(),
            std::path::Path::new("D:\\work\\project")
        );
        assert_eq!(app.sessions[0].title, "project");
        app.apply_session_quota(
            1,
            AccountQuota {
                provider: "Codex".to_string(),
                account: None,
                windows: Vec::new(),
                balance: None,
                updated_at: None,
                source: crate::metrics::MetricsSource::SessionFile,
            },
        );
        assert!(app.sessions[0].quota.is_some());
        assert!(app.sessions[1].quota.is_none());
        assert!(app.accounts.is_empty());
    }

    #[test]
    fn agent_started_in_shell_tracks_its_actual_cwd() {
        let mut app = App::new(Config::default(), None);
        let spec = SessionSpec {
            shell: ShellKind::PowerShell,
            command: String::new(),
            cwd: "D:\\Perch".into(),
        };
        app.sessions.push(Session::new(1, spec, None));
        app.apply_agent(
            1,
            AgentKind::Codex,
            123,
            Some("D:\\demo\\projects\\project".into()),
        );
        let session = &app.sessions[0];
        assert_eq!(
            session.effective_cwd(),
            std::path::Path::new("D:\\demo\\projects\\project")
        );
        assert_eq!(session.title, "project");
    }

    #[test]
    fn delete_removes_selected_session() {
        let mut app = app_with_sessions(2);
        app.remove_session(1);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].id, 2);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn waiting_input_raises_alert_until_seen() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.apply_observation(
            1,
            Observation {
                state: SessionState::Running,
                activity: Default::default(),
                confidence: 80,
                evidence: "user".to_string(),
            },
        );
        assert!(!app.sessions[0].waiting_alert);
        app.apply_observation(
            1,
            Observation {
                state: SessionState::WaitingInput,
                activity: Default::default(),
                confidence: 80,
                evidence: "done".to_string(),
            },
        );
        app.resolve_pending_waiting(Instant::now() + Duration::from_secs(1));
        assert!(app.sessions[0].waiting_alert);
        assert_eq!(app.take_notifications(), vec![1]);
        app.focus = Focus::Terminal;
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(!app.sessions[0].waiting_alert);
    }

    #[test]
    fn search_cycles_matches_and_highlights() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::Terminal;
        app.open_search(
            1,
            vec![
                SearchLine::plain("hello world".to_string()),
                SearchLine::plain("nothing".to_string()),
                SearchLine::plain("say hello".to_string()),
            ],
        );
        let mut last = Vec::new();
        for character in "hello".chars() {
            last = app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        assert_eq!(last.len(), 1);
        assert!(matches!(last[0], Action::SearchJump { id: 1, line: 0 }));
        assert_eq!(app.search_highlight(1), Some((0, 0, 4)));
        let next = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(next[0], Action::SearchJump { id: 1, line: 2 }));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.search.is_none());
    }

    #[test]
    fn search_highlight_uses_actual_terminal_columns_for_wide_chars() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::Terminal;
        app.open_search(
            1,
            vec![SearchLine {
                text: "中文abc".to_string(),
                columns: vec![(0, 1), (2, 3), (4, 4), (5, 5), (6, 6)],
            }],
        );
        for character in "abc".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        assert_eq!(app.search_highlight(1), Some((0, 4, 6)));
    }

    #[test]
    fn arrow_keys_are_forwarded_in_terminal_focus() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::Terminal;
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right] {
            let actions = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            assert!(
                matches!(actions.as_slice(), [Action::Key(key)] if key.code == code),
                "arrow {code:?} should be forwarded"
            );
        }
    }

    #[test]
    fn records_tool_call_history_and_dedups_repeated_observations() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.sessions[0].metrics.model = Some("gpt-5".to_string());
        let observation = |tool: Option<&str>, summary: &str, state: SessionState| Observation {
            state,
            activity: crate::session::Activity {
                summary: summary.to_string(),
                tool: tool.map(str::to_string),
                last_at: None,
            },
            confidence: 80,
            evidence: "test".to_string(),
        };
        app.apply_observation(
            1,
            observation(Some("shell"), "shell: cargo test", SessionState::Running),
        );
        app.apply_observation(
            1,
            observation(Some("shell"), "shell: cargo test", SessionState::Running),
        );
        assert_eq!(app.stats.tools.len(), 1);
        assert_eq!(app.stats.tools[0].agent, "Codex");
        assert_eq!(app.stats.tools[0].model.as_deref(), Some("gpt-5"));
        assert_eq!(app.stats.tools[0].tool, "shell");
        assert_eq!(app.stats.tools[0].detail, "shell: cargo test");
        app.apply_observation(1, observation(None, "done", SessionState::WaitingInput));
        app.apply_observation(
            1,
            observation(Some("shell"), "shell: cargo test", SessionState::Running),
        );
        assert_eq!(app.stats.tools.len(), 2);
    }

    #[test]
    fn rename_and_note_persist_in_snapshot() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::List;
        app.selected = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        for character in "Build".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        for character in "wait".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].custom_title.as_deref(), Some("Build"));
        assert_eq!(app.sessions[0].note.as_deref(), Some("wait"));
        let snapshot = app.store_snapshot();
        assert_eq!(snapshot.sessions[0].custom_title.as_deref(), Some("Build"));
        assert_eq!(snapshot.sessions[0].note.as_deref(), Some("wait"));
    }

    #[test]
    fn collapse_groups_moves_selection_to_visible_session() {
        let mut app = app_with_sessions(2);
        app.focus = Focus::List;
        app.apply_shell_cwd(1, "D:/alpha".into());
        app.apply_shell_cwd(2, "D:/beta".into());
        app.selected = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(app.is_project_collapsed(&app.sessions[0]));
        assert_eq!(app.selected, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!app.is_project_collapsed(&app.sessions[1]));
    }

    #[test]
    fn recent_open_spawns_shell_in_recent_cwd() {
        let mut app = app_with_sessions(0);
        let dir = tempfile::tempdir().unwrap();
        app.recent_cwds.push(dir.path().to_path_buf());
        app.focus = Focus::List;
        let actions = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Spawn(spec) => {
                assert!(spec.command.is_empty());
                assert_eq!(spec.cwd, dir.path());
            }
            _ => panic!("expected spawn"),
        }
    }

    #[test]
    fn recent_open_resumes_agent_for_the_same_directory() {
        let mut app = app_with_sessions(0);
        let dir = tempfile::tempdir().unwrap();
        app.recent_cwds.push(dir.path().to_path_buf());
        app.set_retained_sessions(vec![StoredSession {
            shell: ShellKind::PowerShell,
            command: "codex".into(),
            cwd: dir.path().to_path_buf(),
            custom_title: None,
            note: None,
            chat_id: Some(7),
            was_agent: true,
            resume_command: Some("codex resume 01a2833b-317a-7453-bc7e-3de31930764d".into()),
            agent_active: None,
            agent_launcher: None,
        }]);
        let actions = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(matches!(
            actions.as_slice(),
            [Action::Spawn(SessionSpec { command, cwd, .. })]
                if command == "codex resume 01a2833b-317a-7453-bc7e-3de31930764d"
                    && cwd == dir.path()
        ));
        if let [Action::Spawn(SessionSpec { shell, .. })] = actions.as_slice() {
            assert_eq!(*shell, ShellKind::PowerShell);
        }
    }

    #[test]
    fn shell_command_history_keeps_cwd_and_ignores_agent_input() {
        let mut app = app_with_sessions(1);
        app.apply_shell_cwd(1, "D:/work/project".into());
        for character in "cargo test".chars() {
            app.record_key_input(
                1,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.stats.commands.len(), 1);
        assert_eq!(app.stats.commands[0].command, "cargo test");
        assert_eq!(app.stats.commands[0].cwd, "D:/work/project");

        app.record_paste_input(1, "echo one\necho two\n", true);
        assert_eq!(app.stats.commands.len(), 3);
        app.record_paste_input(1, "echo three\necho four", false);
        assert_eq!(app.stats.commands.len(), 3);
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.stats.commands.len(), 4);
        assert_eq!(
            app.stats.commands.last().unwrap().command,
            "echo three\necho four"
        );

        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.record_key_input(1, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.stats.commands.len(), 4);

        app.apply_agent_exited(1);
        for character in "echo after-agent".chars() {
            app.record_key_input(
                1,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.stats.commands.last().unwrap().command,
            "echo after-agent"
        );
    }

    #[test]
    fn shell_commands_mark_remote_connection_types() {
        let mut app = app_with_sessions(1);
        for character in "ssh user@example.com".chars() {
            app.record_key_input(
                1,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].connection, ConnectionKind::Ssh);

        app.sessions[0].connection = ConnectionKind::Local;
        for character in "Enter-PSSession -ComputerName server".chars() {
            app.record_key_input(
                1,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.sessions[0].connection, ConnectionKind::Remote);
    }

    #[test]
    fn shell_shift_enter_still_commits_history() {
        let mut app = app_with_sessions(1);
        for character in "echo line".chars() {
            app.record_key_input(
                1,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        app.record_key_input(1, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.stats.commands.last().unwrap().command, "echo line");
    }

    #[test]
    fn shell_history_tracks_cursor_edits_and_skips_completion() {
        let mut app = app_with_sessions(1);
        let mut key = |code| app.record_key_input(1, KeyEvent::new(code, KeyModifiers::NONE));
        for ch in "echo ab".chars() {
            key(KeyCode::Char(ch));
        }
        key(KeyCode::Left);
        key(KeyCode::Char('x'));
        key(KeyCode::Enter);
        for ch in "cd da".chars() {
            key(KeyCode::Char(ch));
        }
        key(KeyCode::Tab);
        key(KeyCode::Enter);
        assert_eq!(app.stats.commands.len(), 1);
        assert_eq!(app.stats.commands[0].command, "echo axb");
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(app.show_stats && app.show_shell_history);
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(app.show_stats && !app.show_shell_history);
    }

    #[test]
    fn dragging_horizontal_thumbs_moves_only_their_own_panel() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = app_with_sessions(1);
        let rail = HorizontalRail {
            x: 2,
            y: 10,
            width: 20,
            thumb_width: 5,
            max_offset: 60,
            offset: 0,
        };
        app.list_rail.set(Some(rail));
        app.workspace_rail
            .set(Some(HorizontalRail { y: 20, ..rail }));
        for (row, workspace) in [(10, false), (20, true)] {
            for (kind, column, y) in [
                (MouseEventKind::Down(MouseButton::Left), 3, row),
                (MouseEventKind::Drag(MouseButton::Left), 50, row + 1),
                (MouseEventKind::Up(MouseButton::Left), 50, row + 1),
            ] {
                assert!(app.horizontal_mouse(
                    MouseEvent {
                        kind,
                        column,
                        row: y,
                        modifiers: KeyModifiers::NONE
                    },
                    None
                ));
            }
            assert_eq!(app.list_scroll_x.get(), 60);
            assert_eq!(app.workspace_scroll_x.get(), if workspace { 60 } else { 0 });
        }
    }

    #[test]
    fn horizontal_drag_follows_subcell_pixels_and_applies_release_position() {
        use crossterm::event::{MouseButton::Left, MouseEvent, MouseEventKind};
        let mut app = app_with_sessions(1);
        app.list_rail.set(Some(HorizontalRail {
            x: 2,
            y: 10,
            width: 20,
            thumb_width: 5,
            max_offset: 135,
            offset: 0,
        }));
        let mouse = |kind, pixel: i32| MouseEvent {
            kind,
            column: (pixel / 9) as u16,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        assert!(app.horizontal_mouse(mouse(MouseEventKind::Down(Left), 24), Some((24, 9))));
        for pixel in 25..=140 {
            assert!(
                app.horizontal_mouse(mouse(MouseEventKind::Drag(Left), pixel), Some((pixel, 9)))
            );
            assert_eq!(app.list_scroll_x.get(), (pixel - 24) as usize);
        }
        assert!(app.horizontal_mouse(mouse(MouseEventKind::Up(Left), 159), Some((159, 9))));
        assert_eq!(app.list_scroll_x.get(), 135);
        assert!(!app.horizontal_drag_active());
    }

    #[test]
    fn direct_agent_command_is_saved_without_waiting_for_watcher() {
        let mut app = app_with_sessions(1);
        app.sessions[0].spec.command = "codex --yolo".into();
        let snapshot = app.store_snapshot();
        assert!(snapshot.sessions[0].was_agent);
    }

    #[test]
    fn startup_resumes_each_active_terminal_by_its_saved_id() {
        let mut app = app_with_sessions(2);
        app.sessions[0].spec.command.clear();
        app.sessions[1].spec.command.clear();
        app.apply_agent(1, AgentKind::KimiCode, 100, None);
        app.apply_agent(2, AgentKind::Qoder, 200, None);
        app.apply_resume_command(1, "kimi --session kimi-id".into());
        app.apply_resume_command(2, "qoderclicn --resume qoder-id".into());

        let snapshot = app.store_snapshot();
        let saved = serde_json::to_string(&snapshot).unwrap();
        let restored: SessionStore = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            restored.sessions[0].startup_command(),
            "kimi --session kimi-id"
        );
        assert_eq!(
            restored.sessions[1].startup_command(),
            "qoderclicn --resume qoder-id"
        );

        app.apply_agent_exited(2);
        let snapshot = app.store_snapshot();
        assert_eq!(snapshot.sessions[1].startup_command(), "");
        assert_eq!(
            snapshot.sessions[1].resume_command.as_deref(),
            Some("qoderclicn --resume qoder-id")
        );
    }

    #[test]
    fn shift_enter_does_not_mark_agent_submission() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::Terminal;
        app.apply_agent(1, AgentKind::Codex, 100, None);
        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(
            matches!(actions.as_slice(), [Action::Key(key)] if key.modifiers.contains(KeyModifiers::SHIFT))
        );
        assert!(app.sessions[0].pending_running_until.is_none());
    }

    #[test]
    fn stats_sampling_records_changes() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.sessions[0].metrics.model = Some("gpt".to_string());
        app.sessions[0].metrics.tokens.total = Some(100);
        app.sessions[0].metrics.tokens.input = Some(60);
        app.sessions[0].metrics.tokens.output = Some(20);
        app.sessions[0].metrics.tokens.cached = Some(20);
        let now = Instant::now();
        app.sample_stats(now);
        assert_eq!(app.stats.entries.len(), 1);
        app.sessions[0].metrics.tokens.total = Some(200);
        app.sessions[0].metrics.tokens.input = Some(120);
        app.sample_stats(now + Duration::from_secs(6));
        assert_eq!(app.stats.entries.len(), 2);
        let summaries = app.stats.summaries();
        assert_eq!(summaries[0].samples, 2);
        assert_eq!(summaries[0].latest_tokens, Some(200));
        assert_eq!(summaries[0].latest_input, Some(120));
        assert_eq!(summaries[0].latest_output, Some(20));
        assert_eq!(summaries[0].latest_cached, Some(20));
        assert_eq!(summaries[0].peak_tokens, Some(200));
        assert_eq!(app.stats.entries[0].token_input, Some(60));
    }

    #[test]
    fn waiting_state_waits_for_terminal_output_to_settle() {
        let mut app = app_with_sessions(1);
        app.apply_agent(1, AgentKind::Codex, 100, None);
        app.apply_observation(
            1,
            Observation {
                state: SessionState::Running,
                activity: Default::default(),
                confidence: 80,
                evidence: "user".to_string(),
            },
        );
        let now = Instant::now();
        app.sessions[0].last_output = Some(now);
        app.apply_observation(
            1,
            Observation {
                state: SessionState::WaitingInput,
                activity: Default::default(),
                confidence: 80,
                evidence: "done".to_string(),
            },
        );
        assert_eq!(app.sessions[0].state, SessionState::Running);
        assert!(app.sessions[0].pending_waiting.is_some());
        assert!(app.take_notifications().is_empty());
        app.resolve_pending_waiting(now + Duration::from_millis(300));
        assert_eq!(app.sessions[0].state, SessionState::Running);
        app.resolve_pending_waiting(now + Duration::from_secs(1));
        assert_eq!(app.sessions[0].state, SessionState::WaitingInput);
        assert_eq!(app.take_notifications(), vec![1]);
    }

    #[test]
    fn selection_contains_multi_row_ranges() {
        let selection = Selection {
            session: 1,
            start: (5, 10),
            end: (3, 4),
        };
        assert!(selection.contains(3, 4));
        assert!(selection.contains(3, 20));
        assert!(selection.contains(4, 0));
        assert!(selection.contains(5, 3));
        assert!(selection.contains(5, 10));
        assert!(!selection.contains(5, 11));
        assert!(!selection.contains(2, 5));
    }
    #[test]
    fn audit_alt_zero() {
        app_with_sessions(1).handle_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::ALT));
    }
    #[test]
    fn audit_collapsed() {
        let mut a = app_with_sessions(2);
        a.focus = Focus::List;
        a.apply_shell_cwd(1, "D:/alpha".into());
        a.apply_shell_cwd(2, "D:/beta".into());
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        a.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(!a.is_project_collapsed(a.selected_session().unwrap()));
    }
    #[test]
    fn audit_draft() {
        let mut a = app_with_sessions(1);
        a.open_new_session();
        a.handle_paste("draft".into());
        a.on_spawned(app_with_sessions(2).sessions.pop().unwrap());
        assert_eq!(a.form.command, "draft");
    }
    #[test]
    fn audit_exit() {
        let mut a = app_with_sessions(1);
        a.apply_shell_cwd(1, "D:/alpha".into());
        a.apply_agent_cwd(1, "D:/beta".into());
        let old = a.store_snapshot();
        a.store_dirty = false;
        a.apply_agent_exited(1);
        assert!(a.store_dirty || old.sessions[0].cwd == a.store_snapshot().sessions[0].cwd);
    }
    #[test]
    fn audit_hidden_delete() {
        let mut a = app_with_sessions(2);
        a.focus = Focus::List;
        a.apply_shell_cwd(1, "D:/alpha".into());
        a.apply_shell_cwd(2, "D:/beta".into());
        for k in [KeyCode::Char('c'), KeyCode::Up] {
            a.handle_key(KeyEvent::new(k, KeyModifiers::NONE));
        }
        assert!(!matches!(
            a.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
                .as_slice(),
            [Action::Kill(1)]
        ));
    }
    #[test]
    fn audit_agent_start() {
        let mut a = app_with_sessions(1);
        a.store_dirty = false;
        let old = a.store_snapshot();
        a.apply_agent(1, AgentKind::Codex, 111, Some("D:/beta".into()));
        assert!(a.store_dirty || a.store_snapshot().sessions[0].cwd == old.sessions[0].cwd);
    }
    #[test]
    fn audit_reset() {
        let mut a = app_with_sessions(1);
        a.apply_agent(1, AgentKind::Codex, 111, None);
        a.note_submitted(1);
        a.reset_metrics(1);
        a.tick_timeouts(Instant::now() + Duration::from_secs(30));
        assert_ne!(a.sessions[0].state, SessionState::Running);
    }
    #[test]
    fn audit_late_quota() {
        let mut a = app_with_sessions(2);
        a.remove_session(1);
        a.apply_metrics(
            1,
            AgentMetrics::default(),
            Some(AccountQuota {
                provider: "Codex".into(),
                account: None,
                windows: vec![],
                balance: None,
                updated_at: None,
                source: crate::metrics::MetricsSource::SessionFile,
            }),
        );
        assert!(a.accounts.is_empty(), "late session quota became global");
    }
    #[test]
    fn audit_save_error() {
        let key = "PERCH_AUDIT_LOCAL_DIR";
        if let Some(path) = std::env::var_os(key) {
            assert_eq!(Some(path.clone()), std::env::var_os("LOCALAPPDATA"));
            assert!(std::path::Path::new(&path).is_file());
            let mut a = app_with_sessions(1);
            a.store_dirty = true;
            a.flush_store_if_dirty();
            assert!(a.store_dirty, "failed write lost retry flag");
            return;
        }
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .env(key, tmp.path())
            .env("LOCALAPPDATA", tmp.path())
            .args(["--exact", "app::tests::audit_save_error"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }
    #[test]
    fn audit_tool_reset() {
        let mut a = app_with_sessions(1);
        a.apply_agent(1, AgentKind::Codex, 111, None);
        let event = Observation {
            state: SessionState::Running,
            activity: crate::session::Activity {
                summary: "shell: cargo test".into(),
                tool: Some("shell".into()),
                last_at: None,
            },
            confidence: 80,
            evidence: "test".into(),
        };
        a.apply_observation(1, event.clone());
        a.reset_metrics(1);
        a.apply_observation(1, event);
        assert_eq!(a.stats.tools.len(), 2);
    }
    #[test]
    fn offline_sessions_are_kept_in_store_snapshot() {
        let mut a = app_with_sessions(1);
        a.set_retained_sessions(vec![StoredSession {
            shell: ShellKind::PowerShell,
            command: "chat".into(),
            cwd: "Z:/offline".into(),
            custom_title: Some("Offline".into()),
            note: Some("mount later".into()),
            chat_id: Some(9),
            was_agent: false,
            resume_command: None,
            agent_active: None,
            agent_launcher: None,
        }]);
        let snapshot = a.store_snapshot();
        assert_eq!(snapshot.sessions.len(), 2);
        let offline = snapshot
            .sessions
            .iter()
            .find(|session| session.cwd.as_path() == std::path::Path::new("Z:/offline"))
            .unwrap();
        assert_eq!(offline.custom_title.as_deref(), Some("Offline"));
        assert_eq!(offline.chat_id, Some(9));
    }

    fn deeper_ab() -> App {
        let mut a = app_with_sessions(2);
        a.focus = Focus::List;
        a.apply_shell_cwd(1, "D:/alpha".into());
        a.apply_shell_cwd(2, "D:/beta".into());
        a.selected = 0;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(a.selected_id(), Some(2));
        a
    }
    #[test]
    fn deeper_cd_hidden_delete() {
        let mut a = deeper_ab();
        a.apply_shell_cwd(2, "D:/alpha".into());
        let hidden = a.is_project_collapsed(a.selected_session().unwrap());
        let actions = a.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(!(hidden && matches!(actions.as_slice(), [Action::Kill(2)])));
    }
    #[test]
    fn deeper_agent_hidden() {
        let mut a = deeper_ab();
        a.apply_agent(2, AgentKind::Codex, 101, Some("D:/alpha".into()));
        assert!(!a.is_project_collapsed(a.selected_session().unwrap()));
    }
    #[test]
    fn deeper_group_order() {
        let mut a = app_with_sessions(3);
        a.focus = Focus::List;
        for (id, cwd) in [(1, "D:/alpha"), (2, "D:/beta"), (3, "D:/alpha")] {
            a.apply_shell_cwd(id, cwd.into());
        }
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        let rt = crate::pty::Runtime::new(std::sync::mpsc::channel().0, 100);
        t.draw(|f| crate::ui::draw(f, &a, &rt)).unwrap();
        let mut order: Vec<_> = (0..40)
            .filter_map(|y| a.list_target_at(y).flatten())
            .collect();
        order.dedup();
        assert_eq!(order, vec![0, 2, 1]);
        a.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(a.selected, order[1]);
    }
    #[test]
    fn deeper_restore_off() {
        let mut saved = vec![];
        for _ in 0..3 {
            let mut a = app_with_sessions(1);
            a.config.restore_sessions = false;
            a.set_retained_sessions(saved);
            saved = a.store_snapshot().sessions;
        }
        assert!(
            saved.len() <= 1,
            "saved {} launch commands from three starts",
            saved.len()
        );
    }

    #[test]
    fn deeper_search_ipc() {
        let mut a = app_with_sessions(1);
        a.focus = Focus::Terminal;
        a.open_search(1, vec![SearchLine::plain("abc".to_string())]);
        a.on_spawned(app_with_sessions(2).sessions.pop().unwrap());
        assert!(a
            .search
            .as_ref()
            .is_none_or(|s| Some(s.session) == a.selected_id()));
    }
    #[test]
    fn deeper_redirect() {
        let mut a = app_with_sessions(3);
        a.focus = Focus::List;
        for (id, cwd) in [(1, "D:/alpha"), (2, "D:/beta"), (3, "D:/gamma")] {
            a.apply_shell_cwd(id, cwd.into());
        }
        a.selected = 0;
        a.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        a.apply_agent(2, AgentKind::Codex, 101, Some("D:/beta".into()));
        assert_eq!(a.selected_id(), Some(2));
        a.apply_agent_cwd(2, "D:/alpha".into());
        let actions = a.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(matches!(actions.as_slice(), [Action::Key(_)]));
        assert_eq!(a.selected_id(), Some(2));
    }

    fn review_workspace(root: &std::path::Path) -> App {
        let mut a = app_with_sessions(1);
        a.apply_shell_cwd(1, root.to_owned());
        a.sync_workspace();
        a
    }
    #[test]
    fn revisit_workspace_missing_child() {
        let d = tempfile::tempdir().unwrap();
        let child = d.path().join("sub");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("x.txt"), "data").unwrap();
        let mut a = review_workspace(d.path());
        a.activate_workspace_item(0).unwrap();
        std::fs::rename(&child, d.path().join("renamed")).unwrap();
        a.sync_workspace();
        assert_eq!(a.workspace.current, d.path());
        assert_eq!(a.workspace.items[0].name, "renamed");
    }
    #[test]
    fn revisit_workspace_stale_click() {
        let d = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(d.path().join(name), "ok").unwrap();
        }
        let mut a = review_workspace(d.path());
        let rt = crate::pty::Runtime::new(std::sync::mpsc::channel().0, 10);
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(145, 45)).unwrap();
        a.click_workspace_item(1).unwrap();
        t.draw(|f| crate::ui::draw(f, &a, &rt)).unwrap();
        let row = (0..45)
            .find(|&y| a.workspace_target_at(y) == Some(Some(0)))
            .unwrap();
        std::fs::remove_file(d.path().join("a.txt")).unwrap();
        a.workspace.last_refresh = None;
        a.sync_workspace();
        let activated = a
            .workspace_target_at(row)
            .flatten()
            .and_then(|ix| a.click_workspace_item(ix).unwrap());
        assert_eq!(
            activated.map(|p| p.file_name().unwrap().to_string_lossy().to_string()),
            None,
            "old row for a.txt must not activate b.txt"
        );
    }
    #[test]
    fn revisit_workspace_keep_path() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("b.txt");
        std::fs::write(&path, "ok").unwrap();
        let mut a = review_workspace(d.path());
        a.click_workspace_item(0).unwrap();
        std::fs::write(d.path().join("a.txt"), "ok").unwrap();
        a.workspace.last_refresh = None;
        a.sync_workspace();
        assert_eq!(a.workspace_selected, Some(path));
    }
    #[test]
    fn revisit_older_quota() {
        let mut a = app_with_sessions(1);
        a.apply_agent(1, AgentKind::Codex, 123, None);
        for (ts, used) in [(20, 40), (10, 10)] {
            let mut q = crate::metrics::parse_codex_rate_limits(
                &serde_json::json!({"primary":{"used_percent":used,"window_minutes":300}}),
                "Codex",
            )
            .unwrap();
            q.updated_at = Some(std::time::UNIX_EPOCH + Duration::from_secs(ts));
            a.apply_session_quota(1, q);
        }
        assert_eq!(
            a.sessions[0].quota.as_ref().unwrap().windows[0].used_percent,
            40.
        );
    }
    #[test]
    fn revisit_wait_animation() {
        let mut a = app_with_sessions(1);
        a.apply_agent(1, AgentKind::Codex, 123, None);
        a.note_submitted(1);
        a.apply_observation(
            1,
            Observation {
                state: SessionState::WaitingInput,
                activity: Default::default(),
                confidence: 100,
                evidence: "done".into(),
            },
        );
        let t = Instant::now();
        for k in 1..=120 {
            let now = t + Duration::from_millis(500 * k);
            a.sessions[0].last_output = Some(now - Duration::from_millis(150));
            a.tick_timeouts(now);
            a.resolve_pending_waiting(now);
        }
        assert_eq!(a.sessions[0].state, SessionState::WaitingInput);
    }
    #[test]
    fn revisit_exit_clears_alert() {
        let mut a = app_with_sessions(1);
        a.apply_agent(1, AgentKind::Codex, 123, None);
        a.note_submitted(1);
        a.apply_observation(
            1,
            Observation {
                state: SessionState::WaitingInput,
                activity: Default::default(),
                confidence: 100,
                evidence: "done".into(),
            },
        );
        a.resolve_pending_waiting(Instant::now() + Duration::from_secs(1));
        assert!(a.sessions[0].waiting_alert);
        a.mark_exited(1, Some(0));
        assert!(
            !a.sessions[0].waiting_alert
                && !a.sessions[0].agent_active
                && a.take_notifications().is_empty()
        );
    }
    #[test]
    fn check127_ctrl_f2() {
        let mut a = app_with_sessions(1);
        a.focus = Focus::Terminal;
        let actions = a.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::CONTROL));
        assert!(
            matches!(actions.as_slice(), [Action::Key(_)]),
            "focus after Ctrl+F2: {:?}",
            a.focus
        );
    }

    #[test]
    fn check130_search_match_once_per_input_and_no_rematch_on_jump() {
        let mut app = app_with_sessions(1);
        app.focus = Focus::Terminal;
        app.open_search_cached(
            1,
            vec![SearchLine::plain("abcdef".to_string())],
            Some(1),
            10,
        );
        assert!(!app.update_search_snapshot(1, 10, vec![SearchLine::plain("abcdef".to_string())]));
        assert_eq!(app.search_snapshot_updates, 0);
        for character in "abc".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        assert_eq!(app.search_match_runs, 3);
        assert!(app.update_search_snapshot(2, 10, vec![SearchLine::plain("abcXYZ".to_string())]));
        assert_eq!(app.search_snapshot_updates, 1);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.search_match_runs, 4);
        for _ in 0..20 {
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        assert_eq!(app.search_match_runs, 4);
    }
}
