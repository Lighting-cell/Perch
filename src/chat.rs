use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PRELOAD_BUDGET: u64 = 2 * 1024 * 1024;

fn chat_root() -> Option<PathBuf> {
    if cfg!(test) || std::env::var_os("PERCH_DISABLE_CHAT").is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("chat"))
}

fn archive_dir_in(root: &Path, archive_id: u32) -> PathBuf {
    root.join(format!("Session_{archive_id}"))
}

fn segment_dir_in(root: &Path, archive_id: u32, segment: u32) -> PathBuf {
    archive_dir_in(root, archive_id).join(format!("session{segment}"))
}

fn max_archive_id_in(root: &Path) -> u32 {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("Session_")
                .and_then(|value| value.parse::<u32>().ok())
        })
        .max()
        .unwrap_or(0)
}

fn max_segment_in(root: &Path, archive_id: u32) -> u32 {
    let dir = archive_dir_in(root, archive_id);
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("session")
                .and_then(|value| value.parse::<u32>().ok())
        })
        .max()
        .unwrap_or(0)
}

pub fn allocate_archive_id_above(min_id: u32) -> Option<u32> {
    let root = chat_root()?;
    fs::create_dir_all(&root).ok()?;
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let mut id = max_archive_id_in(&root)
        .max(min_id)
        .max(seed)
        .checked_add(1)?;
    loop {
        let dir = archive_dir_in(&root, id);
        match fs::create_dir(&dir) {
            Ok(()) => return Some(id),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                id = id.checked_add(1)?;
            }
            Err(_) => return None,
        }
    }
}

pub fn allocate_archive_id() -> Option<u32> {
    allocate_archive_id_above(0)
}

pub fn archive_exists(archive_id: u32) -> bool {
    chat_root()
        .map(|root| archive_dir_in(&root, archive_id).is_dir())
        .unwrap_or(false)
}

pub struct ChatSink {
    root: PathBuf,
    archive_id: u32,
    segment: u32,
    file: Option<File>,
}

impl ChatSink {
    pub fn open(archive_id: u32, restore: bool) -> Option<Self> {
        let root = chat_root()?;
        Self::open_archive_at(&root, archive_id, restore)
    }

    fn open_archive_at(root: &Path, archive_id: u32, restore: bool) -> Option<Self> {
        let dir = archive_dir_in(root, archive_id);
        fs::create_dir_all(&dir).ok()?;
        let max = max_segment_in(root, archive_id);
        let segment = if restore {
            max.max(1)
        } else if max > 0 {
            max + 1
        } else {
            1
        };
        let mut sink = Self {
            root: root.to_path_buf(),
            archive_id,
            segment,
            file: None,
        };
        sink.open_current();
        Some(sink)
    }

    #[cfg(test)]
    fn open_at(root: &Path, session_id: u32, restore: bool) -> Option<Self> {
        let binding = root.join(format!(".binding-{session_id}"));
        if restore {
            if let Ok(raw) = fs::read_to_string(&binding) {
                if let Ok(archive_id) = raw.trim().parse::<u32>() {
                    return Self::open_archive_at(root, archive_id, true);
                }
            }
        }
        let archive_id = max_archive_id_in(root) + 1;
        let _ = fs::write(&binding, archive_id.to_string());
        Self::open_archive_at(root, archive_id, false)
    }

    fn open_current(&mut self) {
        let dir = segment_dir_in(&self.root, self.archive_id, self.segment);
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("output.log");
        self.file = OpenOptions::new().create(true).append(true).open(path).ok();
    }

    pub fn rotate(&mut self) {
        self.segment += 1;
        self.open_current();
    }

    pub fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.write_all(bytes)?;
        } else {
            return Err(std::io::Error::other("archive file is not open"));
        }
        Ok(())
    }
}

fn preload_archive_at(root: &Path, archive_id: u32) -> Vec<u8> {
    let max = max_segment_in(root, archive_id);
    if max == 0 {
        return Vec::new();
    }
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut remaining = PRELOAD_BUDGET;
    for segment in (1..=max).rev() {
        if remaining == 0 {
            break;
        }
        let dir = segment_dir_in(root, archive_id, segment);
        let path = dir.join("output.log");
        let Ok(mut file) = File::open(path) else {
            continue;
        };
        let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
            continue;
        };
        let take = len.min(remaining);
        if take == 0 {
            continue;
        }
        if file.seek(SeekFrom::Start(len - take)).is_err() {
            continue;
        }
        let mut data = Vec::with_capacity(take as usize);
        let mut limited = (&mut file).take(take);
        if limited.read_to_end(&mut data).is_err() {
            continue;
        }
        remaining = remaining.saturating_sub(data.len() as u64);
        chunks.push(data);
    }
    chunks.reverse();
    let mut data = Vec::new();
    for chunk in chunks {
        data.extend_from_slice(&chunk);
        if !data.ends_with(b"\r\n") && !data.ends_with(b"\n") {
            data.extend_from_slice(b"\r\n");
        }
    }
    data
}

pub fn preload_raw_bytes(archive_id: u32) -> Vec<u8> {
    let Some(root) = chat_root() else {
        return Vec::new();
    };
    preload_archive_at(&root, archive_id)
}

#[allow(dead_code)]
pub fn preload_bytes(archive_id: u32) -> Vec<u8> {
    let raw = preload_raw_bytes(archive_id);
    if raw.is_empty() {
        return Vec::new();
    }
    let Ok(rows) = std::num::NonZeroU16::try_from(24u16) else {
        return Vec::new();
    };
    let Ok(cols) = std::num::NonZeroU16::try_from(80u16) else {
        return Vec::new();
    };
    let mut parser = crate::vt::Parser::new(rows, cols, 10_000);
    parser.process(&raw);
    parser.screen().readable_history_text().into_bytes()
}

#[cfg(test)]
fn preload_at(root: &Path, session_id: u32) -> Vec<u8> {
    let binding = root.join(format!(".binding-{session_id}"));
    let archive_id = fs::read_to_string(&binding)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(session_id);
    preload_archive_at(root, archive_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_all_segments_and_reloads_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = ChatSink::open_at(dir.path(), 7, false).unwrap();
        sink.write(b"first\r\n").unwrap();
        sink.rotate();
        sink.write(b"second").unwrap();
        drop(sink);
        assert_eq!(preload_at(dir.path(), 7), b"first\r\nsecond\r\n");
        let mut resumed = ChatSink::open_at(dir.path(), 7, true).unwrap();
        resumed.write(b"third").unwrap();
        assert_eq!(preload_at(dir.path(), 7), b"first\r\nsecondthird\r\n");
        let mut fresh = ChatSink::open_at(dir.path(), 7, false).unwrap();
        fresh.write(b"next").unwrap();
        assert_eq!(preload_at(dir.path(), 7), b"next\r\n");
    }

    #[test]
    fn audit_fresh() {
        let t = tempfile::tempdir().unwrap();
        for marker in [b"projectA", b"projectB"] {
            ChatSink::open_at(t.path(), 1, false)
                .unwrap()
                .write(marker)
                .unwrap();
        }
        assert_eq!(
            String::from_utf8(preload_at(t.path(), 1)).unwrap(),
            "projectB\r\n"
        );
    }
}
