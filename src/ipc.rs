#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

const REQUEST_TTL: Duration = Duration::from_secs(60);

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub enum Instance {
    Primary(InstanceGuard),
    Secondary,
}

pub fn acquire_instance() -> Instance {
    let Some(name) = mutex_name() else {
        return Instance::Primary(InstanceGuard(std::ptr::null_mut()));
    };
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return Instance::Primary(InstanceGuard(handle));
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        unsafe {
            CloseHandle(handle);
        }
        Instance::Secondary
    } else {
        Instance::Primary(InstanceGuard(handle))
    }
}

pub fn instance_running() -> bool {
    let Some(name) = mutex_name() else {
        return false;
    };
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return false;
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    unsafe {
        CloseHandle(handle);
    }
    already_exists
}

pub fn open_request(cwd: &Path) -> std::io::Result<()> {
    let Some(dir) = request_dir() else {
        return Ok(());
    };
    fs::create_dir_all(&dir)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!("{stamp}-{}.req", std::process::id());
    let target = dir.join(name);
    let temp = target.with_extension("tmp");
    fs::write(&temp, cwd.to_string_lossy().as_bytes())?;
    fs::rename(temp, target)?;
    Ok(())
}

pub fn drain_requests() -> Vec<PathBuf> {
    let Some(dir) = request_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut files: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("req"))
        .collect();
    files.sort();

    let mut requests = Vec::new();
    for path in files {
        let valid_age = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age <= REQUEST_TTL);
        let content = fs::read_to_string(&path).ok();
        let _ = fs::remove_file(&path);
        if !valid_age {
            continue;
        }
        let Some(content) = content else {
            continue;
        };
        let cwd = PathBuf::from(content.trim());
        if cwd.is_dir() {
            requests.push(cwd);
        }
    }
    requests
}

fn request_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Perch").join("requests"))
}

fn mutex_name() -> Option<Vec<u16>> {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "default".to_string());
    let user: String = user
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .collect();
    let name = format!("Local\\Perch-{user}");
    Some(name.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_name_is_local_and_terminated() {
        let name = mutex_name().unwrap();
        assert_eq!(name.last(), Some(&0));
        let text = String::from_utf16_lossy(&name[..name.len() - 1]);
        assert!(text.starts_with("Local\\Perch-"));
    }
}
