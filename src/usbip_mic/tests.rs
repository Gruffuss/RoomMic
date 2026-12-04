use super::{device::*, protocol::*, ring::Ring, server::*};
use crate::sync::AudioRingBuf;
use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn ring_round_trip_wraps() {
    let mut ring = Ring::new(4);
    ring.write(&[1, 2, 3]);
    assert_eq!(ring.read_silence(&mut [0; 2]), 2);
    ring.write(&[4, 5, 6]);
    let mut out = [0; 4];
    assert_eq!(ring.read_silence(&mut out), 4);
    assert_eq!(out, [3, 4, 5, 6]);
}

#[test]
fn ring_overrun_keeps_newest() {
    let mut ring = Ring::new(4);
    ring.write(&[1, 2, 3, 4, 5, 6]);
    let mut out = [0; 4];
    ring.read_silence(&mut out);
    assert_eq!(out, [3, 4, 5, 6]);
    assert_eq!(ring.stats(), (0, 2, 0));
}

#[test]
fn ring_pads_silence_and_resets() {
    let mut ring = Ring::new(4);
    ring.write(&[7, 8]);
    let mut out = [99; 4];
    assert_eq!(ring.read_silence(&mut out), 2);
    assert_eq!(out, [7, 8, 0, 0]);
    assert_eq!(ring.stats(), (0, 0, 2));
    ring.write(&[9]);
    ring.reset();
    assert_eq!(ring.read_silence(&mut out), 0);
    assert_eq!(out, [0; 4]);
}

#[test]
fn op_header_round_trip() {
    let mut wire = Vec::new();
    write_op(&mut wire, OP_REP_DEVLIST, 0).unwrap();
    assert_eq!(wire, [1, 0x11, 0, 5, 0, 0, 0, 0]);
    assert_eq!(read_op(&mut Cursor::new(wire)).unwrap(), OP_REP_DEVLIST);
}

#[test]
fn no_iso_packet_sentinel_is_accepted() {
    assert!(
        read_iso(&mut std::io::empty(), u32::MAX)
            .unwrap()
            .is_empty()
    );
}

fn submit(sequence: u32, start_frame: u32, packets: u32) -> Submit {
    Submit {
        basic: Basic {
            command: 1,
            sequence,
            device_id: 0x10001,
            direction: 1,
            endpoint: 2,
        },
        transfer_flags: 0,
        length: 192,
        start_frame,
        packet_count: packets,
        interval: 1,
        setup: [0; 8],
    }
}

#[test]
fn ret_submit_non_iso_wire_layout() {
    let req = submit(7, 0, u32::MAX);
    let mut wire = Vec::new();
    write_submit(&mut wire, &req, 0, 4, &[1, 2, 3, 4], &[], 0).unwrap();
    assert_eq!(wire.len(), 52);
    assert_eq!(be_word(&wire, 0), 3);
    assert_eq!(be_word(&wire, 4), 7);
    assert_eq!(&wire[8..20], &[0; 12]);
    assert_eq!(be_word(&wire, 32), u32::MAX);
    assert_eq!(&wire[48..], &[1, 2, 3, 4]);
}

#[test]
fn ret_submit_iso_wire_layout() {
    let req = submit(9, 123, 2);
    let packets = [
        IsoPacket {
            offset: 0,
            length: 96,
            actual: 96,
            status: 0,
        },
        IsoPacket {
            offset: 96,
            length: 96,
            actual: 96,
            status: 0,
        },
    ];
    let mut wire = Vec::new();
    write_submit(&mut wire, &req, 0, 192, &[0; 192], &packets, 0).unwrap();
    assert_eq!(be_word(&wire, 28), 123);
    assert_eq!(be_word(&wire, 32), 2);
    assert_eq!(wire.len(), 48 + 192 + 2 * 16);
    assert_eq!(be_word(&wire, 48 + 192 + 16), 96);
}

