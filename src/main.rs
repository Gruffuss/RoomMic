#![windows_subsystem = "windows"]

// RoomMic Virtual Microphone
//
// Captures microphone audio (WASAPI), captures speaker loopback (WASAPI),
// runs echo cancellation (sonora AEC3), and outputs clean audio to a
// USB/IP microphone or a virtual audio cable.
//
// Runs as a system tray application. Pass --verbose for console diagnostics.

mod aec;
mod audio;
mod autostart;
mod config;
mod controls;
mod engine;
mod install;
mod live;
mod sync;
mod tray;
mod tray_menu;
mod ui;
mod update;
mod partner;
mod usbip_mic;

use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};

use crate::audio::device;
use crate::engine::{AudioEngine, EngineCommand};
use crate::tray::TrayState;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--install-system") => std::process::exit(install::system(true)),
        Some("--uninstall-system") => std::process::exit(install::system(false)),
        Some("--uninstall") => {
            match install::uninstall() {
                Ok(()) => show_box("RoomMic was removed.", false),
                Err(e) => show_box(&format!("RoomMic uninstall failed:\n{e:#}"), true),
            }
            return;
        }
        _ => {}
    }
    #[cfg(feature = "bundle")]
    if !install::running_installed() {
        if let Err(e) = install::install() {
            show_box(&format!("RoomMic setup failed:\n{e:#}"), true);
            std::process::exit(1);
        }
        return;
    }
    let verbose = std::env::args().any(|a| a == "--verbose" || a == "-v");

    match run(verbose) {
        Ok(()) => {}
        Err(e) => {
            let msg = format!("RoomMic error:\n{:#}", e);
            if verbose {
                eprintln!("{}", msg);
            } else {
                // Show a message box since the console may be gone.
                show_error_box(&msg);
            }
            std::process::exit(1);
        }
    }
}

fn show_error_box(msg: &str) {
    show_box(msg, true);
}

fn show_box(msg: &str, error: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW};
    use windows::core::PCWSTR;
    let wide_msg: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    let wide_title: Vec<u16> = "RoomMic"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide_msg.as_ptr()),
            PCWSTR(wide_title.as_ptr()),
            MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION },
        );
    }
}

