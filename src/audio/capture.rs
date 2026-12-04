// Microphone WASAPI capture thread.

use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMOPTIONS_RAW,
    AudioCategory_Other, AudioClientProperties, IAudioCaptureClient, IAudioClient, IAudioClient2,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_Devices_AudioDevice_RawProcessingSupported;
use windows::Win32::System::Com::STGM;
use windows::core::Interface;
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::aec::SAMPLE_RATE;
use crate::audio::device::{self, CoTaskMemGuard, HandleGuard};
use crate::audio::pcm::{convert_to_f32_mono_into, resample_into, resize_zeroed};
use crate::sync::AudioProducer;

/// Run the microphone capture loop. Pushes f32 samples into `producer`.
/// Blocks until `stop` is set to true.
pub fn capture_loop(
    device_id: &str,
    mut producer: AudioProducer,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mm_device = device::open_device_by_id(device_id)?;
    unsafe {
        let audio_client: IAudioClient = mm_device.Activate(CLSCTX_ALL, None)?;
        // RAW: the mic as the device delivers it, before Windows' effects
        // (enhancements, limiters, noise suppression). Her limited copy
        // (flat at -4 dBFS, 2026-12-04) could not be removed where it was
        // limited, and anyone may have effects on. Windows' documented way
        // for apps that do their own echo cancellation; only where the
        // device says it supports raw processing.
        // ponytail: ROOMMIC_NO_RAW=1 is a diagnostic A/B switch.
        let raw = std::env::var_os("ROOMMIC_NO_RAW").is_none() && mm_device
            .OpenPropertyStore(STGM(0))
            .and_then(|s| s.GetValue(&PKEY_Devices_AudioDevice_RawProcessingSupported))
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false);
        if raw {
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: AudioCategory_Other,
                Options: AUDCLNT_STREAMOPTIONS_RAW,
            };
            audio_client.cast::<IAudioClient2>()?.SetClientProperties(&props)?;
        }
        println!("[mic] raw capture: {raw}");
        crate::live::event(format!("Mic captured {}", if raw { "raw, before Windows' effects" } else { "with Windows' effects (no raw mode on this mic)" }), false);

        let pwfx = CoTaskMemGuard::new(audio_client.GetMixFormat()?);
        let wfx = &*pwfx.get();

        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            100_000, // 10ms in 100ns units
            0,
            pwfx.get(),
            None,
        )?;

        let event = HandleGuard::new(CreateEventW(None, false, false, None)?);
        audio_client.SetEventHandle(event.get())?;

        let capture_client: IAudioCaptureClient = audio_client.GetService()?;

        audio_client.Start()?;

        let device_channels = wfx.nChannels as usize;
        let device_rate = wfx.nSamplesPerSec as usize;
        let bits = wfx.wBitsPerSample;
        let mut mono_buf = Vec::new();
        let mut resampled_buf = Vec::new();

        while !stop.load(Ordering::Relaxed) {
            let _ = WaitForSingleObject(event.get(), 20);

            let mut packet_size = capture_client.GetNextPacketSize()?;
            while packet_size > 0 {
                let mut buffer = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                capture_client.GetBuffer(&mut buffer, &mut num_frames, &mut flags, None, None)?;

                let frames = num_frames as usize;

                // AUDCLNT_BUFFERFLAGS_SILENT (0x2): buffer content is undefined.
                let samples = if flags & 0x2 != 0 {
                    resize_zeroed(&mut mono_buf, frames);
                    mono_buf.as_slice()
                } else {
                    convert_to_f32_mono_into(buffer, frames, device_channels, bits, &mut mono_buf);
                    mono_buf.as_slice()
                };

                let samples = if device_rate != SAMPLE_RATE {
                    resample_into(samples, device_rate, SAMPLE_RATE, &mut resampled_buf);
                    resampled_buf.as_slice()
                } else {
                    samples
                };

                producer.push(samples);

                capture_client.ReleaseBuffer(num_frames)?;
                packet_size = capture_client.GetNextPacketSize()?;
            }
        }

        audio_client.Stop()?;
    }
    Ok(())
}
