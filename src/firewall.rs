//! Windows only: lets the user allow PeerShare through Windows Defender Firewall from the app.
//! Windows asks on first run by itself; this covers the case where that prompt was dismissed,
//! which leaves block rules behind that win over any allow rule.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use base64::Engine;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Exit code of the check script when inbound connections to this app are blocked.
const BLOCKED_EXIT_CODE: i32 = 3;
const RECHECK_EVERY: Duration = Duration::from_secs(10);

static BLOCKED: AtomicBool = AtomicBool::new(false);

/// Whether the last check found the firewall blocking this app.
pub fn is_blocked() -> bool {
    BLOCKED.load(Ordering::Relaxed)
}

/// Checks the firewall in the background and keeps checking until this app is allowed.
pub fn watch(ctx: eframe::egui::Context) {
    let spawned = thread::Builder::new().name("firewall-check".into()).spawn(move || {
        while check_blocked() {
            BLOCKED.store(true, Ordering::Relaxed);
            ctx.request_repaint();
            thread::sleep(RECHECK_EVERY);
        }
        BLOCKED.store(false, Ordering::Relaxed);
        ctx.request_repaint();
    });
    if let Err(error) = spawned {
        eprintln!("[firewall] could not start check: {error}");
    }
}

/// Blocked when the firewall is on and this exe has a block rule or no allow rule.
/// Any failure to check counts as allowed, so a broken check never nags.
// ponytail: reads local rules only and ignores per-profile rules; group policy rules are not seen.
fn check_blocked() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let script = format!(
        "$p = '{}'\n\
         if (-not (Get-NetFirewallProfile -PolicyStore ActiveStore | Where-Object {{ $_.Enabled -eq 'True' }})) {{ exit 0 }}\n\
         $rules = @(Get-NetFirewallApplicationFilter -Program $p -ErrorAction SilentlyContinue | Get-NetFirewallRule | Where-Object {{ $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' }})\n\
         if (($rules | Where-Object Action -eq 'Block') -or -not ($rules | Where-Object Action -eq 'Allow')) {{ exit {BLOCKED_EXIT_CODE} }}\n\
         exit 0\n",
        exe.display().to_string().replace('\'', "''")
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encode_command(&script)])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|output| output.status.code() == Some(BLOCKED_EXIT_CODE))
}

/// Replaces this executable's firewall rules with one inbound allow rule.
/// Shows the UAC prompt; returns once the prompt is shown, not when the rule exists.
pub fn allow_this_app() -> io::Result<()> {
    let exe = std::env::current_exe()?.display().to_string().replace('\'', "''");
    let script = format!(
        "$p = '{exe}'\n\
         Get-NetFirewallApplicationFilter -Program $p | Get-NetFirewallRule | Remove-NetFirewallRule\n\
         New-NetFirewallRule -DisplayName 'PeerShare' -Direction Inbound -Program $p -Action Allow -Profile Any | Out-Null\n"
    );
    let encoded = encode_command(&script);
    let elevate = format!(
        "Start-Process powershell -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile','-EncodedCommand','{encoded}'"
    );
    Command::new("powershell")
        .args(["-NoProfile", "-Command", &elevate])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
}

/// -EncodedCommand (base64 of UTF-16LE) sidesteps quoting through two command lines.
fn encode_command(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}
