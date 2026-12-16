use std::path::PathBuf;
use std::process::Command;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Shell::DragQueryFileW;

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

pub fn set_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let owner = crate::win32_window::host_window()
            .unwrap_or_else(|| windows_sys::Win32::System::Console::GetConsoleWindow());
        if OpenClipboard(owner) == 0 {
            return false;
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return false;
        }
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            CloseClipboard();
            return false;
        }
        let target = GlobalLock(handle) as *mut u16;
        if target.is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
        GlobalUnlock(handle);
        if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
            GlobalFree(handle);
            CloseClipboard();
            return false;
        }
        CloseClipboard();
        true
    }
}

pub fn get_text() -> Option<String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            CloseClipboard();
            return None;
        }
        let pointer = GlobalLock(handle) as *const u16;
        if pointer.is_null() {
            CloseClipboard();
            return None;
        }
        let mut len = 0;
        while *pointer.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(pointer, len));
        GlobalUnlock(handle);
        CloseClipboard();
        Some(text)
    }
}

pub fn file_paths() -> Vec<PathBuf> {
    let mut result = Vec::new();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return result;
        }
        let handle = GetClipboardData(CF_HDROP);
        if handle.is_null() {
            CloseClipboard();
            return result;
        }
        let hdrop = handle as windows_sys::Win32::UI::Shell::HDROP;
        let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
        for index in 0..count {
            let len = DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0) as usize;
            if len == 0 {
                continue;
            }
            let mut buffer = vec![0u16; len + 1];
            let copied = DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), len as u32 + 1);
            if copied > 0 {
                buffer.truncate(copied as usize);
                result.push(PathBuf::from(String::from_utf16_lossy(&buffer)));
            }
        }
        CloseClipboard();
    }
    result
}

pub fn image_to_png() -> Option<PathBuf> {
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($img) {
    $dir = Join-Path $env:TEMP 'Perch'
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $path = Join-Path $dir ('clipboard-' + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() + '.png')
    $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    Write-Output $path
}
"#;
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Sta", "-Command", SCRIPT])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        return None;
    }
    let path = PathBuf::from(path);
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}
