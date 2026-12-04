// Self-install. A roommic.exe built with the "bundle" feature is its own
// installer: started from anywhere but its install folder, it copies itself
// to %LOCALAPPDATA%\Programs\RoomMic, installs usbip-win2's signed driver,
// the Visual C++ runtime and a firewall rule for the partner link in one
// admin step, registers an uninstall entry and a Start-menu shortcut, and
// starts the installed copy. `--uninstall` undoes all of it.

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RoomMic";
const FIREWALL_RULE: &str = "RoomMic partner";
const LEGACY_FIREWALL_RULE: &str = "Rust AEC partner";
const UDE_HWID: &str = r"ROOT\USBIP_WIN2\UDE";
/// Written when this installer put the driver in (and so may take it out).
const DRIVER_MARKER: &str = "driver-installed-by-roommic";

#[cfg(feature = "bundle")]
const FILES: &[(&str, &[u8])] = &[
    ("usbip.exe", include_bytes!("../resources/bundle/usbip.exe")),
    ("devnode.exe", include_bytes!("../resources/bundle/devnode.exe")),
    ("libusbip.dll", include_bytes!("../resources/bundle/libusbip.dll")),
    ("resources.dll", include_bytes!("../resources/bundle/resources.dll")),
    ("usbip2_filter.inf", include_bytes!("../resources/bundle/usbip2_filter.inf")),
    ("usbip2_filter.sys", include_bytes!("../resources/bundle/usbip2_filter.sys")),
    ("usbip2_filter.cat", include_bytes!("../resources/bundle/usbip2_filter.cat")),
    ("usbip2_ude.inf", include_bytes!("../resources/bundle/usbip2_ude.inf")),
    ("usbip2_ude.sys", include_bytes!("../resources/bundle/usbip2_ude.sys")),
    ("usbip2_ude.cat", include_bytes!("../resources/bundle/usbip2_ude.cat")),
    ("vc_redist.x64.exe", include_bytes!("../resources/bundle/vc_redist.x64.exe")),
    ("LICENSE-usbip-win2.txt", include_bytes!("../resources/usbip-win2-LICENSE.txt")),
];

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    base.join("Programs").join("RoomMic")
}

/// usbip.exe: our installed copy, else a separate usbip-win2 install.
pub fn usbip_exe() -> PathBuf {
    let ours = install_dir().join("usbip").join("usbip.exe");
    if ours.is_file() { ours } else { PathBuf::from(r"C:\Program Files\USBip\usbip.exe") }
}

fn shortcut(name: &str) -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    base.join(r"Microsoft\Windows\Start Menu\Programs").join(name)
}

/// Runs a program without a console window; Err unless its exit code is in `ok`.
fn run(exe: impl AsRef<std::ffi::OsStr>, args: &[&str], ok: &[i32]) -> Result<()> {
    let exe = exe.as_ref();
    let status = Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .status()
        .with_context(|| format!("starting {}", exe.to_string_lossy()))?;
    let code = status.code().unwrap_or(-1);
    ensure!(ok.contains(&code), "{} {} exited with {code}", exe.to_string_lossy(), args.join(" "));
    Ok(())
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Runs `exe arg` elevated (one UAC prompt) and waits; Err if declined or failed.
fn elevated(exe: &Path, arg: &str) -> Result<()> {
    let script = format!(
        "exit (Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru).ExitCode",
        ps_quote(&exe.to_string_lossy()),
        ps_quote(arg)
    );
    run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &script], &[0])
        .context("the admin step was declined or failed")
}

fn exe_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.parent().context("exe has no folder")?.to_path_buf())
}

/// True when this exe runs from its install folder.
pub fn running_installed() -> bool {
    exe_dir().is_ok_and(|d| d.to_string_lossy().eq_ignore_ascii_case(&install_dir().to_string_lossy()))
}

