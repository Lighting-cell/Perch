mod agents;
mod app;
mod chat;
mod clipboard;
mod config;
mod conpty;
mod diagnostics;
mod ipc;
mod keys;
mod metrics;
mod persist;
mod pty;
mod quota;
mod screen_metrics;
mod session;
mod stats;
mod term;
mod ui;
mod updater;
mod vt;
mod win32_window;
mod windows_focus;

use agents::watcher::{spawn_watcher, WatchCommand, WatchEvent};
use anyhow::Result;
use app::{Action, App, Focus};
use config::{Config, MouseMode};
use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use metrics::MetricsSource;
use pty::{Runtime, RuntimeEvent};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use session::{AgentKind, SessionSpec, SessionState};
use std::collections::HashMap;
use std::io::Write as _;
use std::io::{self, Stdout};
use std::os::windows::process::CommandExt;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

fn startup_cwd<I>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--cwd" {
            return args.next().map(PathBuf::from);
        }
        if let Some(path) = arg.strip_prefix("--cwd=") {
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

fn main() -> Result<()> {
    let native = env!("CARGO_BIN_NAME") == "perch-window";
    let result = launch(native);
    if native {
        if let Err(error) = &result {
            win32_window::show_error(&format!("{error:#}"));
        }
    }
    result
}

fn launch(native: bool) -> Result<()> {
    let started = Instant::now();
    let requested_cwd = startup_cwd(std::env::args().skip(1));
    let _instance_guard = match ipc::acquire_instance() {
        ipc::Instance::Primary(guard) => guard,
        ipc::Instance::Secondary => {
            if let Some(cwd) = requested_cwd.as_deref() {
                if let Err(err) = ipc::open_request(cwd) {
                    diagnostics::log(format!("single instance request error: {err:#}"));
                }
            }
            return Ok(());
        }
    };

    let (mut config, warning) = Config::load();
    let auto_cwd = requested_cwd.filter(|cwd| cwd.is_dir());
    if let Some(cwd) = auto_cwd.clone() {
        config.default_cwd = Some(cwd);
    }
    if let Some(warning) = &warning {
        diagnostics::log(format!("config: {warning}"));
    }
    let scrollback = config.scrollback_lines;
    let providers = config.providers.clone();
    let quota_providers = config.quota_providers.clone();
    let update_check = config.update_check;
    let update_url = config.update_url.clone();
    let loaded = persist::load();
    let store = loaded.store;
    let stats_store = stats::load();
    let mut app = App::new(config, warning);
    app.load_persistent(&store, stats_store);
    if let Some(error) = loaded.error {
        if app.status.is_empty() {
            app.set_status(error);
        } else {
            let current = app.status.clone();
            app.set_status(format!("{current}；{error}"));
        }
    }
    let update_rx = if update_check {
        update_url.map(|url| updater::spawn_checker(url, env!("CARGO_PKG_VERSION")))
    } else {
        None
    };
    let (events_tx, events_rx) = mpsc::channel();
    let mut runtime = Runtime::new(events_tx, scrollback);
    let reserved_archive = store
        .sessions
        .iter()
        .filter_map(|stored| stored.chat_id)
        .max()
        .unwrap_or(0);
    runtime.reserve_archive_ids(reserved_archive);
    let (watch_cmd_tx, watch_cmd_rx) = mpsc::channel();
    let (watch_evt_tx, watch_evt_rx) = mpsc::channel();
    let quota_events = watch_evt_tx.clone();
    let watcher = match spawn_watcher(
        watch_cmd_rx,
        watch_evt_tx,
        Duration::from_secs(1),
        Duration::from_millis(500),
        providers,
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            diagnostics::log(format!("watcher start error: {err}"));
            None
        }
    };
    let _quota_worker = if quota_providers.is_empty() {
        None
    } else {
        match quota::spawn_quota_worker(quota_providers, quota_events) {
            Ok(handle) => Some(handle),
            Err(err) => {
                diagnostics::log(format!("quota worker start error: {err}"));
                None
            }
        }
    };

    let mut terminal = if native {
        let window = win32_window::Window::new()?;
        runtime.set_output_wake(window.output_wake());
        Frontend::Window(Box::new(window))
    } else {
        install_panic_hook();
        Frontend::Console(init_terminal(app.config.mouse_mode)?)
    };
    let mut retained = Vec::new();
    if app.config.restore_sessions {
        for stored in &store.sessions {
            if !stored.cwd.is_dir() {
                retained.push(stored.clone());
                continue;
            }
            let before = app.sessions.len();
            execute_action(
                Action::SpawnRestored(
                    SessionSpec {
                        shell: stored.shell,
                        command: stored.startup_command().to_owned(),
                        cwd: stored.cwd.clone(),
                    },
                    stored.chat_id,
                    !stored.was_agent,
                ),
                &mut app,
                &mut runtime,
                Rect::new(0, 0, 100, 30),
                &watch_cmd_tx,
            )?;
            if app.sessions.len() > before {
                if let Some(session) = app.sessions.last_mut() {
                    session.custom_title = stored.custom_title.clone();
                    session.note = stored.note.clone();
                    session.was_agent = stored.was_agent;
                    session.resume_command = stored.resume_command.clone();
                    session.restoring_agent = stored.agent_active.unwrap_or(stored.was_agent)
                        && !stored.startup_command().is_empty();
                }
            } else {
                retained.push(stored.clone());
            }
        }
    } else {
        retained = Vec::new();
    }
    app.set_retained_sessions(retained);
    if let Some(cwd) = auto_cwd {
        let spec = SessionSpec {
            shell: app.config.default_shell,
            command: String::new(),
            cwd,
        };
        execute_action(
            Action::Spawn(spec),
            &mut app,
            &mut runtime,
            Rect::new(0, 0, 100, 30),
            &watch_cmd_tx,
        )?;
    }
    let result = run(
        &mut terminal,
        &mut app,
        &mut runtime,
        &events_rx,
        &watch_cmd_tx,
        &watch_evt_rx,
        RunState {
            update_rx: update_rx.as_ref(),
            started,
        },
    );
    app.flush_store_if_dirty();
    app.flush_stats_if_dirty();
    let unsaved = app.store_dirty || app.stats_dirty;
    let retained = (app.store_dirty && app.persist_pending_written)
        || (app.stats_dirty && app.stats_pending_written);
    let _ = watch_cmd_tx.send(WatchCommand::Stop);
    if let Some(handle) = watcher {
        let _ = handle.join();
    }
    if let Frontend::Console(console) = &mut terminal {
        restore_terminal(console)?;
    }
    if unsaved {
        if native {
            win32_window::show_error(if retained {
                "部分数据保存在待恢复文件，尚未写入主文件。"
            } else {
                "部分会话或统计数据未能保存。"
            });
        }
        if retained {
            diagnostics::log("exit: unsaved data retained in pending recovery file");
            eprintln!("Perch: 部分数据未能写入主文件，已保留待恢复文件");
        } else {
            diagnostics::log("exit: unsaved session or stats data could not be persisted");
            eprintln!("Perch: 部分会话或统计数据尚未保存");
        }
    }
    result
}

