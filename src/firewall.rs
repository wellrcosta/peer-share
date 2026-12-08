//! Windows only: tells whether Windows Defender Firewall blocks PeerShare, and lets the user
//! allow it from the app. Uses the firewall's own COM API (INetFwPolicy2), like any installer.
//! Windows asks on first run by itself; dismissing that prompt leaves block rules behind,
//! which win over any allow rule.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use eframe::egui;
use windows::Win32::Foundation::{CloseHandle, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, INetFwRule, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_PROFILE_TYPE2, NET_FW_PROFILE2_ALL,
    NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN, NetFwPolicy2, NetFwRule,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IDispatch};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH};
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::core::{BSTR, Interface, PCWSTR, Result, w};

/// Argument of the elevated copy of this app that only adds the firewall rule, then exits.
pub const ALLOW_ARG: &str = "--allow-firewall";
const RULE_NAME: &str = "PeerShare";
const RECHECK_EVERY: Duration = Duration::from_secs(10);

static BLOCKED: AtomicBool = AtomicBool::new(false);

/// Whether the last check found the firewall blocking this app.
pub fn is_blocked() -> bool {
    BLOCKED.load(Ordering::Relaxed)
}

/// Checks the firewall in the background and keeps checking until this app is allowed.
pub fn watch(ctx: egui::Context) {
    spawn("firewall-check", move || {
        while check_blocked() {
            set_blocked(true, &ctx);
            thread::sleep(RECHECK_EVERY);
        }
        set_blocked(false, &ctx);
    });
}

/// Shows the UAC prompt and runs an elevated copy of this app that adds the allow rule,
/// then checks again so the warning goes away at once.
pub fn allow_this_app(ctx: egui::Context) {
    spawn("firewall-allow", move || {
        if let Err(error) = run_elevated_copy() {
            eprintln!("[firewall] could not allow PeerShare: {error}"); // includes a cancelled UAC prompt
        }
        set_blocked(check_blocked(), &ctx);
    });
}

/// Entry point of the elevated copy: disables block rules for this app and adds one allow rule.
pub fn run_allow_mode() -> i32 {
    match allow_in_firewall() {
        Ok(()) => 0,
        Err(error) => {
            crate::crash::log(&format!("[firewall] adding the rule failed: {error}"));
            1
        }
    }
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().name(name.into()).spawn(work) {
        eprintln!("[firewall] could not start {name}: {error}");
    }
}

fn set_blocked(blocked: bool, ctx: &egui::Context) {
    BLOCKED.store(blocked, Ordering::Relaxed);
    ctx.request_repaint();
}

/// Any failure to check counts as allowed, so a broken check never nags.
fn check_blocked() -> bool {
    is_blocked_now().unwrap_or_else(|error| {
        eprintln!("[firewall] check failed: {error}");
        false
    })
}

/// Blocked when the firewall is on for the active network and an enabled inbound rule for
/// this exe blocks it, or none allows it.
// ponytail: ignores "block all incoming connections" and rules that name the exe through env vars.
fn is_blocked_now() -> Result<bool> {
    let policy = open_policy()?;
    let active = unsafe { policy.CurrentProfileTypes()? };
    let firewall_on = active_profiles(active)
        .into_iter()
        .any(|profile| unsafe { policy.get_FirewallEnabled(profile) }.is_ok_and(|on| on.as_bool()));
    if !firewall_on {
        return Ok(false);
    }
    let (mut has_allow, mut has_block) = (false, false);
    for rule in inbound_rules_for_this_exe(&policy)? {
        let applies = unsafe { rule.Profiles()? } & active != 0;
        if !applies {
            continue;
        }
        let action = unsafe { rule.Action()? };
        has_allow |= action == NET_FW_ACTION_ALLOW;
        has_block |= action == NET_FW_ACTION_BLOCK;
    }
    Ok(has_block || !has_allow)
}

fn allow_in_firewall() -> Result<()> {
    let policy = open_policy()?;
    let mut has_allow = false;
    for rule in inbound_rules_for_this_exe(&policy)? {
        if unsafe { rule.Action()? } == NET_FW_ACTION_BLOCK {
            unsafe { rule.SetEnabled(VARIANT_FALSE)? };
        } else if unsafe { rule.Profiles()? } == NET_FW_PROFILE2_ALL.0 {
            has_allow = true;
        }
    }
    if has_allow {
        return Ok(());
    }
    let rule: INetFwRule = unsafe { CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        rule.SetName(&BSTR::from(RULE_NAME))?;
        rule.SetApplicationName(&BSTR::from(this_exe().to_string_lossy().as_ref()))?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
        rule.SetEnabled(VARIANT_TRUE)?;
        policy.Rules()?.Add(&rule)
    }
}

fn open_policy() -> Result<INetFwPolicy2> {
    unsafe {
        // Already initialized on this thread is fine.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
    }
}

fn active_profiles(active: i32) -> Vec<NET_FW_PROFILE_TYPE2> {
    [NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC]
        .into_iter()
        .filter(|profile| active & profile.0 != 0)
        .collect()
}

/// Enabled inbound rules whose program is this executable.
fn inbound_rules_for_this_exe(policy: &INetFwPolicy2) -> Result<Vec<INetFwRule>> {
    let exe = this_exe();
    let rules = unsafe { policy.Rules()?._NewEnum()? }.cast::<IEnumVARIANT>()?;
    let mut found = Vec::new();
    loop {
        let mut item = [VARIANT::default()];
        let mut fetched = 0;
        let _ = unsafe { rules.Next(&mut item, &mut fetched) };
        if fetched == 0 {
            return Ok(found);
        }
        let Some(rule) = rule_from_variant(&item[0]) else { continue };
        if is_enabled_inbound_for(&rule, &exe) {
            found.push(rule);
        }
    }
}

fn rule_from_variant(item: &VARIANT) -> Option<INetFwRule> {
    unsafe {
        let inner = &item.Anonymous.Anonymous;
        if inner.vt != VT_DISPATCH {
            return None;
        }
        let dispatch: &Option<IDispatch> = &inner.Anonymous.pdispVal;
        dispatch.as_ref()?.cast().ok()
    }
}

fn is_enabled_inbound_for(rule: &INetFwRule, exe: &Path) -> bool {
    unsafe {
        let enabled = rule.Enabled().is_ok_and(|on| on.as_bool());
        let inbound = rule.Direction().is_ok_and(|direction| direction == NET_FW_RULE_DIR_IN);
        let program = rule.ApplicationName().map(|name| name.to_string()).unwrap_or_default();
        enabled && inbound && program.eq_ignore_ascii_case(&exe.to_string_lossy())
    }
}

fn this_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// Runs this exe again as administrator with `ALLOW_ARG` and waits for it.
/// A GUI-subsystem exe opens no console, so the user sees only the UAC prompt.
fn run_elevated_copy() -> Result<()> {
    let exe: Vec<u16> = this_exe().as_os_str().encode_wide().chain([0]).collect();
    let args: Vec<u16> = ALLOW_ARG.encode_utf16().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info)?;
        if !info.hProcess.is_invalid() {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
    }
    Ok(())
}
