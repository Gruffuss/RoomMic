// WASAPI device enumeration and selection.

use anyhow::{Context, Result, bail};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    eCapture, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::PWSTR;

/// Initialises COM (must be called once per thread before any WASAPI work).
pub fn com_init() -> Result<ComGuard> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .context("CoInitializeEx")
    }
    .map(|_| ComGuard)
}

pub struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

pub struct HandleGuard(HANDLE);

impl HandleGuard {
    pub fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub fn get(&self) -> HANDLE {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub struct CoTaskMemGuard<T>(*mut T);

impl<T> CoTaskMemGuard<T> {
    pub fn new(ptr: *mut T) -> Self {
        Self(ptr)
    }

    pub fn get(&self) -> *mut T {
        self.0
    }
}

impl<T> Drop for CoTaskMemGuard<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const _));
            }
        }
    }
}

fn get_enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance MMDeviceEnumerator")
    }
}

/// Information about an audio endpoint.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub index: usize,
    pub name: String,
    pub id: String,
}

fn enumerate_devices(
    data_flow: windows::Win32::Media::Audio::EDataFlow,
) -> Result<Vec<DeviceInfo>> {
    let enumerator = get_enumerator()?;
    let collection: IMMDeviceCollection =
        unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)? };
    let count = unsafe { collection.GetCount()? };
    let mut devices = Vec::with_capacity(count as usize);
    for i in 0..count {
        let device: IMMDevice = unsafe { collection.Item(i)? };
        let id = unsafe {
            let pwstr: PWSTR = device.GetId()?;
            let s = pwstr.to_string()?;
            windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
            s
        };
        let name = get_device_name(&device).unwrap_or_else(|_| format!("Device {i}"));
        devices.push(DeviceInfo {
            index: i as usize,
            name,
            id,
        });
    }
    Ok(devices)
}

fn get_device_name(device: &IMMDevice) -> Result<String> {
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM(0))?;
        let prop = store.GetValue(&PKEY_Device_FriendlyName)?;
        let name = prop.to_string();
        Ok(name)
    }
}

/// List all active capture devices (microphones).
pub fn list_capture_devices() -> Result<Vec<DeviceInfo>> {
    enumerate_devices(eCapture)
}

/// List all active render devices (speakers / virtual cables).
pub fn list_render_devices() -> Result<Vec<DeviceInfo>> {
    enumerate_devices(eRender)
}

/// Get the default capture (microphone) device ID.
pub fn default_capture_device_id() -> Result<String> {
    let enumerator = get_enumerator()?;
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, windows::Win32::Media::Audio::eConsole)
            .context("GetDefaultAudioEndpoint(capture)")?;
        let pwstr: PWSTR = device.GetId()?;
        let s = pwstr.to_string()?;
        windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
        Ok(s)
    }
}

/// Get the default render (speaker) device ID.
pub fn default_render_device_id() -> Result<String> {
    let enumerator = get_enumerator()?;
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, windows::Win32::Media::Audio::eConsole)
            .context("GetDefaultAudioEndpoint(render)")?;
        let pwstr: PWSTR = device.GetId()?;
        let s = pwstr.to_string()?;
        windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
        Ok(s)
    }
}

/// Open a device by its endpoint ID string (safe to call from any COM-initialised thread).
pub fn open_device_by_id(id: &str) -> Result<IMMDevice> {
    let enumerator = get_enumerator()?;
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        enumerator
            .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
            .context("GetDevice by ID")
    }
}

/// Returns true if the device name looks like a virtual audio cable.
/// A capture device's Windows volume as WebRTC counts it, 0-255 over the scalar 0-1
/// (as Chrome maps it on Windows).
pub struct MicVolume {
    vol: windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume,
}

impl MicVolume {
    pub fn open(id: &str) -> Result<Self> {
        let vol = unsafe { open_device_by_id(id)?.Activate(CLSCTX_ALL, None)? };
        Ok(Self { vol })
    }

    pub fn get(&self) -> Option<i32> {
        unsafe { self.vol.GetMasterVolumeLevelScalar() }.ok().map(|s| (s * 255.0).round() as i32)
    }

    pub fn set(&self, level: i32) {
        let scalar = level.clamp(0, 255) as f32 / 255.0;
        if let Err(e) = unsafe { self.vol.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) } {
            eprintln!("[mic] could not set the mic volume: {e}");
        }
    }
}

pub fn is_virtual_cable(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("cable")
}

/// Returns true if the capture endpoint is usually a virtual/redirected input.
///
/// These endpoints are valid devices, but they are bad automatic microphone
/// fallbacks because they often appear during RDP/Steam/streaming sessions.
pub fn is_auto_mic_excluded(name: &str) -> bool {
    let lower = name.to_lowercase();
    is_virtual_cable(name)
        || lower.contains("rust-aec")
        || lower.contains("roommic")
        || lower.contains("steam")
        || lower.contains("remote")
        || lower.contains("rdp")
        || lower.contains("redirected")
        || lower.contains("virtual")
        || lower.contains("stream")
}

/// Returns true if a render endpoint is usually a bad automatic loopback source.
pub fn is_auto_speaker_excluded(name: &str) -> bool {
    let lower = name.to_lowercase();
    is_virtual_cable(name)
        || lower.contains("remote")
        || lower.contains("rdp")
        || lower.contains("redirected")
        || lower.contains("virtual")
}