fn run(verbose: bool) -> Result<()> {
    unsafe {
        if verbose {
            // Allocate a dedicated console window for diagnostics.
            // Closing this window (or pressing Ctrl+C in it) exits the app.
            // ponytail: output already redirected (to a file) keeps going there.
            let out = windows::Win32::System::Console::GetStdHandle(windows::Win32::System::Console::STD_OUTPUT_HANDLE);
            if !out.is_ok_and(|h| !h.is_invalid() && !h.0.is_null()) {
                let _ = windows::Win32::System::Console::AllocConsole();
            }
        } else {
            // Free any console inherited from a parent shell.
            let _ = windows::Win32::System::Console::FreeConsole();
        }
    }

    // Use STA COM on main thread (required for Win32 message pump / shell).
    // Audio threads will init their own MTA COM.
    unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        )
        .ok()
        .context("CoInitializeEx (STA)")?;
    }

    // --- Device enumeration ---
    let capture_devices = device::list_capture_devices()?;
    let render_devices = device::list_render_devices()?;

    if verbose {
        println!("=== Capture devices (microphones) ===");
        for d in &capture_devices {
            println!("  [{}] {}", d.index, d.name);
        }
        println!("=== Render devices (speakers / virtual cables) ===");
        for d in &render_devices {
            println!("  [{}] {}", d.index, d.name);
        }
        println!();
    }

    // --- CLI device selection ---
    let args: Vec<String> = std::env::args().collect();
    // Skip flags like --verbose when looking for positional args.
    let positional: Vec<&str> = args[1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();

    let mic_query = positional.first().copied();
    let speaker_query = positional.get(1).copied();
    let output_query = positional.get(2).copied();

    // Load persisted device choices (priority: CLI arg > saved config > auto-detect).
    let cfg = config::load();

    // Select mic: CLI arg > saved config ID > default (if not a cable) > first real mic.
    // Returns None when no mic is available (e.g. Remote Desktop with no audio).
    let cfg_mic = cfg.mic.clone();
    let preferred_mic_id: Option<String> = if let Some(q) = mic_query {
        Some(device::find_device_id_by_name(&capture_devices, q).context("Mic device not found")?)
    } else {
        cfg_mic.clone()
    };
    let mic_id: Option<String> = if let Some(id) = preferred_mic_id.as_ref() {
        if capture_devices.iter().any(|d| d.id == *id) {
            if verbose {
                println!(
                    "Mic: loaded from config ({})",
                    device::device_name_by_id(&capture_devices, id)
                );
            }
            Some(id.clone())
        } else {
            if verbose {
                println!("Preferred mic is not present, waiting for it to return.");
            }
            None
        }
    } else {
        match device::default_capture_device_id() {
            Ok(default_id) => {
                let default_name = device::device_name_by_id(&capture_devices, &default_id);
                if device::is_auto_mic_excluded(&default_name) {
                    if verbose {
                        println!(
                            "Default capture device '{}' is virtual/redirected, looking for a real mic...",
                            default_name
                        );
                    }
                    device::find_real_capture_device(&capture_devices).ok()
                } else {
                    Some(default_id)
                }
            }
            Err(_) => {
                if verbose {
                    println!("No capture device found, starting without microphone.");
                }
                None
            }
        }
    };

    // Select speaker for loopback: CLI arg > saved config ID > default real render device.
    let cfg_speaker = cfg.speaker.clone();
    let preferred_speaker_id: Option<String> = if let Some(q) = speaker_query {
        Some(
            device::find_device_id_by_name(&render_devices, q)
                .context("Speaker device not found")?,
        )
    } else {
        cfg_speaker.clone()
    };
    let speaker_id: Option<String> = if let Some(id) = preferred_speaker_id.as_ref() {
        if render_devices.iter().any(|d| d.id == *id) {
            if verbose {
                println!(
                    "Speaker: loaded from config ({})",
                    device::device_name_by_id(&render_devices, id)
                );
            }
            Some(id.clone())
        } else {
            if verbose {
                println!("Preferred speaker is not present, waiting for it to return.");
            }
            None
        }
    } else {
        match device::default_render_device_id() {
            Ok(default_id) => render_devices
                .iter()
                .find(|d| d.id == default_id)
                .and_then(|d| {
                    if device::is_auto_speaker_excluded(&d.name) {
                        if verbose {
                            println!(
                                "Default render device '{}' is virtual/redirected, looking for a real speaker...",
                                d.name
                            );
                        }
                        None
                    } else {
                        Some(default_id)
                    }
                })
                .or_else(|| device::find_real_render_device(&render_devices).ok()),
            Err(_) => {
                if verbose {
                    println!("No render device found, starting without speaker.");
                }
                None
            }
        }
    };

    // CLI > saved output > USB/IP if installed > cable.
    let usbip_available = install::usbip_exe().is_file();
    let cfg_output = cfg.output.clone();
    let preferred_output_id: Option<String> = if let Some(q) = output_query {
        Some(device::find_output_by_name(&render_devices, q).context("Output device not found")?)
    } else {
        cfg_output.clone()
    };
    let output_id: Option<String> = if let Some(id) = preferred_output_id.as_ref() {
        if device::output_present(&render_devices, id) {
            Some(id.clone())
        } else {
            if verbose {
                println!("Preferred output is not present, waiting for it to return.");
            }
            None
        }
    } else {
        match device::find_auto_output(&render_devices, usbip_available) {
            Ok(id) => Some(id),
            Err(_) => {
                if verbose {
                    println!(
                        "No USB/IP microphone or virtual audio cable available, starting without output."
                    );
                }
                None
            }
        }
    };

    if verbose {
        match &mic_id {
            Some(id) => println!("Mic: {}", device::device_name_by_id(&capture_devices, id)),
            None => println!("Mic: (none)"),
        }
        match &speaker_id {
            Some(id) => println!(
                "Speaker: {}",
                device::device_name_by_id(&render_devices, id)
            ),
            None => println!("Speaker: (none)"),
        }
        match &output_id {
            Some(id) if id == usbip_mic::OUTPUT_ID => {
                println!("Output: {}", usbip_mic::OUTPUT_NAME)
            }
            Some(id) => println!("Output: {}", device::device_name_by_id(&render_devices, id)),
            None => println!("Output: (none)"),
        }
    }

    // --- Shared state and command channel ---
    let state = Arc::new(Mutex::new(TrayState {
        capture_devices,
        render_devices,
        preferred_mic_id: preferred_mic_id.or_else(|| mic_id.clone()),
        current_mic_id: mic_id,
        preferred_speaker_id: preferred_speaker_id.or_else(|| speaker_id.clone()),
        current_speaker_id: speaker_id,
        preferred_output_id: preferred_output_id.or_else(|| output_id.clone()),
        current_output_id: output_id,
        aec_enabled: true,
        auto_volume: cfg.auto_volume,
        noise: cfg.noise,
        mic_active: false,
        partner: match (cfg.partner_id, cfg.partner_name.clone()) {
            (Some(_), name) => partner::PartnerState::Paired { name: name.unwrap_or_default(), online: false },
            _ => partner::PartnerState::NotPaired { found: vec![], asked_by: None, asking: None },
        },
    }));

    let link = start_partner_link(&cfg, state.clone());

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<EngineCommand>();

    let engine = AudioEngine::new(cmd_rx, state.clone(), verbose, usbip_available, link)?;
    let engine_thread = thread::Builder::new()
        .name("aec-engine".into())
        .spawn(move || {
            if let Err(e) = engine.run() {
                eprintln!("[error] engine: {:#}", e);
            }
        })?;

    update::start_checker();
    let result = ui::run(state, cmd_tx.clone());
    let _ = cmd_tx.send(EngineCommand::Shutdown);
    engine_thread.join().ok();
    result
}