enum Frontend {
    Console(Terminal<CrosstermBackend<Stdout>>),
    Window(Box<win32_window::Window>),
}

pub(crate) struct FrontendInput {
    event: Event,
    wheel_delta: Option<i32>,
    pointer_x: Option<(i32, i32)>,
}

impl From<Event> for FrontendInput {
    fn from(event: Event) -> Self {
        Self {
            event,
            wheel_delta: None,
            pointer_x: None,
        }
    }
}

pub(crate) struct WheelScreen {
    offset: usize,
    limit: usize,
    height: u16,
    mouse: Option<crate::vt::MouseProtocolEncoding>,
    alternate_scroll: bool,
    application_cursor: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelRoute {
    History,
    Mouse(crate::vt::MouseProtocolEncoding),
    Arrows,
}

struct TerminalWheel {
    route: Option<(u32, WheelRoute)>,
    units: i64,
    last_offset: usize,
    system_lines: u32,
}

impl Default for TerminalWheel {
    fn default() -> Self {
        Self {
            route: None,
            units: 0,
            last_offset: 0,
            system_lines: windows_focus::wheel_scroll_lines(),
        }
    }
}

enum WheelAction {
    None,
    Scroll(i32),
    Send(Vec<u8>),
}

impl TerminalWheel {
    fn apply(
        &mut self,
        id: u32,
        screen: WheelScreen,
        mut mouse: crossterm::event::MouseEvent,
        delta: i32,
    ) -> WheelAction {
        let route = if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            WheelRoute::History
        } else if let Some(encoding) = screen.mouse {
            WheelRoute::Mouse(encoding)
        } else if screen.alternate_scroll {
            WheelRoute::Arrows
        } else {
            WheelRoute::History
        };
        if self.route != Some((id, route)) {
            self.route = Some((id, route));
            self.units = 0;
            self.last_offset = screen.offset;
        }
        if route == WheelRoute::History {
            if self.last_offset != screen.offset {
                self.units = 0;
            }
            let lines = if self.system_lines == u32::MAX {
                u32::from(screen.height)
            } else {
                self.system_lines
            };
            let start = screen.offset as i64 * 120;
            let target = (start + self.units + i64::from(delta) * i64::from(lines))
                .clamp(0, screen.limit as i64 * 120);
            let rounded = (target + 59) / 120;
            self.units = target - rounded * 120;
            self.last_offset = rounded as usize;
            let rows = (rounded - screen.offset as i64) as i32;
            return if rows == 0 {
                WheelAction::None
            } else {
                WheelAction::Scroll(rows)
            };
        }
        let delta = i64::from(delta);
        if self.units.signum() != delta.signum() {
            self.units = 0;
        }
        self.units += delta;
        let notches = self.units / 120;
        self.units %= 120;
        if notches == 0 {
            return WheelAction::None;
        }
        let up = notches > 0;
        mouse.kind = if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        let bytes = match route {
            WheelRoute::Mouse(encoding) => encode_inner_mouse_with(
                encoding,
                mouse.kind,
                mouse.column,
                mouse.row,
                mouse.modifiers,
            )
            .unwrap_or_default(),
            WheelRoute::Arrows => term::encode_key(
                KeyEvent::new(
                    if up { KeyCode::Up } else { KeyCode::Down },
                    KeyModifiers::NONE,
                ),
                term::InputMode {
                    application_cursor: screen.application_cursor,
                },
            )
            .unwrap_or_default(),
            WheelRoute::History => unreachable!(),
        };
        if bytes.is_empty() {
            WheelAction::None
        } else {
            WheelAction::Send(bytes.repeat(notches.unsigned_abs() as usize))
        }
    }
}

impl Frontend {
    fn size(&self) -> Result<ratatui::layout::Size> {
        Ok(match self {
            Self::Console(terminal) => terminal.size()?,
            Self::Window(window) => window.size(),
        })
    }

    fn draw(&mut self, app: &App, runtime: &Runtime) -> Result<()> {
        match self {
            Self::Console(terminal) => {
                terminal.draw(|frame| ui::draw(frame, app, runtime))?;
                // Crossterm has no native IME window API. Keep the hidden
                // console caret at the current terminal anchor, and move it
                // to the status corner whenever focus leaves text input so a
                // stale composition cannot reappear over the session list.
                let size = terminal.size()?;
                let position = app
                    .frame_cursor
                    .get()
                    .or_else(|| app.ime_anchor.get())
                    .unwrap_or((size.width.saturating_sub(1), size.height.saturating_sub(1)));
                let mut out = io::stdout().lock();
                let _ = crossterm::queue!(out, crossterm::cursor::MoveTo(position.0, position.1));
                let _ = out.flush();
            }
            Self::Window(window) => window.draw(app, runtime)?,
        }
        Ok(())
    }

    fn sync_input(&mut self, app: &App) {
        if let Self::Window(window) = self {
            window.sync_input(app);
        }
    }

    fn next_event(
        &mut self,
        timeout: Duration,
        frame_pending: bool,
    ) -> Result<Option<FrontendInput>> {
        match self {
            Self::Console(_) if event::poll(timeout)? => Ok(Some(event::read()?.into())),
            Self::Console(_) => Ok(None),
            Self::Window(window) => Ok(window.next_event(timeout, frame_pending)),
        }
    }
}

struct RunState<'a> {
    update_rx: Option<&'a Receiver<Option<updater::UpdateInfo>>>,
    started: Instant,
}

