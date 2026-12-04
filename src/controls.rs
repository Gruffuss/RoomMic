// Actions shared by the tray menu and the settings window, so the two can't drift.

use std::sync::Mutex;

use crossbeam_channel::Sender;

use crate::audio::device::{self, DeviceInfo};
use crate::autostart;
use crate::engine::EngineCommand;
use crate::tray::TrayState;
use crate::usbip_mic;

#[derive(Clone, PartialEq, Debug)]
pub struct Choice {
    pub id: String,
    pub name: String,
}

fn choices(devices: &[DeviceInfo]) -> Vec<Choice> {
    devices.iter().map(|d| Choice { id: d.id.clone(), name: d.name.clone() }).collect()
}

pub fn mic_choices(st: &TrayState) -> Vec<Choice> {
    choices(&st.capture_devices)
}

pub fn speaker_choices(st: &TrayState) -> Vec<Choice> {
    choices(&st.render_devices)
}

/// The USB/IP mic first, then every render device.
pub fn output_choices(st: &TrayState) -> Vec<Choice> {
    let mut out = vec![Choice { id: usbip_mic::OUTPUT_ID.into(), name: usbip_mic::OUTPUT_NAME.into() }];
    out.extend(choices(&st.render_devices));
    out
}

/// The name to show for the chosen device: "Not connected" when it is absent
/// (only its id is saved), "None" when nothing is chosen.
pub fn selected_label(choices: &[Choice], preferred: Option<&str>) -> String {
    match preferred {
        None => "None".into(),
        Some(id) => choices
            .iter()
            .find(|c| c.id == id)
            .map_or_else(|| "Not connected".into(), |c| c.name.clone()),
    }
}

pub fn select_mic(tx: &Sender<EngineCommand>, id: String) {
    let _ = tx.send(EngineCommand::SetMicDevice(id));
}

pub fn select_speaker(tx: &Sender<EngineCommand>, id: String) {
    let _ = tx.send(EngineCommand::SetSpeakerDevice(id));
}

pub fn select_output(tx: &Sender<EngineCommand>, id: String) {
    let _ = tx.send(EngineCommand::SetOutputDevice(id));
}

pub fn set_aec(tx: &Sender<EngineCommand>, on: bool) {
    let _ = tx.send(EngineCommand::SetAecEnabled(on));
}

pub fn set_auto_volume(tx: &Sender<EngineCommand>, state: &std::sync::Mutex<crate::tray::TrayState>, on: bool) {
    let _ = tx.send(EngineCommand::SetAutoVolume(on));
    state.lock().unwrap().auto_volume = on;
    crate::config::save_auto_volume(on);
}

/// `id`: an index into aec::NOISE_LEVELS, as text (the picker's value).
pub fn select_noise(tx: &Sender<EngineCommand>, id: String) {
    let Ok(level) = id.parse::<u8>() else { return };
    let _ = tx.send(EngineCommand::SetNoise(level));
    crate::config::save_noise(level);
}

pub fn noise_choices() -> Vec<Choice> {
    crate::aec::NOISE_LEVELS.iter().enumerate().map(|(i, n)| Choice { id: i.to_string(), name: n.to_string() }).collect()
}

pub fn pair_with(tx: &Sender<EngineCommand>, id: u64) {
    let _ = tx.send(EngineCommand::PairWith(id));
}

pub fn accept_pair(tx: &Sender<EngineCommand>, id: u64) {
    let _ = tx.send(EngineCommand::AcceptPair(id));
}

pub fn decline_pair(tx: &Sender<EngineCommand>) {
    let _ = tx.send(EngineCommand::DeclinePair);
}

pub fn cancel_pair(tx: &Sender<EngineCommand>) {
    let _ = tx.send(EngineCommand::CancelPair);
}

pub fn unpair(tx: &Sender<EngineCommand>) {
    let _ = tx.send(EngineCommand::Unpair);
}