/// Starts the partner link and the thread that turns its events into the
/// window's state and the saved pairing. Without the port (another copy
/// running) RoomMic runs without a partner.
fn start_partner_link(
    cfg: &config::Config,
    state: Arc<Mutex<TrayState>>,
) -> Option<Arc<partner::link::Link>> {
    use partner::PartnerState;
    use partner::link::{Link, LinkEvent};
    use std::hash::{BuildHasher, Hasher};

    let name = config::host_name();
    let self_id = cfg.own_id(&name).unwrap_or_else(|| {
        let id = std::collections::hash_map::RandomState::new().build_hasher().finish();
        config::save_partner(id, None);
        id
    });
    let (tx, rx) = crossbeam_channel::unbounded();
    let link = match Link::start(self_id, name, cfg.partner_id, tx) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            live::event(format!("Partner link off: {e:#}"), true);
            return None;
        }
    };
    let _ = thread::Builder::new().name("partner-events".into()).spawn(move || {
        let mut found = Vec::new();
        for ev in rx {
            // Save before taking the lock: the UI thread waits on it.
            match &ev {
                LinkEvent::Paired { id, name } => config::save_partner(self_id, Some((*id, name))),
                LinkEvent::Unpaired => config::save_partner(self_id, None),
                _ => {}
            }
            let mut st = state.lock().unwrap();
            match ev {
                LinkEvent::PeersChanged(peers) => {
                    found = peers;
                    if let PartnerState::NotPaired { found: f, .. } = &mut st.partner {
                        *f = found.clone();
                    }
                }
                LinkEvent::PairAsked { id, name } => {
                    if let PartnerState::NotPaired { asked_by, .. } = &mut st.partner {
                        *asked_by = Some((id, name));
                    }
                }
                LinkEvent::Asking(who) => {
                    if let PartnerState::NotPaired { asking, .. } = &mut st.partner {
                        *asking = who;
                    }
                }
                LinkEvent::AskWithdrawn => {
                    if let PartnerState::NotPaired { asked_by, .. } = &mut st.partner {
                        *asked_by = None;
                    }
                }
                LinkEvent::Paired { name, .. } => {
                    live::event(format!("Paired with {name}"), false);
                    st.partner = PartnerState::Paired { name, online: true };
                }
                LinkEvent::Unpaired => {
                    live::event("Partner unpaired", false);
                    st.partner = PartnerState::NotPaired { found: found.clone(), asked_by: None, asking: None };
                }
                LinkEvent::Online(on) => {
                    if let PartnerState::Paired { online, name } = &mut st.partner {
                        *online = on;
                        live::event(format!("Partner {name} {}", if on { "linked" } else { "offline" }), !on);
                    }
                }
            }
        }
    });
    Some(link)
}
