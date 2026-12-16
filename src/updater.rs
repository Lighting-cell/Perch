use crate::quota::http_get_json;
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub url: Option<String>,
}

pub fn spawn_checker(url: String, current: &str) -> Receiver<Option<UpdateInfo>> {
    let (tx, rx) = channel();
    let current = current.to_string();
    let _ = thread::Builder::new()
        .name("perch-update".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            loop {
                let info = check_once(&url, &current);
                if tx.send(info).is_err() {
                    break;
                }
                // 进程退出会直接结束该后台线程。
                thread::sleep(Duration::from_secs(6 * 3600));
            }
        });
    rx
}

fn check_once(url: &str, current: &str) -> Option<UpdateInfo> {
    let value = http_get_json(url, None).ok()?;
    let remote = value
        .get("tag_name")
        .or_else(|| value.get("version"))
        .or_else(|| value.get("latest_version"))
        .and_then(|value| value.as_str())?;
    let remote = remote.trim().trim_start_matches('v');
    if !is_newer(remote, current.trim_start_matches('v')) {
        return None;
    }
    Some(UpdateInfo {
        version: remote.to_string(),
        url: value
            .get("html_url")
            .or_else(|| value.get("url"))
            .and_then(|value| value.as_str())
            .map(str::to_string),
    })
}

fn is_newer(remote: &str, current: &str) -> bool {
    fn parts(value: &str) -> Vec<u64> {
        value
            .trim_start_matches('v')
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(|character| character.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect()
    }
    let remote = parts(remote);
    let current = parts(current);
    for index in 0..remote.len().max(current.len()) {
        let left = remote.get(index).copied().unwrap_or(0);
        let right = current.get(index).copied().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.6.0", "0.5.9"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("0.5.9", "0.5.9"));
        assert!(!is_newer("0.5.8", "0.5.9"));
    }
}