/// Find a device by substring of its friendly name (case-insensitive). Returns its ID.
pub fn find_device_id_by_name(devices: &[DeviceInfo], query: &str) -> Result<String> {
    let query_lower = query.to_lowercase();
    for info in devices {
        if info.name.to_lowercase().contains(&query_lower) {
            return Ok(info.id.clone());
        }
    }
    bail!("No device matching '{query}' found")
}

pub fn find_output_by_name(devices: &[DeviceInfo], query: &str) -> Result<String> {
    use crate::usbip_mic::{OUTPUT_ID, OUTPUT_NAME};

    if query.eq_ignore_ascii_case(OUTPUT_ID) || query.eq_ignore_ascii_case(OUTPUT_NAME) {
        return Ok(OUTPUT_ID.to_string());
    }
    find_device_id_by_name(devices, query).or_else(|error| {
        if OUTPUT_NAME.to_lowercase().contains(&query.to_lowercase()) {
            Ok(OUTPUT_ID.to_string())
        } else {
            Err(error)
        }
    })
}

pub fn find_auto_output(devices: &[DeviceInfo], usbip_available: bool) -> Result<String> {
    if usbip_available {
        return Ok(crate::usbip_mic::OUTPUT_ID.to_string());
    }
    find_device_id_by_name(devices, "cable input")
        .or_else(|_| find_device_id_by_name(devices, "vb-audio virtual cable"))
}

pub fn output_present(devices: &[DeviceInfo], id: &str) -> bool {
    id == crate::usbip_mic::OUTPUT_ID || devices.iter().any(|d| d.id == id)
}

/// Find the first capture device that is suitable for automatic mic selection.
pub fn find_real_capture_device(devices: &[DeviceInfo]) -> Result<String> {
    for info in devices {
        if !is_auto_mic_excluded(&info.name) {
            return Ok(info.id.clone());
        }
    }
    bail!("No real microphone found (all capture devices appear to be virtual/redirected)")
}

/// Find the first render device that is suitable for automatic speaker loopback.
pub fn find_real_render_device(devices: &[DeviceInfo]) -> Result<String> {
    for info in devices {
        if !is_auto_speaker_excluded(&info.name) {
            return Ok(info.id.clone());
        }
    }
    bail!("No real speaker found (all render devices appear to be virtual/redirected)")
}

/// Get the device name for a given device ID, or "Unknown" if not found.
pub fn device_name_by_id(devices: &[DeviceInfo], id: &str) -> String {
    devices
        .iter()
        .find(|d| d.id == id)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| "Unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, id: &str) -> DeviceInfo {
        DeviceInfo {
            index: 0,
            name: name.into(),
            id: id.into(),
        }
    }

    #[test]
    fn automatic_mic_selection_excludes_our_usb_mic() {
        let devices = [
            dev("Microphone (rust-aec Mic)", "legacy"),
            dev("Microphone (RoomMic)", "own"),
            dev("Trust Gaming Microphone", "real"),
        ];
        assert_eq!(find_real_capture_device(&devices).unwrap(), "real");
    }

    #[test]
    fn auto_output_finds_default_and_renamed_cable() {
        let speakers = dev("Speakers (High Definition Audio Device)", "spk");
        let stock = [
            speakers.clone(),
            dev("CABLE Input (VB-Audio Virtual Cable)", "cab"),
        ];
        assert_eq!(find_auto_output(&stock, false).unwrap(), "cab");
        let renamed = [
            speakers,
            dev("RoomMic out (VB-Audio Virtual Cable)", "cab"),
        ];
        assert_eq!(find_auto_output(&renamed, false).unwrap(), "cab");
    }

    #[test]
    fn usb_mic_selection_accepts_cli_config_and_auto_selection() {
        let devices = [dev("CABLE Input (VB-Audio Virtual Cable)", "cab")];
        assert_eq!(find_output_by_name(&devices, "USBIP").unwrap(), "usbip");
        assert_eq!(
            find_output_by_name(&devices, "RoomMic (USB/IP)").unwrap(),
            "usbip"
        );
        assert_eq!(find_output_by_name(&devices, "cable input").unwrap(), "cab");
        assert!(output_present(&[], "usbip"));
        assert!(!output_present(&[], "cab"));
        assert_eq!(find_auto_output(&devices, true).unwrap(), "usbip");
    }
}

// ---------------------------------------------------------------------------
// Device change notifications: a flag raised when Windows adds, removes,
// enables or disables an audio endpoint, so the UI re-reads the lists.
// ---------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::core::{PCWSTR, implement};

#[implement(IMMNotificationClient)]
struct DeviceChanges(Arc<AtomicBool>);

impl IMMNotificationClient_Impl for DeviceChanges_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Keeps the notification registered while alive (WASAPI keeps no reference of its own).
pub struct DeviceWatch {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    pub changed: Arc<AtomicBool>,
}

impl DeviceWatch {
    pub fn start() -> Result<Self> {
        let changed = Arc::new(AtomicBool::new(false));
        let enumerator = get_enumerator()?;
        let client: IMMNotificationClient = DeviceChanges(changed.clone()).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
            .context("RegisterEndpointNotificationCallback")?;
        Ok(DeviceWatch { enumerator, client, changed })
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) };
    }
}
