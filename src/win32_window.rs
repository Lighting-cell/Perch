use crate::{
    app::{App, Focus},
    pty::Runtime,
    session::SessionId,
    ui,
};
use anyhow::{Context, Result};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    backend::TestBackend,
    buffer::{Buffer, Cell},
    layout::{Rect, Size},
    style::{Color, Modifier},
    Terminal,
};
use std::{cell::Cell as LocalCell, ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use std::{collections::VecDeque, io, ptr, time::Duration};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Arc,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetWaitableTimer, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
    TIMER_MODIFY_STATE,
};
use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::*,
        Input::{Ime::*, KeyboardAndMouse::*},
        WindowsAndMessaging::*,
    },
};

const CLASS: &[u16] = &[80, 101, 114, 99, 104, 87, 105, 110, 100, 111, 119, 0];
thread_local! {
    static HOST: LocalCell<HWND> = const { LocalCell::new(ptr::null_mut()) };
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn show_error(text: &str) {
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            wide(text).as_ptr(),
            wide("Perch").as_ptr(),
            MB_ICONERROR,
        );
    }
}

pub fn host_window() -> Option<HWND> {
    let hwnd = HOST.get();
    (!hwnd.is_null()).then_some(hwnd)
}

pub struct Window {
    hwnd: HWND,
    state: Box<State>,
    terminal: Terminal<TestBackend>,
    previous: Option<Buffer>,
    previous_rails: [Option<crate::app::HorizontalRail>; 2],
    output_wake: Arc<OwnedHandle>,
    frame_timer: Option<OwnedHandle>,
    pump_deferred: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputTarget {
    List,
    Terminal(SessionId),
    Editor,
}

fn input_target(app: &App) -> InputTarget {
    if app.edit.is_some() || app.search.is_some() || app.focus == Focus::NewSession {
        InputTarget::Editor
    } else if app.focus == Focus::Terminal && !app.show_stats {
        app.selected_id()
            .map(InputTarget::Terminal)
            .unwrap_or(InputTarget::List)
    } else {
        InputTarget::List
    }
}

struct State {
    events: VecDeque<crate::FrontendInput>,
    closed: bool,
    focused: bool,
    caret_visible: bool,
    caret_anchor: Option<(u16, u16)>,
    input_target: InputTarget,
    last_terminal_anchor: Option<(u16, u16)>,
    high_surrogate: Option<u16>,
    mouse: Option<MouseButton>,
    pixels: (i32, i32),
    cell: (i32, i32),
    dpi: u32,
    surface: Option<Surface>,
}

impl State {
    fn size(&self) -> Size {
        Size::new(
            (self.pixels.0 / self.cell.0).clamp(1, 500) as u16,
            (self.pixels.1 / self.cell.1).clamp(1, 250) as u16,
        )
    }

    fn changed_size(&mut self, hwnd: HWND) {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(hwnd, &mut rect);
        }
        self.pixels = (rect.right.max(1), rect.bottom.max(1));
        self.dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        self.cell = ((9 * self.dpi / 96) as i32, (19 * self.dpi / 96) as i32);
        self.caret_anchor = None;
        let size = self.size();
        self.events
            .push_back(Event::Resize(size.width, size.height).into());
    }
}

