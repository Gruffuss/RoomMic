mod device;
mod protocol;
mod ring;
mod server;
mod setup;
#[cfg(test)]
mod tests;

pub const OUTPUT_ID: &str = "usbip";
pub const OUTPUT_NAME: &str = "RoomMic (USB/IP)";
const PRODUCT: &str = "RoomMic";
pub const PORT: u16 = 3241;
pub const BUS_ID: &str = "1-1";

pub use server::Server;

use std::sync::atomic::AtomicBool;

/// For the settings window only: usbip-win2 has imported the device.
/// Written by the running server.
pub static CONNECTED: AtomicBool = AtomicBool::new(false);
pub use setup::ensure_attached;
