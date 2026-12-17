pub mod claude;
pub mod codex;
pub mod kimi;
pub mod mcode;
pub mod qoder;

use super::transcript::TranscriptWatch;
use super::SessionUpdate;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct ProbeAttach {
    pub watch: TranscriptWatch,
    pub update: Option<SessionUpdate>,
}

pub(super) fn attach_file<F>(path: std::path::PathBuf, build: F) -> Option<ProbeAttach>
where
    F: FnOnce(&[String]) -> Option<SessionUpdate>,
{
    let (watch, lines) = TranscriptWatch::attach(path).ok()?;
    let update = build(&lines);
    Some(ProbeAttach { watch, update })
}

pub(super) const LATEST_SCAN_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn tail_lines(path: &std::path::Path, max_bytes: u64) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return Vec::new();
    };
    let start = len.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&data)
        .lines()
        .map(str::to_string)
        .collect()
}

pub(super) fn read_header_lines(path: &std::path::Path, max_bytes: u64) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    let mut reader = file.take(max_bytes);
    if reader.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_string)
        .collect()
}

pub(super) fn one_line(text: &str, max_chars: usize) -> String {
    let compact = one_line_full(text);
    let trimmed = compact.trim();
    let mut result: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        result.push('…');
    }
    result
}

/// Flatten a transcript value without truncating its command or path. Tool
/// history wraps this value in the statistics panel, so truncating it here
/// would permanently discard part of the recorded tool call.
pub(super) fn one_line_full(text: &str) -> String {
    let mut compact = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space && !compact.is_empty() {
                compact.push(' ');
                last_space = true;
            }
            continue;
        }
        compact.push(ch);
        last_space = false;
    }
    compact.trim().to_string()
}

pub(super) fn encoded_project_dir(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .trim_end_matches(['\\', '/'])
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .collect()
}

pub(super) fn matching_project_dirs(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let encoded = encoded_project_dir(cwd);
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().eq_ignore_ascii_case(&encoded))
                .unwrap_or(false)
        })
        .collect()
}

pub(super) fn recent_in_project_dirs(
    dirs: &[PathBuf],
    since: SystemTime,
    depth: usize,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in dirs {
        for path in crate::agents::transcript::recent_jsonl(dir, since, depth) {
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            found.push((modified, path));
        }
    }
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let mut seen = std::collections::HashSet::new();
    found
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_qoder_claude_project_directories() {
        assert_eq!(
            encoded_project_dir(Path::new(r"D:\demo\projects\Perch")),
            "D--demo-projects-Perch"
        );
        assert_eq!(
            encoded_project_dir(Path::new(r"D:\demo\项目")),
            "D--demo---"
        );
        assert_eq!(
            encoded_project_dir(Path::new(r"\\?\D:\demo\projects\Perch")),
            "D--demo-projects-Perch"
        );
        assert_eq!(
            encoded_project_dir(Path::new(r"D:\demo\projects\Perch\")),
            "D--demo-projects-Perch"
        );
    }
}
