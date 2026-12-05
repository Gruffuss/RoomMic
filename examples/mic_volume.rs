//! Diagnostic: what a capture endpoint's Windows volume does.
//! Prints whether the device does the volume in hardware, its range, and (with --measure)
//! the quiet-room floor in RAW mode at the current level and 12 dB lower, then restores the level.
//! If the floor drops by the full 12 dB the volume is a plain scale of the digitised signal;
//! if it drops by less, part of the floor comes after the gain (real gain before the converter).
//! cargo run --release --example mic_volume -- [name substring, default "Trust"] [--measure]
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::Interface;

fn rms_db(dev: &IMMDevice, secs: f32) -> f32 {
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
        let props = AudioClientProperties {
            cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: AudioCategory_Other,
            Options: AUDCLNT_STREAMOPTIONS_RAW,
        };
        let _ = client.cast::<IAudioClient2>().unwrap().SetClientProperties(&props);
        let wfx = client.GetMixFormat().unwrap();
        let (ch, rate, bits) = ((*wfx).nChannels as usize, (*wfx).nSamplesPerSec as f32, (*wfx).wBitsPerSample);
        assert_eq!(bits, 32, "expects the float mix format");
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, wfx, None).unwrap();
        let cap: IAudioCaptureClient = client.GetService().unwrap();
        client.Start().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300)); // settle
        let (mut sum, mut n, mut skip) = (0f64, 0usize, true);
        let want = (secs * rate) as usize;
        while n < want {
            std::thread::sleep(std::time::Duration::from_millis(10));
            while cap.GetNextPacketSize().unwrap() > 0 {
                let (mut p, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut p, &mut frames, &mut flags, None, None).unwrap();
                if !skip && flags & 0x2 == 0 {
                    let s = std::slice::from_raw_parts(p as *const f32, frames as usize * ch);
                    for f in s.chunks_exact(ch) {
                        sum += (f[0] as f64).powi(2);
                        n += 1;
                    }
                }
                cap.ReleaseBuffer(frames).unwrap();
            }
            skip = false; // drop what queued during the settle
        }
        client.Stop().unwrap();
        (10.0 * (sum / n as f64 + 1e-20).log10()) as f32
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let measure = args.iter().any(|a| a == "--measure");
    let query = args.iter().find(|a| !a.starts_with("--")).cloned().unwrap_or("Trust".into()).to_lowercase();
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
            let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let hw = vol.QueryHardwareSupport().unwrap();
            let (mut lo, mut hi, mut step) = (0f32, 0f32, 0f32);
            vol.GetVolumeRange(&mut lo, &mut hi, &mut step).unwrap();
            let db = vol.GetMasterVolumeLevel().unwrap();
            let scalar = vol.GetMasterVolumeLevelScalar().unwrap();
            let (mut cur, mut steps) = (0u32, 0u32);
            vol.GetVolumeStepInfo(&mut cur, &mut steps).unwrap();
            println!("{name}");
            println!("  hardware support mask {hw:#x} (1 = volume in hardware, 2 = mute, 4 = meter)");
            println!("  range {lo:.2} .. {hi:.2} dB, step {step:.3} dB, {steps} steps");
            println!("  now {db:.2} dB (scalar {scalar:.3}, step {cur})");
            if measure {
                let ctx = std::ptr::null();
                let low = (db - 12.0).max(lo);
                let a = rms_db(&dev, 4.0);
                vol.SetMasterVolumeLevel(low, ctx).unwrap();
                let b = rms_db(&dev, 4.0);
                vol.SetMasterVolumeLevel(db, ctx).unwrap();
                let c = rms_db(&dev, 4.0);
                println!("  floor at {db:.1} dB: {a:.1} dBFS; at {low:.1} dB: {b:.1} dBFS; back at {db:.1} dB: {c:.1} dBFS");
                println!("  level restored: {:.2} dB", vol.GetMasterVolumeLevel().unwrap());
            }
        }
    }
}
