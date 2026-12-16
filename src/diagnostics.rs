use std::io::Write;
use std::path::PathBuf;

pub fn log(message: impl AsRef<str>) {
    let Some(path) = log_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{}", message.as_ref());
    }
}

fn log_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PERCH_LOG") {
        return Some(PathBuf::from(path));
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Perch").join("perch.log"))
}
