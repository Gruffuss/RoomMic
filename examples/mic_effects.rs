//! Diagnostic: which effects Windows applies to a capture endpoint, per way of opening it
//! (default, communications, raw). Read-only: opens a stream, asks, closes; nothing is switched.
//! Only effects whose maker reports them (IAudioSystemEffects3) are listed.
//! cargo run --release --example mic_effects -- [name substring, default "Trust"]
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::Interface;

const NAMES: [(u128, &str); 19] = [
    (0x6f64adbe_8211_11e2_8c70_2c27d7f001fa, "acoustic echo cancellation"),
    (0x6f64adbf_8211_11e2_8c70_2c27d7f001fa, "noise suppression"),
    (0x6f64adc0_8211_11e2_8c70_2c27d7f001fa, "automatic gain control"),
    (0x6f64adc1_8211_11e2_8c70_2c27d7f001fa, "beamforming"),
    (0x6f64adc2_8211_11e2_8c70_2c27d7f001fa, "constant tone removal"),
    (0x6f64adc3_8211_11e2_8c70_2c27d7f001fa, "equalizer"),
    (0x6f64adc4_8211_11e2_8c70_2c27d7f001fa, "loudness equalizer"),
    (0x6f64adc5_8211_11e2_8c70_2c27d7f001fa, "bass boost"),
    (0x6f64adc6_8211_11e2_8c70_2c27d7f001fa, "virtual surround"),
    (0x6f64adc7_8211_11e2_8c70_2c27d7f001fa, "virtual headphones"),
    (0x6f64adc8_8211_11e2_8c70_2c27d7f001fa, "speaker fill"),
    (0x6f64adc9_8211_11e2_8c70_2c27d7f001fa, "room correction"),
    (0x6f64adca_8211_11e2_8c70_2c27d7f001fa, "bass management"),
    (0x6f64adcb_8211_11e2_8c70_2c27d7f001fa, "environmental effects"),
    (0x6f64adcc_8211_11e2_8c70_2c27d7f001fa, "speaker protection"),
    (0x6f64adcd_8211_11e2_8c70_2c27d7f001fa, "speaker compensation"),
    (0x6f64adce_8211_11e2_8c70_2c27d7f001fa, "dynamic range compression"),
    (0x6f64adcf_8211_11e2_8c70_2c27d7f001fa, "far-field beamforming"),
    (0x6f64add0_8211_11e2_8c70_2c27d7f001fa, "deep noise suppression"),
];

unsafe fn effects(dev: &IMMDevice, category: AUDIO_STREAM_CATEGORY, raw: bool) -> windows::core::Result<Vec<String>> {
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        eCategory: category,
        Options: if raw { AUDCLNT_STREAMOPTIONS_RAW } else { AUDCLNT_STREAMOPTIONS_NONE },
    };
    client.cast::<IAudioClient2>()?.SetClientProperties(&props)?;
    let wfx = client.GetMixFormat()?;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, wfx, None)?;
    CoTaskMemFree(Some(wfx as *const _));
    let manager: IAudioEffectsManager = client.GetService()?;
    let (mut list, mut n) = (std::ptr::null_mut::<AUDIO_EFFECT>(), 0u32);
    manager.GetAudioEffects(&mut list, &mut n)?;
    let out = unsafe { std::slice::from_raw_parts(list, n as usize) }
        .iter()
        .map(|e| {
            let id = e.id.to_u128();
            let name = NAMES.iter().find(|(g, _)| *g == id).map(|(_, n)| n.to_string()).unwrap_or(format!("{:?}", e.id));
            format!("{name}: {}{}", if e.state == AUDIO_EFFECT_STATE_ON { "on" } else { "off" }, if e.canSetState.as_bool() { ", an app may switch it" } else { "" })
        })
        .collect();
    unsafe { CoTaskMemFree(Some(list as *const _)) };
    Ok(out)
}

fn main() {
    let query = std::env::args().nth(1).unwrap_or("Trust".into()).to_lowercase();
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let all = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).unwrap();
        for i in 0..all.GetCount().unwrap() {
            let dev = all.Item(i).unwrap();
            let name = dev.OpenPropertyStore(STGM(0)).unwrap().GetValue(&PKEY_Device_FriendlyName).unwrap().to_string();
            if !name.to_lowercase().contains(&query) {
                continue;
            }
            println!("{name}");
            for (label, category, raw) in [
                ("default (how RoomMic opened it before RAW)", AudioCategory_Other, false),
                ("communications", AudioCategory_Communications, false),
                ("speech", AudioCategory_Speech, false),
                ("raw (how RoomMic opens it now)", AudioCategory_Other, true),
            ] {
                match effects(&dev, category, raw) {
                    Ok(e) if e.is_empty() => println!("  {label}: none reported"),
                    Ok(e) => println!("  {label}: {}", e.join("; ")),
                    Err(err) => println!("  {label}: could not ask ({err})"),
                }
            }
        }
    }
}