impl Window {
    pub fn new() -> Result<Self> {
        let output_wake = unsafe {
            let handle = CreateEventW(ptr::null(), 0, 0, ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error()).context("CreateEventW");
            }
            Arc::new(OwnedHandle::from_raw_handle(handle))
        };
        let frame_timer = unsafe {
            const SYNCHRONIZE: u32 = 0x0010_0000;
            let handle = CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                SYNCHRONIZE | TIMER_MODIFY_STATE,
            );
            (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle))
        };
        let mut state = Box::new(State {
            events: VecDeque::new(),
            closed: false,
            focused: false,
            caret_visible: false,
            caret_anchor: None,
            input_target: InputTarget::List,
            last_terminal_anchor: None,
            high_surrogate: None,
            mouse: None,
            pixels: (1, 1),
            cell: (9, 19),
            dpi: 96,
            surface: None,
        });
        let hwnd = unsafe {
            // Set before the first HWND so coordinate conversions use device pixels.
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let module = GetModuleHandleW(ptr::null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: module,
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                hIcon: LoadIconW(module, ptr::without_provenance(1)),
                lpszClassName: CLASS.as_ptr(),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(io::Error::last_os_error()).context("RegisterClassW");
            }
            CreateWindowExW(
                0,
                CLASS.as_ptr(),
                wide("Perch").as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1200,
                740,
                ptr::null_mut(),
                ptr::null_mut(),
                module,
                (&mut *state as *mut State).cast(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error()).context("CreateWindowExW");
        }
        state.changed_size(hwnd);
        let size = state.size();
        let window = Self {
            hwnd,
            state,
            terminal: Terminal::new(TestBackend::new(size.width, size.height))
                .expect("in-memory terminal"),
            previous: None,
            previous_rails: [None, None],
            output_wake,
            frame_timer,
            pump_deferred: false,
        };
        HOST.set(hwnd);
        unsafe {
            DragAcceptFiles(hwnd, 1);
            ShowWindow(hwnd, SW_SHOW);
        }
        Ok(window)
    }

    pub fn size(&self) -> Size {
        self.state.size()
    }

    pub fn closed(&self) -> bool {
        self.state.closed
    }

    pub fn output_wake(&self) -> Arc<OwnedHandle> {
        self.output_wake.clone()
    }

    /// Synchronize the native IME target with Perch's logical focus before the
    /// next Win32 message is dispatched. The host window itself never loses
    /// focus when the user clicks between panes, so WM_KILLFOCUS cannot do this
    /// job for us.
    pub fn sync_input(&mut self, app: &App) {
        self.set_input_target(input_target(app));
    }

    pub fn next_event(
        &mut self,
        timeout: Duration,
        frame_pending: bool,
    ) -> Option<crate::FrontendInput> {
        let mut msg = MSG::default();
        let pump_deferred = std::mem::take(&mut self.pump_deferred);
        if self.state.events.is_empty() && !self.state.closed && !pump_deferred {
            let mut handles = [self.output_wake.as_raw_handle(), ptr::null_mut()];
            let mut count = 1;
            let mut millis = timeout.as_millis() as u32;
            unsafe {
                if frame_pending && !timeout.is_zero() {
                    if let Some(timer) = &self.frame_timer {
                        let handle = timer.as_raw_handle();
                        let due = -(timeout.as_nanos().div_ceil(100) as i64);
                        if SetWaitableTimer(handle, &due, 0, None, ptr::null(), 0) != 0 {
                            handles[1] = handle;
                            count = 2;
                            millis = u32::MAX;
                        }
                    }
                }
                let ready = MsgWaitForMultipleObjectsEx(
                    count,
                    handles.as_ptr(),
                    millis,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
                // Observe PTY output before servicing synchronous window messages.
                // The next iteration always pumps messages so input stays responsive.
                if ready == 0 {
                    self.pump_deferred = true;
                    return None;
                }
            }
        }
        for _ in 0..64 {
            if !self.state.events.is_empty() || self.state.closed {
                break;
            }
            unsafe {
                if PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                if msg.message == WM_QUIT {
                    self.state.closed = true;
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.state.events.pop_front()
    }

    pub fn draw(&mut self, app: &App, runtime: &Runtime) -> Result<()> {
        // Do this before painting as well as in the event-loop preflight. It
        // keeps direct redraws and resize-triggered frames from briefly using
        // the previous pane's IME composition target.
        let target = input_target(app);
        self.set_input_target(target);
        let size = self.size();
        if self.terminal.size()? != size {
            self.terminal.backend_mut().resize(size.width, size.height);
            self.terminal
                .resize(Rect::new(0, 0, size.width, size.height))?;
        }
        // Compose into the frame buffer. GDI owns the diff and presentation.
        self.terminal.current_buffer_mut().reset();
        ui::draw_native(&mut self.terminal.get_frame(), app, runtime);
        let buffer = self.terminal.current_buffer_mut();
        let pixels = self.state.pixels;
        let cell = self.state.cell;
        let replace = self
            .state
            .surface
            .as_ref()
            .is_none_or(|s| s.pixels != pixels || s.cell != cell);
        if replace {
            self.state.surface = Some(Surface::new(self.hwnd, pixels, cell)?);
        }
        let surface = self.state.surface.as_ref().expect("surface");
        let full_redraw = replace
            || self
                .previous
                .as_ref()
                .is_none_or(|old| old.area != buffer.area);
        if full_redraw {
            self.previous = Some(Buffer::empty(buffer.area));
        }
        let previous = self.previous.as_mut().expect("previous frame");
        let width = usize::from(size.width);
        let rails = if app.show_stats || app.focus == crate::app::Focus::NewSession {
            [None, None]
        } else {
            [app.list_rail.get(), app.workspace_rail.get()]
        };
        let (rail_track, rail_thumb) = ui::rail_colors(app.config.theme);
        let mut damage = None::<(i32, i32)>;
        let mut scratch = Vec::with_capacity(width);
        let mut advance = Vec::with_capacity(width);
        for (y, row) in buffer.content.chunks_exact(width).enumerate() {
            let old_row = &mut previous.content[y * width..(y + 1) * width];
            let rail_changed = self.previous_rails.iter().zip(rails).any(|(old, new)| {
                *old != new
                    && old
                        .iter()
                        .chain(new.iter())
                        .any(|rail| usize::from(rail.y) == y)
            });
            if !full_redraw && old_row == row && !rail_changed {
                continue;
            }
            surface.paint_row(y as i32, row, &mut scratch, &mut advance);
            for rail in rails
                .into_iter()
                .flatten()
                .filter(|rail| usize::from(rail.y) == y)
            {
                surface.paint_rail(
                    rail,
                    colors(&row[usize::from(rail.x)]).1,
                    rail_track,
                    rail_thumb,
                );
            }
            old_row.clone_from_slice(row);
            let y = y as i32 * cell.1;
            damage = Some((damage.map_or(y, |(top, _)| top), y + cell.1));
        }
        self.previous_rails = rails;
        if let Some((top, bottom)) = damage {
            let rect = RECT {
                left: 0,
                top: if replace { 0 } else { top },
                right: pixels.0,
                bottom: if replace { pixels.1 } else { bottom },
            };
            unsafe {
                let dc = GetDC(self.hwnd);
                let painted = if dc.is_null() {
                    false
                } else {
                    let painted = surface.blit(dc, rect);
                    ReleaseDC(self.hwnd, dc);
                    painted
                };
                if !painted {
                    InvalidateRect(self.hwnd, &rect, 0);
                }
            }
        }
        if let InputTarget::Terminal(_) = target {
            if let Some(anchor) = app.ime_anchor.get() {
                self.state.last_terminal_anchor = Some(anchor);
            }
        }
        let frame_cursor = app.frame_cursor.get();
        let (anchor, visible) = match target {
            InputTarget::Terminal(_) => (
                frame_cursor
                    .or(app.ime_anchor.get())
                    .or(self.state.last_terminal_anchor),
                frame_cursor.is_some(),
            ),
            InputTarget::Editor => (frame_cursor, frame_cursor.is_some()),
            InputTarget::List => (None, false),
        };
        self.update_caret(anchor, visible);
        Ok(())
    }

    fn set_input_target(&mut self, target: InputTarget) {
        if self.state.input_target == target {
            return;
        }
        self.state.input_target = target;
        self.state.caret_anchor = None;
        self.state.last_terminal_anchor = None;
        if self.state.focused {
            unsafe {
                if self.state.caret_visible {
                    HideCaret(self.hwnd);
                }
            }
            self.state.caret_visible = false;
            cancel_ime(self.hwnd, self.state.cell.1);
        }
    }

    fn update_caret(&mut self, anchor: Option<(u16, u16)>, visible: bool) {
        if !self.state.focused {
            return;
        }
        let (w, h) = self.state.cell;
        unsafe {
            if self.state.caret_anchor != anchor {
                self.state.caret_anchor = anchor;
                if let Some((x, y)) = anchor {
                    let point = POINT {
                        x: i32::from(x) * w,
                        y: i32::from(y) * h,
                    };
                    SetCaretPos(point.x, point.y);
                    set_ime_position(self.hwnd, Some(point), h);
                } else {
                    // A field can disappear without changing the logical pane
                    // (for example, a zero-sized editor during a resize). Cancel
                    // once on that transition so no composition survives at a
                    // stale caret, while avoiding the old per-frame cancellation.
                    cancel_ime(self.hwnd, h);
                }
            }
            if self.state.caret_visible != visible {
                self.state.caret_visible = visible;
                if visible {
                    ShowCaret(self.hwnd);
                } else {
                    HideCaret(self.hwnd);
                }
            }
        }
    }
}

fn set_ime_position(hwnd: HWND, point: Option<POINT>, cell_height: i32) {
    unsafe {
        let context = ImmGetContext(hwnd);
        if context.is_null() {
            return;
        }
        let point = point.unwrap_or(POINT {
            x: -32768,
            y: -32768,
        });
        let composition = COMPOSITIONFORM {
            dwStyle: CFS_POINT,
            ptCurrentPos: point,
            ..Default::default()
        };
        ImmSetCompositionWindow(context, &composition);
        let candidate = CANDIDATEFORM {
            dwStyle: CFS_CANDIDATEPOS,
            ptCurrentPos: POINT {
                x: point.x,
                y: point.y + cell_height,
            },
            ..Default::default()
        };
        ImmSetCandidateWindow(context, &candidate);
        ImmReleaseContext(hwnd, context);
    }
}

fn cancel_ime(hwnd: HWND, cell_height: i32) {
    unsafe {
        let context = ImmGetContext(hwnd);
        if !context.is_null() {
            ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
            ImmReleaseContext(hwnd, context);
        }
    }
    // Keep both IME windows away from the content after cancelling. This is
    // deliberately a one-shot transition operation, never a per-frame call.
    set_ime_position(hwnd, None, cell_height);
}

impl Drop for Window {
    fn drop(&mut self) {
        HOST.set(ptr::null_mut());
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

fn dropped_paths(drop: HDROP) -> String {
    let mut paths = Vec::new();
    unsafe {
        for i in 0..DragQueryFileW(drop, u32::MAX, ptr::null_mut(), 0) {
            let len = DragQueryFileW(drop, i, ptr::null_mut(), 0);
            if len != 0 {
                let mut path = vec![0; len as usize + 1];
                let n = DragQueryFileW(drop, i, path.as_mut_ptr(), len + 1);
                if n != 0 {
                    let path = PathBuf::from(OsString::from_wide(&path[..n as usize]));
                    paths.push(crate::quote_path(&path));
                }
            }
        }
        DragFinish(drop);
    }
    paths.join(" ")
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    fonts: [HFONT; 8],
    old_font: HGDIOBJ,
    pixels: (i32, i32),
    cell: (i32, i32),
}

impl Surface {
    fn paint_rail(&self, rail: crate::app::HorizontalRail, bg: u32, track: Color, thumb: Color) {
        let (w, h) = self.cell;
        let left = i32::from(rail.x) * w;
        let top = i32::from(rail.y) * h;
        let right = left + i32::from(rail.width) * w;
        let (thumb_left, thumb_width, _) = rail.thumb_geometry(w);
        let mid = top + h / 2;
        let fill = |left, top, right, bottom, color| unsafe {
            SetDCBrushColor(self.dc, color);
            FillRect(
                self.dc,
                &RECT {
                    left,
                    top,
                    right,
                    bottom,
                },
                GetStockObject(DC_BRUSH) as HBRUSH,
            );
        };
        fill(left, top, right, top + h, bg);
        fill(left, mid, right, mid + 1, color(track, bg));
        let half = (h / 10).max(1);
        fill(
            thumb_left,
            mid - half,
            thumb_left + thumb_width,
            mid + half + 1,
            color(thumb, bg),
        );
    }

    fn new(hwnd: HWND, pixels: (i32, i32), cell: (i32, i32)) -> Result<Self> {
        unsafe {
            let display = GetDC(hwnd);
            if display.is_null() {
                return Err(io::Error::last_os_error()).context("GetDC");
            }
            let dc = CreateCompatibleDC(display);
            let bitmap = CreateCompatibleBitmap(display, pixels.0, pixels.1);
            ReleaseDC(hwnd, display);
            if dc.is_null() || bitmap.is_null() {
                if !dc.is_null() {
                    DeleteDC(dc);
                }
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                return Err(io::Error::last_os_error()).context("create window back buffer");
            }
            let old_bitmap = SelectObject(dc, bitmap);
            let face = wide("Consolas");
            let fonts = std::array::from_fn(|i| {
                CreateFontW(
                    -(cell.1 * 16 / 19),
                    0,
                    0,
                    0,
                    if i & 1 != 0 { 700 } else { 400 },
                    ((i >> 1) & 1) as u32,
                    ((i >> 2) & 1) as u32,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    FIXED_PITCH.into(),
                    face.as_ptr(),
                )
            });
            let old_font = GetCurrentObject(dc, OBJ_FONT as u32);
            SetBkMode(dc, TRANSPARENT as i32);
            PatBlt(dc, 0, 0, pixels.0, pixels.1, BLACKNESS);
            Ok(Self {
                dc,
                bitmap,
                old_bitmap,
                fonts,
                old_font,
                pixels,
                cell,
            })
        }
    }

    unsafe fn blit(&self, target: HDC, rect: RECT) -> bool {
        BitBlt(
            target,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            self.dc,
            rect.left,
            rect.top,
            SRCCOPY,
        ) != 0
    }

    fn paint_row(&self, y: i32, row: &[Cell], text: &mut Vec<u16>, advance: &mut Vec<i32>) {
        let (w, h) = self.cell;
        let top = y * h;
        // Background runs and text runs are separate so wide glyphs cover both cells.
        let mut x = 0;
        while x < row.len() {
            let bg = colors(&row[x]).1;
            let end = (x + 1..row.len())
                .find(|&i| colors(&row[i]).1 != bg)
                .unwrap_or(row.len());
            let rect = RECT {
                left: x as i32 * w,
                top,
                right: end as i32 * w,
                bottom: top + h,
            };
            unsafe {
                SetDCBrushColor(self.dc, bg);
                FillRect(self.dc, &rect, GetStockObject(DC_BRUSH) as HBRUSH);
            }
            x = end;
        }
        let mut x = 0;
        while x < row.len() {
            let symbol = row[x].symbol();
            if row[x].skip || symbol == " " || symbol.is_empty() {
                x += 1;
                continue;
            }
            let style = text_style(&row[x]);
            let start = x;
            text.clear();
            advance.clear();
            while x < row.len() {
                let Some((unit, columns)) = gdi_run_cell(row[x].symbol()) else {
                    break;
                };
                if row[x].skip
                    || x + columns > row.len()
                    || (columns == 2 && !is_wide_tail(row, x))
                    || text_style(&row[x]) != style
                {
                    break;
                }
                text.push(unit);
                advance.push(w * columns as i32);
                x += columns;
            }
            if text.is_empty() {
                text.extend(symbol.encode_utf16());
                // A wide glyph at a pane edge may have had its continuation
                // replaced by an overlay. Never consume that overlay cell.
                let columns = 1 + usize::from(is_wide_tail(row, x));
                x = (x + columns).min(row.len());
            }
            let rect = RECT {
                left: start as i32 * w,
                top,
                right: x as i32 * w,
                bottom: top + h,
            };
            unsafe {
                let font = self.fonts[style.1];
                SelectObject(self.dc, if font.is_null() { self.old_font } else { font });
                SetTextColor(self.dc, style.0);
                ExtTextOutW(
                    self.dc,
                    rect.left,
                    top,
                    ETO_CLIPPED,
                    &rect,
                    text.as_ptr(),
                    text.len() as u32,
                    if advance.is_empty() {
                        ptr::null()
                    } else {
                        advance.as_ptr()
                    },
                );
            }
        }
    }
}

fn is_wide_tail(row: &[Cell], x: usize) -> bool {
    row.get(x + 1).is_some_and(|next| {
        next.skip
            || (next.symbol() == " " && unicode_width::UnicodeWidthStr::width(row[x].symbol()) == 2)
    })
}

fn gdi_run_cell(symbol: &str) -> Option<(u16, usize)> {
    match symbol.as_bytes() {
        [byte @ 32..=126] => Some((u16::from(*byte), 1)),
        [_, _, _] => {
            let ch = symbol.chars().next()?;
            if ch.len_utf8() == 3 && matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
            {
                Some((ch as u16, 2))
            } else {
                None
            }
        }
        _ => None,
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old_font);
            SelectObject(self.dc, self.old_bitmap);
            for font in self.fonts {
                if !font.is_null() {
                    DeleteObject(font);
                }
            }
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn text_style(cell: &Cell) -> (u32, usize) {
    let flags = cell.modifier;
    let font = usize::from(flags.contains(Modifier::BOLD))
        | (usize::from(flags.contains(Modifier::ITALIC)) << 1)
        | (usize::from(flags.contains(Modifier::UNDERLINED)) << 2);
    (colors(cell).0, font)
}

fn colors(cell: &Cell) -> (u32, u32) {
    let mut fg = color(cell.fg, 0xcccccc);
    let mut bg = color(cell.bg, 0);
    if cell.modifier.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.modifier.contains(Modifier::DIM) {
        fg = (fg & 0xfefefe) >> 1;
    }
    if cell.modifier.contains(Modifier::HIDDEN) {
        fg = bg;
    }
    (fg, bg)
}

fn color(color: Color, default: u32) -> u32 {
    const BASE: [u32; 16] = [
        0x000000, 0x0000cd, 0x00cd00, 0x00cdcd, 0xee0000, 0xcd00cd, 0xcdcd00, 0xe5e5e5, 0x7f7f7f,
        0x0000ff, 0x00ff00, 0x00ffff, 0xff5c5c, 0xff00ff, 0xffff00, 0xffffff,
    ];
    let rgb = |r: u8, g: u8, b: u8| u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16);
    match color {
        Color::Reset => default,
        Color::Rgb(r, g, b) => rgb(r, g, b),
        Color::Indexed(i @ 0..=15) => BASE[i as usize],
        Color::Indexed(i @ 16..=231) => {
            let i = i - 16;
            let level = |n| if n == 0 { 0 } else { 55 + n * 40 };
            rgb(level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        Color::Indexed(i) => {
            let g = 8 + (i - 232) * 10;
            rgb(g, g, g)
        }
        Color::Black => BASE[0],
        Color::Red => BASE[1],
        Color::Green => BASE[2],
        Color::Yellow => BASE[3],
        Color::Blue => BASE[4],
        Color::Magenta => BASE[5],
        Color::Cyan => BASE[6],
        Color::Gray => BASE[7],
        Color::DarkGray => BASE[8],
        Color::LightRed => BASE[9],
        Color::LightGreen => BASE[10],
        Color::LightYellow => BASE[11],
        Color::LightBlue => BASE[12],
        Color::LightMagenta => BASE[13],
        Color::LightCyan => BASE[14],
        Color::White => BASE[15],
    }
}

fn modifiers() -> KeyModifiers {
    let pressed = |key| unsafe { GetKeyState(key as i32) < 0 };
    let mut modifiers = KeyModifiers::NONE;
    modifiers.set(KeyModifiers::SHIFT, pressed(VK_SHIFT));
    modifiers.set(KeyModifiers::CONTROL, pressed(VK_CONTROL));
    modifiers.set(KeyModifiers::ALT, pressed(VK_MENU));
    modifiers
}

fn virtual_key(key: u16, modifiers: KeyModifiers) -> Option<KeyCode> {
    Some(match key {
        VK_BACK => KeyCode::Backspace,
        VK_TAB if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        VK_TAB => KeyCode::Tab,
        VK_RETURN => KeyCode::Enter,
        VK_ESCAPE => KeyCode::Esc,
        VK_LEFT => KeyCode::Left,
        VK_RIGHT => KeyCode::Right,
        VK_UP => KeyCode::Up,
        VK_DOWN => KeyCode::Down,
        VK_HOME => KeyCode::Home,
        VK_END => KeyCode::End,
        VK_PRIOR => KeyCode::PageUp,
        VK_NEXT => KeyCode::PageDown,
        VK_INSERT => KeyCode::Insert,
        VK_DELETE => KeyCode::Delete,
        VK_F1..=VK_F24 => KeyCode::F((key - VK_F1 + 1) as u8),
        65..=90 if modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            KeyCode::Char(char::from(key as u8).to_ascii_lowercase())
        }
        _ => return None,
    })
}

fn mouse_event(state: &mut State, hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mut point = POINT {
        x: lp as i16 as i32,
        y: (lp >> 16) as i16 as i32,
    };
    let button = match message {
        WM_LBUTTONDOWN | WM_LBUTTONUP => Some(MouseButton::Left),
        WM_RBUTTONDOWN | WM_RBUTTONUP => Some(MouseButton::Right),
        WM_MBUTTONDOWN | WM_MBUTTONUP => Some(MouseButton::Middle),
        _ => None,
    };
    let mut wheel_delta = None;
    let kind = match message {
        WM_MOUSEWHEEL => {
            unsafe {
                ScreenToClient(hwnd, &mut point);
            }
            let delta = (wp >> 16) as i16 as i32;
            if delta == 0 {
                return 0;
            }
            wheel_delta = Some(delta);
            if delta > 0 {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            }
        }
        WM_MOUSEMOVE => state
            .mouse
            .map_or(MouseEventKind::Moved, MouseEventKind::Drag),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let button = button.expect("mouse down");
            state.mouse = Some(button);
            // Capturing preserves a selection drag outside the client area.
            MouseEventKind::Down(button)
        }
        _ => {
            state.mouse = None;
            MouseEventKind::Up(button.expect("mouse up"))
        }
    };
    let size = state.size();
    let event = Event::Mouse(MouseEvent {
        kind,
        column: (point.x / state.cell.0).clamp(0, i32::from(size.width) - 1) as u16,
        row: (point.y / state.cell.1).clamp(0, i32::from(size.height) - 1) as u16,
        modifiers: modifiers(),
    });
    state.events.push_back(crate::FrontendInput {
        event,
        wheel_delta,
        pointer_x: Some((point.x, state.cell.0)),
    });
    unsafe {
        match kind {
            MouseEventKind::Down(_) => {
                SetCapture(hwnd);
            }
            MouseEventKind::Up(_) => {
                ReleaseCapture();
            }
            _ => {}
        }
    }
    0
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if raw.is_null() {
        return DefWindowProcW(hwnd, message, wp, lp);
    }
    // Win32 messages are dispatched on the UI thread. Calls that may dispatch another
    // message must happen after the last access through this borrow.
    let state = &mut *raw;
    match message {
        WM_CLOSE => {
            state.closed = true;
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wp, lp)
        }
        WM_SIZE => {
            if wp != SIZE_MINIMIZED as usize {
                state.changed_size(hwnd);
            }
            0
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let r = paint.rcPaint;
            if let Some(surface) = &state.surface {
                surface.blit(dc, r);
            } else {
                PatBlt(
                    dc,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    BLACKNESS,
                );
            }
            EndPaint(hwnd, &paint);
            0
        }
        WM_SETFOCUS => {
            state.focused = true;
            state.caret_anchor = None;
            state.caret_visible = false;
            // The host HWND can regain focus while the logical pane is still
            // the non-editable list. Cancel any composition left by the
            // previous foreground window before the next IME message arrives.
            cancel_ime(hwnd, state.cell.1);
            state.events.push_back(Event::FocusGained.into());
            CreateCaret(hwnd, ptr::null_mut(), 2, state.cell.1);
            0
        }
        WM_KILLFOCUS => {
            state.focused = false;
            state.caret_visible = false;
            state.caret_anchor = None;
            state.input_target = InputTarget::List;
            state.last_terminal_anchor = None;
            state.high_surrogate = None;
            cancel_ime(hwnd, state.cell.1);
            state.events.push_back(Event::FocusLost.into());
            DestroyCaret();
            0
        }
        WM_IME_STARTCOMPOSITION | WM_INPUTLANGCHANGE => {
            if state.input_target == InputTarget::List {
                let result = DefWindowProcW(hwnd, message, wp, lp);
                // Perch's list is not an input field. If Windows starts a
                // composition there (for example after an input-language
                // switch), immediately cancel it rather than letting the
                // candidate window land at the previous terminal caret.
                cancel_ime(hwnd, state.cell.1);
                result
            } else {
                if let Some((x, y)) = state.caret_anchor.or(state.last_terminal_anchor) {
                    set_ime_position(
                        hwnd,
                        Some(POINT {
                            x: x as i32 * state.cell.0,
                            y: y as i32 * state.cell.1,
                        }),
                        state.cell.1,
                    );
                }
                // Prime the composition/candidate windows before the default
                // handler can make them visible; this prevents one frame at
                // the previous pane's caret when the input language changes.
                DefWindowProcW(hwnd, message, wp, lp)
            }
        }
        WM_CAPTURECHANGED => {
            if state.mouse.take().is_some() {
                state.events.push_back(Event::FocusLost.into());
            }
            0
        }
        WM_DROPFILES => {
            let paths = dropped_paths(wp as HDROP);
            if !paths.is_empty() {
                state.events.push_back(Event::Paste(paths).into());
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let mods = modifiers();
            // AltGr generates a printable character through WM_CHAR.
            if GetKeyState(VK_RMENU as i32) >= 0 || !mods.contains(KeyModifiers::CONTROL) {
                if let Some(code) = virtual_key(wp as u16, mods) {
                    if message != WM_SYSKEYDOWN || wp as u16 != VK_F4 {
                        state
                            .events
                            .push_back(Event::Key(KeyEvent::new(code, mods)).into());
                        return 0;
                    }
                }
            }
            DefWindowProcW(hwnd, message, wp, lp)
        }
        WM_CHAR | WM_SYSCHAR => {
            let unit = wp as u16;
            // Special keys and Ctrl shortcuts already arrived as virtual keys.
            if unit < 32 || unit == 127 || message == WM_SYSCHAR {
                return 0;
            }
            if (0xd800..=0xdbff).contains(&unit) {
                state.high_surrogate = Some(unit);
                return 0;
            }
            let ch = if (0xdc00..=0xdfff).contains(&unit) {
                state.high_surrogate.take().and_then(|high| {
                    char::from_u32(
                        0x10000 + ((u32::from(high) - 0xd800) << 10) + u32::from(unit) - 0xdc00,
                    )
                })
            } else {
                state.high_surrogate = None;
                char::from_u32(u32::from(unit))
            };
            if let Some(ch) = ch {
                let mods = modifiers() & KeyModifiers::SHIFT;
                state
                    .events
                    .push_back(Event::Key(KeyEvent::new(KeyCode::Char(ch), mods)).into());
            }
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_MOUSEMOVE | WM_MOUSEWHEEL => mouse_event(state, hwnd, message, wp, lp),
        _ => DefWindowProcW(hwnd, message, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_session() -> App {
        let mut app = App::new(crate::config::Config::default(), None);
        app.sessions.push(crate::session::Session::new(
            7,
            crate::session::SessionSpec {
                shell: crate::session::ShellKind::Cmd,
                command: String::new(),
                cwd: ".".into(),
            },
            None,
        ));
        app
    }

    #[test]
    fn input_target_tracks_logical_pane_focus() {
        let mut app = app_with_session();
        assert_eq!(input_target(&app), InputTarget::List);

        app.focus = Focus::Terminal;
        assert_eq!(input_target(&app), InputTarget::Terminal(7));

        app.focus = Focus::NewSession;
        assert_eq!(input_target(&app), InputTarget::Editor);

        app.focus = Focus::Terminal;
        app.show_stats = true;
        assert_eq!(input_target(&app), InputTarget::List);
    }

    #[test]
    fn repaint_erases_old_pixels_and_keeps_border_next_to_wide_text() {
        let surface = Surface::new(ptr::null_mut(), (27, 19), (9, 19)).unwrap();
        let mut text = Vec::new();
        let mut advance = Vec::new();
        let mut row = [Cell::default(), Cell::default(), Cell::default()];
        for cell in &mut row {
            cell.set_bg(Color::Red).set_symbol("X");
        }
        surface.paint_row(0, &row, &mut text, &mut advance);
        for cell in &mut row {
            cell.reset();
        }
        row[0].set_symbol("中");
        row[1].set_symbol("┃").set_fg(Color::Cyan);
        assert!(!is_wide_tail(&row, 0));
        surface.paint_row(0, &row, &mut text, &mut advance);
        let black = colors(&row[2]).1;
        for y in 0..19 {
            for x in 18..27 {
                assert_eq!(unsafe { GetPixel(surface.dc, x, y) }, black);
            }
        }
        assert!((0..19).any(|y| (9..18).any(|x| unsafe { GetPixel(surface.dc, x, y) } != black)));
    }

    #[test]
    fn native_rail_repaints_each_pixel_of_thumb_travel() {
        let surface = Surface::new(ptr::null_mut(), (180, 19), (9, 19)).unwrap();
        let mut rail = crate::app::HorizontalRail {
            x: 0,
            y: 0,
            width: 20,
            thumb_width: 5,
            max_offset: 135,
            offset: 0,
        };
        let cyan = color(Color::Cyan, 0);
        for offset in 0..=135 {
            rail.offset = offset;
            surface.paint_rail(rail, 0, Color::DarkGray, Color::Cyan);
            assert_eq!(unsafe { GetPixel(surface.dc, offset as i32, 8) }, cyan);
            if offset > 0 {
                assert_eq!(unsafe { GetPixel(surface.dc, offset as i32 - 1, 8) }, 0);
            }
        }
    }
}