/// The user's part of the install: files, the admin step, uninstall entry,
/// shortcut, then start the installed copy.
#[cfg(feature = "bundle")]
pub fn install() -> Result<()> {
    let dir = install_dir();
    let usb = dir.join("usbip");
    fs::create_dir_all(&usb)?;
    let exe = dir.join("roommic.exe");
    let old_dir = dir.with_file_name("rust-aec");
    let migrating = old_dir.is_dir();
    stop_installed("roommic", &exe)
        .context("Exit RoomMic from its tray icon, then run setup again")?;
    if migrating {
        stop_installed("rust-aec", &old_dir.join("rust-aec.exe"))
            .context("Exit the previous installation from its tray icon, then run setup again")?;
        copy_legacy_settings(&old_dir, &dir)?;
    }
    fs::copy(std::env::current_exe()?, &exe)
        .context("replacing roommic.exe")?;
    fs::write(dir.join("THIRD_PARTY_NOTICES"), include_bytes!("../THIRD_PARTY_NOTICES"))?;
    for (name, bytes) in FILES {
        fs::write(usb.join(name), bytes).with_context(|| format!("writing {name}"))?;
    }
    // An update over a working install needs no admin prompt.
    let admin = if system_ready() { Ok(()) } else { elevated(&exe, "--install-system") };
    fs::remove_file(usb.join("vc_redist.x64.exe")).ok();
    admin.with_context(|| format!("see {}", dir.join("install.log").display()))?;
    let exe_s = exe.to_string_lossy().into_owned();
    let uninstall = format!("\"{exe_s}\" --uninstall");
    let dir_s = dir.to_string_lossy().into_owned();
    for (name, kind, value) in [
        ("DisplayName", "REG_SZ", "RoomMic"),
        ("DisplayIcon", "REG_SZ", exe_s.as_str()),
        ("DisplayVersion", "REG_SZ", env!("CARGO_PKG_VERSION")),
        ("InstallLocation", "REG_SZ", dir_s.as_str()),
        ("UninstallString", "REG_SZ", uninstall.as_str()),
        ("NoModify", "REG_DWORD", "1"),
        ("NoRepair", "REG_DWORD", "1"),
    ] {
        run("reg", &["add", UNINSTALL_KEY, "/v", name, "/t", kind, "/d", value, "/f"], &[0])?;
    }
    let lnk = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut({});$s.TargetPath={};$s.Save()",
        ps_quote(&shortcut("RoomMic.lnk").to_string_lossy()),
        ps_quote(&exe_s)
    );
    run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &lnk], &[0])?;
    if migrating {
        let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if run("reg", &["query", run_key, "/v", "RustAEC"], &[0]).is_ok() {
            crate::autostart::enable_autostart_for(&exe)?;
            run("reg", &["delete", run_key, "/v", "RustAEC", "/f"], &[0])?;
        }
        let old_uninstall = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustAEC";
        if run("reg", &["query", old_uninstall], &[0]).is_ok() {
            run("reg", &["delete", old_uninstall, "/f"], &[0])?;
        }
        let old_shortcut = shortcut("Rust AEC.lnk");
        if old_shortcut.try_exists()? {
            fs::remove_file(old_shortcut)?;
        }
        let _ = fs::remove_dir_all(&old_dir);
    }
    Command::new(&exe).current_dir(&dir).spawn()?;
    Ok(())
}

#[cfg(feature = "bundle")]
fn stop_installed(process: &str, exe: &Path) -> Result<()> {
    let stop = format!(
        "Get-Process {process} -ErrorAction SilentlyContinue | Where-Object Path -eq {} | Stop-Process -Force -ErrorAction Stop; Start-Sleep -Milliseconds 500",
        ps_quote(&exe.to_string_lossy())
    );
    run("powershell", &["-NoProfile", "-NonInteractive", "-Command", &stop], &[0])
}

#[cfg(any(feature = "bundle", test))]
fn copy_legacy_settings(old_dir: &Path, dir: &Path) -> Result<()> {
    let old_config = old_dir.join("rust-aec.cfg");
    let config = dir.join(crate::config::FILE_NAME);
    if !config.try_exists()? && old_config.try_exists()? {
        let pending = config.with_extension("cfg.migrating");
        fs::copy(&old_config, &pending).context("copying the legacy settings")?;
        fs::rename(&pending, &config).context("saving the migrated settings")?;
    }
    if old_dir.join("driver-installed-by-rust-aec").is_file() {
        fs::write(dir.join(DRIVER_MARKER), "")?;
    }
    Ok(())
}

/// The elevated part, run as `--install-system` / `--uninstall-system` by
/// the installed exe. Logs to install.log beside it.
pub fn system(install: bool) -> i32 {
    let log = exe_dir().map(|d| d.join("install.log")).unwrap_or_default();
    let result = if install { system_install() } else { system_uninstall() };
    let line = match &result {
        Ok(()) => format!("{} ok\n", if install { "install" } else { "uninstall" }),
        Err(e) => format!("{} failed: {e:#}\n", if install { "install" } else { "uninstall" }),
    };
    let _ = fs::OpenOptions::new().create(true).append(true).open(&log).and_then(|mut f| {
        std::io::Write::write_all(&mut f, line.as_bytes())
    });
    result.is_err() as i32
}

/// Driver, firewall rule and VC++ runtime are all in place.
#[cfg(feature = "bundle")]
fn system_ready() -> bool {
    let vc = r"HKLM\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64";
    driver_present()
        && run("netsh", &["advfirewall", "firewall", "show", "rule", &format!("name={FIREWALL_RULE}")], &[0]).is_ok()
        && !legacy_firewall_present()
        && run("reg", &["query", vc, "/v", "Installed"], &[0]).is_ok()
}

fn legacy_firewall_present() -> bool {
    run("netsh", &["advfirewall", "firewall", "show", "rule", &format!("name={LEGACY_FIREWALL_RULE}")], &[0]).is_ok()
}

fn driver_present() -> bool {
    run("sc", &["query", "usbip2_ude"], &[0]).is_ok()
}

