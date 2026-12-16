use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const ATTACH_TAIL_BYTES: u64 = 256 * 1024;
const READ_LIMIT_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TranscriptWatch {
    pub path: PathBuf,
    pub offset: u64,
    pub partial: Vec<u8>,
    pub last_modified: SystemTime,
    pub file_identity: Option<(u64, u64)>,
    pub prefix_tail: Vec<u8>,
    pub quota_owner: Option<(String, Option<String>)>,
}

fn file_identity(file: &File) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return None;
        }
        let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
        Some((info.dwVolumeSerialNumber as u64, index))
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        None
    }
}

impl TranscriptWatch {
    pub fn attach(path: PathBuf) -> std::io::Result<(Self, Vec<String>)> {
        let mut file = File::open(&path)?;
        let metadata = file.metadata()?;
        let len = metadata.len();
        let last_modified = metadata.modified().unwrap_or_else(|_| SystemTime::now());
        let start = len.saturating_sub(ATTACH_TAIL_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;

        let last_newline = tail.iter().rposition(|byte| *byte == b'\n');
        let (complete, offset) = match last_newline {
            Some(index) => (&tail[..=index], start + index as u64 + 1),
            None => (&tail[..0], start),
        };
        let lines = split_lines(complete);
        let window = offset.min(256) as usize;
        let mut prefix_tail = vec![0u8; window];
        if window > 0 {
            file.seek(SeekFrom::Start(offset - window as u64))?;
            file.read_exact(&mut prefix_tail)?;
        }
        Ok((
            Self {
                path,
                offset,
                partial: Vec::new(),
                last_modified,
                file_identity: file_identity(&file),
                prefix_tail,
                quota_owner: None,
            },
            lines,
        ))
    }

    pub fn read_new_lines(&mut self) -> std::io::Result<Vec<String>> {
        let mut file = File::open(&self.path)?;
        let metadata = file.metadata()?;
        let len = metadata.len();
        self.last_modified = metadata.modified().unwrap_or_else(|_| SystemTime::now());
        let identity = file_identity(&file);
        let replaced = match (self.file_identity, identity) {
            (Some(previous), Some(current)) => previous != current,
            _ => false,
        };
        if identity.is_some() {
            self.file_identity = identity;
        }

        let mut reset = replaced || len < self.offset;
        if !reset && self.offset > 0 && !self.prefix_tail.is_empty() {
            let window = self.prefix_tail.len() as u64;
            if self.offset >= window {
                let mut current = vec![0u8; window as usize];
                file.seek(SeekFrom::Start(self.offset - window))?;
                if file.read_exact(&mut current).is_ok() && current != self.prefix_tail {
                    reset = true;
                }
            } else {
                reset = true;
            }
        }
        if reset {
            self.offset = 0;
            self.partial.clear();
            self.prefix_tail.clear();
        }
        if len == self.offset {
            return Ok(Vec::new());
        }

        file.seek(SeekFrom::Start(self.offset))?;
        let to_read = (len - self.offset).min(READ_LIMIT_BYTES);
        let mut chunk = Vec::with_capacity(to_read as usize);
        file.take(to_read).read_to_end(&mut chunk)?;
        self.offset += chunk.len() as u64;
        let mut tail = std::mem::take(&mut self.prefix_tail);
        tail.extend_from_slice(&chunk);
        if tail.len() > 256 {
            let overflow = tail.len() - 256;
            tail.drain(..overflow);
        }
        self.prefix_tail = tail;
        self.partial.extend_from_slice(&chunk);

        let Some(last_newline) = self.partial.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        let complete: Vec<u8> = self.partial.drain(..=last_newline).collect();
        Ok(split_lines(&complete))
    }
}

fn split_lines(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect()
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from)
}

#[cfg(test)]
pub fn newest_jsonl(root: &Path, since: SystemTime, max_depth: usize) -> Option<PathBuf> {
    recent_jsonl(root, since, max_depth).into_iter().next()
}

pub fn recent_jsonl(root: &Path, since: SystemTime, max_depth: usize) -> Vec<PathBuf> {
    let since = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);
    let mut found = Vec::new();
    visit(root, since, max_depth, &mut found);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.into_iter().map(|(_, path)| path).collect()
}

fn visit(dir: &Path, since: SystemTime, depth: usize, found: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                visit(&path, since, depth - 1, found);
            }
            continue;
        }
        if path
            .components()
            .any(|component| component.as_os_str() == "subagents")
        {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < since {
            continue;
        }
        found.push((modified, path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tails_partial_lines_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, b"{\"a\":1}\n{\"b\":").unwrap();

        let (mut watch, initial) = TranscriptWatch::attach(path.clone()).unwrap();
        assert_eq!(initial, vec!["{\"a\":1}"]);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"2}\n").unwrap();
        file.flush().unwrap();
        drop(file);

        let lines = watch.read_new_lines().unwrap();
        assert_eq!(lines, vec!["{\"b\":2}"]);
    }

    #[test]
    fn finds_only_recent_jsonl_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        let new = dir.path().join("new.jsonl");
        std::fs::write(&old, b"{}\n").unwrap();
        std::fs::write(&new, b"{}\n").unwrap();
        let now = SystemTime::now();
        let path = newest_jsonl(dir.path(), now, 1).unwrap();
        assert!(path == new || path == old);
        assert!(newest_jsonl(dir.path(), now + Duration::from_secs(3600), 1).is_none());
    }

    #[test]
    fn revisit_equal_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.jsonl");
        std::fs::write(&path, b"old\n").unwrap();
        let (mut w, _) = TranscriptWatch::attach(path.clone()).unwrap();
        std::fs::rename(&path, dir.path().join("prev.jsonl")).unwrap();
        std::fs::write(&path, b"new\n").unwrap();
        assert_eq!(w.read_new_lines().unwrap(), vec!["new"]);
    }
}