/// Flips "Start with Windows" and returns the new state.
pub fn toggle_autostart() -> bool {
    if autostart::is_autostart_enabled() {
        let _ = autostart::disable_autostart();
    } else {
        let _ = autostart::enable_autostart();
    }
    autostart::is_autostart_enabled()
}

/// Re-reads the device lists from Windows into the shared state.
pub fn refresh_devices(state: &Mutex<TrayState>) {
    if let (Ok(capture), Ok(render)) = (device::list_capture_devices(), device::list_render_devices()) {
        let mut st = state.lock().unwrap();
        st.capture_devices = capture;
        st.render_devices = render;
    }
}

/// The update row's state; the newer release itself is `update::AVAILABLE`.
#[derive(Clone, PartialEq, Debug)]
pub enum UpdateStatus {
    /// Not checked by hand yet, or the last check's local time ("14:02").
    Idle(Option<String>),
    Checking,
    Downloading,
    /// The line to show; the error itself goes to the Live events.
    Failed(String),
}

pub static UPDATE: Mutex<UpdateStatus> = Mutex::new(UpdateStatus::Idle(None));

fn set_update(s: UpdateStatus) {
    *UPDATE.lock().unwrap() = s;
}

/// Check for updates: asks GitHub on a thread of its own.
pub fn check_for_update() {
    set_update(UpdateStatus::Checking);
    std::thread::spawn(|| match crate::update::check_now() {
        Ok(_) => {
            let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
            set_update(UpdateStatus::Idle(Some(format!("{:02}:{:02}", t.wHour, t.wMinute))));
        }
        Err(e) => {
            // The details (curl's message) go to the Live card's events.
            crate::live::event(format!("Update check: {e:#}"), false);
            set_update(UpdateStatus::Failed("Could not check GitHub; details under Live".into()));
        }
    });
}

/// Update: downloads the setup and starts it, which closes and replaces this copy.
pub fn install_update() {
    if *UPDATE.lock().unwrap() == UpdateStatus::Downloading {
        return;
    }
    set_update(UpdateStatus::Downloading);
    std::thread::spawn(|| {
        if let Err(e) = crate::update::install_latest() {
            crate::live::event(format!("Update failed: {e:#}"), true);
            set_update(UpdateStatus::Failed("Update failed; details under Live".into()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::device::DeviceInfo;
    use crate::tray::TrayState;
    use crate::usbip_mic;

    fn ch(id: &str, name: &str) -> Choice {
        Choice { id: id.into(), name: name.into() }
    }

    fn dev(index: usize, id: &str, name: &str) -> DeviceInfo {
        DeviceInfo { index, id: id.into(), name: name.into() }
    }

    #[test]
    fn selected_label_present_device() {
        assert_eq!(
            selected_label(&[ch("a", "Trust GXT 232 Microphone")], Some("a")),
            "Trust GXT 232 Microphone"
        );
    }

    #[test]
    fn selected_label_absent_device() {
        assert_eq!(selected_label(&[ch("a", "Mic A")], Some("gone")), "Not connected");
    }

    #[test]
    fn selected_label_nothing_chosen() {
        assert_eq!(selected_label(&[ch("a", "Mic A")], None), "None");
    }

    #[test]
    fn output_choices_start_with_usbip_mic() {
        let st = TrayState {
            capture_devices: vec![],
            render_devices: vec![dev(0, "spk", "Speakers"), dev(1, "cab", "CABLE Input")],
            preferred_mic_id: None,
            current_mic_id: None,
            preferred_speaker_id: None,
            current_speaker_id: None,
            preferred_output_id: None,
            current_output_id: None,
            aec_enabled: true,
            auto_volume: false,
            noise: 2,
            mic_active: false,
            partner: crate::partner::PartnerState::NotPaired { found: vec![], asked_by: None, asking: None },
        };
        let ids: Vec<String> = output_choices(&st).into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![usbip_mic::OUTPUT_ID.to_string(), "spk".into(), "cab".into()]);
    }
}
