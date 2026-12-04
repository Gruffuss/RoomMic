use std::os::windows::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use super::{BUS_ID, PORT};

/// Attach our microphone now, on every start. Needs no elevation (measured
/// 2026-12-04: attach, detach and `port --stash` all succeed from a normal
/// shell). Without this the driver's own reattach waits ReattachFirstDelay
/// (30 s default), then 1.5x longer each try (usbip-win2 wiki, "How automatic
/// reattachment works"); measured 16-27 s. A port of ours left from the last
/// run is detached first: attaching beside it gave Windows a second mic
/// ("2- RoomMic") once the old port reconnected too (seen 2026-12-04).
/// The server must already be listening: `attach` connects to it.
pub fn ensure_attached() -> Result<()> {
    let exe = crate::install::usbip_exe();
    ensure!(exe.is_file(), "Install usbip-win2 first. usbip.exe was not found at {}.", exe.display());
    let port = PORT.to_string();
    for p in our_ports(&usbip(&["port"])?) {
        usbip(&["detach", "-p", &p.to_string()])?;
    }
    // -t after "attach" means --terse in usbip-win2. The TCP port is a global option.
    usbip(&["--tcp-port", &port, "attach", "-r", "127.0.0.1", "-b", BUS_ID])?;
    // Stash once so the mic also comes back at driver load (boot).
    if !usbip(&["list", "--stashed"])?.contains(&format!("127.0.0.1:{PORT}/{BUS_ID}")) {
        usbip(&["port", "--stash"])?;
    }
    Ok(())
}

/// Port numbers that `usbip port` lists for our microphone.
fn our_ports(listing: &str) -> Vec<u32> {
    let ours = format!("usbip://127.0.0.1:{PORT}/{BUS_ID}");
    let mut port = None;
    let mut found = Vec::new();
    for line in listing.lines() {
        if let Some(rest) = line.strip_prefix("Port ") {
            port = rest.split(':').next().and_then(|n| n.trim().parse::<u32>().ok());
        } else if line.trim().strip_prefix("-> ") == Some(ours.as_str()) {
            found.extend(port.take());
        }
    }
    found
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

#[cfg(test)]
mod tests {
    use super::our_ports;

    // `usbip port` on Vladimir's PC after the 0.4.1 update, 2026-12-04.
    const TWO: &str = "Imported USB devices
====================
Port 01: device in use at Full Speed(12Mbps)
         unknown vendor : unknown product (ffff:aec1)
           -> usbip://127.0.0.1:3241/1-1
           -> remote bus/dev: 001/001
           -> serial: 
           -> mode: zero-copy
Port 02: device in use at Full Speed(12Mbps)
         unknown vendor : unknown product (ffff:aec1)
           -> usbip://127.0.0.1:3241/1-1
           -> remote bus/dev: 001/001
           -> serial: 
           -> mode: zero-copy
Port 03: device in use at High Speed(480Mbps)
         unknown vendor : unknown product (1234:5678)
           -> usbip://192.168.1.9:3240/2-1
";

    #[test]
    fn finds_every_port_of_our_mic_only() {
        assert_eq!(our_ports(TWO), vec![1, 2]);
    }

    #[test]
    fn nothing_attached() {
        assert_eq!(our_ports("Imported USB devices\n====================\n"), Vec::<u32>::new());
    }
}
