//! Windows only: lets the user allow PeerShare through Windows Defender Firewall from the app.
//! Windows asks on first run by itself; this covers the case where that prompt was dismissed,
//! which leaves block rules behind that win over any allow rule.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::Command;

use base64::Engine;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Replaces this executable's firewall rules with one inbound allow rule.
/// Shows the UAC prompt; returns once the prompt is shown, not when the rule exists.
pub fn allow_this_app() -> io::Result<()> {
    let exe = std::env::current_exe()?.display().to_string().replace('\'', "''");
    let script = format!(
        "$p = '{exe}'\n\
         Get-NetFirewallApplicationFilter -Program $p | Get-NetFirewallRule | Remove-NetFirewallRule\n\
         New-NetFirewallRule -DisplayName 'PeerShare' -Direction Inbound -Program $p -Action Allow -Profile Any | Out-Null\n"
    );
    // -EncodedCommand (base64 of UTF-16LE) sidesteps quoting through two command lines.
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let elevate = format!(
        "Start-Process powershell -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile','-EncodedCommand','{encoded}'"
    );
    Command::new("powershell")
        .args(["-NoProfile", "-Command", &elevate])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
}