fn system_install() -> Result<()> {
    let dir = exe_dir()?;
    let usb = dir.join("usbip");
    // 1638: a newer runtime is already installed; 3010: needs a restart.
    run(usb.join("vc_redist.x64.exe"), &["/install", "/quiet", "/norestart"], &[0, 1638, 3010])?;
    if !driver_present() {
        let filter = usb.join("usbip2_filter.inf");
        run("pnputil", &["/add-driver", &filter.to_string_lossy(), "/install"], &[0, 3010])?;
        let ude = usb.join("usbip2_ude.inf");
        run(usb.join("devnode.exe"), &["install", &ude.to_string_lossy(), UDE_HWID], &[0])?;
        fs::write(dir.join(DRIVER_MARKER), "")?;
    }
    let exe = std::env::current_exe()?;
    let _ = run("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}")], &[0, 1]);
    run(
        "netsh",
        &[
            "advfirewall", "firewall", "add", "rule",
            &format!("name={FIREWALL_RULE}"), "dir=in", "action=allow", "protocol=UDP",
            &format!("localport={}", crate::partner::protocol::PORT),
            &format!("program={}", exe.to_string_lossy()),
        ],
        &[0],
    )?;
    if legacy_firewall_present() {
        run("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={LEGACY_FIREWALL_RULE}")], &[0])?;
    }
    Ok(())
}

fn system_uninstall() -> Result<()> {
    let dir = exe_dir()?;
    let _ = run("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}")], &[0, 1]);
    if dir.join(DRIVER_MARKER).is_file() {
        let usb = dir.join("usbip");
        let _ = run(usb.join("usbip.exe"), &["detach", "--all"], &[0]);
        let _ = run(usb.join("devnode.exe"), &["remove", UDE_HWID, "root"], &[0]);
        let windir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        for inf in oem_infs(&windir.join("INF"), &["usbip2_ude.sys", "usbip2_filter.sys"]) {
            let name = inf.file_name().unwrap_or_default().to_string_lossy().into_owned();
            run("pnputil", &["/delete-driver", &name, "/uninstall", "/force"], &[0, 3010])?;
        }
    }
    Ok(())
}

/// `--uninstall`, from Windows' installed-apps list.
pub fn uninstall() -> Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe_dir()?;
    if !running_installed() {
        bail!("run the uninstall from Windows' installed apps");
    }
    let pid = format!("PID ne {}", std::process::id());
    let _ = run("taskkill", &["/F", "/FI", "IMAGENAME eq roommic.exe", "/FI", &pid], &[0, 128]);
    elevated(&exe, "--uninstall-system")?;
    let _ = crate::autostart::disable_autostart();
    let _ = run("reg", &["delete", UNINSTALL_KEY, "/f"], &[0]);
    let _ = fs::remove_file(shortcut("RoomMic.lnk"));
    // The folder holds this running exe: delete it once we have exited.
    Command::new("cmd")
        .arg("/c")
        .raw_arg(format!("ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display()))
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    Ok(())
}

/// INF files in `inf_dir` (Windows\INF) that install any of `sys_names`:
/// the published oemNN.inf names of our drivers. INF files are UTF-16 or
/// 8-bit, so both encodings are searched.
pub fn oem_infs(inf_dir: &Path, sys_names: &[&str]) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(inf_dir) else { return Vec::new() };
    let wanted: Vec<String> = sys_names.iter().map(|s| s.to_ascii_lowercase()).collect();
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            name.starts_with("oem") && name.ends_with(".inf")
        })
        .filter(|p| {
            let Ok(bytes) = fs::read(p) else { return false };
            let text = if bytes.starts_with(&[0xff, 0xfe]) {
                let wide: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&wide)
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let text = text.to_ascii_lowercase();
            wanted.iter().any(|w| text.contains(w.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_settings_and_driver_ownership_without_overwriting_new_settings() {
        let root = std::env::temp_dir().join(format!("roommic-migration-{}", std::process::id()));
        let old = root.join("old");
        let new = root.join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join("rust-aec.cfg"), "output=usbip").unwrap();
        fs::write(old.join("driver-installed-by-rust-aec"), "").unwrap();

        copy_legacy_settings(&old, &new).unwrap();
        let config = new.join(crate::config::FILE_NAME);
        assert_eq!(fs::read_to_string(&config).unwrap(), "output=usbip");
        assert!(new.join(DRIVER_MARKER).is_file());

        fs::write(&config, "output=cable").unwrap();
        copy_legacy_settings(&old, &new).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), "output=cable");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_our_drivers_in_both_encodings() {
        let dir = std::env::temp_dir().join(format!("raec-inf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let utf16: Vec<u8> = "\u{feff}[Files]\r\nusbip2_ude.sys\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(dir.join("oem7.inf"), utf16).unwrap();
        std::fs::write(dir.join("oem8.inf"), "[Files]\r\nUSBIP2_FILTER.SYS\r\n").unwrap();
        std::fs::write(dir.join("oem9.inf"), "[Files]\r\nother.sys\r\n").unwrap();
        std::fs::write(dir.join("machine.inf"), "usbip2_ude.sys").unwrap();
        let mut got: Vec<String> = oem_infs(&dir, &["usbip2_ude.sys", "usbip2_filter.sys"])
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        got.sort();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got, ["oem7.inf", "oem8.inf"]);
    }
}
