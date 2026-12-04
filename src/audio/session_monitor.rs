// Session monitor: fully callback-driven, counter-free.
//
// Every relevant audio session callback (creation, state change, disconnect)
// calls recheck(), which queries the OS directly for the current active
// session count and sends Resume or Pause if the state changed.
//
// No internal counter is maintained — the OS is the single source of truth.
// This makes the monitor correct regardless of startup order, missed events,
// or rapid session churn.
//
// Device targeting: the monitor is given the render-side device ID (e.g. CABLE
// Input). At startup it reads that device's parent PnP device — the device
// all its endpoints hang under.  Only capture endpoints with the same parent
// are watched, so sessions on unrelated microphones
// (second real mic, webcam, etc.) are never counted.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::Win32::Foundation::BOOL;
use windows::Win32::Media::Audio::eCapture;
use windows::Win32::Media::Audio::{
    AudioSessionDisconnectReason, AudioSessionState, AudioSessionStateActive,
    AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice, IMMDeviceCollection,
    IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::{PCWSTR, implement};
use windows_core::Interface;

use crate::engine::EngineCommand;
use crate::tray::TrayState;

// ---------------------------------------------------------------------------
// Shared state — no counter, just the last command we sent.
// ---------------------------------------------------------------------------

struct SharedState {
    /// Parent PnP device of the output render device (e.g. CABLE Input).
    /// Only capture endpoints with this parent are watched.
    /// None = no output device; monitor registers nothing and stays paused.
    watch_parent: Mutex<Option<String>>,
    cmd_tx: Sender<EngineCommand>,
    /// true = we last sent Resume; false = we last sent Pause (or haven't sent yet).
    engine_running: AtomicBool,
    verbose: bool,
    /// WASAPI does NOT AddRef IAudioSessionEvents on RegisterAudioSessionNotification;
    /// the caller must keep the objects alive for the duration of monitoring.
    session_events: Mutex<Vec<SessionEventKeeper>>,
    /// Set by disconnect/expiry callbacks so the monitor loop can unregister and
    /// drop stale session callbacks instead of letting the keeper Vec grow forever.
    needs_prune: AtomicBool,
}

unsafe impl Send for SharedState {}
unsafe impl Sync for SharedState {}

struct SessionEventKeeper {
    instance_id: Option<String>,
    session: IAudioSessionControl,
    evts: IAudioSessionEvents,
}

// ---------------------------------------------------------------------------
// Parent PnP device lookup.
// ---------------------------------------------------------------------------

/// PnP instance ID of the device an endpoint belongs to (e.g. `ROOT\\MEDIA\\0000`
/// for VB-Cable). The render and capture endpoints of one device share it.
/// ContainerID is not used: virtual devices (VB-Cable, NVIDIA Broadcast) all
/// carry the same placeholder ContainerID, so it cannot tell them apart.
unsafe fn get_parent_devnode(device: &IMMDevice) -> Option<String> {
    let id = unsafe { pwstr_to_string_and_free(device.GetId().ok()?) }?;
    let endpoint: Vec<u16> = format!("SWD\\MMDEVAPI\\{id}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut node = 0u32;
    let mut parent = 0u32;
    let mut buf = [0u16; 256]; // MAX_DEVICE_ID_LEN is 200
    unsafe {
        if CM_Locate_DevNodeW(&mut node, PCWSTR(endpoint.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
            != CR_SUCCESS
            || CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS
            || CM_Get_Device_IDW(parent, &mut buf, 0) != CR_SUCCESS
        {
            return None;
        }
    }
    let len = buf.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Given the device ID of a render endpoint, return its parent PnP device.
fn resolve_watch_parent(output_render_id: &str) -> Option<String> {
    unsafe {
        let device = crate::audio::device::open_device_by_id(output_render_id).ok()?;
        get_parent_devnode(&device)
    }
}

// ---------------------------------------------------------------------------
// Recheck: ask the OS for the real count, send command only on change.
// ---------------------------------------------------------------------------

fn recheck(state: &SharedState) {
    // COM may not be initialized on the callback thread — initialize lazily.
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    let watch_parent = state.watch_parent.lock().unwrap().clone();
    let active = count_active_sessions(watch_parent.as_deref());

    if com_initialized {
        unsafe {
            CoUninitialize();
        }
    }

    if active > 0 {
        if !state.engine_running.swap(true, Ordering::SeqCst) {
            if state.verbose {
                eprintln!("[monitor] {} active session(s) → Resume", active);
            }
            let _ = state.cmd_tx.send(EngineCommand::Resume);
        }
    } else {
        if state.engine_running.swap(false, Ordering::SeqCst) {
            if state.verbose {
                eprintln!("[monitor] 0 active sessions → Pause");
            }
            let _ = state.cmd_tx.send(EngineCommand::Pause);
        }
    }
}

unsafe fn pwstr_to_string_and_free(pwstr: windows_core::PWSTR) -> Option<String> {
    if pwstr.0.is_null() {
        return None;
    }
    let text = unsafe { pwstr.to_string() }.ok();
    unsafe {
        CoTaskMemFree(Some(pwstr.0 as *const _));
    }
    text
}

fn session_instance_id(session: &IAudioSessionControl) -> Option<String> {
    let session2 = session.cast::<IAudioSessionControl2>().ok()?;
    unsafe { pwstr_to_string_and_free(session2.GetSessionInstanceIdentifier().ok()?) }
}

fn same_session(
    entry: &SessionEventKeeper,
    session: &IAudioSessionControl,
    instance_id: Option<&str>,
) -> bool {
    match (entry.instance_id.as_deref(), instance_id) {
        (Some(existing), Some(current)) => existing == current,
        _ => Interface::as_raw(&entry.session) == Interface::as_raw(session),
    }
}

fn prune_session_events_locked(events: &mut Vec<SessionEventKeeper>) {
    events.retain(|entry| {
        let keep = matches!(
            unsafe { entry.session.GetState() },
            Ok(state) if state != AudioSessionStateExpired
        );
        if !keep {
            unsafe {
                let _ = entry
                    .session
                    .UnregisterAudioSessionNotification(&entry.evts);
            }
        }
        keep
    });
}

fn prune_expired_sessions(state: &SharedState) {
    let mut events = state.session_events.lock().unwrap();
    prune_session_events_locked(&mut events);
}

fn register_session_events(state: &Arc<SharedState>, session: &IAudioSessionControl) {
    let instance_id = session_instance_id(session);

    {
        let mut events = state.session_events.lock().unwrap();
        prune_session_events_locked(&mut events);
        if events
            .iter()
            .any(|entry| same_session(entry, session, instance_id.as_deref()))
        {
            return;
        }
    }

    let evts: IAudioSessionEvents = SessionEvents {
        state: Arc::downgrade(state),
    }
    .into();
    if unsafe { session.RegisterAudioSessionNotification(&evts) }.is_err() {
        return;
    }

    let mut events = state.session_events.lock().unwrap();
    prune_session_events_locked(&mut events);
    if events
        .iter()
        .any(|entry| same_session(entry, session, instance_id.as_deref()))
    {
        unsafe {
            let _ = session.UnregisterAudioSessionNotification(&evts);
        }
        return;
    }

    events.push(SessionEventKeeper {
        instance_id,
        session: session.clone(),
        evts,
    });
}

// ---------------------------------------------------------------------------
// Count active sessions on capture endpoints with the target parent PnP device.
// Returns 0 if no parent device is configured.
// ---------------------------------------------------------------------------

fn count_active_sessions(watch_parent: Option<&str>) -> usize {
    let Some(target) = watch_parent else {
        return 0;
    };
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return 0;
        };

        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return 0;
        };
        let collection: IMMDeviceCollection = collection;

        let dev_count = match collection.GetCount() {
            Ok(n) => n,
            Err(_) => return 0,
        };
        let mut active = 0usize;

        for i in 0..dev_count {
            let device: IMMDevice = match collection.Item(i) {
                Ok(d) => d,
                Err(_) => continue,
            };

            // Filter by parent device: only watch the virtual cable's capture endpoint(s).
            match get_parent_devnode(&device) {
                Some(p) if p == target => {} // match — proceed
                _ => continue,                        // no match — skip
            }

            let manager: IAudioSessionManager2 = match device.Activate(CLSCTX_ALL, None) {
                Ok(m) => m,
                Err(_) => continue,
            };

            let Ok(session_enum) = manager.GetSessionEnumerator() else {
                continue;
            };
            let session_enum: IAudioSessionEnumerator = session_enum;
            let session_count = match session_enum.GetCount() {
                Ok(c) => c,
                Err(_) => continue,
            };

            for j in 0..session_count {
                let session: IAudioSessionControl = match session_enum.GetSession(j) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                if !matches!(session.GetState(), Ok(s) if s == AudioSessionStateActive) {
                    continue;
                }
                // Exclude sessions owned by this process.
                if let Ok(s2) = session.cast::<IAudioSessionControl2>() {
                    if s2.GetProcessId().ok() == Some(GetCurrentProcessId()) {
                        continue;
                    }
                }
                active += 1;
            }
        }

        active
    }
}

// ---------------------------------------------------------------------------
// Per-session events — every event triggers a recheck.
// ---------------------------------------------------------------------------

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    state: Weak<SharedState>,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: *const windows::core::GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: *const windows::core::GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        _: f32,
        _: BOOL,
        _: *const windows::core::GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const windows::core::GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _: *const windows::core::GUID,
        _: *const windows::core::GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, new_state: AudioSessionState) -> windows::core::Result<()> {
        if let Some(state) = self.state.upgrade() {
            if new_state == AudioSessionStateExpired {
                state.needs_prune.store(true, Ordering::Release);
            }
            recheck(&state);
        }
        Ok(())
    }

    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows::core::Result<()> {
        if let Some(state) = self.state.upgrade() {
            state.needs_prune.store(true, Ordering::Release);
            recheck(&state);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Per-device session creation notification.
// ---------------------------------------------------------------------------

#[implement(IAudioSessionNotification)]
struct SessionNotification {
    state: Arc<SharedState>,
}

impl IAudioSessionNotification_Impl for SessionNotification_Impl {
    fn OnSessionCreated(
        &self,
        new_session: Option<&IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        if let Some(session) = new_session {
            register_session_events(&self.state, session);
        }
        recheck(&self.state);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Register IAudioSessionNotification + existing-session events on the
// capture endpoints with the target parent PnP device.
// Returns no keepers if no parent device is configured.
// Returns keepers that must stay alive for the duration of the session.
// ---------------------------------------------------------------------------

fn register_all(
    watch_parent: Option<&str>,
    state: &Arc<SharedState>,
) -> Vec<(IAudioSessionManager2, IAudioSessionNotification)> {
    let mut keepers = Vec::new();
    let Some(target) = watch_parent else {
        return keepers;
    };
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return keepers;
        };

        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return keepers;
        };
        let collection: IMMDeviceCollection = collection;

        let dev_count = match collection.GetCount() {
            Ok(n) => n,
            Err(_) => return keepers,
        };

        for i in 0..dev_count {
            let device: IMMDevice = match collection.Item(i) {
                Ok(d) => d,
                Err(_) => continue,
            };

            match get_parent_devnode(&device) {
                Some(p) if p == target => {}
                _ => continue,
            }

            let manager: IAudioSessionManager2 = match device.Activate(CLSCTX_ALL, None) {
                Ok(m) => m,
                Err(_) => continue,
            };

            let notif: IAudioSessionNotification = SessionNotification {
                state: Arc::clone(state),
            }
            .into();
            if manager.RegisterSessionNotification(&notif).is_ok() {
                keepers.push((manager.clone(), notif));
            }

            // Register events on sessions that already exist.
            let Ok(session_enum) = manager.GetSessionEnumerator() else {
                continue;
            };
            let session_enum: IAudioSessionEnumerator = session_enum;
            let session_count = match session_enum.GetCount() {
                Ok(c) => c,
                Err(_) => continue,
            };
            for j in 0..session_count {
                let session: IAudioSessionControl = match session_enum.GetSession(j) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                register_session_events(state, &session);
            }
        }
    }
    keepers
}

fn unregister_all(
    keepers: &mut Vec<(IAudioSessionManager2, IAudioSessionNotification)>,
    state: &Arc<SharedState>,
) {
    for (manager, notif) in keepers.drain(..) {
        unsafe {
            let _ = manager.UnregisterSessionNotification(&notif);
        }
    }

    let mut events = state.session_events.lock().unwrap();
    for entry in events.drain(..) {
        unsafe {
            let _ = entry
                .session
                .UnregisterAudioSessionNotification(&entry.evts);
        }
    }
}

fn rebind_monitor(
    state: &Arc<SharedState>,
    keepers: &mut Vec<(IAudioSessionManager2, IAudioSessionNotification)>,
    current_output_id: &mut Option<String>,
    new_output_id: Option<String>,
) {
    if *current_output_id == new_output_id {
        return;
    }

    unregister_all(keepers, state);
    let watch_parent = new_output_id.as_deref().and_then(resolve_watch_parent);
    {
        let mut watch = state.watch_parent.lock().unwrap();
        *watch = watch_parent.clone();
    }
    state.needs_prune.store(false, Ordering::Release);
    *keepers = register_all(watch_parent.as_deref(), state);
    *current_output_id = new_output_id;

    if state.verbose {
        match &watch_parent {
            Some(p) => eprintln!("[monitor] rebound to parent device {}", p),
            None => eprintln!("[monitor] no output device after rebind"),
        }
        eprintln!("[monitor] registered on {} device(s)", keepers.len());
    }

    recheck(state);
}

// ---------------------------------------------------------------------------
// Public entry point.
// ---------------------------------------------------------------------------

/// `output_render_id`: device ID of the render endpoint RoomMic writes to
/// (e.g. CABLE Input). The monitor watches capture endpoints with the same
/// parent PnP device.
pub fn session_monitor_loop(
    output_render_id: Option<String>,
    cmd_tx: Sender<EngineCommand>,
    tray_state: Arc<Mutex<TrayState>>,
    stop: Arc<AtomicBool>,
    verbose: bool,
) {
    let _com = crate::audio::device::com_init().expect("COM init failed in session-monitor thread");

    let mut current_output_id = output_render_id;
    let watch_parent = current_output_id
        .as_deref()
        .and_then(resolve_watch_parent);

    if verbose {
        match &watch_parent {
            Some(p) => eprintln!("[monitor] watching parent device {}", p),
            None => {
                eprintln!("[monitor] no output device — monitor inactive (engine stays paused)")
            }
        }
    }

    let state = Arc::new(SharedState {
        watch_parent: Mutex::new(watch_parent.clone()),
        cmd_tx,
        engine_running: AtomicBool::new(false),
        verbose,
        session_events: Mutex::new(Vec::new()),
        needs_prune: AtomicBool::new(false),
    });

    let mut keepers = register_all(watch_parent.as_deref(), &state);

    if verbose {
        eprintln!("[monitor] registered on {} device(s)", keepers.len());
    }

    recheck(&state);
    let mut last_recheck = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
        let latest_output_id = tray_state.lock().unwrap().current_output_id.clone();
        rebind_monitor(
            &state,
            &mut keepers,
            &mut current_output_id,
            latest_output_id,
        );
        if state.needs_prune.swap(false, Ordering::AcqRel) {
            prune_expired_sessions(&state);
        }
        if last_recheck.elapsed() >= Duration::from_secs(2) {
            recheck(&state);
            last_recheck = Instant::now();
        }
    }

    unregister_all(&mut keepers, &state);
}
