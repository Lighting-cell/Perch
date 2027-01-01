use anyhow::{anyhow, Result};
use std::ffi::c_void;
use std::fs::File;
use std::mem::{size_of, zeroed};
use std::os::windows::{
    ffi::OsStrExt,
    io::{FromRawHandle, RawHandle},
};
use std::path::Path;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

const WAIT_TIMEOUT: u32 = 258;

type Create = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type Resize = unsafe extern "system" fn(HPCON, COORD) -> i32;
type Close = unsafe extern "system" fn(HPCON);
type Export = unsafe extern "system" fn() -> isize;

struct ConsoleApi {
    create: Create,
    resize: Resize,
    close: Close,
    flags: u32,
}

static SYSTEM: ConsoleApi = ConsoleApi {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
    flags: 0x1 | 0x2 | 0x4,
};

fn bundled_api() -> Option<&'static ConsoleApi> {
    static BUNDLED: OnceLock<Option<ConsoleApi>> = OnceLock::new();
    BUNDLED
        .get_or_init(|| {
            if !cfg!(target_arch = "x86_64") || std::env::var_os("PERCH_SYSTEM_CONPTY").is_some() {
                return None;
            }
            let exe = std::env::current_exe().ok()?;
            let root = exe.parent()?.join("conpty");
            let path = root.join("conpty.dll");
            if !path.is_file() || !root.join("x64/OpenConsole.exe").is_file() {
                return None;
            }
            let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                let module = LoadLibraryExW(
                    path.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if module.is_null() {
                    crate::diagnostics::log(format!(
                        "bundled ConPTY load failed: {}",
                        std::io::Error::last_os_error()
                    ));
                    return None;
                }
                let create = GetProcAddress(module, c"ConptyCreatePseudoConsole".as_ptr().cast());
                let resize = GetProcAddress(module, c"ConptyResizePseudoConsole".as_ptr().cast());
                let close = GetProcAddress(module, c"ConptyClosePseudoConsole".as_ptr().cast());
                if let (Some(create), Some(resize), Some(close)) = (create, resize, close) {
                    // The signed SDK DLL stays loaded for the process lifetime so all
                    // sessions can use these exports through asynchronous shutdown.
                    crate::diagnostics::log("ConPTY backend: bundled OpenConsole");
                    Some(ConsoleApi {
                        create: std::mem::transmute::<Export, Create>(create),
                        resize: std::mem::transmute::<Export, Resize>(resize),
                        close: std::mem::transmute::<Export, Close>(close),
                        flags: 0,
                    })
                } else {
                    FreeLibrary(module);
                    crate::diagnostics::log("bundled ConPTY missing required exports");
                    None
                }
            }
        })
        .as_ref()
}

#[derive(Clone, Copy)]
pub struct PseudoConsole {
    handle: HPCON,
    api: &'static ConsoleApi,
}

pub struct Spawned {
    pub hpc: PseudoConsole,
    pub reader: File,
    pub writer: File,
    pub child: Child,
}

pub struct Child {
    process: HANDLE,
    thread: HANDLE,
    pid: u32,
}

unsafe impl Send for Child {}

impl Child {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        let result = unsafe { WaitForSingleObject(self.process, 0) };
        if result == WAIT_TIMEOUT {
            return Ok(None);
        }
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut code = 0u32;
        if unsafe { GetExitCodeProcess(self.process, &mut code) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some(code as i32))
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        if unsafe { TerminateProcess(self.process, 1) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe {
            if !self.process.is_null() {
                CloseHandle(self.process);
            }
            if !self.thread.is_null() {
                CloseHandle(self.thread);
            }
        }
    }
}

