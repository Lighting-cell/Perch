use std::collections::{HashMap, HashSet};
use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FlashWindowEx, GetForegroundWindow, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow,
    SystemParametersInfoW, FLASHWINFO, FLASHW_ALL, FLASHW_TIMERNOFG, SPI_GETWHEELSCROLLLINES,
    SW_RESTORE,
};

pub fn wheel_scroll_lines() -> u32 {
    let mut lines: u32 = 3;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            &mut lines as *mut u32 as *mut _,
            0,
        )
    };
    if ok == 0 || lines == 0 || lines > 50 {
        3
    } else {
        lines
    }
}

pub fn flash_host_window() -> bool {
    let Some(hwnd) = host_window() else {
        return false;
    };
    let flash = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 5,
        dwTimeout: 0,
    };
    unsafe {
        FlashWindowEx(&flash);
    }
    true
}

pub fn activate_host_window() -> bool {
    let Some(hwnd) = host_window() else {
        return false;
    };
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd) != 0 {
            return true;
        }

        let foreground = GetForegroundWindow();
        if !foreground.is_null() {
            let foreground_thread = GetWindowThreadProcessId(foreground, std::ptr::null_mut());
            let current_thread = GetCurrentThreadId();
            if foreground_thread != 0
                && foreground_thread != current_thread
                && AttachThreadInput(current_thread, foreground_thread, 1) != 0
            {
                let activated = SetForegroundWindow(hwnd) != 0;
                AttachThreadInput(current_thread, foreground_thread, 0);
                if activated {
                    return true;
                }
            }
        }

        let flash = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
            uCount: 3,
            dwTimeout: 0,
        };
        FlashWindowEx(&flash);
    }
    false
}

/// 查找承载当前 Perch 的可见宿主窗口。
/// 从右键菜单 / 快捷方式启动时父进程可能已退出，不能只依赖进程祖先。
fn host_window() -> Option<HWND> {
    if let Some(hwnd) = crate::win32_window::host_window() {
        return Some(hwnd);
    }
    if let Some(pid) = terminal_ancestor_pid(std::process::id()) {
        if let Some(hwnd) = find_window_for_pids(&HashSet::from([pid])) {
            return Some(hwnd);
        }
    }
    let console = unsafe { GetConsoleWindow() };
    if !console.is_null() && unsafe { IsWindowVisible(console) } != 0 {
        return Some(console);
    }
    let processes = process_table();
    let terminal_pids: HashSet<u32> = processes
        .iter()
        .filter(|(_, (_, name))| name.to_ascii_lowercase().contains("windowsterminal"))
        .map(|(pid, _)| *pid)
        .collect();
    if terminal_pids.is_empty() {
        return None;
    }
    find_window_for_pids(&terminal_pids)
}

fn terminal_ancestor_pid(start: u32) -> Option<u32> {
    let processes = process_table();
    let mut pid = start;
    for _ in 0..12 {
        let (parent, name) = processes.get(&pid)?;
        let lower = name.to_ascii_lowercase();
        if lower.contains("windowsterminal") {
            return Some(pid);
        }
        if *parent == 0 || *parent == pid {
            break;
        }
        pid = *parent;
    }
    None
}

fn process_table() -> HashMap<u32, (u32, String)> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() {
        return HashMap::new();
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut result = HashMap::new();
    if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
        loop {
            let name = String::from_utf16_lossy(
                &entry.szExeFile[..entry
                    .szExeFile
                    .iter()
                    .position(|value| *value == 0)
                    .unwrap_or(entry.szExeFile.len())],
            );
            result.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
            if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }
    unsafe {
        CloseHandle(snapshot);
    }
    result
}

struct EnumContext {
    pids: HashSet<u32>,
    best: HWND,
    best_area: i64,
    best_is_perch: bool,
}

fn find_window_for_pids(pids: &HashSet<u32>) -> Option<HWND> {
    let mut context = EnumContext {
        pids: pids.clone(),
        best: std::ptr::null_mut(),
        best_area: 0,
        best_is_perch: false,
    };
    unsafe {
        EnumWindows(
            Some(enum_window),
            &mut context as *mut EnumContext as LPARAM,
        );
    }
    if context.best.is_null() {
        None
    } else {
        Some(context.best)
    }
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let context = &mut *(lparam as *mut EnumContext);
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if !context.pids.contains(&pid) {
        return 1;
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    let area = (rect.right - rect.left) as i64 * (rect.bottom - rect.top) as i64;
    if area <= 0 {
        return 1;
    }
    let is_perch = window_title(hwnd).to_ascii_lowercase().contains("perch");
    let better = if context.best.is_null() {
        true
    } else if is_perch != context.best_is_perch {
        is_perch
    } else {
        area > context.best_area
    };
    if better {
        context.best = hwnd;
        context.best_area = area;
        context.best_is_perch = is_perch;
    }
    1
}

fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0u16; 512];
    let length = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if length <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..length as usize])
}
