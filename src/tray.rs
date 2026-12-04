// System tray icon. Clicks are handed to the GPUI side, which draws the menu
// (src/tray_menu.rs) and the settings window (src/ui.rs).

use std::sync::atomic::{AtomicPtr, Ordering};

use anyhow::Result;
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use crate::audio::device::DeviceInfo;
use crate::config;
use crate::engine::EngineCommand;

const WM_TRAYICON: u32 = WM_APP + 1;
const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
const WTS_CONSOLE_CONNECT: u32 = 0x1;
const WTS_SESSION_UNLOCK: u32 = 0x8;

pub struct TrayState {
    pub capture_devices: Vec<DeviceInfo>,
    pub render_devices: Vec<DeviceInfo>,
    pub preferred_mic_id: Option<String>,
    pub current_mic_id: Option<String>,
    pub preferred_speaker_id: Option<String>,
    pub current_speaker_id: Option<String>,
    pub preferred_output_id: Option<String>,
    pub current_output_id: Option<String>,
    /// Echo cancellation switch; written by the engine.
    pub aec_enabled: bool,
    /// Auto volume switch; saved in the config.
    pub auto_volume: bool,
    /// Noise suppression level, an index into aec::NOISE_LEVELS; saved.
    pub noise: u8,
    /// True while an app is recording (the engine is not paused); written by the engine.
    pub mic_active: bool,
    /// Partner link status; written by the partner-events thread.
    pub partner: crate::partner::PartnerState,
}

impl TrayState {
    pub fn save_config(&self) {
        config::save(
            self.preferred_mic_id.as_deref(),
            self.preferred_speaker_id.as_deref(),
            self.preferred_output_id.as_deref(),
        );
    }
}

/// What a click on the tray icon asks the GPUI side for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrayEvent {
    /// Left click: open (or focus) the settings window.
    Open,
    /// Right click: show the menu at the cursor, in logical pixels of the
    /// monitor under it (physical position divided by that monitor's scale).
    Menu { x: f32, y: f32 },
    /// WM_CLOSE sent to the tray window (an installer, or a script): exit like Exit does.
    Quit,
}

struct TrayContext {
    cmd_tx: Sender<EngineCommand>,
    events: async_channel::Sender<TrayEvent>,
    nid: NOTIFYICONDATAW,
    /// Echo on and recording, idle, echo off (resources 1, 2, 3).
    icons: [HICON; 3],
}

static TRAY_CTX: AtomicPtr<TrayContext> = AtomicPtr::new(std::ptr::null_mut());

fn get_ctx() -> Option<&'static TrayContext> {
    let ptr = TRAY_CTX.load(Ordering::Acquire);
    if ptr.is_null() {
        None
    } else {
        unsafe { Some(&*ptr) }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Adds the tray icon and its hidden message window. No message loop of its own:
/// it lives on the thread that runs GPUI, whose loop dispatches its messages.
pub fn install(cmd_tx: Sender<EngineCommand>, events: async_channel::Sender<TrayEvent>) -> Result<()> {
    unsafe {
        let class_name = wide("RoomMicTrayClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let title = wide("RoomMic");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )?;

        // The embedded state icons (resources/app.rc), or Windows' default.
        let hmodule = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let hinstance = windows::Win32::Foundation::HINSTANCE(hmodule.0);
        let icons = [1usize, 2, 3].map(|id| {
            LoadIconW(hinstance, PCWSTR(id as *const u16)).unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap())
        });
        let hicon = icons[1];

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: hicon,
            ..Default::default()
        };
        set_tip(&mut nid, "RoomMic: idle");

        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        // Register for session change notifications (unlock, console connect).
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);

        let ctx = Box::new(TrayContext { cmd_tx, events, nid, icons });
        TRAY_CTX.store(Box::into_raw(ctx), Ordering::Release);
    }
    Ok(())
}

fn set_tip(nid: &mut NOTIFYICONDATAW, tip: &str) {
    let tip: Vec<u16> = tip.encode_utf16().collect();
    let len = tip.len().min(nid.szTip.len() - 1);
    nid.szTip = [0; 128];
    nid.szTip[..len].copy_from_slice(&tip[..len]);
}

/// Shows the engine's state on the icon: teal while recording with echo
/// cancellation on, grey when idle, orange while recording with it off.
pub fn show_state(recording: bool, aec_enabled: bool) {
    let Some(ctx) = get_ctx() else { return };
    let (ix, tip) = match (recording, aec_enabled) {
        (false, _) => (1, "RoomMic: idle"),
        (true, true) => (0, "RoomMic: echo cancellation on"),
        (true, false) => (2, "RoomMic: echo cancellation off"),
    };
    let mut nid = ctx.nid;
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = ctx.icons[ix];
    set_tip(&mut nid, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// Removes the tray icon and its window; call after GPUI's loop has ended.
pub fn uninstall() {
    let ptr = TRAY_CTX.swap(std::ptr::null_mut(), Ordering::AcqRel);
    if ptr.is_null() {
        return;
    }
    unsafe {
        let ctx = Box::from_raw(ptr);
        let _ = WTSUnRegisterSessionNotification(ctx.nid.hWnd);
        let _ = Shell_NotifyIconW(NIM_DELETE, &ctx.nid);
        let _ = DestroyWindow(ctx.nid.hWnd);
    }
}

/// The cursor in logical pixels of the monitor it is on.
fn cursor_logical() -> (f32, f32) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x.max(1) as f32 / 96.;
        (pt.x as f32 / scale, pt.y as f32 / scale)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAYICON => {
                let event = (lparam.0 & 0xFFFF) as u32;
                if let Some(ctx) = get_ctx() {
                    if event == WM_RBUTTONUP {
                        // The click lets this process take the foreground, so the menu can get focus.
                        let _ = SetForegroundWindow(hwnd);
                        let (x, y) = cursor_logical();
                        let _ = ctx.events.try_send(TrayEvent::Menu { x, y });
                    } else if event == WM_LBUTTONUP {
                        let _ = ctx.events.try_send(TrayEvent::Open);
                    }
                }
                LRESULT(0)
            }
            WM_WTSSESSION_CHANGE => {
                let reason = wparam.0 as u32;
                if reason == WTS_CONSOLE_CONNECT || reason == WTS_SESSION_UNLOCK {
                    if let Some(ctx) = get_ctx() {
                        let _ = ctx.cmd_tx.send(EngineCommand::RefreshDevices);
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                if let Some(ctx) = get_ctx() {
                    let _ = ctx.events.try_send(TrayEvent::Quit);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
