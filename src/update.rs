//! Checks GitHub for a newer release. Copies installed with the Windows installer can update
//! themselves; everything else gets a link to the release page.

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use eframe::egui;

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/wellrcosta/peer-share/releases/latest";
const INSTALLER_ASSET: &str = "peer-share-setup-windows-x86_64.exe";
const USER_AGENT: &str = "peer-share-updater";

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
                ctx.request_repaint();
            }
        })
        .expect("failed to spawn update thread");
    updates
}

fn fetch_newer_release() -> Result<Option<Release>> {
    let body = ureq::get(LATEST_RELEASE_API)
        .header("User-Agent", USER_AGENT)
        .call()?
        .body_mut()
        .read_to_string()?;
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
}