#[test]
fn mic_descriptors_validate() {
    let cfg = configuration_descriptor();
    assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]) as usize, cfg.len());
    assert_eq!(cfg[4], 2);

    let mut descs = Vec::new();
    let mut rest = cfg.as_slice();
    while !rest.is_empty() {
        let size = usize::from(rest[0]);
        assert!((2..=rest.len()).contains(&size));
        let (desc, next) = rest.split_at(size);
        descs.push(desc);
        rest = next;
    }
    let interfaces: Vec<_> = descs
        .iter()
        .filter(|d| d[1] == 4)
        .map(|d| (d[2], d[3], d[4], d[6]))
        .collect();
    assert_eq!(interfaces, [(0, 0, 0, 1), (1, 0, 0, 2), (1, 1, 1, 2)]);

    let ac = &descs[2..6];
    assert_eq!(&ac[0][7..], &[1, 1]);
    assert_eq!(
        u16::from_le_bytes([ac[0][5], ac[0][6]]) as usize,
        ac.iter().map(|d| d.len()).sum::<usize>()
    );
    assert_eq!(&ac[1][4..6], &[1, 2]); // microphone terminal
    assert_eq!(ac[1][7], 1); // mono
    assert_eq!(ac[2][4], ac[1][3]); // feature source
    assert_eq!(&ac[3][4..6], &[1, 1]); // USB streaming terminal
    assert_eq!(ac[3][7], ac[2][3]);
    assert_eq!(descs[8][3], ac[3][3]); // AS terminal link
    assert_eq!(&descs[9][4..], &[1, 2, 16, 1, 0x80, 0xbb, 0]);
}

#[test]
fn mic_endpoint_is_synchronous_full_speed() {
    let cfg = configuration_descriptor();
    let mut rest = cfg.as_slice();
    let mut endpoints = Vec::new();
    while !rest.is_empty() {
        let (desc, next) = rest.split_at(usize::from(rest[0]));
        if desc[1] == 5 {
            endpoints.push(desc);
        }
        rest = next;
    }
    assert_eq!(endpoints, [&[9, 5, 0x82, 0x0d, 96, 0, 1, 0, 0]]);
}

#[test]
fn mic_uses_its_own_product_identity() {
    assert_eq!(&DEVICE_DESCRIPTOR[2..4], &[0x10, 0x01]);
    assert_eq!(&DEVICE_DESCRIPTOR[8..12], &[0xff, 0xff, 0xc1, 0xae]);
    let mut device = Device::default();
    let product = device.control([0x80, 6, 2, 3, 9, 4, 255, 0], &[]).unwrap();
    let chars: Vec<u16> = product[2..]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    assert_eq!(String::from_utf16(&chars).unwrap(), "RoomMic");
}

#[test]
fn get_device_descriptor() {
    let mut device = Device::default();
    let data = device.control([0x80, 6, 0, 1, 0, 0, 18, 0], &[]).unwrap();
    assert_eq!(data.len(), 18);
    assert_eq!(&data[0..2], &[18, 1]);
}

const CONFIGURE: [u8; 8] = [0, 9, 1, 0, 0, 0, 0, 0];
const ALT_ON: [u8; 8] = [1, 11, 1, 0, 1, 0, 0, 0];
const ALT_OFF: [u8; 8] = [1, 11, 0, 0, 1, 0, 0, 0];

#[test]
fn set_and_get_capture_interface() {
    let mut device = Device::default();
    assert!(device.control(ALT_ON, &[]).is_err());
    device.control(CONFIGURE, &[]).unwrap();
    device.control(ALT_ON, &[]).unwrap();
    assert_eq!(
        device.control([0x81, 10, 0, 0, 1, 0, 1, 0], &[]).unwrap(),
        [1]
    );
    assert!(device.capture_active());
    for interface in [0u16, 2, 257] {
        let mut setup = ALT_ON;
        setup[4..6].copy_from_slice(&interface.to_le_bytes());
        assert!(device.control(setup, &[]).is_err());
    }
    device.control(CONFIGURE, &[]).unwrap();
    assert!(!device.capture_active());
    assert_eq!(
        device.control([0x81, 10, 0, 0, 1, 0, 1, 0], &[]).unwrap(),
        [0]
    );
}

#[test]
fn sampling_rate_is_fixed_at_48_khz() {
    let mut device = Device::default();
    assert_eq!(
        device
            .control([0xa2, 0x81, 0, 1, 0x82, 0, 3, 0], &[])
            .unwrap(),
        [0x80, 0xbb, 0]
    );
    assert!(
        device
            .control([0x22, 1, 0, 1, 0x82, 0, 3, 0], &[0x44, 0xac, 0])
            .is_err()
    );
    assert!(device.control([0xa2, 0x81, 0, 1, 1, 0, 3, 0], &[]).is_err());
}