fn run(
    terminal: &mut Frontend,
    app: &mut App,
    runtime: &mut Runtime,
    events_rx: &Receiver<RuntimeEvent>,
    watch_commands: &Sender<WatchCommand>,
    watch_events: &Receiver<WatchEvent>,
    state: RunState<'_>,
) -> Result<()> {
    let started = state.started;
    let update_rx = state.update_rx;
    let mut dirty = true;
    let mut first_frame = true;
    let mut last_tick = Instant::now();
    let mut last_anim = Instant::now();
    let mut last_draw = Instant::now()
        .checked_sub(Duration::from_millis(16))
        .unwrap_or_else(Instant::now);
    let mut wheel = TerminalWheel::default();
    let mut panel_wheel = (0u8, 0i32);
    let mut name_checks: HashMap<u32, Instant> = HashMap::new();
    let frame_interval = match terminal {
        Frontend::Console(_) => Duration::from_millis(16),
        Frontend::Window(_) => Duration::from_millis(2),
    };
    let native_window = matches!(terminal, Frontend::Window(_));

    loop {
        if matches!(terminal, Frontend::Window(window) if window.closed()) {
            break;
        }
        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let terminal_area = ui::terminal_area(area);
        let workspace_area = ui::workspace_area(area);
        if !app.horizontal_drag_active() && app.sync_workspace() {
            dirty = true;
        }
        // The list, terminal and editor are panes inside one HWND.  Sync the
        // logical input target before dispatching the next Win32 message so
        // WM_CHAR/WM_IME events cannot be delivered with the previous pane's
        // IME state after a focus-changing key or mouse event.
        terminal.sync_input(app);

        if matches!(app.focus, Focus::NewSession)
            || app.show_stats
            || app.search.is_some()
            || app.edit.is_some()
        {
            wheel.route = None;
        }

        let draw_interval = if native_window && app.horizontal_drag_active() {
            Duration::from_millis(8)
        } else {
            frame_interval
        };
        if dirty && last_draw.elapsed() >= draw_interval {
            if let Some(id) = app.selected_id() {
                if terminal_area.width > 0 && terminal_area.height > 0 {
                    runtime.resize(id, terminal_area.width, terminal_area.height);
                }
            }
            terminal.draw(app, runtime)?;
            last_draw = Instant::now();
            dirty = false;
            if first_frame {
                first_frame = false;
                let elapsed = started.elapsed().as_millis();
                diagnostics::log(format!(
                    "startup: {elapsed} ms, scrollback={}",
                    app.config.scrollback_lines
                ));
                if app.status.is_empty() {
                    app.set_status(format!("内部启动到首帧 {elapsed} ms"));
                }
            }
        }

        let mut poll_timeout = if app
            .sessions
            .iter()
            .any(|session| !session.state.is_terminal())
        {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(8)
        };
        if dirty && matches!(terminal, Frontend::Window(_)) {
            poll_timeout = poll_timeout.min(draw_interval.saturating_sub(last_draw.elapsed()));
        }
        if let Some(FrontendInput {
            event,
            wheel_delta,
            pointer_x,
        }) = terminal.next_event(poll_timeout, dirty)?
        {
            let mut panel_steps = 1;
            if let (Event::Mouse(mouse), Some(delta)) = (&event, wheel_delta) {
                let panel = if app.show_stats {
                    1
                } else if mouse_over(mouse.column, mouse.row, workspace_area) {
                    2
                } else if ui::list_contains(area, mouse.column, mouse.row) {
                    3
                } else {
                    0
                };
                if panel != panel_wheel.0 || panel_wheel.1.signum() != delta.signum() {
                    panel_wheel = (panel, 0);
                }
                if panel != 0 {
                    wheel.route = None;
                    panel_wheel.1 += delta;
                    panel_steps = (panel_wheel.1 / 120).unsigned_abs() as i32;
                    panel_wheel.1 %= 120;
                }
            }
            match event {
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    dirty = true;
                    let editing = app.search.is_some() || app.edit.is_some();
                    let plain_edit = !editing && !app.show_stats;
                    if editing && is_paste_shortcut(key) && !is_alt_v(key) {
                        if let Some(text) = clipboard::get_text() {
                            apply_paste_to_app(text, app, runtime, terminal_area, watch_commands)?;
                        }
                    } else if plain_edit && app.focus == Focus::Terminal && is_paste_shortcut(key) {
                        if let Some(id) = app.selected_id() {
                            paste_clipboard(id, runtime, app, is_alt_v(key));
                        }
                    } else if plain_edit && app.focus == Focus::Terminal && is_copy_shortcut(key) {
                        copy_selection(app, runtime);
                    } else if plain_edit
                        && app.focus != Focus::NewSession
                        && keys::matches(&app.config.key_search, key)
                    {
                        if let Some(id) = app.selected_id() {
                            if let Some((version, columns, lines)) = runtime.search_snapshot(id) {
                                let lines = lines
                                    .into_iter()
                                    .map(|(text, columns)| app::SearchLine { text, columns })
                                    .collect();
                                app.open_search_cached(id, lines, Some(version), columns);
                            }
                        }
                    } else if plain_edit
                        && app.focus == Focus::Terminal
                        && keys::matches(&app.config.key_copy_all, key)
                    {
                        copy_all_output(app, runtime);
                    } else {
                        if app.search.is_some() && key.code != KeyCode::Esc {
                            sync_search_snapshot(app, runtime);
                        }
                        for action in app.handle_key(key) {
                            execute_action(action, app, runtime, terminal_area, watch_commands)?;
                        }
                    }
                }
                Event::Paste(text) => {
                    dirty = true;
                    apply_paste_to_app(text, app, runtime, terminal_area, watch_commands)?;
                }
                Event::Mouse(mouse) if app.show_stats => {
                    let max = app.stats_max_scroll.get();
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            app.stats_scroll = app
                                .stats_scroll
                                .saturating_sub(3 * panel_steps as usize)
                                .min(max);
                            dirty = true;
                        }
                        MouseEventKind::ScrollDown => {
                            app.stats_scroll =
                                (app.stats_scroll + 3 * panel_steps as usize).min(max);
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse)
                    if app.config.mouse_mode == MouseMode::Perch
                        && app.focus != Focus::NewSession
                        && app.search.is_none()
                        && app.edit.is_none()
                        && !app.show_stats =>
                {
                    let offsets = (app.list_scroll_x.get(), app.workspace_scroll_x.get());
                    if app.horizontal_mouse(mouse, pointer_x) {
                        dirty |= offsets != (app.list_scroll_x.get(), app.workspace_scroll_x.get());
                    } else if mouse_over(mouse.column, mouse.row, workspace_area) {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                                    app.scroll_workspace_horizontal(-3 * panel_steps);
                                } else {
                                    app.scroll_workspace(-3 * panel_steps);
                                }
                                dirty = true;
                            }
                            MouseEventKind::ScrollDown => {
                                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                                    app.scroll_workspace_horizontal(3 * panel_steps);
                                } else {
                                    app.scroll_workspace(3 * panel_steps);
                                }
                                dirty = true;
                            }
                            MouseEventKind::Down(MouseButton::Left) => {
                                if let Some(Some(index)) =
                                    app.workspace_target_at_position(mouse.row, mouse.column)
                                {
                                    app.begin_workspace_drag(index);
                                    dirty = true;
                                }
                            }
                            MouseEventKind::Drag(MouseButton::Left) => {
                                if app.workspace_drag.is_some() {
                                    app.mark_workspace_dragged();
                                    dirty = true;
                                }
                            }
                            MouseEventKind::Up(MouseButton::Left) => {
                                if let Some(index) = app.cancel_workspace_drag() {
                                    match app.click_workspace_item(index) {
                                        Ok(Some(path)) => match open_with_system(&path) {
                                            Ok(()) => app.set_status(format!(
                                                "已使用系统默认程序打开: {}",
                                                path.display()
                                            )),
                                            Err(err) => app.set_status(format!(
                                                "打开文件失败: {} ({err})",
                                                path.display()
                                            )),
                                        },
                                        Ok(None) => {}
                                        Err(message) => app.set_status(message),
                                    }
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    } else if app.workspace_drag.is_some()
                        && matches!(
                            mouse.kind,
                            MouseEventKind::Drag(MouseButton::Left)
                                | MouseEventKind::Up(MouseButton::Left)
                        )
                    {
                        if matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) {
                            app.mark_workspace_dragged();
                            dirty = true;
                        } else if mouse_over(mouse.column, mouse.row, terminal_area) {
                            app.mark_workspace_dragged();
                            if let Some(path) = app.take_workspace_drop() {
                                app.focus = Focus::Terminal;
                                let text = format!("{} ", quote_path(&path));
                                apply_paste_to_app(
                                    text,
                                    app,
                                    runtime,
                                    terminal_area,
                                    watch_commands,
                                )?;
                                app.set_status(format!("已将路径拖入终端: {}", path.display()));
                            }
                            dirty = true;
                        } else if let Some(index) = app.cancel_workspace_drag() {
                            match app.click_workspace_item(index) {
                                Ok(Some(path)) => match open_with_system(&path) {
                                    Ok(()) => app.set_status(format!(
                                        "已使用系统默认程序打开: {}",
                                        path.display()
                                    )),
                                    Err(err) => app.set_status(format!(
                                        "打开文件失败: {} ({err})",
                                        path.display()
                                    )),
                                },
                                Ok(None) => {}
                                Err(message) => app.set_status(message),
                            }
                            dirty = true;
                        }
                    } else if mouse_over(mouse.column, mouse.row, terminal_area) {
                        let col = mouse.column.saturating_sub(terminal_area.x);
                        let row = mouse.row.saturating_sub(terminal_area.y);
                        if let Some(id) = app.selected_id() {
                            let inner_mouse = runtime
                                .inner_mouse_mode(id)
                                .filter(|(mode, _)| *mode != crate::vt::MouseProtocolMode::None);
                            if matches!(
                                mouse.kind,
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            ) {
                                if let Some(screen) = runtime.wheel_state(id) {
                                    let input = crossterm::event::MouseEvent {
                                        column: col,
                                        row,
                                        ..mouse
                                    };
                                    let delta = wheel_delta.unwrap_or(
                                        if mouse.kind == MouseEventKind::ScrollUp {
                                            120
                                        } else {
                                            -120
                                        },
                                    );
                                    match wheel.apply(id, screen, input, delta) {
                                        WheelAction::Scroll(rows) => {
                                            app.clear_selection();
                                            runtime.scroll(id, rows);
                                            dirty = true;
                                        }
                                        WheelAction::Send(bytes) => {
                                            if let Err(err) = runtime.write_raw(id, &bytes) {
                                                diagnostics::log(format!(
                                                    "mouse scroll error: {err:#}"
                                                ));
                                            }
                                        }
                                        WheelAction::None => {}
                                    }
                                }
                            } else if let Some((mode, encoding)) = inner_mouse {
                                let unsupported_move = matches!(mouse.kind, MouseEventKind::Moved)
                                    && mode != crate::vt::MouseProtocolMode::AnyMotion;
                                if matches!(mouse.kind, MouseEventKind::Down(_)) {
                                    app.focus = Focus::Terminal;
                                    app.clear_selection();
                                }
                                if unsupported_move {
                                    // Button-only tracking modes ignore plain cursor movement.
                                } else if let Some(bytes) = encode_inner_mouse_with(
                                    encoding,
                                    mouse.kind,
                                    col,
                                    row,
                                    mouse.modifiers,
                                ) {
                                    if let Err(err) = runtime.write_raw(id, &bytes) {
                                        diagnostics::log(format!("mouse forward error: {err:#}"));
                                    }
                                    dirty = true;
                                }
                            } else {
                                match mouse.kind {
                                    MouseEventKind::Down(MouseButton::Left) => {
                                        app.focus = Focus::Terminal;
                                        app.begin_selection(id, row, col);
                                        dirty = true;
                                    }
                                    MouseEventKind::Drag(MouseButton::Left) => {
                                        app.update_selection(id, row, col);
                                        dirty = true;
                                    }
                                    MouseEventKind::Up(MouseButton::Left) => {
                                        if let Some(selection) = app.selection {
                                            if selection.is_empty() {
                                                if runtime.click_move_cursor(id, row, col) {
                                                    app.invalidate_command_input(id);
                                                }
                                                app.clear_selection();
                                            } else {
                                                copy_selection(app, runtime);
                                            }
                                            dirty = true;
                                        }
                                    }
                                    MouseEventKind::Down(MouseButton::Right) => {
                                        app.focus = Focus::Terminal;
                                        paste_clipboard(id, runtime, app, false);
                                        dirty = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else if ui::list_contains(area, mouse.column, mouse.row)
                        && matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        )
                        && mouse.modifiers.contains(KeyModifiers::SHIFT)
                    {
                        let direction = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            -3
                        } else {
                            3
                        };
                        app.scroll_list_horizontal(direction * panel_steps);
                        dirty = true;
                    } else if ui::list_contains(area, mouse.column, mouse.row)
                        && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                    {
                        app.focus = Focus::List;
                        app.clear_selection();
                        if let Some(Some(index)) = app.list_target_at(mouse.row) {
                            if index < app.sessions.len() {
                                app.selected = index;
                            }
                        }
                        dirty = true;
                    }
                }
                Event::FocusLost | Event::Resize(_, _) => {
                    app.cancel_pointer_drag();
                    wheel.route = None;
                    dirty = true;
                }
                Event::FocusGained => dirty = true,
                _ => {}
            }
        }

        let mut output_ids: Vec<u32> = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            match event {
                RuntimeEvent::Output(id) => {
                    runtime.acknowledge_output(id);
                    if !output_ids.contains(&id) {
                        output_ids.push(id);
                    }
                    if !native_window || app.selected_id() == Some(id) {
                        dirty = true;
                    }
                }
                RuntimeEvent::Response(id, bytes) => {
                    if let Err(err) = runtime.write_response(id, &bytes) {
                        diagnostics::log(format!("terminal response error: {err:#}"));
                    }
                }
                RuntimeEvent::ArchiveError(id, message) => {
                    diagnostics::log(format!("archive write error: session={id} {message}"));
                    app.set_status(format!("会话 #{id} 归档写入失败: {message}"));
                    dirty = true;
                }
                RuntimeEvent::Closed(id) => {
                    let _ = watch_commands.send(WatchCommand::Untrack(id));
                    app.mark_exited(id, None);
                    dirty = true;
                }
            }
        }
        for id in output_ids {
            app.note_output(id);
        }

        while let Ok(event) = watch_events.try_recv() {
            match event {
                WatchEvent::Agent {
                    id,
                    agent,
                    pid,
                    evidence,
                    cwd,
                } => {
                    diagnostics::log(format!(
                        "agent detected: session={id} agent={agent:?} pid={pid} evidence={evidence} cwd={:?}",
                        cwd.as_ref().map(|path| path.display().to_string())
                    ));
                    let label = agent.label().to_string();
                    runtime.rotate_chat_segment(id);
                    app.apply_agent(id, agent, pid, cwd);
                    app.set_status(format!("识别到 {label}（pid {pid}）"));
                    dirty = true;
                }
                WatchEvent::AgentCwd { id, cwd } => {
                    diagnostics::log(format!(
                        "agent cwd updated: session={id} path={}",
                        cwd.display()
                    ));
                    app.apply_agent_cwd(id, cwd);
                    dirty = true;
                }
                WatchEvent::ResumeCommand { id, command } => {
                    app.apply_resume_command(id, command);
                    dirty = true;
                }
                WatchEvent::Connection {
                    id,
                    kind,
                    pid,
                    evidence,
                } => {
                    diagnostics::log(format!(
                        "connection detected: session={id} kind={kind:?} pid={pid:?} evidence={evidence}"
                    ));
                    app.apply_connection(id, kind);
                    dirty = true;
                }
                WatchEvent::AgentExited { id } => {
                    diagnostics::log(format!("agent exited: session={id}"));
                    app.apply_agent_exited(id);
                    dirty = true;
                }
                WatchEvent::ShellCwd { id, cwd } => {
                    diagnostics::log(format!(
                        "shell cwd updated: session={id} path={}",
                        cwd.display()
                    ));
                    app.apply_shell_cwd(id, cwd);
                    dirty = true;
                }
                WatchEvent::Observation { id, observation } => {
                    diagnostics::log(format!(
                        "observation: session={id} state={:?} confidence={} evidence={}",
                        observation.state, observation.confidence, observation.evidence
                    ));
                    app.apply_observation(id, observation);
                    dirty = true;
                }
                WatchEvent::Metrics { id, metrics, quota } => {
                    if let Some(metrics) = &metrics {
                        diagnostics::log(format!(
                            "metrics: session={id} provider={:?} context={:?} tokens={:?}",
                            metrics.provider, metrics.context, metrics.tokens
                        ));
                    }
                    if let Some(quota) = &quota {
                        diagnostics::log(format!(
                            "quota: session={id} provider={} account={:?} windows={:?} balance={:?}",
                            quota.provider, quota.account, quota.windows, quota.balance
                        ));
                    }
                    if let Some(metrics) = metrics {
                        app.apply_metrics(id, *metrics, quota);
                    } else if let Some(quota) = quota {
                        if id == 0 {
                            app.apply_account_quota(quota);
                        } else {
                            app.apply_session_quota(id, quota);
                        }
                    }
                    dirty = true;
                }
                WatchEvent::ResetMetrics { id } => {
                    runtime.rotate_chat_segment(id);
                    app.reset_metrics(id);
                    dirty = true;
                }
            }
        }

        let notify_flash = app.config.notify_flash;
        for id in app.take_notifications() {
            let looking = app.focus == Focus::Terminal && app.selected_id() == Some(id);
            if looking {
                if let Some(session) = app.sessions.iter_mut().find(|session| session.id == id) {
                    session.waiting_alert = false;
                }
                continue;
            }
            if notify_flash {
                let flashed = windows_focus::flash_host_window();
                diagnostics::log(format!("notify waiting: session={id} flash={flashed}"));
            }
            app.set_status(format!("会话 #{id} 等待输入"));
        }

        if last_tick.elapsed() >= Duration::from_millis(500) {
            let now = Instant::now();
            app.tick_timeouts(now);
            app.resolve_pending_waiting(now);
            app.sample_stats(now);
            app.flush_store_if_dirty();
            app.flush_stats_if_dirty();
            if let Some(rx) = update_rx {
                while let Ok(info) = rx.try_recv() {
                    if let Some(info) = info {
                        diagnostics::log(format!("update available: v{}", info.version));
                        app.update_notice = Some(format!("发现新版本 v{}", info.version));
                    }
                }
            }
            for (id, code) in runtime.poll_exits() {
                let _ = watch_commands.send(WatchCommand::Untrack(id));
                app.mark_exited(id, code);
            }
            runtime.poll_cleanup();
            let mut screen_quotas = Vec::new();
            let mut screen_updates = Vec::new();
            let mut reattach = Vec::new();
            for session in &app.sessions {
                if session.state.is_terminal() || !session.agent_active {
                    continue;
                }
                let Some(contents) = runtime.screen_contents(session.id) else {
                    continue;
                };
                if session.agent == AgentKind::Qoder {
                    if let Some(quota) = screen_metrics::parse_qoder_usage(&contents) {
                        screen_quotas.push((session.id, quota));
                    }
                }
                let mut metrics = session.metrics.clone();
                let mut changed = false;
                let screen_context =
                    metrics.context.is_none() || metrics.source == MetricsSource::Screen;
                if screen_context {
                    if let Some(context) = screen_metrics::parse_context_line(&contents) {
                        if metrics.context != Some(context) {
                            metrics.context = Some(context);
                            metrics.context_limit = Some(context.limit);
                            metrics.updated_at = Some(SystemTime::now());
                            metrics.source = MetricsSource::Screen;
                            changed = true;
                        }
                    }
                }
                if session.agent == AgentKind::Codex {
                    if let Some(name) =
                        screen_metrics::parse_codex_session_name(&contents, session.effective_cwd())
                    {
                        let name_diff = metrics.session_name.as_deref() != Some(name.as_str());
                        let needs_check =
                            name_diff || metrics.session_name_source != MetricsSource::Screen;
                        let due = name_checks
                            .get(&session.id)
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
                        if needs_check && due {
                            name_checks.insert(session.id, Instant::now());
                            if agents::codex_threads::codex_has_named_thread(
                                &name,
                                session.effective_cwd(),
                            ) {
                                if name_diff {
                                    reattach.push(session.id);
                                }
                                metrics.session_name = Some(name);
                                metrics.session_name_source = MetricsSource::Screen;
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    screen_updates.push((session.id, metrics));
                }
            }
            for (id, quota) in screen_quotas {
                app.apply_session_quota(id, quota);
            }
            for id in reattach {
                let _ = watch_commands.send(WatchCommand::Reattach(id));
            }
            for (id, metrics) in screen_updates {
                app.apply_metrics(id, metrics, None);
            }
            let requests = ipc::drain_requests();
            if !requests.is_empty() && !windows_focus::activate_host_window() {
                diagnostics::log("single instance open: host window activation failed");
            }
            for cwd in requests {
                diagnostics::log(format!("single instance open: {}", cwd.display()));
                let spec = SessionSpec {
                    shell: app.config.default_shell,
                    command: String::new(),
                    cwd,
                };
                execute_action(
                    Action::Spawn(spec),
                    app,
                    runtime,
                    terminal_area,
                    watch_commands,
                )?;
            }
            // 刷新运行时长与状态栏。
            dirty = true;
            last_tick = Instant::now();
        }

        if last_anim.elapsed() >= Duration::from_millis(160) {
            if app.sessions.iter().any(|session| {
                session.state == SessionState::Running
                    && session.agent.is_known()
                    && session.agent_active
            }) {
                app.anim_frame = app.anim_frame.wrapping_add(1);
                dirty = true;
            }
            last_anim = Instant::now();
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

pub(crate) fn apply_paste_to_app(
    text: String,
    app: &mut App,
    runtime: &mut Runtime,
    terminal_area: Rect,
    watch_commands: &Sender<WatchCommand>,
) -> Result<()> {
    sync_search_snapshot(app, runtime);
    for action in app.handle_paste(text) {
        execute_action(action, app, runtime, terminal_area, watch_commands)?;
    }
    Ok(())
}

fn sync_search_snapshot(app: &mut App, runtime: &Runtime) {
    let Some((session, version, columns)) = app.search_cache_key() else {
        return;
    };
    let Some((version, columns, lines)) =
        runtime.search_snapshot_if_changed(session, version, columns)
    else {
        return;
    };
    let lines = lines
        .into_iter()
        .map(|(text, columns)| app::SearchLine { text, columns })
        .collect();
    app.update_search_snapshot(version, columns, lines);
}

fn execute_action(
    action: Action,
    app: &mut App,
    runtime: &mut Runtime,
    terminal_area: Rect,
    watch_commands: &Sender<WatchCommand>,
) -> Result<()> {
    match action {
        Action::Spawn(spec) => {
            spawn_action(spec, None, app, runtime, terminal_area, watch_commands)?;
        }
        Action::SpawnRestored(spec, archive_id, replay_chat) => {
            spawn_action(
                spec,
                Some((archive_id, replay_chat)),
                app,
                runtime,
                terminal_area,
                watch_commands,
            )?;
        }
        Action::Key(key) => {
            if let Some(id) = app.selected_id() {
                let agent_shift_enter = key.code == KeyCode::Enter
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && app.selected_session().is_some_and(app::session_is_agent);
                let result = if agent_shift_enter {
                    runtime.write_shift_enter(id)
                } else {
                    runtime.write_key(id, key)
                };
                if let Err(err) = result {
                    diagnostics::log(format!("write key error: {err:#}"));
                    app.set_status(format!("写入失败: {err}"));
                } else if !runtime.is_alternate_screen(id) {
                    app.record_key_input(id, key);
                }
            }
        }
        Action::Paste(text) => {
            if let Some(id) = app.selected_id() {
                let bracketed = runtime.bracketed_paste(id);
                if let Err(err) = runtime.write_paste(id, &text) {
                    diagnostics::log(format!("paste error: {err:#}"));
                    app.set_status(format!("粘贴失败: {err}"));
                } else {
                    if !bracketed && text.contains(['\n', '\r']) {
                        app.note_submitted(id);
                    }
                    if !runtime.is_alternate_screen(id) {
                        app.record_paste_input(id, &text, !bracketed);
                    }
                }
            }
        }
        Action::Scroll { id, delta } => {
            if runtime.is_alternate_screen(id) {
                let code = if delta > 0 {
                    KeyCode::PageUp
                } else {
                    KeyCode::PageDown
                };
                if let Err(err) = runtime.write_key(id, KeyEvent::new(code, KeyModifiers::NONE)) {
                    diagnostics::log(format!("terminal paging error: {err:#}"));
                }
            } else {
                runtime.scroll(id, delta);
            }
        }
        Action::SearchJump { id, line } => runtime.scroll_to_line(id, line),
        Action::Kill(id) => {
            runtime.kill(id);
            let _ = watch_commands.send(WatchCommand::Untrack(id));
            app.remove_session(id);
        }
        Action::Cleanup(ids) => {
            for id in ids {
                runtime.remove(id);
                let _ = watch_commands.send(WatchCommand::Untrack(id));
            }
        }
        Action::Quit => app.should_quit = true,
    }
    Ok(())
}

#[cfg(test)]
fn encode_inner_mouse(
    encoding: crate::vt::MouseProtocolEncoding,
    kind: MouseEventKind,
    col: u16,
    row: u16,
) -> Option<Vec<u8>> {
    encode_inner_mouse_with(encoding, kind, col, row, KeyModifiers::NONE)
}

fn encode_inner_mouse_with(
    encoding: crate::vt::MouseProtocolEncoding,
    kind: MouseEventKind,
    col: u16,
    row: u16,
    modifiers: KeyModifiers,
) -> Option<Vec<u8>> {
    let (button, release) = match kind {
        MouseEventKind::Down(MouseButton::Left) => (0u8, false),
        MouseEventKind::Down(MouseButton::Middle) => (1u8, false),
        MouseEventKind::Down(MouseButton::Right) => (2u8, false),
        MouseEventKind::Up(MouseButton::Left) => (0u8, true),
        MouseEventKind::Up(MouseButton::Middle) => (1u8, true),
        MouseEventKind::Up(MouseButton::Right) => (2u8, true),
        MouseEventKind::Drag(MouseButton::Left) => (32u8, false),
        MouseEventKind::Drag(MouseButton::Middle) => (33u8, false),
        MouseEventKind::Drag(MouseButton::Right) => (34u8, false),
        MouseEventKind::Moved => (35u8, false),
        MouseEventKind::ScrollUp => (64u8, false),
        MouseEventKind::ScrollDown => (65u8, false),
        _ => return None,
    };
    let modifier_bits = u8::from(modifiers.contains(KeyModifiers::SHIFT)) * 4
        + u8::from(modifiers.contains(KeyModifiers::ALT)) * 8
        + u8::from(modifiers.contains(KeyModifiers::CONTROL)) * 16;
    let col = col.saturating_add(1);
    let row = row.saturating_add(1);
    match encoding {
        crate::vt::MouseProtocolEncoding::Sgr => {
            let suffix = if release { 'm' } else { 'M' };
            let code = button + modifier_bits;
            Some(format!("\x1b[<{code};{col};{row}{suffix}").into_bytes())
        }
        _ => {
            let legacy_code = if release || button == 35 { 3 } else { button };
            let x = 32u16.checked_add(col)?;
            let y = 32u16.checked_add(row)?;
            let mut out = vec![0x1b, b'[', b'M', 32 + legacy_code + modifier_bits];
            if encoding == crate::vt::MouseProtocolEncoding::Utf8 {
                if x > 2015 || y > 2015 {
                    return None;
                }
                for value in [x, y] {
                    let ch = char::from_u32(value as u32)?;
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
            } else {
                if x > 255 || y > 255 {
                    return None;
                }
                out.push(x as u8);
                out.push(y as u8);
            }
            Some(out)
        }
    }
}

fn open_with_system(path: &std::path::Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("文件不存在".to_string());
    }
    let mut command = std::process::Command::new("cmd.exe");
    command
        .args(["/C", "start", ""])
        .arg(path)
        .current_dir(path.parent().unwrap_or_else(|| std::path::Path::new(".")))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000);
    command.spawn().map(|_| ()).map_err(|err| err.to_string())
}

fn mouse_over(column: u16, row: u16, area: Rect) -> bool {
    area.width > 0
        && area.height > 0
        && column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

fn is_paste_shortcut(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v' | 'V'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn is_alt_v(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('v' | 'V')) && key.modifiers.contains(KeyModifiers::ALT)
}

fn is_copy_shortcut(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('c' | 'C'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
}

fn quote_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.is_empty()
        || text.chars().any(|character| {
            character.is_whitespace()
                || matches!(
                    character,
                    '&' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | ';' | '!'
                )
        })
    {
        format!("\"{text}\"")
    } else {
        text.into_owned()
    }
}

fn spawn_action(
    spec: SessionSpec,
    restore: Option<(Option<u32>, bool)>,
    app: &mut App,
    runtime: &mut Runtime,
    terminal_area: Rect,
    watch_commands: &Sender<WatchCommand>,
) -> Result<()> {
    let cols = if terminal_area.width > 0 {
        terminal_area.width
    } else {
        100
    };
    let rows = if terminal_area.height > 0 {
        terminal_area.height
    } else {
        30
    };
    let spawned = match restore {
        Some((archive_id, replay_chat)) => {
            runtime.spawn_restored(spec, cols, rows, archive_id, replay_chat)
        }
        None => runtime.spawn(spec, cols, rows),
    };
    match spawned {
        Ok(session) => {
            let track = session.pid.map(|shell_pid| WatchCommand::Track {
                id: session.id,
                shell_pid,
                started_at: session.started_wall,
                cwd: session.spec.cwd.clone(),
                expected_resume: agents::watcher::exact_resume_command(&session.spec.command)
                    .then(|| session.spec.command.clone()),
            });
            app.on_spawned(session);
            if let Some(command) = track {
                let _ = watch_commands.send(command);
            }
        }
        Err(err) => {
            diagnostics::log(format!("spawn error: {err:#}"));
            app.on_spawn_error(format!("{err:#}"));
        }
    }
    Ok(())
}

fn copy_selection(app: &mut App, runtime: &Runtime) -> bool {
    let Some(selection) = app.selection else {
        app.set_status("没有选中文本");
        return false;
    };
    if selection.is_empty() {
        app.set_status("没有选中文本");
        return false;
    }
    let Some(text) = runtime.selection_text(selection.session, selection.start, selection.end)
    else {
        app.set_status("没有选中文本");
        return false;
    };
    if clipboard::set_text(&text) {
        app.set_status(format!("已复制 {} 字符", text.chars().count()));
        true
    } else {
        app.set_status("复制失败：无法写入剪贴板");
        false
    }
}

fn copy_all_output(app: &mut App, runtime: &Runtime) -> bool {
    let Some(id) = app.selected_id() else {
        app.set_status("没有选中会话");
        return false;
    };
    let text = runtime.snapshot_text(id);
    if text.is_empty() {
        app.set_status("当前会话没有可复制内容");
        return false;
    }
    if clipboard::set_text(&text) {
        app.set_status(format!("已复制整段输出 {} 字符", text.chars().count()));
        true
    } else {
        app.set_status("复制失败：无法写入剪贴板");
        false
    }
}

fn paste_clipboard(id: u32, runtime: &mut Runtime, app: &mut App, image_first: bool) {
    let image_payload = || {
        clipboard::image_to_png().map(|path| {
            let mut text = quote_path(&path);
            text.push(' ');
            text
        })
    };
    let files_payload = || {
        let files = clipboard::file_paths();
        if files.is_empty() {
            None
        } else {
            let mut text = files
                .iter()
                .map(|path| quote_path(path))
                .collect::<Vec<_>>()
                .join(" ");
            text.push(' ');
            Some(text)
        }
    };

    let (payload, label) = if image_first {
        if let Some(payload) = image_payload() {
            (Some(payload), "已粘贴图片")
        } else if let Some(payload) = files_payload() {
            (Some(payload), "已粘贴文件")
        } else if let Some(text) = clipboard::get_text() {
            (Some(text), "已粘贴")
        } else {
            (None, "")
        }
    } else if let Some(payload) = files_payload() {
        (Some(payload), "已粘贴文件")
    } else if let Some(text) = clipboard::get_text() {
        (Some(text), "已粘贴")
    } else if let Some(payload) = image_payload() {
        (Some(payload), "已粘贴图片")
    } else {
        (None, "")
    };

    if let Some(payload) = payload {
        let bracketed = runtime.bracketed_paste(id);
        if let Err(err) = runtime.write_paste(id, &payload) {
            diagnostics::log(format!("clipboard paste error: {err:#}"));
            app.set_status(format!("粘贴失败: {err}"));
        } else {
            if !bracketed && payload.contains(['\n', '\r']) {
                app.note_submitted(id);
            }
            if !runtime.is_alternate_screen(id) {
                app.record_paste_input(id, &payload, !bracketed);
            }
            app.set_status(label);
        }
    } else {
        app.set_status("剪贴板没有可粘贴内容");
    }
}

fn init_terminal(mouse_mode: MouseMode) -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if mouse_mode == MouseMode::Perch {
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
    } else {
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.hide_cursor()?;
    terminal.clear()?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture,
        Show
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn install_panic_hook() {
    let original = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            LeaveAlternateScreen,
            DisableBracketedPaste,
            DisableMouseCapture,
            Show
        );
        original(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wheel_mouse() -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 7,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn wheel_trace_matches_windows_terminal_viewport_rounding_and_bounds() {
        // The reference coordinates are measured from the top of the buffer,
        // whereas Perch's scrollback offset is measured from its bottom.
        for (system_lines, effective_lines) in [(0, 0), (3, 3), (8, 8), (u32::MAX, 24)] {
            let mut wheel = TerminalWheel {
                system_lines,
                ..TerminalWheel::default()
            };
            let mut top = 900.0f64;
            let mut offset = 0;
            for delta in [
                20, 20, 20, 20, 20, 20, 120, 120, -120, 360, -35, -85, -960, 120,
            ]
            .into_iter()
            .cycle()
            .take(1_400)
            {
                top = (top - f64::from(effective_lines * delta) / 120.0).clamp(0.0, 900.0);
                let screen = WheelScreen {
                    offset,
                    limit: 900,
                    height: 24,
                    mouse: None,
                    alternate_scroll: false,
                    application_cursor: false,
                };
                if let WheelAction::Scroll(rows) = wheel.apply(1, screen, wheel_mouse(), delta) {
                    offset = (offset as i32 + rows) as usize;
                }
                assert_eq!(
                    offset,
                    900 - top.round() as usize,
                    "line setting {system_lines}, delta {delta}"
                );
            }
        }
    }

    #[test]
    fn wheel_routes_mouse_in_either_buffer_and_respects_alternate_scroll() {
        let mut wheel = TerminalWheel::default();
        let screen = || WheelScreen {
            offset: 0,
            limit: 100,
            height: 24,
            mouse: Some(crate::vt::MouseProtocolEncoding::Sgr),
            alternate_scroll: false,
            application_cursor: false,
        };
        assert!(matches!(
            wheel.apply(1, screen(), wheel_mouse(), 40),
            WheelAction::None
        ));
        assert!(
            matches!(wheel.apply(1, screen(), wheel_mouse(), 80), WheelAction::Send(bytes) if bytes == b"\x1b[<64;6;8M")
        );
        let alt = WheelScreen {
            limit: 0,
            mouse: None,
            alternate_scroll: true,
            application_cursor: true,
            ..screen()
        };
        assert!(
            matches!(wheel.apply(1, alt, wheel_mouse(), -120), WheelAction::Send(bytes) if bytes == b"\x1bOB")
        );
        let disabled = WheelScreen {
            limit: 0,
            mouse: None,
            ..screen()
        };
        assert!(matches!(
            wheel.apply(1, disabled, wheel_mouse(), -120),
            WheelAction::None
        ));
    }

    #[test]
    fn mouse_over_respects_terminal_area() {
        let area = Rect::new(48, 1, 80, 20);
        assert!(mouse_over(48, 1, area));
        assert!(mouse_over(127, 20, area));
        assert!(!mouse_over(47, 1, area));
        assert!(!mouse_over(48, 21, area));
    }

    #[test]
    fn quote_path_protects_shell_metacharacters() {
        assert_eq!(
            quote_path(Path::new(r"D:\work\plain.txt")),
            r"D:\work\plain.txt"
        );
        assert_eq!(
            quote_path(Path::new(r"D:\work\a&b\file.txt")),
            r#""D:\work\a&b\file.txt""#
        );
    }

    #[test]
    fn parses_cwd_argument() {
        assert_eq!(
            startup_cwd(["--cwd".to_string(), r"D:\work".to_string()]),
            Some(PathBuf::from(r"D:\work"))
        );
        assert_eq!(
            startup_cwd(["--cwd=D:/work".to_string()]),
            Some(PathBuf::from("D:/work"))
        );
        assert_eq!(startup_cwd(Vec::<String>::new()), None);
    }

    #[test]
    fn deeper_mouse_move() {
        assert_eq!(
            encode_inner_mouse(
                crate::vt::MouseProtocolEncoding::Sgr,
                MouseEventKind::Moved,
                2,
                3
            ),
            Some(b"\x1b[<35;3;4M".to_vec())
        );
    }
    #[test]
    fn deeper_mouse_utf8() {
        assert_eq!(
            encode_inner_mouse(
                crate::vt::MouseProtocolEncoding::Utf8,
                MouseEventKind::Down(MouseButton::Left),
                100,
                0
            ),
            Some(vec![27, 91, 77, 32, 194, 133, 33])
        );
    }

    #[test]
    fn deeper_control_sgr() {
        assert_eq!(
            encode_inner_mouse(
                crate::vt::MouseProtocolEncoding::Sgr,
                MouseEventKind::Down(MouseButton::Left),
                2,
                3
            ),
            Some(b"\x1b[<0;3;4M".to_vec())
        );
    }
}
