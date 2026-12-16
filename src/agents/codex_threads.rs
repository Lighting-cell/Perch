use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_uchar};
use std::path::Path;

#[repr(C)]
struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct SqliteStmt {
    _private: [u8; 0],
}

#[link(name = "winsqlite3")]
extern "system" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut Sqlite3,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut Sqlite3) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        sql: *const c_char,
        bytes: c_int,
        stmt: *mut *mut SqliteStmt,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut SqliteStmt) -> c_int;
    fn sqlite3_finalize(stmt: *mut SqliteStmt) -> c_int;
    fn sqlite3_column_text(stmt: *mut SqliteStmt, column: c_int) -> *const c_uchar;
    fn sqlite3_column_bytes(stmt: *mut SqliteStmt, column: c_int) -> c_int;
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 1;

struct Db(*mut Sqlite3);

impl Drop for Db {
    fn drop(&mut self) {
        unsafe {
            sqlite3_close(self.0);
        }
    }
}

struct Stmt(*mut SqliteStmt);

impl Drop for Stmt {
    fn drop(&mut self) {
        unsafe {
            sqlite3_finalize(self.0);
        }
    }
}

#[derive(Debug)]
struct ThreadRow {
    name: Option<String>,
    rollout_path: String,
    cwd: String,
}

pub fn codex_thread_name(rollout_path: &Path) -> Option<String> {
    thread_name_from_rows(&thread_rows(), rollout_path)
}

pub fn codex_has_named_thread(name: &str, cwd: &Path) -> bool {
    named_thread_in_rows(&thread_rows(), name, cwd)
}

fn thread_rows() -> Vec<ThreadRow> {
    let Some(home) = std::env::var_os("USERPROFILE") else {
        return Vec::new();
    };
    let db_path = std::path::PathBuf::from(home)
        .join(".codex")
        .join("state_5.sqlite");
    if !db_path.is_file() {
        return Vec::new();
    }

    let Ok(path) = CString::new(db_path.to_string_lossy().as_bytes()) else {
        return Vec::new();
    };
    let mut db = std::ptr::null_mut();
    if unsafe {
        sqlite3_open_v2(
            path.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY,
            std::ptr::null(),
        )
    } != SQLITE_OK
    {
        if !db.is_null() {
            unsafe {
                sqlite3_close(db);
            }
        }
        return Vec::new();
    }
    let db = Db(db);

    let Ok(sql) = CString::new(
        "SELECT name, rollout_path, cwd FROM threads ORDER BY updated_at_ms DESC LIMIT 1000",
    ) else {
        return Vec::new();
    };
    let mut stmt = std::ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db.0, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) }
        != SQLITE_OK
    {
        return Vec::new();
    }
    let stmt = Stmt(stmt);
    let mut rows = Vec::new();
    while unsafe { sqlite3_step(stmt.0) } == SQLITE_ROW {
        rows.push(ThreadRow {
            name: column_text(stmt.0, 0),
            rollout_path: column_text(stmt.0, 1).unwrap_or_default(),
            cwd: column_text(stmt.0, 2).unwrap_or_default(),
        });
    }
    rows
}

fn thread_name_from_rows(rows: &[ThreadRow], rollout_path: &Path) -> Option<String> {
    let target = normalize_path(&rollout_path.to_string_lossy());
    rows.iter()
        .find(|row| normalize_path(&row.rollout_path) == target)
        .and_then(|row| row.name.clone())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn named_thread_in_rows(rows: &[ThreadRow], name: &str, cwd: &Path) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    let cwd = normalize_path(&cwd.to_string_lossy());
    rows.iter().any(|row| {
        row.name.as_deref().map(str::trim) == Some(name) && normalize_path(&row.cwd) == cwd
    })
}

fn column_text(stmt: *mut SqliteStmt, column: c_int) -> Option<String> {
    let text = unsafe { sqlite3_column_text(stmt, column) };
    if text.is_null() {
        return None;
    }
    let len = unsafe { sqlite3_column_bytes(stmt, column) };
    if len <= 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(text, len as usize) };
    let text = String::from_utf8_lossy(bytes).into_owned();
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn normalize_path(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('/', "\\")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: Option<&str>, rollout_path: &str, cwd: &str) -> ThreadRow {
        ThreadRow {
            name: name.map(str::to_string),
            rollout_path: rollout_path.to_string(),
            cwd: cwd.to_string(),
        }
    }

    #[test]
    fn normalizes_windows_paths() {
        assert_eq!(
            normalize_path(r"\\?\C:\Users\Example\.codex\sessions\a.jsonl"),
            normalize_path("c:/users/example/.codex/sessions/a.jsonl")
        );
    }

    #[test]
    fn uses_only_explicit_thread_names() {
        let rows = vec![
            row(None, r"C:\sessions\new.jsonl", r"D:\work"),
            row(Some("named"), r"C:\sessions\named.jsonl", r"D:\work"),
        ];
        assert_eq!(
            thread_name_from_rows(&rows, Path::new(r"C:\sessions\new.jsonl")),
            None
        );
        assert_eq!(
            thread_name_from_rows(&rows, Path::new(r"C:\sessions\named.jsonl")).as_deref(),
            Some("named")
        );
    }

    #[test]
    fn matches_named_thread_by_cwd() {
        let rows = vec![row(
            Some("识别模型"),
            r"C:\sessions\named.jsonl",
            r"\\?\D:\demo\projects\Perch",
        )];
        assert!(named_thread_in_rows(
            &rows,
            "识别模型",
            Path::new(r"D:\demo\projects\Perch")
        ));
        assert!(!named_thread_in_rows(
            &rows,
            "新会话标题",
            Path::new(r"D:\demo\projects\Perch")
        ));
    }

    #[test]
    fn checks_real_named_thread_when_configured() {
        let Ok(name) = std::env::var("PERCH_CODEX_THREAD_NAME") else {
            return;
        };
        let Ok(cwd) = std::env::var("PERCH_CODEX_THREAD_CWD") else {
            return;
        };
        assert!(
            codex_has_named_thread(&name, Path::new(&cwd)),
            "missing named thread {name:?} for {cwd}"
        );
    }
}