#[test]
fn iso_completions_are_serialized_per_endpoint() {
    let mut timeline = Timeline::default();
    let now = Instant::now();
    assert_eq!(
        timeline.reserve(2, 10, now) - now,
        Duration::from_millis(10)
    );
    assert_eq!(
        timeline.reserve(2, 10, now) - now,
        Duration::from_millis(20)
    );
    assert_eq!(
        timeline.reserve(1, 10, now) - now,
        Duration::from_millis(10)
    );
    let later = now + Duration::from_millis(100);
    assert_eq!(
        timeline.reserve(2, 10, later) - later,
        Duration::from_millis(10)
    );
}

#[test]
fn device_list_encoding() {
    let mut wire = Vec::new();
    write_device_list(&mut wire).unwrap();
    assert_eq!(wire.len(), 332);
    assert_eq!(be_word(&wire, 8), 1);
    assert_eq!(&wire[268..272], b"1-1\0");
    assert_eq!(&wire[312..316], &[0xff, 0xff, 0xae, 0xc1]);
    assert_eq!(wire[323], 2);
    assert_eq!(&wire[324..], &[1, 1, 0, 0, 1, 2, 0, 0]);
}

fn receive<const N: usize>(client: &mut TcpStream) -> [u8; N] {
    let mut data = [0; N];
    client.read_exact(&mut data).unwrap();
    data
}

