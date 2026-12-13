//! Leaves a trace when the app dies: panics and native crashes go to a log file, and the next
//! launch tells the user the previous run closed unexpectedly.
//!
//! Each running instance holds a lock on its own marker file and deletes it on a clean exit.
//! A marker that can be locked at startup belongs to a run that died without cleaning up.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MARKER_PREFIX: &str = "peer-share-running-";
/// Unix seconds of recent automatic restarts, comma separated, passed from each run to the next.
const RESTARTS_ENV: &str = "PEER_SHARE_RESTARTS";
/// The room to rejoin after an automatic restart, as JSON.
const REJOIN_ENV: &str = "PEER_SHARE_REJOIN";
/// More restarts than this within `RESTART_WINDOW_SECS` means restarting does not help: stay closed.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW_SECS: u64 = 60;

/// Graphics card and backend in use, added to each logged panic.
static GPU: OnceLock<String> = OnceLock::new();
/// The room we are in, so a restart can rejoin it.
static CURRENT_ROOM: Mutex<Option<Rejoin>> = Mutex::new(None);

#[derive(Serialize, Deserialize, Clone)]
pub struct Rejoin {
    pub room: String,
    pub password: String,
    pub nick: String,
    pub quality: crate::sender::Quality,
    pub share_audio: bool,
    /// What we were sharing; None when not sharing.
    pub sharing: Option<SharedSource>,
}

/// Enough to find the same screen or window again in a fresh source list.
#[derive(Serialize, Deserialize, Clone)]
pub struct SharedSource {
    /// None where the system picker chose it (Linux): that picker is shown again.
    pub label: Option<String>,
    pub process_id: Option<u32>,
    /// The camera was shared, not a screen.
    #[serde(default)]
    pub camera: bool,
}

/// This instance's marker, kept open so its lock lives as long as the process.
static MARKER: Mutex<Option<(File, PathBuf)>> = Mutex::new(None);

pub fn log_path() -> PathBuf {
    std::env::temp_dir().join("peer-share-crash.log")
}

/// Appends one line to the crash log; never fails loudly, it runs while things are breaking.
pub fn log(message: &str) {
    let seconds = unix_now();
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

pub fn set_gpu(description: String) {
    let _ = GPU.set(description);
}

/// Remembered so an automatic restart can bring the user back into the room.
pub fn set_current_room(room: Option<Rejoin>) {
    *CURRENT_ROOM.lock().unwrap_or_else(|e| e.into_inner()) = room;
}

/// Some when this run is an automatic restart; carries the room to rejoin, if any.
pub fn restarted() -> Option<Option<Rejoin>> {
    std::env::var_os(RESTARTS_ENV)?;
    Some(std::env::var(REJOIN_ENV).ok().and_then(|json| serde_json::from_str(&json).ok()))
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
        let gpu = GPU.get().map(|gpu| format!(" (GPU: {gpu})")).unwrap_or_default();
        log(&format!("[{thread}] {info}{gpu}"));
        // ponytail: matched by file path; egui-wgpu panics instead of recovering a lost GPU.
        if info.location().is_some_and(|location| location.file().contains("wgpu")) {
            restart_after_gpu_loss();
        }
        default_hook(info);
    }));
}

/// Starts a fresh copy of the app, the way a browser restarts its GPU process after a driver
/// reset, unless that already happened too often in the last minute.
fn restart_after_gpu_loss() {
    let now = unix_now();
    let mut restarts: Vec<u64> = std::env::var(RESTARTS_ENV)
        .unwrap_or_default()
        .split(',')
        .filter_map(|time| time.parse().ok())
        .filter(|time| now.saturating_sub(*time) < RESTART_WINDOW_SECS)
        .collect();
    if restarts.len() >= MAX_RESTARTS {
        log("[restart] graphics failed again right after restarting; staying closed");
        return;
    }
    restarts.push(now);
    let Ok(exe) = std::env::current_exe() else { return };
    let times = restarts.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let mut command = std::process::Command::new(exe);
    command.env(RESTARTS_ENV, times);
    let room = CURRENT_ROOM.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match room.and_then(|room| serde_json::to_string(&room).ok()) {
        Some(json) => command.env(REJOIN_ENV, json),
        None => command.env_remove(REJOIN_ENV),
    };
    // Handled: the new copy must not report this run as an unexpected close.
    clean_exit();
    if let Err(error) = command.spawn() {
        log(&format!("[restart] could not start a new copy: {error}"));
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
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
