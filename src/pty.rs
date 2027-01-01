use crate::conpty;
use crate::session::{Session, SessionId, SessionSpec, ShellKind};
use crate::term::{encode_key, encode_paste, InputMode};
use anyhow::{anyhow, Context, Result};
use crossterm::event::KeyEvent;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::num::NonZeroU16;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

type SearchRows = Vec<(String, Vec<(usize, usize)>)>;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, SetEvent, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};

pub enum RuntimeEvent {
    Output(SessionId),
    Response(SessionId, Vec<u8>),
    ArchiveError(SessionId, String),
    Closed(SessionId),
}

type ParserHandle = Arc<Mutex<crate::vt::Parser>>;

struct Entry {
    writer: Option<File>,
    hpc: Option<conpty::PseudoConsole>,
    child: Option<conpty::Child>,
    job: Option<JobHandle>,
    term: ParserHandle,
    chat: Option<Arc<Mutex<crate::chat::ChatSink>>>,
    size: (u16, u16),
    output_pending: Arc<AtomicBool>,
    exit_reported: bool,
    close_at: Option<Instant>,
    remove_after_cleanup: bool,
}

pub struct JobHandle(HANDLE);

impl JobHandle {
    pub fn attach(pid: u32) -> anyhow::Result<Self> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(anyhow!(
                    "CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                let err = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(anyhow!("SetInformationJobObject failed: {err}"));
            }

            let process = OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if process.is_null() {
                let err = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(anyhow!("OpenProcess({pid}) failed: {err}"));
            }

            let assigned = AssignProcessToJobObject(job, process);
            CloseHandle(process);
            if assigned == 0 {
                let err = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(anyhow!("AssignProcessToJobObject({pid}) failed: {err}"));
            }

            Ok(Self(job))
        }
    }

    pub fn terminate(&self) {
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct Runtime {
    entries: HashMap<SessionId, Entry>,
    events: Sender<RuntimeEvent>,
    next_id: SessionId,
    scrollback: usize,
    archive_floor: u32,
    output_wake: Option<Arc<OwnedHandle>>,
}

impl Runtime {
    pub fn new(events: Sender<RuntimeEvent>, scrollback: usize) -> Self {
        Self {
            entries: HashMap::new(),
            events,
            next_id: 1,
            scrollback: scrollback.max(10),
            archive_floor: 0,
            output_wake: None,
        }
    }

    pub fn set_output_wake(&mut self, event: Arc<OwnedHandle>) {
        self.output_wake = Some(event);
    }

    pub fn reserve_archive_ids(&mut self, max_existing: u32) {
        self.archive_floor = self.archive_floor.max(max_existing);
    }

    fn allocate_archive(&mut self) -> Option<u32> {
        let id = if self.archive_floor == 0 {
            crate::chat::allocate_archive_id()?
        } else {
            crate::chat::allocate_archive_id_above(self.archive_floor)?
        };
        self.archive_floor = self.archive_floor.max(id);
        Some(id)
    }

    pub fn spawn(&mut self, spec: SessionSpec, cols: u16, rows: u16) -> Result<Session> {
        self.spawn_internal(spec, cols, rows, false, None, false)
    }

    pub fn spawn_restored(
        &mut self,
        spec: SessionSpec,
        cols: u16,
        rows: u16,
        archive_id: Option<u32>,
        replay_chat: bool,
    ) -> Result<Session> {
        self.spawn_internal(spec, cols, rows, true, archive_id, replay_chat)
    }

    fn spawn_internal(
        &mut self,
        spec: SessionSpec,
        cols: u16,
        rows: u16,
        restore_chat: bool,
        restore_archive: Option<u32>,
        replay_chat: bool,
    ) -> Result<Session> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let cols = cols.max(1);
        let rows = rows.max(1);

        let (program, args) = shell_argv(spec.shell, &spec.command);
        let spawned = conpty::spawn(program, &args, &spec.cwd, cols, rows)?;
        let pid = Some(spawned.child.pid());
        let job = pid.and_then(|pid| match JobHandle::attach(pid) {
            Ok(job) => Some(job),
            Err(err) => {
                crate::diagnostics::log(format!("job attach failed: pid={pid} err={err:#}"));
                None
            }
        });
        let reader = spawned.reader;
        let writer = spawned.writer;
        let hpc = spawned.hpc;
        let mut child = spawned.child;

        let parser = Arc::new(Mutex::new(crate::vt::Parser::new(
            non_zero(rows),
            non_zero(cols),
            self.scrollback,
        )));
        let archive_id = if restore_chat {
            match restore_archive {
                Some(id) => Some(id),
                None => self.allocate_archive(),
            }
        } else {
            self.allocate_archive()
        };
        if let Some(archive_id) = archive_id {
            if restore_chat && replay_chat {
                if !crate::chat::archive_exists(archive_id) {
                    crate::diagnostics::log(format!(
                        "chat archive missing for restored session: archive_id={archive_id}"
                    ));
                }
                let history = crate::chat::preload_raw_bytes(archive_id);
                if !history.is_empty() {
                    if let Ok(mut parser) = parser.lock() {
                        parser.replay_history(&history);
                    }
                }
            }
        }
        let opened = archive_id.and_then(|archive_id| {
            // A shell restored from an Agent keeps the archive id for continuity,
            // but starts a new segment instead of appending shell output to the
            // old Agent screen when replay_chat is disabled.
            crate::chat::ChatSink::open(archive_id, restore_chat && replay_chat)
                .map(|sink| (archive_id, Arc::new(Mutex::new(sink))))
        });
        let (archive_id, chat_sink) = match opened {
            Some((archive_id, sink)) => (Some(archive_id), Some(sink)),
            None => (None, None),
        };

        let tx = self.events.clone();
        let wake = self.output_wake.clone();
        let output_pending = Arc::new(AtomicBool::new(false));
        let reader_pending = output_pending.clone();
        let parser_for_reader = parser.clone();
        let chat_for_reader = chat_sink.clone();
        let thread = thread::Builder::new()
            .name(format!("perch-pty-{id}"))
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut reader = reader;
                let mut buf = vec![0u8; 256 * 1024];
                let mut archive_error = false;
                let signal = || {
                    if let Some(wake) = &wake {
                        unsafe {
                            SetEvent(wake.as_raw_handle());
                        }
                    }
                };
                'read: loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            let _ = tx.send(RuntimeEvent::Closed(id));
                            signal();
                            break;
                        }
                        Ok(n) => {
                            let chunk = &buf[..n];
                            if let Some(sink) = &chat_for_reader {
                                if let Ok(mut sink) = sink.lock() {
                                    match sink.write(chunk) {
                                        Ok(()) => archive_error = false,
                                        Err(err) => {
                                            if !archive_error {
                                                archive_error = true;
                                                let _ = tx.send(RuntimeEvent::ArchiveError(
                                                    id,
                                                    err.to_string(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            let responses = match parser_for_reader.lock() {
                                Ok(mut parser) => {
                                    parser.process(chunk);
                                    parser.take_responses()
                                }
                                Err(_) => Vec::new(),
                            };
                            let has_responses = !responses.is_empty();
                            for reply in responses {
                                if tx.send(RuntimeEvent::Response(id, reply)).is_err() {
                                    break 'read;
                                }
                            }
                            if wake.is_none() || !reader_pending.swap(true, Ordering::AcqRel) {
                                if tx.send(RuntimeEvent::Output(id)).is_err() {
                                    break;
                                }
                                signal();
                            } else if has_responses || archive_error {
                                signal();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            let _ = tx.send(RuntimeEvent::Closed(id));
                            signal();
                            break;
                        }
                    }
                }
            });

        if let Err(err) = thread {
            let _ = child.kill();
            conpty::close(hpc);
            return Err(anyhow!("创建 PTY reader 线程失败: {err}"));
        }

        self.entries.insert(
            id,
            Entry {
                writer: Some(writer),
                hpc: Some(hpc),
                child: Some(child),
                job,
                term: parser,
                chat: chat_sink,
                size: (cols, rows),
                output_pending,
                exit_reported: false,
                close_at: None,
                remove_after_cleanup: false,
            },
        );

        let mut session = Session::new(id, spec, pid);
        session.chat_id = archive_id;
        Ok(session)
    }

    pub fn write(&mut self, id: SessionId, bytes: &[u8]) -> Result<()> {
        self.write_bytes(id, bytes, true)
    }

    pub fn write_response(&mut self, id: SessionId, bytes: &[u8]) -> Result<()> {
        self.write_bytes(id, bytes, false)
    }

    fn write_bytes(&mut self, id: SessionId, bytes: &[u8], reset_scrollback: bool) -> Result<()> {
        let entry = self
            .entries
            .get_mut(&id)
            .with_context(|| format!("会话 {id} 不存在"))?;
        if reset_scrollback {
            if let Ok(mut parser) = entry.term.lock() {
                parser.screen_mut().set_scrollback(0);
            }
        }
        let writer = entry.writer.as_mut().context("会话已退出，无法写入输入")?;
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    pub fn write_key(&mut self, id: SessionId, key: KeyEvent) -> Result<()> {
        let mode = {
            let entry = self
                .entries
                .get(&id)
                .with_context(|| format!("会话 {id} 不存在"))?;
            let parser = entry.term.lock().map_err(|_| anyhow!("终端状态锁已损坏"))?;
            InputMode {
                application_cursor: parser.screen().application_cursor(),
            }
        };
        if let Some(bytes) = encode_key(key, mode) {
            self.write(id, &bytes)?;
        }
        Ok(())
    }

    pub fn write_shift_enter(&mut self, id: SessionId) -> Result<()> {
        self.write_raw(id, &crate::term::encode_shift_enter())
    }

    pub fn write_paste(&mut self, id: SessionId, text: &str) -> Result<()> {
        let bracketed = {
            let entry = self
                .entries
                .get(&id)
                .with_context(|| format!("会话 {id} 不存在"))?;
            let parser = entry.term.lock().map_err(|_| anyhow!("终端状态锁已损坏"))?;
            parser.screen().bracketed_paste()
        };
        let bytes = encode_paste(text, bracketed);
        self.write(id, &bytes)
    }

    pub fn scroll(&mut self, id: SessionId, delta: i32) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        if let Ok(mut parser) = entry.term.lock() {
            let screen = parser.screen_mut();
            let max = screen.scrollback_len();
            let current = screen.scrollback();
            let next = (current as i64 + delta as i64).clamp(0, max as i64) as usize;
            screen.set_scrollback(next);
        }
    }

    pub fn wheel_state(&self, id: SessionId) -> Option<crate::WheelScreen> {
        let parser = self.entries.get(&id)?.term.lock().ok()?;
        let screen = parser.screen();
        Some(crate::WheelScreen {
            offset: screen.scrollback(),
            limit: if screen.alternate_screen() {
                0
            } else {
                screen.scrollback_len()
            },
            height: screen.size().0.get(),
            mouse: (screen.mouse_protocol_mode() != crate::vt::MouseProtocolMode::None)
                .then(|| screen.mouse_protocol_encoding()),
            alternate_scroll: screen.alternate_scroll(),
            application_cursor: screen.application_cursor(),
        })
    }

    pub fn is_alternate_screen(&self, id: SessionId) -> bool {
        self.entries
            .get(&id)
            .and_then(|entry| {
                entry
                    .term
                    .lock()
                    .ok()
                    .map(|parser| parser.screen().alternate_screen())
            })
            .unwrap_or(false)
    }

    pub fn bracketed_paste(&self, id: SessionId) -> bool {
        self.entries
            .get(&id)
            .and_then(|entry| {
                entry
                    .term
                    .lock()
                    .ok()
                    .map(|parser| parser.screen().bracketed_paste())
            })
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn snapshot_search_lines(&self, id: SessionId) -> SearchRows {
        let Some(entry) = self.entries.get(&id) else {
            return Vec::new();
        };
        let Ok(parser) = entry.term.lock() else {
            return Vec::new();
        };
        parser.screen().search_lines_snapshot()
    }

    pub fn search_snapshot(&self, id: SessionId) -> Option<(u64, u16, SearchRows)> {
        let entry = self.entries.get(&id)?;
        let parser = entry.term.lock().ok()?;
        let (_, cols) = parser.screen().size();
        let width = cols.get();
        let version = parser.screen().content_version();
        let lines = parser.screen().search_lines_snapshot();
        Some((version, width, lines))
    }

    pub fn search_snapshot_if_changed(
        &self,
        id: SessionId,
        version: Option<u64>,
        columns: u16,
    ) -> Option<(u64, u16, SearchRows)> {
        let entry = self.entries.get(&id)?;
        let parser = entry.term.lock().ok()?;
        let (_, cols) = parser.screen().size();
        let width = cols.get();
        let current = parser.screen().content_version();
        if version == Some(current) && columns == width && width > 0 {
            return None;
        }
        let lines = parser.screen().search_lines_snapshot();
        Some((current, width, lines))
    }

    pub fn snapshot_text(&self, id: SessionId) -> String {
        let Some(entry) = self.entries.get(&id) else {
            return String::new();
        };
        let Ok(mut parser) = entry.term.lock() else {
            return String::new();
        };
        let screen = parser.screen_mut();
        let original = screen.scrollback();
        let scrollback = screen.scrollback_len();
        let (rows, cols) = screen.size();
        let rows = rows.get();
        let cols = cols.get();
        let mut pieces: Vec<(String, bool)> = Vec::with_capacity(scrollback + rows as usize);
        for offset in (1..=scrollback).rev() {
            screen.set_scrollback(offset);
            let wrapped = screen.row_wrapped(0);
            let (text, _) = if wrapped {
                row_text_cells_raw(screen, 0, cols)
            } else {
                row_text_cells(screen, 0, cols)
            };
            pieces.push((text, wrapped));
        }
        screen.set_scrollback(0);
        for row in 0..rows {
            let wrapped = screen.row_wrapped(row);
            let (text, _) = if wrapped {
                row_text_cells_raw(screen, row, cols)
            } else {
                row_text_cells(screen, row, cols)
            };
            pieces.push((text, wrapped));
        }
        screen.set_scrollback(original.min(scrollback));
        let mut out = String::new();
        for (text, wrapped) in pieces {
            out.push_str(&text);
            if !wrapped {
                out.push('\n');
            }
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    pub fn rotate_chat_segment(&mut self, id: SessionId) {
        if let Some(entry) = self.entries.get(&id) {
            if let Some(chat) = &entry.chat {
                if let Ok(mut chat) = chat.lock() {
                    chat.rotate();
                }
            }
        }
    }

    pub fn inner_mouse_mode(
        &self,
        id: SessionId,
    ) -> Option<(
        crate::vt::MouseProtocolMode,
        crate::vt::MouseProtocolEncoding,
    )> {
        let entry = self.entries.get(&id)?;
        let parser = entry.term.lock().ok()?;
        let screen = parser.screen();
        Some((
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
        ))
    }

    pub fn write_raw(&mut self, id: SessionId, bytes: &[u8]) -> Result<()> {
        self.write_bytes(id, bytes, false)
    }

    pub fn click_move_cursor(&mut self, id: SessionId, row: u16, col: u16) -> bool {
        let Some(entry) = self.entries.get(&id) else {
            return false;
        };
        let info = {
            let Ok(parser) = entry.term.lock() else {
                return false;
            };
            let screen = parser.screen();
            (
                screen.application_cursor(),
                screen.scrollback(),
                screen.cursor_position(),
            )
        };
        let (application_cursor, scrollback, (cursor_row, cursor_col)) = info;
        if scrollback != 0 || row != cursor_row {
            return false;
        }
        let delta = col as i32 - cursor_col as i32;
        if delta == 0 {
            return true;
        }
        let sequence: &[u8] = match (delta < 0, application_cursor) {
            (true, true) => b"\x1bOD",
            (false, true) => b"\x1bOC",
            (true, false) => b"\x1b[D",
            (false, false) => b"\x1b[C",
        };
        let mut bytes = Vec::new();
        for _ in 0..delta.unsigned_abs() {
            bytes.extend_from_slice(sequence);
        }
        self.write_bytes(id, &bytes, false).is_ok()
    }

    pub fn scroll_to_line(&self, id: SessionId, line: usize) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let Ok(mut parser) = entry.term.lock() else {
            return;
        };
        let screen = parser.screen_mut();
        let scrollback = screen.scrollback_len();
        let rows = screen.size().0.get() as usize;
        let top_target = line.saturating_sub(rows / 2).min(scrollback);
        screen.set_scrollback(scrollback - top_target);
    }

    pub fn selection_text(
        &self,
        id: SessionId,
        start: (u16, u16),
        end: (u16, u16),
    ) -> Option<String> {
        let entry = self.entries.get(&id)?;
        let parser = entry.term.lock().ok()?;
        let screen = parser.screen();
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let raw = screen.contents_between(start.0, start.1, end.0, end.1);
        let mut out = String::new();
        for line in raw.lines() {
            out.push_str(line.trim_end());
            out.push('\n');
        }
        while out.ends_with('\n') {
            out.pop();
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub fn scrollback_offset(&self, id: SessionId) -> usize {
        self.entries
            .get(&id)
            .and_then(|entry| {
                entry
                    .term
                    .lock()
                    .ok()
                    .map(|parser| parser.screen().scrollback())
            })
            .unwrap_or(0)
    }

    pub fn resize(&mut self, id: SessionId, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.size == (cols, rows) {
            return;
        }
        if let Some(hpc) = entry.hpc {
            conpty::resize(hpc, cols, rows);
        }
        if let Ok(mut parser) = entry.term.lock() {
            parser.set_size(non_zero(rows), non_zero(cols));
        }
        entry.size = (cols, rows);
    }

    pub fn acknowledge_output(&self, id: SessionId) {
        if let Some(entry) = self.entries.get(&id) {
            entry.output_pending.store(false, Ordering::Release);
        }
    }

    pub fn poll_exits(&mut self) -> Vec<(SessionId, Option<i32>)> {
        let mut exited = Vec::new();
        for (id, entry) in self.entries.iter_mut() {
            if entry.exit_reported {
                continue;
            }
            let result = match entry.child.as_mut() {
                Some(child) => child.try_wait(),
                None => continue,
            };
            match result {
                Ok(Some(code)) => {
                    entry.exit_reported = true;
                    entry.child = None;
                    // 留一点时间让 reader 读完 shell 退出前的最后一段输出。
                    entry.close_at = Some(Instant::now() + Duration::from_millis(150));
                    exited.push((*id, Some(code)));
                }
                Ok(None) => {}
                Err(_) => {
                    entry.exit_reported = true;
                    entry.child = None;
                    entry.close_at = Some(Instant::now() + Duration::from_millis(150));
                    exited.push((*id, None));
                }
            }
        }
        exited
    }

    pub fn kill(&mut self, id: SessionId) {
        if let Some(entry) = self.entries.get_mut(&id) {
            if let Some(job) = &entry.job {
                job.terminate();
            }
            if let Some(child) = entry.child.as_mut() {
                let _ = child.kill();
            }
            entry.remove_after_cleanup = true;
            entry.close_at = Some(Instant::now() + Duration::from_millis(50));
        }
    }

    pub fn poll_cleanup(&mut self) {
        let now = Instant::now();
        let mut remove = Vec::new();
        for (id, entry) in self.entries.iter_mut() {
            if entry.close_at.is_some_and(|at| now >= at) {
                if let Some(hpc) = entry.hpc.take() {
                    conpty::close(hpc);
                }
                entry.writer = None;
                entry.job = None;
                entry.close_at = None;
                if entry.remove_after_cleanup {
                    remove.push(*id);
                }
            }
        }
        for id in remove {
            self.entries.remove(&id);
        }
    }

    pub fn remove(&mut self, id: SessionId) {
        if let Some(mut entry) = self.entries.remove(&id) {
            if let Some(child) = entry.child.as_mut() {
                let _ = child.kill();
            }
            if let Some(hpc) = entry.hpc.take() {
                conpty::close(hpc);
            }
        }
    }

    pub fn term(&self, id: SessionId) -> Option<ParserHandle> {
        self.entries.get(&id).map(|entry| entry.term.clone())
    }

    pub fn screen_contents(&self, id: SessionId) -> Option<String> {
        self.entries.get(&id).and_then(|entry| {
            entry
                .term
                .lock()
                .ok()
                .map(|parser| parser.screen().contents_live())
        })
    }

    pub fn shutdown(&mut self) {
        for entry in self.entries.values_mut() {
            if let Some(child) = entry.child.as_mut() {
                let _ = child.kill();
            }
            if let Some(hpc) = entry.hpc.take() {
                conpty::close(hpc);
            }
        }
        self.entries.clear();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn non_zero(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap_or_else(|| NonZeroU16::new(1).unwrap())
}

/// 原样保留用户命令；只把它作为一个 argv 元素交给 Windows shell。
fn row_text_cells(
    screen: &crate::vt::Screen,
    row: u16,
    cols: u16,
) -> (String, Vec<(usize, usize)>) {
    row_text_cells_impl(screen, row, cols, true)
}

fn row_text_cells_raw(
    screen: &crate::vt::Screen,
    row: u16,
    cols: u16,
) -> (String, Vec<(usize, usize)>) {
    row_text_cells_impl(screen, row, cols, false)
}

fn row_text_cells_impl(
    screen: &crate::vt::Screen,
    row: u16,
    cols: u16,
    trim: bool,
) -> (String, Vec<(usize, usize)>) {
    let mut entries: Vec<(char, usize, usize, bool)> = Vec::new();
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        if cell.has_contents() {
            let end = col as usize + usize::from(cell.is_wide());
            for character in cell.contents().chars() {
                entries.push((character, col as usize, end, false));
            }
        } else {
            entries.push((' ', col as usize, col as usize, cell.is_padding()));
        }
    }
    if trim {
        while entries
            .last()
            .is_some_and(|(character, _, _, _)| *character == ' ')
        {
            entries.pop();
        }
    } else {
        while entries.last().is_some_and(|(_, _, _, padding)| *padding) {
            entries.pop();
        }
    }
    let mut text = String::new();
    let mut cells = Vec::new();
    for (character, start, end, _) in entries {
        text.push(character);
        cells.push((start, end));
    }
    (text, cells)
}

pub fn shell_argv(shell: ShellKind, raw: &str) -> (&'static str, Vec<String>) {
    let interactive = raw.trim().is_empty();
    match shell {
        ShellKind::Cmd => {
            let mut args = vec!["/K".to_string()];
            if !interactive {
                args.push(raw.to_string());
            }
            ("cmd.exe", args)
        }
        ShellKind::PowerShell => {
            let mut args = vec!["-NoLogo".to_string(), "-NoExit".to_string()];
            if !interactive {
                args.push("-Command".to_string());
                args.push(raw.to_string());
            }
            ("powershell.exe", args)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_command_is_passed_as_one_argument() {
        let (program, args) = shell_argv(ShellKind::Cmd, "codex --foo \"a b\"");
        assert_eq!(program, "cmd.exe");
        assert_eq!(
            args,
            vec!["/K".to_string(), "codex --foo \"a b\"".to_string()]
        );
    }

    #[test]
    fn empty_command_starts_interactive_shell() {
        assert_eq!(shell_argv(ShellKind::Cmd, "").1, vec!["/K".to_string()]);
        assert_eq!(
            shell_argv(ShellKind::PowerShell, "").1,
            vec!["-NoLogo".to_string(), "-NoExit".to_string()]
        );
    }

    #[test]
    fn powershell_keeps_shell_alive_and_command_raw() {
        let (program, args) = shell_argv(ShellKind::PowerShell, "claude --resume");
        assert_eq!(program, "powershell.exe");
        assert_eq!(
            args,
            vec![
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                "claude --resume".to_string()
            ]
        );
    }

    #[test]
    fn conpty_round_trip_with_query_response() {
        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let mut runtime = Runtime::new(events_tx, 100);
        let spec = SessionSpec {
            shell: ShellKind::Cmd,
            command: "echo perch-rt-ok & exit".to_string(),
            cwd: std::env::current_dir().unwrap_or_else(|_| ".".into()),
        };
        let session = runtime.spawn(spec, 80, 24).expect("spawn ConPTY");
        let id = session.id;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut exited = false;

        while Instant::now() < deadline {
            while let Ok(event) = events_rx.try_recv() {
                match event {
                    RuntimeEvent::Response(id, bytes) => {
                        let _ = runtime.write_response(id, &bytes);
                    }
                    RuntimeEvent::Output(_)
                    | RuntimeEvent::Closed(_)
                    | RuntimeEvent::ArchiveError(_, _) => {}
                }
            }
            if !runtime.poll_exits().is_empty() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(exited, "ConPTY session did not exit");
        std::thread::sleep(Duration::from_millis(200));
        runtime.poll_cleanup();
        std::thread::sleep(Duration::from_millis(100));
        let handle = runtime.term(id).expect("terminal handle");
        let parser = handle.lock().expect("parser lock");
        let contents = parser.screen().contents();
        assert!(
            contents.contains("perch-rt-ok"),
            "screen contents: {contents:?}"
        );
    }
    #[test]
    fn audit_kill_releases_parser() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::new(tx, 100);
        let id = rt
            .spawn(
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: String::new(),
                    cwd: std::env::current_dir().unwrap(),
                },
                80,
                24,
            )
            .unwrap()
            .id;
        rt.kill(id);
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(100));
            rt.poll_exits();
            rt.poll_cleanup();
        }
        assert!(rt.term(id).is_none(), "removed session still owns parser");
    }

    #[test]
    fn deeper_tui_cursor() {
        use ratatui::backend::{Backend, TestBackend};
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::new(tx, 100);
        let session = rt
            .spawn(
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: "echo ready & exit".into(),
                    cwd: std::env::current_dir().unwrap(),
                },
                80,
                24,
            )
            .unwrap();
        let id = session.id;
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(ev) = rx.try_recv() {
                if let RuntimeEvent::Response(i, b) = ev {
                    let _ = rt.write_response(i, &b);
                }
            }
            if !rt.poll_exits().is_empty() {
                break;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(250));
        rt.poll_cleanup();
        let mut a = crate::app::App::new(crate::config::Config::default(), None);
        a.on_spawned(session);
        let mut t = ratatui::Terminal::new(TestBackend::new(140, 40)).unwrap();
        let handle = rt.term(id).unwrap();
        for (seq, visible) in [(b"\x1b[?25h", true), (b"\x1b[?25l", false)] {
            handle.lock().unwrap().process(seq);
            t.draw(|f| crate::ui::draw(f, &a, &rt)).unwrap();
            let mut hidden = t.backend().clone();
            hidden.hide_cursor().unwrap();
            assert_eq!(t.backend() != &hidden, visible);
        }
    }

    fn deeper_cmd_read(name: &str, command: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), b"PERCH_FILE_MARKER\r\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::new(tx, 100);
        let id = rt
            .spawn(
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: command.to_string(),
                    cwd: dir.path().to_owned(),
                },
                100,
                24,
            )
            .unwrap()
            .id;
        let end = Instant::now() + Duration::from_secs(6);
        while Instant::now() < end {
            while let Ok(ev) = rx.try_recv() {
                if let RuntimeEvent::Response(i, b) = ev {
                    let _ = rt.write_response(i, &b);
                }
            }
            if !rt.poll_exits().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(250));
        rt.poll_cleanup();
        let output = rt.snapshot_text(id);
        assert!(
            output.contains("PERCH_FILE_MARKER"),
            "assertion failed: {:?}",
            output
        );
    }
    #[test]
    fn deeper_cmd_control() {
        deeper_cmd_read("demo.txt", "type demo.txt & exit");
    }
    #[test]
    fn deeper_cmd_quotes() {
        deeper_cmd_read("demo file.txt", r#"type "demo file.txt" & exit"#);
    }

    fn review_finished() -> (Runtime, SessionId) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::new(tx, 100);
        let id = rt
            .spawn(
                SessionSpec {
                    shell: ShellKind::Cmd,
                    command: "echo ready & exit".into(),
                    cwd: std::env::current_dir().unwrap(),
                },
                80,
                24,
            )
            .unwrap()
            .id;
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(ev) = rx.try_recv() {
                if let RuntimeEvent::Response(i, b) = ev {
                    let _ = rt.write_response(i, &b);
                }
            }
            if !rt.poll_exits().is_empty() {
                break;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(250));
        rt.poll_cleanup();
        (rt, id)
    }
    #[test]
    fn revisit_copy_space() {
        let (rt, id) = review_finished();
        let h = rt.term(id).unwrap();
        {
            let mut p = h.lock().unwrap();
            *p = crate::vt::Parser::new(non_zero(3), non_zero(4), 100);
            p.process(b"foo bar");
            assert_eq!(p.screen().contents_between(0, 0, 1, 3), "foo bar");
        }
        assert_eq!(rt.snapshot_text(id), "foo bar");
    }
    #[test]
    fn revisit_copy_history() {
        let (mut rt, id) = review_finished();
        let h = rt.term(id).unwrap();
        {
            let mut p = h.lock().unwrap();
            *p = crate::vt::Parser::new(non_zero(2), non_zero(10), 100);
            p.process(b"abcdefgh\r\nline2\r\nline3");
        }
        let before = rt.snapshot_text(id);
        assert_eq!(before, "abcdefgh\nline2\nline3");
        rt.resize(id, 5, 2);
        assert_eq!(rt.snapshot_text(id), before);
    }

    #[test]
    fn check126_join_boundary() {
        let (mut rt, id) = review_finished();
        let h = rt.term(id).unwrap();
        {
            let mut p = h.lock().unwrap();
            *p = crate::vt::Parser::new(non_zero(2), non_zero(4), 100);
            p.process(b"abcdefghij");
        }
        assert_eq!(rt.snapshot_text(id), "abcdefghij");
        rt.resize(id, 12, 2);
        assert_eq!(rt.snapshot_text(id), "abcdefghij");
    }
    #[test]
    fn check126_wide_padding() {
        let (rt, id) = review_finished();
        let h = rt.term(id).unwrap();
        {
            let mut p = h.lock().unwrap();
            *p = crate::vt::Parser::new(non_zero(3), non_zero(4), 100);
            p.process("abc中Z".as_bytes());
        }
        assert_eq!(rt.snapshot_text(id), "abc中Z");
    }

    fn fixture127(text: &str) -> (Runtime, SessionId) {
        // These parser fixtures inject their own output. A real reader can
        // append a final ConPTY flush after the fixture has replaced its parser.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::new(tx, 100);
        let id = 1;
        let mut parser = crate::vt::Parser::new(non_zero(4), non_zero(4), 100);
        parser.process(text.as_bytes());
        rt.entries.insert(
            id,
            Entry {
                writer: None,
                hpc: None,
                child: None,
                job: None,
                term: Arc::new(Mutex::new(parser)),
                chat: None,
                size: (4, 4),
                output_pending: Arc::new(AtomicBool::new(false)),
                exit_reported: true,
                close_at: None,
                remove_after_cleanup: false,
            },
        );
        (rt, id)
    }
    #[test]
    fn check127_drag_copy() {
        let (rt, id) = fixture127("abc中Z");
        assert_eq!(rt.snapshot_text(id), "abc中Z");
        assert_eq!(
            rt.selection_text(id, (0, 0), (1, 2)).as_deref(),
            Some("abc中Z")
        );
    }
    #[test]
    fn check127_real_space() {
        let (rt, id) = fixture127("abc XYZ");
        assert_eq!(
            rt.selection_text(id, (0, 0), (1, 2)).as_deref(),
            Some("abc XYZ")
        );
    }
    fn search127(text: &str) -> bool {
        let (rt, id) = fixture127(text);
        let mut a = crate::app::App::new(crate::config::Config::default(), None);
        a.open_search(
            id,
            rt.snapshot_search_lines(id)
                .into_iter()
                .map(|(text, columns)| crate::app::SearchLine { text, columns })
                .collect(),
        );
        for c in "cde".chars() {
            a.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(c),
                crossterm::event::KeyModifiers::NONE,
            ));
        }
        a.search_highlight(id).is_some()
    }
    #[test]
    fn check127_search_soft() {
        assert!(search127("abcdef"));
    }
    #[test]
    fn check127_search_hard() {
        assert!(!search127("abc\r\ndef"));
    }
    #[test]
    fn check127_search_simple() {
        assert!(search127("cdef"));
    }

    #[test]
    fn check130_search_snapshot_version_cache() {
        let (rt, id) = fixture127("abcdef");
        let (version, width, lines) = rt.search_snapshot(id).unwrap();
        assert_eq!(width, 4);
        assert!(lines[0].0.contains("abcdef"));
        assert!(rt
            .search_snapshot_if_changed(id, Some(version), width)
            .is_none());
        let h = rt.term(id).unwrap();
        {
            let mut p = h.lock().unwrap();
            p.process(b"\r\nxy");
            assert!(p.screen().content_version() > version);
        }
        let (next_version, next_width, _) = rt.search_snapshot(id).unwrap();
        assert!(next_version > version);
        assert_eq!(next_width, width);
        {
            let mut p = h.lock().unwrap();
            let before = p.screen().content_version();
            p.screen_mut().set_scrollback(1);
            assert_eq!(p.screen().content_version(), before);
        }
        let (latest_version, latest_width, _) = rt.search_snapshot(id).unwrap();
        assert!(rt
            .search_snapshot_if_changed(id, Some(latest_version), latest_width)
            .is_none());
    }

    #[test]
    fn check131_shortcut_paste_syncs_search_snapshot() {
        let (mut rt, id) = fixture127("NEEDLE\r\n");
        let mut app = crate::app::App::new(crate::config::Config::default(), None);
        let (version, columns, rows) = rt.search_snapshot(id).unwrap();
        app.open_search_cached(
            id,
            rows.into_iter()
                .map(|(text, columns)| crate::app::SearchLine { text, columns })
                .collect(),
            Some(version),
            columns,
        );
        app.handle_paste("NEEDLE".to_owned());
        assert_eq!(app.search_summary().unwrap().2, 1);
        {
            let h = rt.term(id).unwrap();
            let mut p = h.lock().unwrap();
            p.process(b"NEEDLE1\r\n");
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let area = ratatui::layout::Rect::new(0, 0, 100, 30);
        crate::apply_paste_to_app("1".to_owned(), &mut app, &mut rt, area, &tx).unwrap();
        assert_eq!(app.search_summary().unwrap().2, 1);
        {
            let h = rt.term(id).unwrap();
            let mut p = h.lock().unwrap();
            p.process(b"NEEDLE12\r\n");
        }
        crate::apply_paste_to_app("2".to_owned(), &mut app, &mut rt, area, &tx).unwrap();
        assert_eq!(app.search_summary().unwrap().2, 1);
    }
}
