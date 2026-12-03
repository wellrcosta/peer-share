//! Leaves a trace when the app dies: panics and native crashes go to a log file, and the next
//! launch tells the user the previous run closed unexpectedly.
//!
//! Each running instance holds a lock on its own marker file and deletes it on a clean exit.
//! A marker that can be locked at startup belongs to a run that died without cleaning up.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MARKER_PREFIX: &str = "peer-share-running-";

/// This instance's marker, kept open so its lock lives as long as the process.
static MARKER: Mutex<Option<(File, PathBuf)>> = Mutex::new(None);

pub fn log_path() -> PathBuf {
    std::env::temp_dir().join("peer-share-crash.log")
}

/// Appends one line to the crash log; never fails loudly, it runs while things are breaking.
pub fn log(message: &str) {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(file, "[unix {seconds}] {message}");
    }
}

/// Installs the crash hooks and returns a message when an earlier run died unexpectedly.
pub fn install() -> Option<String> {
    log_panics();
    #[cfg(windows)]
    native::log_crashes();
    let crashed = take_stale_markers();
    create_marker();
    crashed.then(|| {
        let mut message = "PeerShare closed unexpectedly last time.".to_owned();
        if log_path().exists() {
            message += &format!(" Details were saved to {}", log_path().display());
        }
        message
    })
}

/// Call right before the process exits on purpose.
pub fn clean_exit() {
    if let Some((file, path)) = MARKER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        drop(file);
        let _ = fs::remove_file(path);
    }
}

fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_owned();
        log(&format!("[{thread}] {info}"));
        default_hook(info);
    }));
}

/// Deletes markers whose owner is gone; true when there was one.
fn take_stale_markers() -> bool {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return false };
    let mut found = false;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(MARKER_PREFIX) {
            continue;
        }
        let owner_gone = File::open(entry.path()).is_ok_and(|file| file.try_lock().is_ok());
        if owner_gone {
            found = true;
            let _ = fs::remove_file(entry.path());
        }
    }
    found
}

fn create_marker() {
    let path = std::env::temp_dir().join(format!("{MARKER_PREFIX}{}", std::process::id()));
    let Ok(file) = File::create(&path) else { return };
    if file.try_lock().is_ok() {
        *MARKER.lock().unwrap_or_else(|e| e.into_inner()) = Some((file, path));
    }
}

/// Access violations and stack overflows skip the panic hook; log them before Windows ends us.
#[cfg(windows)]
mod native {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows::core::PCWSTR;

    /// Let Windows go on with its own crash handling after we log.
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    pub fn log_crashes() {
        unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
    }

    unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
        let record = unsafe { info.as_ref().and_then(|info| info.ExceptionRecord.as_ref()) };
        if let Some(record) = record {
            let address = record.ExceptionAddress as usize;
            super::log(&format!("[native] exception {:#010x} at {}", record.ExceptionCode.0 as u32, module_offset(address)));
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    /// "module.dll+0x1234", so the address means something without the process.
    fn module_offset(address: usize) -> String {
        let mut module = HMODULE::default();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if unsafe { GetModuleHandleExW(flags, PCWSTR(address as *const u16), &mut module) }.is_err() {
            return format!("{address:#x}");
        }
        let mut name = [0u16; 260];
        let length = unsafe { GetModuleFileNameW(Some(module), &mut name) } as usize;
        let path = String::from_utf16_lossy(&name[..length]);
        let file = path.rsplit('\\').next().unwrap_or(&path);
        format!("{file}+{:#x}", address - module.0 as usize)
    }
}