fn import(server: &Server) -> TcpStream {
    let mut client = TcpStream::connect(server.addr()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    client.set_nodelay(true).unwrap();
    let mut request = [0; 40];
    request[..8].copy_from_slice(&[1, 0x11, 0x80, 3, 0, 0, 0, 0]);
    request[8..11].copy_from_slice(b"1-1");
    client.write_all(&request).unwrap();
    let response = receive::<320>(&mut client);
    assert_eq!(&response[..8], &[1, 0x11, 0, 3, 0, 0, 0, 0]);
    assert_eq!(&response[264..268], b"1-1\0");
    client
}

fn usb_control_reply(client: &mut TcpStream, sequence: u32, setup: [u8; 8]) -> Vec<u8> {
    let mut wire = Vec::new();
    let direction = u32::from(setup[0] >> 7);
    let length = u32::from(u16::from_le_bytes([setup[6], setup[7]]));
    for field in [
        1,
        sequence,
        0x10001,
        direction,
        0,
        0,
        length,
        0,
        u32::MAX,
        0,
    ] {
        wire.extend(field.to_be_bytes());
    }
    wire.extend(setup);
    client.write_all(&wire).unwrap();
    let reply = receive::<48>(client);
    assert_eq!(be_word(&reply, 0), 3);
    assert_eq!(be_word(&reply, 4), sequence);
    assert_eq!(be_word(&reply, 20), 0);
    assert_eq!(be_word(&reply, 32), u32::MAX);
    let mut data = vec![0; be_word(&reply, 24) as usize];
    client.read_exact(&mut data).unwrap();
    data
}

fn usb_control(client: &mut TcpStream, sequence: u32, setup: [u8; 8]) {
    assert!(usb_control_reply(client, sequence, setup).is_empty());
}

fn iso_transfer(sequence: u32, packets: u32) -> Vec<u8> {
    let mut wire = Vec::new();
    for field in [
        1,
        sequence,
        0x10001,
        1,
        2,
        0,
        96 * packets,
        0,
        packets,
        1,
        0,
        0,
    ] {
        wire.extend(field.to_be_bytes());
    }
    for i in 0..packets {
        for field in [96 * i, 96, 0, 0] {
            wire.extend(field.to_be_bytes());
        }
    }
    wire
}

#[test]
fn loopback_stream_pcm_and_pause_events() {
    let (mut output, input) = AudioRingBuf::new(9600).split();
    let (events, rx) = mpsc::channel();
    let server = Server::start(
        0,
        input,
        move |active| {
            let _ = events.send(active);
        },
        false,
    )
    .unwrap();
    let mut client = import(&server);
    let wait = Duration::from_secs(3);
    let device = usb_control_reply(&mut client, 11, [0x80, 6, 0, 1, 0, 0, 18, 0]);
    assert_eq!(&device[8..12], &[0xff, 0xff, 0xc1, 0xae]);
    let cfg = usb_control_reply(&mut client, 12, [0x80, 6, 0, 2, 0, 0, 9, 0]);
    assert_eq!(cfg, [9, 2, 109, 0, 2, 1, 0, 0x80, 50]);
    let cfg = usb_control_reply(&mut client, 13, [0x80, 6, 0, 2, 0, 0, 109, 0]);
    assert_eq!(cfg.len(), 109);
    usb_control(&mut client, 1, CONFIGURE);
    usb_control(&mut client, 2, ALT_ON);
    assert!(rx.recv_timeout(wait).unwrap());

    // 20 ms of headroom, with distinguishable clipped/zero data.
    let mut frame = [-2.0; 960];
    frame[0] = 2.0;
    frame[1] = 0.0;
    assert_eq!(output.push(&frame), frame.len());
    client.write_all(&iso_transfer(3, 2)).unwrap();
    let reply = receive::<272>(&mut client);
    assert_eq!(be_word(&reply, 4), 3);
    assert_eq!(be_word(&reply, 24), 192);
    assert_eq!(be_word(&reply, 32), 2);
    assert_eq!(&reply[48..54], &[0xff, 0x7f, 0, 0, 0, 0x80]);
    assert_eq!(be_word(&reply, 248), 96);

    usb_control(&mut client, 4, ALT_OFF);
    assert!(!rx.recv_timeout(wait).unwrap());
    client.write_all(&iso_transfer(5, 1)).unwrap();
    let reply = receive::<160>(&mut client);
    assert_eq!(&reply[48..144], &[0; 96]);

    usb_control(&mut client, 6, ALT_ON);
    assert!(rx.recv_timeout(wait).unwrap());
    usb_control(&mut client, 7, CONFIGURE);
    assert!(!rx.recv_timeout(wait).unwrap());
    usb_control(&mut client, 8, ALT_ON);
    assert!(rx.recv_timeout(wait).unwrap());
    drop(client);
    assert!(!rx.recv_timeout(wait).unwrap());
    let mut client = import(&server);
    usb_control(&mut client, 1, CONFIGURE);
    usb_control(&mut client, 2, ALT_ON);
    assert!(rx.recv_timeout(wait).unwrap());
    drop(server);
    assert!(!rx.recv_timeout(wait).unwrap());
    assert_eq!(client.read(&mut [0]).unwrap_or(0), 0);
}

#[test]
fn queued_iso_replies_follow_the_full_speed_clock() {
    let (_, input) = AudioRingBuf::new(9600).split();
    let server = Server::start(0, input, |_| {}, false).unwrap();
    let mut client = import(&server);
    let mut batch = iso_transfer(1, 10);
    batch.extend(iso_transfer(2, 10));
    let submitted = Instant::now();
    client.write_all(&batch).unwrap();

    let first = receive::<1168>(&mut client);
    assert_eq!(be_word(&first, 4), 1);
    assert!(submitted.elapsed() >= Duration::from_millis(10));
    let second = receive::<1168>(&mut client);
    assert_eq!(be_word(&second, 4), 2);
    assert!(submitted.elapsed() >= Duration::from_millis(20));
}

#[test]
fn unlink_cancels_the_queued_submit() {
    let (_, input) = AudioRingBuf::new(9600).split();
    let server = Server::start(0, input, |_| {}, false).unwrap();
    let mut client = import(&server);
    let mut traffic = iso_transfer(1, 250);
    for field in [2u32, 2, 0x10001, 0, 0, 1, 0, 0, 0, 0, 0, 0] {
        traffic.extend(field.to_be_bytes());
    }
    client.write_all(&traffic).unwrap();
    let reply = receive::<48>(&mut client);
    assert_eq!(be_word(&reply, 0), 4);
    assert_eq!(be_word(&reply, 4), 2);
    assert_eq!(be_word(&reply, 20) as i32, -104);
    usb_control(&mut client, 3, CONFIGURE);
}
