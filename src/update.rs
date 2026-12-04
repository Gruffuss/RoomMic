// Updates from the project's GitHub releases. An installed copy checks the
// latest release at start and once a day; "Update" downloads that release's
// RoomMic-setup.exe and runs it, which replaces this copy and restarts it.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const RELEASES: &str = "https://github.com/Gruffuss/RoomMic/releases/latest";
const SETUP: &str = "RoomMic-setup.exe";

/// The newer release's tag ("v0.4.0") once a check found one.
pub static AVAILABLE: Mutex<Option<String>> = Mutex::new(None);

fn parse(v: &str) -> Option<[u32; 3]> {
    let mut it = v.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
    let v = [it.next()??, it.next()??, it.next()??];
    it.next().is_none().then_some(v)
}

/// True when release tag `latest` is a higher version than `current`.
pub fn newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(l), Some(c)) if l > c)
}

fn curl(args: &[&str]) -> Result<String> {
    // curl.exe ships with Windows 10 1803 and later.
    let out = Command::new("curl.exe")
        .args(["-sS", "--fail", "--max-time", "120"])
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .context("starting curl.exe")?;
    ensure!(out.status.success(), "curl: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The latest release's tag, read from where /releases/latest redirects.
fn latest_tag() -> Result<String> {
    let url = curl(&["-o", "NUL", "-w", "%{redirect_url}", RELEASES])?;
    let tag = url.rsplit_once("/tag/").map(|(_, t)| t.trim().to_string()).unwrap_or_default();
    ensure!(!tag.is_empty(), "no release found");
    Ok(tag)
}

/// One check (blocks for the request): the newer release's tag, also kept
/// in AVAILABLE, or None when up to date. Works in any build.
pub fn check_now() -> Result<Option<String>> {
    let tag = latest_tag()?;
    let found = newer(&tag, env!("CARGO_PKG_VERSION")).then_some(tag);
    *AVAILABLE.lock().unwrap() = found.clone();
    Ok(found)
}

/// Checks now and then once a day, from an installed copy only.
pub fn start_checker() {
    if !crate::install::running_installed() {
        return;
    }
    let _ = std::thread::Builder::new().name("update-check".into()).spawn(|| loop {
        match check_now() {
            Ok(Some(tag)) => crate::live::event(format!("Update available: {tag}"), false),
            Ok(None) => {}
            // Not red: no release yet, or offline, is normal.
            Err(e) => crate::live::event(format!("Update check: {e:#}"), false),
        }
        std::thread::sleep(Duration::from_secs(24 * 3600));
    });
}

/// Downloads the latest setup and starts it; the setup closes this copy,
/// replaces it and starts the new one.
pub fn install_latest() -> Result<()> {
    let tag = AVAILABLE.lock().unwrap().clone().context("no update found")?;
    let url = format!("https://github.com/Gruffuss/RoomMic/releases/download/{tag}/{SETUP}");
    let path = std::env::temp_dir().join(SETUP);
    curl(&["-L", "-o", &path.to_string_lossy(), &url])?;
    Command::new(&path).spawn().context("starting the downloaded setup")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(newer("v0.4.0", "0.3.3"));
        assert!(newer("0.3.10", "0.3.9"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("v0.3.3", "0.3.3"));
        assert!(!newer("v0.3.2", "0.3.3"));
        assert!(!newer("garbage", "0.3.3"));
        assert!(!newer("", "0.3.3"));
    }
}
