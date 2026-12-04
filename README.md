# RoomMic

<img src="resources/icon.svg" width="80" align="right" alt="RoomMic icon">

Real-time Acoustic Echo Cancellation for Windows. Removes speaker echo from your microphone and outputs clean audio to a virtual microphone that other apps (Discord, Zoom, Teams, OBS) can use.

Runs as a **system tray application**. Click the tray icon to open the settings window.

## How It Works

```
Physical Mic ─────► AEC Engine ─────► USB/IP Mic ─────► Recording app
Speaker Output ───► echo reference      or VB-Cable
```

1. Captures your microphone and speaker output simultaneously.
2. Runs WebRTC AEC3 echo cancellation to remove the speaker signal from the mic.
3. Sends clean audio to the USB/IP microphone or to VB-Cable.
4. The recording app reads from the selected virtual microphone.

## Install

Windows 10/11. Download `RoomMic-setup.exe` from [Releases](https://github.com/Gruffuss/RoomMic/releases/latest) and run it. It installs everything it needs (the USB/IP microphone driver, the Visual C++ runtime and a firewall rule) after one Administrator prompt. Then pick **Microphone (RoomMic)** as the input in Discord, Zoom or any other app.

Updates: the settings window shows an update button when a new release is out.

## Build from source

Needs the Rust toolchain (`cargo`). A source build without the installer needs [usbip-win2](https://github.com/vadimgrn/usbip-win2) or [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) installed separately.

### Build the installer

With the bundle files in `resources/bundle`, run the following in PowerShell.

```powershell
cargo build --release --features bundle --target-dir target/bundle
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target/bundle/release/roommic.exe dist/RoomMic-setup.exe
```

The installer is `dist\RoomMic-setup.exe`. To run from a source build without the installer, follow the steps below.

### 1. Build

```sh
cargo build --release
```

### 2. Set up the output

For USB/IP, install usbip-win2. On its first USB/IP run RoomMic attaches its microphone and runs `usbip port --stash` by itself, without Administrator rights; later runs reuse the saved attachment.

For VB-Cable, install VB-Audio Virtual Cable and select **CABLE Input** as the RoomMic output.

### 3. Run

```sh
# Normal mode — runs as a tray icon, no console window
cargo run --release

# Verbose mode — opens a dedicated console window with diagnostics
cargo run --release -- --verbose
```

The program starts immediately even if no devices are detected (e.g. when launched at startup before audio drivers are ready, or via Remote Desktop). It waits silently and starts the AEC pipeline automatically when all required devices become available — on session unlock or physical console login.

Device selections made via the tray menu are saved to `roommic.cfg` (next to the executable) and restored on the next launch.

### 4. Set the Virtual Mic in Your App

In Discord, Zoom, Teams, OBS, or any app:

- Go to **audio / voice settings**
- Set **Input Device** to **Microphone (RoomMic)** for USB/IP or **CABLE Output** for VB-Cable. Select **Output → RoomMic (USB/IP)** in the RoomMic tray if a cable preference is saved.

Your app now receives echo-cancelled audio.

## Usage

```
roommic.exe [--verbose] [mic_name] [speaker_name] [output_name]
```

### Flags

| Flag | Description |
|---|---|
| `--verbose`, `-v` | Open a dedicated console for diagnostics. Ctrl+C in that window exits the app. |

### Positional Arguments

All positional arguments are optional. Each is a case-insensitive substring matched against the device's friendly name. If an argument is omitted, the last saved choice from `roommic.cfg` is used (if the device is still present), then auto-detection, then wait.

| Argument | Default | Example |
|---|---|---|
| `mic_name` | First real (non-cable) microphone | `"Realtek"` |
| `speaker_name` | Windows default speakers | `"Speakers"` |
| `output_name` | USB/IP when usbip-win2 is installed, otherwise VB-Cable | `usbip` or `"CABLE Input"` |

**Examples:**

```sh
# Use all defaults (auto-detect everything, tray icon only)
roommic.exe

# Verbose mode with all defaults
roommic.exe --verbose

# Specify microphone only
roommic.exe "Realtek Microphone"

# Specify all three devices with verbose output
roommic.exe --verbose "Realtek" "Speakers (Realtek)" "CABLE Input"
```

## Settings Window

Left-click the tray icon (or pick **Open RoomMic** in its menu) to open the settings window. It shows the same choices as the tray menu (microphone, speaker, output, Start with Windows, Exit), whether an app is recording from RoomMic right now, and an **Echo cancellation** switch. A **Live** card shows two level meters, **Mic in** and **Clean out**: while sound plays from your speakers and you are quiet, Clean out should stay well below Mic in. Its **Details** show how much audio waits in each queue and the latest events (paused, resumed, devices refreshed, errors). With the USB/IP output selected, a line under Output says whether Windows has the USB mic connected. With the switch off, the recording app hears your raw microphone, echo included, which makes it easy to compare on and off in Discord's Mic Test. Echo cancellation is always on when RoomMic starts. Closing the window leaves RoomMic running in the tray. The window follows Windows' light or dark setting.

## System Tray

The application runs in the Windows notification area (system tray). Right-click the tray icon to:

- **Open RoomMic** — Open the settings window
- **Microphone** — Select which capture device to use (radio-button selection; shows "No devices found" if none are active)
- **Speaker (Loopback)** — Select which render device to capture system audio from
- **Output** selects the USB/IP microphone or a cable render device.
- **Echo cancellation** — Turn echo cancellation off or on (the microphone stays live)
- **Start with Windows** — Toggle automatic startup (adds/removes a registry entry in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)
- **Help** — A link to this project's page
- **Exit** — Stop the AEC engine and quit

The tray icon shows the state: teal while an app records with echo cancellation on, grey when idle, orange while recording with it off.

Device changes take effect immediately. The USB/IP server stays connected while its output remains selected. Device lists are refreshed each time the menu is opened. **Selections are saved to `roommic.cfg`** next to the executable and restored on the next launch.

### Remote Desktop & Startup Behaviour

- When launched with no audio devices available (e.g. Remote Desktop, early autostart), the app starts silently with a tray icon and waits.
- On **session unlock** or **physical console login**, it re-enumerates devices and starts the pipeline automatically.
- No error dialogs or crashes — the app is always running and ready.

## Project Structure

```
src/
  main.rs              # CLI parsing, device selection, tray + engine startup
  ui.rs                # Settings window (GPUI), runs the app's main loop
  controls.rs          # Actions shared by the tray menu and the window
  engine.rs            # AEC processing loop + audio thread management
  tray.rs              # Win32 system tray icon
  tray_menu.rs         # Tray right-click menu, drawn by GPUI
  live.rs              # Levels, queues and events for the window's Live card
  config.rs            # Load/save device selections to roommic.cfg
  autostart.rs         # Windows registry autostart (HKCU Run key)
  audio/
    device.rs          # WASAPI device enumeration, cable filtering
    capture.rs         # Microphone capture thread
    loopback.rs        # Speaker loopback capture thread
    pcm.rs             # Reusable PCM conversion/resampling scratch helpers
    render.rs          # Clean audio output thread (writes to virtual cable)
    session_monitor.rs # WASAPI session callbacks → Resume/Pause mic on demand
  usbip_mic/           # USB/IP server, UAC1 mic, PCM buffer and one-time setup
  partner/             # Partner mic: LAN discovery, pairing, mic streaming, drift-corrected buffer
  aec/align.rs         # Per-reference delay measurement and alignment
  aec/
    mod.rs             # AEC processor (sonora WebRTC AEC3)
  sync/
    mod.rs             # Lock-free ring buffers for inter-thread audio
build.rs               # Embeds app.ico via Windows resource compiler
resources/
  icon.svg             # Application icon (the window's mark)
  make_icons.py        # Draws the three tray icons (needs Pillow)
  app.ico              # Icon: echo cancellation on (also the .exe icon)
  idle.ico             # Tray icon while nothing records
  echo-off.ico         # Tray icon while recording with echo cancellation off
  app.rc               # Windows resource script
vendor/
  sonora-aec3/         # Patched fork of sonora-aec3 (off-by-one fix in adaptive_fir_filter.rs)
```

## Technical Details

| Property | Value |
|---|---|
| Audio API | WASAPI (Windows Audio Session API) |
| AEC Engine | [sonora](https://crates.io/crates/sonora) — pure Rust WebRTC AEC3 |
| Sample rate | 48 kHz |
| Frame size | 480 samples (10ms) |
| Channels | Mono (downmixed internally) |
| Format support | f32 and i16 PCM |
| Buffer size | 200ms ring buffers |
| Rust edition | 2024 |

### Architecture

```
Main thread:       GPUI event loop (settings window) + system tray icon
Engine thread:     AEC processing loop
  loopback-capture: speaker capture → reference buffer
  mic-capture:      microphone → mic buffer (stops on Pause)
  output:           output buffer → USB/IP mic or virtual cable
Activity source:   USB streaming alt settings or WASAPI cable session callbacks
```

Commands flow from the tray to the engine via a crossbeam channel (`SetMicDevice`, `SetSpeakerDevice`, `SetOutputDevice`, `SetAecEnabled`, `RefreshDevices`, `Shutdown`). Device changes trigger a full pipeline restart. `RefreshDevices` is sent automatically on Windows session unlock and console connect events (via `WTSRegisterSessionNotification`).

For USB/IP, Windows starts capture by selecting alternate setting 1 on the streaming interface. Closing the stream or disconnecting releases the physical microphone while the server keeps listening.

For VB-Cable, the session monitor pairs the render and capture endpoints by their parent PnP device. It registers `IAudioSessionNotification` only on the matching capture endpoint (CABLE Output), ignoring all unrelated microphones and webcams. Existing and newly created session callbacks are deduplicated by session-instance ID, and expired/disconnected callback keepers are pruned so long recording-session churn does not grow memory usage over time. When any external program opens CABLE Output for recording, the callback fires instantly (~0 ms), the engine resumes AEC processing and starts mic capture if needed. When all recording sessions end, the microphone is released immediately while the reference pipeline stays warm; the paused render thread writes silence via `AUDCLNT_BUFFERFLAGS_SILENT`, loopback discards data, and the engine blocks on the next command instead of polling.

## Partner Mic

When two people sit in one room, each one's mic picks up the other's voice through the air, so the other people in a call hear them twice and each hears themselves back. With RoomMic running on both PCs, the two copies pair over the home network and each sends its raw mic to the other; each copy then cancels the other person's voice from its own mic, next to the speaker echo.

1. Start RoomMic on both PCs. On the first start Windows asks whether to allow it on the network: allow it on private networks.
2. In the settings window, the **Partner** card lists the other PC by its computer name. Click **Pair** on one PC and **Accept** on the other.
3. The card shows **linked** while the other copy is running and **offline** when it stops. **Unpair** ends the pairing on both.

The pairing is saved and comes back on the next start. RoomMic measures how late the partner's audio arrives (a wireless headset can add tens of ms) and holds your mic back by that plus 40 ms, so the partner's audio arrives before their voice does through the air. The window's events show the hold whenever it changes; your voice reaches the call that much later. Audio travels unencrypted on UDP port 3242 inside the local network.

## Config File

Device selections are automatically saved to `roommic.cfg` in the same directory as the executable whenever you change a device from the tray menu. On the next launch the saved IDs are restored (if the devices are still present), falling back to auto-detection otherwise.

```ini
mic=<WASAPI endpoint ID>
speaker=<WASAPI endpoint ID>
output=usbip
self_id=<this copy's partner-link id>
partner_id=<the paired copy's id>
partner_name=<the paired PC's name>
```

A WASAPI render endpoint ID also works as the `output` value for the cable fallback. Selection priority is CLI, then saved config, then auto-detection when there is no saved choice.

You can delete `roommic.cfg` to reset all devices to auto-detect.

## Troubleshooting

**No tray menu submenus show a device**
- The cable or mic drivers may not have initialised yet. Wait a moment and right-click again — the list refreshes each time.
- Alternatively, lock and unlock the session to trigger an automatic device refresh.

**No echo cancellation effect**
- Make sure the correct speaker device is selected under **Speaker (Loopback)** — it must be the device actually playing audio.
- Make sure **Output (Cable)** is set to **CABLE Input**.

**Other app still hears echo**
- Confirm the app's input device is set to **CABLE Output**, not your physical microphone.

**Tray icon not visible**
- Check the Windows notification area overflow (click the ^ arrow in the taskbar).
- Run with `--verbose` to see console output and verify the program is running.

**Works via Remote Desktop but not physically (or vice versa)**
- Lock and unlock the session — this triggers a device refresh and restarts the pipeline.

## Credits

- RoomMic began as a fork of [DeviesVi/rust-aec](https://github.com/DeviesVi/rust-aec), the original Windows echo canceller.
- [Virtual-Cables](https://github.com/tarekwasfy01/Virtual-Cables) provided the USB/IP server and USB audio device ported to RoomMic.
- [usbip-win2](https://github.com/vadimgrn/usbip-win2) provides the bundled Windows USB/IP driver and tools.
- [sonora](https://crates.io/crates/sonora) provides the Rust port of WebRTC AEC3. RoomMic uses a patched copy of `sonora-aec3` in `vendor/sonora-aec3`.

See [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES) for the full licence notices.
