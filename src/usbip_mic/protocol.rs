use std::io::{self, Read, Write};

pub(super) const OP_REQ_IMPORT: u16 = 0x8003;
pub(super) const OP_REP_IMPORT: u16 = 0x0003;
pub(super) const OP_REQ_DEVLIST: u16 = 0x8005;
pub(super) const OP_REP_DEVLIST: u16 = 0x0005;

pub(super) const CMD_SUBMIT: u32 = 1;
pub(super) const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
pub(super) const DIRECTION_OUT: u32 = 0;
pub(super) const DIRECTION_IN: u32 = 1;
pub(super) const DEVICE_ID: u32 = 0x0001_0001;
pub(super) const SPEED_FULL: u32 = 2;
pub(super) const NO_ISO_PACKETS: u32 = u32::MAX;
pub(super) const MAX_TRANSFER_LENGTH: usize = 16 * 1024 * 1024;

pub(super) const STATUS_OK: i32 = 0;
pub(super) const STATUS_INVALID: i32 = -22;
pub(super) const STATUS_PIPE: i32 = -32;
pub(super) const STATUS_CONN_RESET: i32 = -104;

const VERSION: [u8; 2] = 0x0111u16.to_be_bytes();

pub(super) fn be_word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

pub(super) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(super) fn read_op(reader: &mut impl Read) -> io::Result<u16> {
    let mut wire = [0; 8];
    reader.read_exact(&mut wire)?;
    if wire[..2] != VERSION {
        return Err(invalid(format!(
            "unsupported USB/IP version {:02x?}",
            &wire[..2]
        )));
    }
    Ok(u16::from_be_bytes([wire[2], wire[3]]))
}

pub(super) fn write_op(writer: &mut impl Write, opcode: u16, status: u32) -> io::Result<()> {
    let mut wire = [0; 8];
    wire[..2].copy_from_slice(&VERSION);
    wire[2..4].copy_from_slice(&opcode.to_be_bytes());
    wire[4..].copy_from_slice(&status.to_be_bytes());
    writer.write_all(&wire)
}

pub(super) struct Basic {
    pub command: u32,
    pub sequence: u32,
    pub device_id: u32,
    pub direction: u32,
    pub endpoint: u32,
}

impl Basic {
    pub(super) fn read(reader: &mut impl Read) -> io::Result<Self> {
        let mut wire = [0; 20];
        reader.read_exact(&mut wire)?;
        Ok(Self {
            command: be_word(&wire, 0),
            sequence: be_word(&wire, 4),
            device_id: be_word(&wire, 8),
            direction: be_word(&wire, 12),
            endpoint: be_word(&wire, 16),
        })
    }
}

pub(super) struct Submit {
    pub basic: Basic,
    pub transfer_flags: u32,
    pub length: usize,
    pub start_frame: u32,
    pub packet_count: u32,
    pub interval: u32,
    pub setup: [u8; 8],
}

impl Submit {
    pub(super) fn read(reader: &mut impl Read, basic: Basic) -> io::Result<Self> {
        let mut wire = [0; 28];
        reader.read_exact(&mut wire)?;
        let length = be_word(&wire, 4) as usize;
        if length > MAX_TRANSFER_LENGTH {
            return Err(invalid(format!("invalid USB/IP transfer length {length}")));
        }
        Ok(Self {
            basic,
            transfer_flags: be_word(&wire, 0),
            length,
            start_frame: be_word(&wire, 8),
            packet_count: be_word(&wire, 12),
            interval: be_word(&wire, 16),
            setup: wire[20..].try_into().unwrap(),
        })
    }

    fn is_iso(&self) -> bool {
        self.packet_count != 0 && self.packet_count != NO_ISO_PACKETS
    }
}

pub(super) struct IsoPacket {
    pub offset: u32,
    pub length: u32,
    pub actual: u32,
    pub status: i32,
}

pub(super) fn read_iso(reader: &mut impl Read, count: u32) -> io::Result<Vec<IsoPacket>> {
    if count == NO_ISO_PACKETS {
        return Ok(Vec::new());
    }
    if count > 4096 {
        return Err(invalid(format!("invalid isochronous packet count {count}")));
    }
    let mut packets = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let mut wire = [0; 16];
        reader.read_exact(&mut wire)?;
        packets.push(IsoPacket {
            offset: be_word(&wire, 0),
            length: be_word(&wire, 4),
            actual: be_word(&wire, 8),
            status: be_word(&wire, 12) as i32,
        });
    }
    Ok(packets)
}

pub(super) fn write_submit(
    writer: &mut impl Write,
    submit: &Submit,
    status: i32,
    actual: u32,
    data: &[u8],
    packets: &[IsoPacket],
    errors: u32,
) -> io::Result<()> {
    let (actual, data) = if status == STATUS_OK {
        (actual, data)
    } else {
        (0, &[][..])
    };
    let (start, count) = if submit.is_iso() {
        (submit.start_frame, packets.len() as u32)
    } else {
        (0, NO_ISO_PACKETS)
    };
    let mut wire = Vec::with_capacity(48 + data.len() + packets.len() * 16);
    for field in [
        RET_SUBMIT,
        submit.basic.sequence,
        0,
        0,
        0,
        status as u32,
        actual,
        start,
        count,
        errors,
        0,
        0,
    ] {
        wire.extend(field.to_be_bytes());
    }
    wire.extend_from_slice(data);
    for packet in packets {
        for field in [
            packet.offset,
            packet.length,
            packet.actual,
            packet.status as u32,
        ] {
            wire.extend(field.to_be_bytes());
        }
    }
    writer.write_all(&wire)
}

pub(super) fn write_unlink(writer: &mut impl Write, sequence: u32, status: i32) -> io::Result<()> {
    let mut wire = [0; 48];
    wire[..4].copy_from_slice(&RET_UNLINK.to_be_bytes());
    wire[4..8].copy_from_slice(&sequence.to_be_bytes());
    wire[20..24].copy_from_slice(&status.to_be_bytes());
    writer.write_all(&wire)
}