pub fn spawn(program: &str, args: &[String], cwd: &Path, cols: u16, rows: u16) -> Result<Spawned> {
    let mut api = bundled_api().unwrap_or(&SYSTEM);
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut input_read: HANDLE = std::ptr::null_mut();
    let mut input_write: HANDLE = std::ptr::null_mut();
    if unsafe { CreatePipe(&mut input_read, &mut input_write, &attrs, 0) } == 0 {
        return Err(anyhow!(
            "CreatePipe(input) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    attrs.bInheritHandle = 1;
    let mut output_read: HANDLE = std::ptr::null_mut();
    let mut output_write: HANDLE = std::ptr::null_mut();
    // The default anonymous-pipe buffer is only a few KiB on Windows. Under
    // sustained terminal output that back-pressures the child before the
    // reader thread can drain ConPTY. Keep the same large buffer for both the
    // system and bundled ConPTY backends.
    let output_capacity = 256 * 1024;
    if unsafe { CreatePipe(&mut output_read, &mut output_write, &attrs, output_capacity) } == 0 {
        unsafe {
            CloseHandle(input_read);
            CloseHandle(input_write);
        }
        return Err(anyhow!(
            "CreatePipe(output) failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let size = COORD {
        X: cols.max(1) as i16,
        Y: rows.max(1) as i16,
    };
    let mut hpc: HPCON = 0;
    let mut hr = unsafe { (api.create)(size, input_read, output_write, api.flags, &mut hpc) };
    if (hr != 0 || hpc == 0) && !std::ptr::eq(api, &SYSTEM) {
        crate::diagnostics::log(format!(
            "bundled ConPTY create failed: 0x{hr:08x}; retrying system ConPTY"
        ));
        api = &SYSTEM;
        hpc = 0;
        hr = unsafe { (api.create)(size, input_read, output_write, api.flags, &mut hpc) };
    }
    unsafe {
        CloseHandle(input_read);
        CloseHandle(output_write);
    }
    if hr != 0 || hpc == 0 {
        unsafe {
            CloseHandle(input_write);
            CloseHandle(output_read);
        }
        return Err(anyhow!("CreatePseudoConsole failed: HRESULT 0x{hr:08x}"));
    }

    let cmdline = build_command_line(program, args);
    let mut cmdline_utf16: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
    let cwd_utf16: Vec<u16> = cwd
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut attr_size = 0usize;
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size);
    }
    let mut storage: Vec<usize> = vec![0; attr_size.div_ceil(size_of::<usize>()).max(1)];
    let attr_list = storage.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) } == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            (api.close)(hpc);
            CloseHandle(input_write);
            CloseHandle(output_read);
        }
        return Err(anyhow!("InitializeProcThreadAttributeList failed: {err}"));
    }
    let updated = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            hpc as *const c_void,
            size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if updated == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            DeleteProcThreadAttributeList(attr_list);
            (api.close)(hpc);
            CloseHandle(input_write);
            CloseHandle(output_read);
        }
        return Err(anyhow!("UpdateProcThreadAttribute failed: {err}"));
    }

    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attr_list;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline_utf16.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null(),
            cwd_utf16.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        )
    };
    unsafe {
        DeleteProcThreadAttributeList(attr_list);
    }
    if created == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            (api.close)(hpc);
            CloseHandle(input_write);
            CloseHandle(output_read);
        }
        return Err(anyhow!("CreateProcessW failed: {err}"));
    }

    let reader = unsafe { File::from_raw_handle(output_read as RawHandle) };
    let writer = unsafe { File::from_raw_handle(input_write as RawHandle) };
    Ok(Spawned {
        hpc: PseudoConsole { handle: hpc, api },
        reader,
        writer,
        child: Child {
            process: info.hProcess,
            thread: info.hThread,
            pid: info.dwProcessId,
        },
    })
}

pub fn close(hpc: PseudoConsole) {
    unsafe {
        (hpc.api.close)(hpc.handle);
    }
}

pub fn resize(hpc: PseudoConsole, cols: u16, rows: u16) {
    let size = COORD {
        X: cols.max(1) as i16,
        Y: rows.max(1) as i16,
    };
    unsafe {
        (hpc.api.resize)(hpc.handle, size);
    }
}

fn build_command_line(program: &str, args: &[String]) -> String {
    let base = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if base.eq_ignore_ascii_case("cmd.exe") || base.eq_ignore_ascii_case("cmd") {
        let mut line = quote_arg(program);
        if let Some((first, rest)) = args.split_first() {
            line.push(' ');
            line.push_str(first);
            if !rest.is_empty() {
                line.push(' ');
                line.push_str(&rest.join(" "));
            }
        }
        return line;
    }
    let mut line = quote_arg(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_arg(arg));
    }
    line
}

fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.chars().any(|ch| matches!(ch, ' ' | '\t' | '"')) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            out.push(ch);
        } else if ch == '"' {
            for _ in 0..=backslashes {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes {
        out.push('\\');
    }
    out.push('"');
    out
}
