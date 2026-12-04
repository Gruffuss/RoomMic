use std::os::windows::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use super::{BUS_ID, PORT};

/// Attach our microphone now, on every start. Needs no elevation (measured
/// 2026-12-04: attach and `port --stash` both succeed from a normal shell).
/// Without this the driver's own reattach waits ReattachFirstDelay (30 s
/// default), then 1.5x longer each try (usbip-win2 wiki, "How automatic
/// reattachment works"); measured 16-27 s. Repeating attach for the same
/// device is allowed: the wiki says it restarts the attempts from scratch.
/// The server must already be listening: `attach` connects to it.
pub fn ensure_attached() -> Result<()> {
    let exe = crate::install::usbip_exe();
    ensure!(exe.is_file(), "Install usbip-win2 first. usbip.exe was not found at {}.", exe.display());
    let port = PORT.to_string();
    // -t after "attach" means --terse in usbip-win2. The TCP port is a global option.
    usbip(&["--tcp-port", &port, "attach", "-r", "127.0.0.1", "-b", BUS_ID])?;
    // Stash once so the mic also comes back at driver load (boot).
    if !usbip(&["list", "--stashed"])?.contains(&format!("127.0.0.1:{PORT}/{BUS_ID}")) {
        usbip(&["port", "--stash"])?;
    }
    Ok(())
}

fn usbip(args: &[&str]) -> Result<String> {
    let output = Command::new(crate::install::usbip_exe())
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .with_context(|| format!("Could not start usbip.exe {}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    ensure!(
        output.status.success(),
        "usbip.exe {} failed ({}): {}{}",
        args.join(" "),
        output.status,
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(stdout)
}
