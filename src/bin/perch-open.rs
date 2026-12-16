#![windows_subsystem = "windows"]

#[path = "../diagnostics.rs"]
mod diagnostics;
#[path = "../ipc.rs"]
mod ipc;

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

fn main() {
    let requested_cwd = parse_cwd(std::env::args().skip(1));
    if ipc::instance_running() {
        if let Some(cwd) = requested_cwd {
            if let Err(err) = ipc::open_request(&cwd) {
                diagnostics::log(format!("open request failed: {err}"));
            }
        }
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        diagnostics::log("spawn perch failed: current_exe unavailable");
        return;
    };
    let Some(dir) = exe.parent() else {
        diagnostics::log("spawn perch failed: executable has no parent directory");
        return;
    };
    let mut command = Command::new(dir.join("perch.exe"));
    if let Some(cwd) = requested_cwd {
        command.arg("--cwd").arg(cwd);
    }
    if let Err(err) = command.creation_flags(CREATE_NEW_CONSOLE).spawn() {
        diagnostics::log(format!("spawn perch failed: {err}"));
    }
}

fn parse_cwd<I>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--cwd" {
            return args.next().map(PathBuf::from);
        }
        if let Some(path) = arg.strip_prefix("--cwd=") {
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}
