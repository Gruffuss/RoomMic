# RoomMic — Agent Guidelines

## Project Overview

Real-time Acoustic Echo Cancellation (AEC) for Windows. Captures microphone + speaker loopback via WASAPI, runs WebRTC AEC3 (sonora), and outputs clean audio to a USB/IP microphone or a virtual audio cable for apps such as Discord, Zoom and Teams. Runs as a system tray application.

## Architecture

```
Main thread:       GPUI event loop (src/ui.rs) + system tray icon (src/tray.rs)
Engine thread:     AEC processing loop (src/engine.rs)
  loopback-capture: WASAPI loopback → ref_ring
  mic-capture:      WASAPI capture → mic_ring (stops on Pause)
  output:           out_ring → USB/IP microphone or WASAPI cable renderer
Activity source:    USB streaming alt settings or WASAPI cable session callbacks
```

- **Main thread**: Runs GPUI's application loop (`ui::run`, `QuitMode::Explicit`). GPUI's Windows loop is `GetMessageW(None)` + `DispatchMessageW`, so it also pumps the tray's hidden `HWND_MESSAGE` window; `tray::install` runs before the loop and `tray::uninstall` after it. A tray left click (or **Open RoomMic**) sends on an `async_channel` that a GPUI task awaits to open or focus the one settings window. A right click sends the cursor position, and `src/tray_menu.rs` draws the menu as GPUI popup windows. Exit sends `Shutdown` and calls `cx.quit()`; `WM_CLOSE` on the tray window does the same, so stopping the app that way removes the icon (a forced kill leaves a dead icon until it is hovered). Both the tray and the window send `EngineCommand` to the engine thread via `crossbeam-channel`, through the shared functions in `src/controls.rs`.
- **Engine thread**: Owns the AEC processor + audio threads + ring buffers. The reference pipeline (loopback-capture + render) and AEC state can stay warm across `EngineCommand::Pause`/`Resume`; only `MicCapture` is torn down on `Pause`, so the real microphone is released while long-lived allocations stay stable. While paused, loopback still drains WASAPI but discards data, render writes silence with `AUDCLNT_BUFFERFLAGS_SILENT`, and the engine thread blocks on the next command instead of polling. Resume latency for restarting mic capture is still ~50–100 ms.
- **USB/IP microphone** serves a mono 48 kHz, 16-bit PCM UAC1 device on loopback TCP port 3241. The server and output ring stay up while selected, including across pause, device refresh and speaker changes. Streaming interface 1 alt 1 sends `Resume`. Alt 0, configuration changes and disconnect send `Pause` when the stream is active.
- **Cable session monitor thread** registers `IAudioSessionNotification` only on capture endpoints with the same parent PnP devnode as the configured cable render endpoint. Each callback re-queries the OS for the live active session count; own-process sessions (RoomMic's MicCapture) are excluded by PID. `IAudioSessionEvents` keepers are deduplicated by session-instance ID and pruned on disconnect/expiry so repeated pause/resume or external session churn does not grow memory usage over time. Sends `Resume`/`Pause` to the engine only when state changes.
- **Inter-thread comms**: Lock-free SPSC ring buffers (`ringbuf` crate), 200ms capacity. Commands via `crossbeam-channel`.
- **Processing**: 10ms frames (480 samples @ 48kHz). AEC via `sonora` (pure-Rust WebRTC AEC3 port).
- **Audio API**: WASAPI directly via the `windows` crate (v0.58). Windows-only.

## Key Files

| File | Purpose |
|---|---|
| `src/main.rs` | CLI parsing, device selection (with cable filtering), tray + engine startup |
| `src/engine.rs` | `AudioEngine` — AEC processing loop, `RefPipeline`/`MicCapture` lifecycle, `EngineCommand` handling (`SetAecEnabled(false)` keeps processing so the filters stay adapted, but outputs the raw mic frame) |
| `src/audio/session_monitor.rs` | COM callback session monitor — detects recording sessions via `IAudioSessionNotification`/`IAudioSessionEvents`, sends `Resume`/`Pause` to engine |
| `src/tray.rs` | Win32 system tray icon (no menu of its own), `TrayEvent`s to the GPUI side, `TrayState` shared with engine (`aec_enabled` and `mic_active` are written by the engine) |
| `src/tray_menu.rs` | The tray right-click menu and its flyouts, drawn by GPUI as exact-size popup windows |
| `src/ui.rs` | Settings window (GPUI via `gpui-kit` 0.12.0); re-reads `TrayState` every 500 ms and the Live card's values every 100 ms while open |
| `src/live.rs` | Peaks, queue fills and the last 8 engine events, written by the engine and read by the Live card |
| `src/controls.rs` | Actions shared by the tray menu and the window: device choices, selection, echo switch, autostart |
| `src/autostart.rs` | Registry-based Windows autostart (`HKCU\...\Run`) |
| `src/audio/device.rs` | WASAPI device enumeration, substring matching, virtual cable detection |
| `src/audio/capture.rs` | Mic capture thread (shared mode, event-driven, 10ms buffer) |
| `src/audio/loopback.rs` | Speaker loopback capture (`AUDCLNT_STREAMFLAGS_LOOPBACK`) |
| `src/audio/pcm.rs` | Reusable PCM scratch helpers for conversion/resampling/zero-fill |
| `src/audio/render.rs` | Writes clean audio to the virtual cable render endpoint |
| `src/usbip_mic/server.rs` | Loopback USB/IP listener, isochronous scheduling and PCM sink |
| `src/usbip_mic/protocol.rs` | USB/IP management and URB encoding |
| `src/usbip_mic/device.rs` | Mic-only UAC1 descriptors and control requests |
| `src/usbip_mic/ring.rs` | Bounded PCM buffer that keeps the newest samples and zero-fills short reads |
| `src/usbip_mic/setup.rs` | First-run usbip-win2 attach and stash (no elevation) |
| `src/partner/protocol.rs` | Partner link packets (`RAEC` v1) on UDP port 3242 |
| `src/partner/jitter.rs` | Partner audio buffer: sequence placement, adaptive resampling against clock drift |
| `src/partner/link.rs` | LAN discovery (Hello broadcast), pairing, raw-mic streaming, online/offline |
| `src/aec/align.rs` | Measures each reference's delay against the mic and delays each so both lead equally (sonora shares one delay estimate) |
| `src/aec/mod.rs` | `AecProcessor` wrapping `sonora::AudioProcessing`; `tuned_aec3()` holds the AEC3 tuning both cancellers run |
| `src/aec/speaker_stage.rs` | Tests only: the speaker canceller on its own, its known-answer case (word starts, quiet end of the voice, echo left) and replays of AEC3 tunings V0-V5 |
| `src/sync/mod.rs` | `AudioRingBuf` — SPSC ring buffer wrapper |
| `build.rs` | Embeds the icons in `resources/app.rc` via `embed-resource`: `app.ico` (1, echo on), `idle.ico` (2), `echo-off.ico` (3); `resources/make_icons.py` draws them. The tray icon switches between them with the engine's state (`tray::show_state`) |

## CLI Usage

```
roommic.exe [--verbose] [mic_name] [speaker_name] [output_name]
```

- `--verbose` / `-v`: Open a dedicated console window for diagnostic output (device lists, buffer levels, peak levels every 2s). Ctrl+C in that window exits the app.
- All positional arguments are optional substring matches (case-insensitive).
- **mic_name**: Microphone device. Default: first real (non-virtual-cable) capture device.
- **speaker_name**: Speaker for loopback. Default: Windows default render device.
- `output_name` accepts `usbip`, `RoomMic (USB/IP)`, or a cable render device's friendly name. CLI choices take precedence over `roommic.cfg`. Auto-detection prefers USB/IP when `C:\Program Files\USBip\usbip.exe` exists and otherwise looks for VB-Cable.

## USB/IP microphone setup

Install [usbip-win2](https://github.com/vadimgrn/usbip-win2). No setup step and no elevation: when the USB/IP output starts, RoomMic serves bus ID `1-1` on `127.0.0.1:3241`, runs `usbip.exe --tcp-port 3241 attach -r 127.0.0.1 -b 1-1` on every start (so the mic appears at once instead of after the driver's 30 s reattach delay), and runs `usbip.exe port --stash` once if `usbip.exe list --stashed` does not list it, so the mic also returns at driver load. Both commands work unelevated (measured 2026-12-04).

Start `.\target\release\roommic.exe` and select **Output → RoomMic (USB/IP)** if a cable choice is saved. The config file stores the selection as `output=usbip`. Wait for the driver to reattach and select **Microphone (RoomMic)** in the recording app.

## Virtual cable fallback

Install [VB-Audio Virtual Cable](https://vb-audio.com/Cable/), select **CABLE Input** as RoomMic's output and select **CABLE Output** as the recording app's input.

## Key Design Decisions

- **GUI subsystem (`#![windows_subsystem = "windows"]`)**: No console window on startup. With `--verbose`, allocates a dedicated console window via `AllocConsole()`. This gives reliable Ctrl+C support. Note: `AttachConsole(ATTACH_PARENT_PROCESS)` was attempted but GUI subsystem processes do not receive `CTRL_C_EVENT` even after attaching, so a dedicated window is the only reliable approach.
- **No tray crate**: The icon uses Win32 directly (`Shell_NotifyIconW`) via the `windows` crate. GPUI draws the right-click menu.
- **Mic auto-selection** excludes names containing "cable", "roommic", or the legacy device name to avoid feeding a virtual microphone back into itself.
- **Device hot-swap** rebuilds the affected audio pipeline. The USB/IP listener stays up until the output changes away from USB/IP or the app exits. Mic-device changes also reset the warm AEC state so the next resume cannot reuse filters adapted to the previous microphone. The AEC re-adapts in ~1-2 seconds.
- **Shared state**: `TrayState` (device lists + current selections) is protected by `Arc<Mutex<>>`, accessed by the tray menu, the settings window and the engine. Device changes reach an open window through an `IMMNotificationClient` (`audio::device::DeviceWatch`).
- **On-demand pipeline**: The reference pipeline is started on demand and may stay alive while idle so pause/resume cycles do not repeatedly churn long-lived allocations. `MicCapture` is still stopped whenever all external recording sessions end, which keeps the real microphone handle (and the in-use indicator) released while idle.
- **WASAPI session event lifetime**: `IAudioSessionManager2::RegisterSessionNotification` and `IAudioSessionControl::RegisterAudioSessionNotification` do **not** `AddRef` the callback objects. The caller must hold strong references for the entire monitoring period. In `session_monitor.rs`, `IAudioSessionNotification` objects are stored in `_keepers` and `IAudioSessionEvents` objects in `SharedState::session_events`; dropping either silently kills all callbacks.
- **Session callback dedupe/prune**: Session-event keepers are keyed by `IAudioSessionControl2::GetSessionInstanceIdentifier()` when available. This prevents duplicate registrations between startup enumeration and `OnSessionCreated`, and lets the monitor unregister/drop expired or disconnected callbacks before the keeper vector can grow indefinitely.
- **Counter-free session detection**: Rather than maintaining a local active-session count (which can drift on missed events or late startup), each callback calls `count_active_sessions()` to query the OS directly. Sessions owned by the current process (PID match via `IAudioSessionControl2::GetProcessId`) are excluded so MicCapture's own session cannot prevent a self-Pause.

## Development Notes

- All audio conversion handles both f32 and i16 PCM formats, with mono mixdown and naive linear resampling when device sample rate != 48kHz.
- The `sonora` crate is the AEC engine (pure Rust WebRTC AEC3 port).
- Loopback capture uses WASAPI's built-in loopback mode — no extra virtual device needed for capturing speaker output.
- **AEC3 tuning**: both cancellers run AEC3's default plus WebRTC's own newest-mode values for the suppressor's gain dynamics and near-end reaction (max_inc_factor 100, max_dec_factor_lf 0, dominant near-end trigger 2 blocks; `NeuralResidualEchoEstimatorImpl::AdjustConfig`, webrtc e10cd19640), set in `tuned_aec3()` in `src/aec/mod.rs` and passed through sonora's `echo_canceller3_config`. `speaker_tuning_keeps_word_starts` is the known-answer test for the speaker canceller.
- `sonora` is used as released (0.3.x from crates.io, no local fork). Until 0.4.4 the app carried a patched `sonora-aec3` 0.1.0 in `vendor/` for a filter-shrink panic that `sonora` 0.2.0 fixed upstream.

## Known Issues

*(none)*

## Robustness

- **AUDCLNT_BUFFERFLAGS_SILENT**: When WASAPI marks a capture buffer as silent (flag `0x2`), the buffer contents are undefined. Both `capture.rs` and `loopback.rs` push clean zeros instead.
- **Zero-filled reusable buffers**: The PCM scratch buffers in `audio/pcm.rs` are fully zeroed before silent packets or short reads are reused, so stale samples cannot leak back into capture/render output.
- **Gap-free render output**: The render thread always writes a full WASAPI buffer, zero-padding any shortfall from the ring buffer. While paused it releases the buffer with `AUDCLNT_BUFFERFLAGS_SILENT` instead of manually clearing memory, which keeps CPU usage low without risking stale audio.
