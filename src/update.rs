//! Checks GitHub for a newer release. Copies installed with the Windows installer can update
//! themselves; everything else gets a link to the release page.
//! The same answer's Date header tells whether this computer's clock is wrong.

use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use eframe::egui;

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/wellrcosta/peer-share/releases/latest";
const INSTALLER_ASSET: &str = "peer-share-setup-windows-x86_64.exe";
const USER_AGENT: &str = "peer-share-updater";
/// Relays drop room messages from clocks off by more than about a minute, so others never see us.
const CLOCK_TOLERANCE_SECS: i64 = 30;
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Seconds this computer's clock is ahead of GitHub's (negative = behind), once known.
// ponytail: global, set once per run by the update check; nothing else measures time.
static CLOCK_OFFSET: OnceLock<i64> = OnceLock::new();

#[derive(Clone)]
pub struct Release {
    pub version: String,
    pub page_url: String,
    installer_url: Option<String>,
}

#[derive(Clone)]
pub enum UpdateState {
    UpToDate,
    Available(Release),
    Installing,
    Failed(String),
}

pub type Updates = Arc<Mutex<UpdateState>>;

pub fn check_in_background(ctx: egui::Context) -> Updates {
    let updates = Arc::new(Mutex::new(UpdateState::UpToDate));
    let result = updates.clone();
    thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            // Offline or rate limited: no notice, nothing else to do.
            if let Ok(Some(release)) = fetch_newer_release() {
                *result.lock().unwrap() = UpdateState::Available(release);
            }
            ctx.request_repaint();
        })
        .expect("failed to spawn update thread");
    updates
}

fn fetch_newer_release() -> Result<Option<Release>> {
    let mut response = ureq::get(LATEST_RELEASE_API).header("User-Agent", USER_AGENT).call()?;
    if let Some(date) = response.headers().get("date").and_then(|value| value.to_str().ok()) {
        record_clock_offset(date);
    }
    let body = response.body_mut().read_to_string()?;
    let json: serde_json::Value = serde_json::from_str(&body)?;
    let tag = json["tag_name"].as_str().context("release has no tag")?;
    if !is_newer(tag, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let installer_url = json["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|asset| asset["name"] == INSTALLER_ASSET)
        .and_then(|asset| asset["browser_download_url"].as_str())
        .map(String::from);
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_owned(),
        page_url: json["html_url"].as_str().unwrap_or_default().to_owned(),
        installer_url,
    }))
}

fn record_clock_offset(server_date: &str) {
    let Some(server) = parse_http_date(server_date) else { return };
    let Ok(local) = SystemTime::now().duration_since(UNIX_EPOCH) else { return };
    let _ = CLOCK_OFFSET.set(local.as_secs() as i64 - server);
}

/// Unix seconds by GitHub's clock when known, else this computer's: relays judge events by it.
pub fn corrected_unix_now() -> u64 {
    let local = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64);
    (local - CLOCK_OFFSET.get().copied().unwrap_or(0)).max(0) as u64
}

/// A warning when this computer's clock is too far off for rooms to work.
pub fn clock_warning() -> Option<String> {
    let offset = *CLOCK_OFFSET.get()?;
    if offset.abs() <= CLOCK_TOLERANCE_SECS {
        return None;
    }
    let direction = if offset > 0 { "ahead" } else { "behind" };
    Some(format!(
        "This computer's clock is {} {direction}. Turn on automatic time in the system settings, or others may not see you in rooms.",
        human_duration(offset.unsigned_abs())
    ))
}

fn human_duration(seconds: u64) -> String {
    match seconds {
        0..120 => format!("{seconds} seconds"),
        120..7200 => format!("{} minutes", seconds / 60),
        _ => format!("{} hours", seconds / 3600),
    }
}

/// Unix seconds of an IMF-fixdate ("Sun, 06 Nov 1994 08:49:37 GMT"), what HTTP servers send.
fn parse_http_date(date: &str) -> Option<i64> {
    let [_, day, month, year, time, "GMT"] = date.split_whitespace().collect::<Vec<_>>()[..] else { return None };
    let month = MONTHS.iter().position(|name| *name == month)? as i64 + 1;
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let mut clock = time.split(':').map(|part| part.parse::<i64>().ok());
    let (hours, minutes, seconds) = (clock.next()??, clock.next()??, clock.next()??);
    Some(days_from_civil(year, month, day) * 86_400 + hours * 3600 + minutes * 60 + seconds)
}

/// Days since 1970-01-01 of a Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1; // counted from March 1st
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn is_newer(tag: &str, current: &str) -> bool {
    parse_version(tag) > parse_version(current)
}

fn parse_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.trim_start_matches('v').split('.').map(|part| part.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Only copies the installer put in place can be replaced by running a newer installer.
pub fn can_self_install(release: &Release) -> bool {
    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("unins000.exe").exists()))
        .unwrap_or(false);
    cfg!(windows) && installed && release.installer_url.is_some()
}

/// Downloads the installer, starts it and quits so it can replace the running executable.
/// The installer reopens the app when it finishes.
pub fn install(release: Release, updates: Updates, ctx: egui::Context) {
    *updates.lock().unwrap() = UpdateState::Installing;
    thread::Builder::new()
        .name("update-install".into())
        .spawn(move || {
            let result = release.installer_url.as_deref().context("no installer").and_then(run_installer);
            match result {
                // ponytail: quits without leaving the room; peers drop us after the presence timeout.
                Ok(()) => {
                    crate::crash::clean_exit();
                    std::process::exit(0)
                }
                Err(error) => *updates.lock().unwrap() = UpdateState::Failed(format!("{error:#}")),
            }
            ctx.request_repaint();
        })
        .expect("failed to spawn update thread");
}

#[cfg(windows)]
fn run_installer(url: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let path = std::env::temp_dir().join(INSTALLER_ASSET);
    let mut response = ureq::get(url).header("User-Agent", USER_AGENT).call()?;
    let mut file = std::fs::File::create(&path)?;
    std::io::copy(&mut response.body_mut().as_reader(), &mut file).context("downloading the installer")?;
    drop(file);
    // `start` goes through ShellExecute, which shows the UAC prompt the installer needs.
    std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(&path)
        .arg("/SILENT")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

#[cfg(not(windows))]
fn run_installer(_url: &str) -> Result<()> {
    anyhow::bail!("self-update is only available on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("v0.1.10", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("v0.1.2", "0.1.2"));
        assert!(!is_newer("v0.1.1", "0.1.2"));
        assert!(!is_newer("nightly", "0.1.2"));
    }

    #[test]
    fn parses_http_dates() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Tue, 29 Feb 2028 23:59:59 GMT"), Some(1_835_481_599));
        assert_eq!(parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"), None);
    }
}
