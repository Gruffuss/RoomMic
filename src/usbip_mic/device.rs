use super::PRODUCT;

pub(super) const CAPTURE_INTERFACE: u16 = 1;
pub(super) const CAPTURE_ENDPOINT: u8 = 0x82;
pub(super) const PACKET_BYTES: usize = 96;
const RATE_48K: [u8; 3] = [0x80, 0xbb, 0];
const FEATURE_ID: u8 = 5;
const VOLUME_MIN: i16 = -60 * 256;

pub(super) const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 1, 0x10, 0x01, 0, 0, 0, 64, 0xff, 0xff, 0xc1, 0xae, 1, 0, 1, 2, 3, 1,
];

#[rustfmt::skip]
const CONFIGURATION_DESCRIPTOR: [u8; 109] = [
    9, 2, 109, 0, 2, 1, 0, 0x80, 50,                  // Configuration
    9, 4, 0, 0, 0, 1, 1, 0, 0,                        // AudioControl interface
    9, 0x24, 1, 0, 1, 39, 0, 1, 1,                    // AC header, one streaming interface (1)
    12, 0x24, 2, 4, 1, 2, 0, 1, 0, 0, 0, 0,           // Mono microphone input terminal
    9, 0x24, 6, FEATURE_ID, 4, 1, 3, 0, 0,              // Feature unit, master mute and volume
    9, 0x24, 3, 6, 1, 1, 0, FEATURE_ID, 0,              // USB streaming output terminal
    9, 4, 1, 0, 0, 1, 2, 0, 0,                        // AudioStreaming alt 0, zero bandwidth
    9, 4, 1, 1, 1, 1, 2, 0, 0,                        // AudioStreaming alt 1
    7, 0x24, 1, 6, 1, 1, 0,                           // Streaming terminal link, PCM
    11, 0x24, 2, 1, 1, 2, 16, 1, 0x80, 0xbb, 0,        // Type I, mono, 16-bit, 48 kHz
    9, 5, CAPTURE_ENDPOINT, 0x0d, 96, 0, 1, 0, 0,      // Synchronous full-speed IN, 1 ms polling
    7, 0x25, 1, 0, 0, 0, 0,                           // Class-specific endpoint
];

pub(super) fn configuration_descriptor() -> &'static [u8; 109] {
    &CONFIGURATION_DESCRIPTOR
}

fn descriptor(value: u16) -> Option<Vec<u8>> {
    let text = match value {
        0x0100 => return Some(DEVICE_DESCRIPTOR.to_vec()),
        0x0200 => return Some(configuration_descriptor().to_vec()),
        0x0300 => return Some(vec![4, 3, 9, 4]), // English (US)
        0x0301 | 0x0302 => PRODUCT,
        0x0303 => "ROOMMIC-USB-MIC",
        _ => return None,
    };
    let mut data = vec![0, 3];
    for ch in text.encode_utf16() {
        data.extend(ch.to_le_bytes());
    }
    data[0] = data.len() as u8;
    Some(data)
}

#[derive(Default)]
pub(super) struct Device {
    configuration: u8,
    capture_alt: u8,
    mute: bool,
    volume: i16,
}

impl Device {
    pub(super) fn capture_active(&self) -> bool {
        self.configuration == 1 && self.capture_alt == 1
    }

    pub(super) fn gain(&self) -> f32 {
        if self.mute {
            0.0
        } else {
            10.0_f32.powf(f32::from(self.volume) / (20.0 * 256.0))
        }
    }

    pub(super) fn control(&mut self, setup: [u8; 8], out: &[u8]) -> Result<Vec<u8>, ()> {
        let request_type = setup[0];
        let request = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        let length = usize::from(u16::from_le_bytes([setup[6], setup[7]]));

        let reply = match request_type & 0x60 {
            0 => self.standard(request_type, request, value, index),
            0x20 => self.audio(request_type, request, value, index, out),
            _ => None,
        };
        let mut reply = reply.ok_or(())?;
        reply.truncate(length);
        Ok(reply)
    }

    fn standard(&mut self, kind: u8, request: u8, value: u16, index: u16) -> Option<Vec<u8>> {
        match (kind, request) {
            (0x80, 6) => descriptor(value),
            (0, 5) if value <= 127 => Some(Vec::new()), // SET_ADDRESS is handled by the virtual bus.
            (0, 9) if value <= 1 => {
                self.configuration = value as u8;
                self.capture_alt = 0;
                Some(Vec::new())
            }
            (0x80, 8) => Some(vec![self.configuration]),
            (1, 11) if self.configuration == 1 && index == CAPTURE_INTERFACE && value <= 1 => {
                self.capture_alt = value as u8;
                Some(Vec::new())
            }
            (1, 11) if self.configuration == 1 && index == 0 && value == 0 => Some(Vec::new()),
            (0x81, 10) if index == 0 => Some(vec![0]),
            (0x81, 10) if index == CAPTURE_INTERFACE => Some(vec![self.capture_alt]),
            (0x80..=0x82, 0) | (0x82, 12) => Some(vec![0, 0]), // GET_STATUS / SYNCH_FRAME
            (0..=2, 1 | 3) => Some(Vec::new()),                // CLEAR_FEATURE / SET_FEATURE
            _ => None,
        }
    }

    fn audio(
        &mut self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        out: &[u8],
    ) -> Option<Vec<u8>> {
        if index == u16::from(CAPTURE_ENDPOINT) && value == 0x0100 {
            return match (kind, request) {
                (0x22, 1) if out.starts_with(&RATE_48K) => Some(Vec::new()),
                (0xa2, 0x81..=0x83) => Some(RATE_48K.to_vec()),
                (0xa2, 0x84) => Some(vec![1, 0, 0]),
                _ => None,
            };
        }
        if index != u16::from(FEATURE_ID) << 8 {
            return None;
        }
        match (kind, value, request) {
            (0x21, 0x0100, 1) if !out.is_empty() => {
                self.mute = out[0] != 0;
                Some(Vec::new())
            }
            (0xa1, 0x0100, 0x81) => Some(vec![u8::from(self.mute)]),
            (0x21, 0x0200, 1) if out.len() >= 2 => {
                self.volume = i16::from_le_bytes([out[0], out[1]]).clamp(VOLUME_MIN, 0);
                Some(Vec::new())
            }
            (0xa1, 0x0200, 0x81) => Some(self.volume.to_le_bytes().to_vec()),
            (0xa1, 0x0200, 0x82) => Some(VOLUME_MIN.to_le_bytes().to_vec()),
            (0xa1, 0x0200, 0x83) => Some(vec![0, 0]),
            (0xa1, 0x0200, 0x84) => Some(256i16.to_le_bytes().to_vec()),
            _ => None,
        }
    }
}
