use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::aec::{FRAME_SIZE, SAMPLE_RATE};
use crate::sync::AudioConsumer;

use super::BUS_ID;
use super::device::{
    CAPTURE_ENDPOINT, DEVICE_DESCRIPTOR, Device, PACKET_BYTES, configuration_descriptor,
};
use super::protocol::*;
use super::ring::Ring;

const CAPTURE_EP_NUMBER: u32 = (CAPTURE_ENDPOINT & 0x0f) as u32;

pub struct Server {
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
    #[cfg(test)]
    address: SocketAddr,
}

impl Server {
    pub fn start(
        port: u16,
        consumer: AudioConsumer,
        on_stream_change: impl Fn(bool) + Send + Sync + 'static,
        verbose: bool,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            imported: AtomicBool::new(false),
            active: AtomicBool::new(false),
            notify: Box::new(on_stream_change),
            sink: Mutex::new(Sink {
                consumer,
                pcm: Ring::new(SAMPLE_RATE / 5 * 2), // 200 ms, 16-bit mono.
                primed: false,
            }),
            verbose,
        });
        let state = shared.clone();
        let listener = thread::Builder::new()
            .name("usbip-listener".into())
            .spawn(move || {
                state.listen(&listener, address);
            })?;
        Ok(Self {
            shared,
            listener: Some(listener),
            #[cfg(test)]
            address,
        })
    }

    #[cfg(test)]
    pub(super) fn addr(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        super::CONNECTED.store(false, Ordering::Relaxed);
        if let Some(listener) = self.listener.take() {
            listener.thread().unpark();
            let _ = listener.join();
        }
    }
}

struct Sink {
    consumer: AudioConsumer,
    pcm: Ring,
    primed: bool,
}

impl Sink {
    fn pump(&mut self) {
        let mut samples = [0.0; FRAME_SIZE];
        let mut wire = [0; FRAME_SIZE * 2];
        // Limit this call to the samples present at entry so the USB worker can
        // meet its deadline even when the producer runs concurrently.
        let mut remaining = self.consumer.available();
        while remaining != 0 {
            let count = self.consumer.pop(&mut samples[..remaining.min(FRAME_SIZE)]);
            if count == 0 {
                break;
            }
            for (dest, sample) in wire.chunks_exact_mut(2).zip(&samples[..count]) {
                let pcm = (sample * 32768.0).clamp(-32768.0, 32767.0) as i16;
                dest.copy_from_slice(&pcm.to_le_bytes());
            }
            self.pcm.write(&wire[..count * 2]);
            remaining -= count;
        }
    }

    fn reset(&mut self) {
        self.consumer.discard(self.consumer.available());
        self.pcm.reset();
        self.primed = false;
    }

    fn read(&mut self, data: &mut [u8]) {
        self.pump();
        // Queue 20 ms once to absorb the engine's 10 ms frame granularity.
        self.primed |= self.pcm.stats().0 >= 4 * FRAME_SIZE;
        if self.primed {
            self.pcm.read_silence(data);
        }
    }
}

struct Shared {
    stop: AtomicBool,
    imported: AtomicBool,
    active: AtomicBool,
    notify: Box<dyn Fn(bool) + Send + Sync>,
    sink: Mutex<Sink>,
    verbose: bool,
}

impl Shared {
    fn set_active(&self, active: bool) {
        let mut sink = self.sink.lock().unwrap();
        if self.active.load(Ordering::Relaxed) != active {
            sink.reset();
            self.active.store(active, Ordering::Release);
            (self.notify)(active);
        }
    }

    fn listen(self: &Arc<Self>, listener: &TcpListener, address: SocketAddr) {
        if self.verbose {
            eprintln!("[usbip] Listening on {address}, bus ID {BUS_ID}");
        }
        let mut clients: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
        while !self.stop.load(Ordering::Acquire) {
            let mut index = 0;
            while index < clients.len() {
                if clients[index].1.is_finished() {
                    let (_, client) = clients.swap_remove(index);
                    let _ = client.join();
                } else {
                    index += 1;
                }
            }

            let active = self.active.load(Ordering::Acquire);
            if active {
                let mut sink = self.sink.lock().unwrap();
                if self.active.load(Ordering::Relaxed) {
                    sink.pump();
                }
            }

            match listener.accept() {
                Ok((stream, _)) => {
                    let state = self.clone();
                    let client = (|| {
                        let socket = stream.try_clone()?;
                        let worker = thread::Builder::new().name("usbip-client".into()).spawn(
                            move || {
                                if let Err(error) = state.handle(stream) {
                                    if state.verbose
                                        && !state.stop.load(Ordering::Acquire)
                                        && !matches!(
                                            error.kind(),
                                            io::ErrorKind::UnexpectedEof
                                                | io::ErrorKind::ConnectionReset
                                        )
                                    {
                                        eprintln!("[usbip] Connection ended: {error}");
                                    }
                                }
                            },
                        )?;
                        Ok::<_, io::Error>((socket, worker))
                    })();
                    match client {
                        Ok(client) => clients.push(client),
                        Err(error) => eprintln!("[usbip] Could not start connection: {error}"),
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // Keep the PCM buffer current even between host requests.
                    thread::park_timeout(Duration::from_millis(if active { 5 } else { 25 }));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    eprintln!("[usbip] Accept failed: {error}");
                    break;
                }
            }
        }
        for (stream, _) in &clients {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (_, client) in clients {
            let _ = client.join();
        }
    }

    fn handle(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let closed = AtomicBool::new(false);
        let mut reader = BufReader::with_capacity(
            64 * 1024,
            ConnectionReader {
                stream: stream.try_clone()?,
                stop: &self.stop,
                closed: &closed,
                deadline: Some(Instant::now() + Duration::from_secs(30)),
            },
        );
        match read_op(&mut reader)? {
            OP_REQ_DEVLIST => write_device_list(&mut stream),
            OP_REQ_IMPORT => {
                let mut bus = [0; 32];
                reader.read_exact(&mut bus)?;
                let valid_bus = bus.starts_with(BUS_ID.as_bytes())
                    && bus[BUS_ID.len()..].iter().all(|&b| b == 0);
                if valid_bus && !self.imported.load(Ordering::Acquire) {
                    super::CONNECTED.store(true, Ordering::Relaxed);
                }
                if !valid_bus || self.imported.swap(true, Ordering::AcqRel) {
                    return write_op(&mut stream, OP_REP_IMPORT, 1);
                }
                let result = (|| {
                    write_op(&mut stream, OP_REP_IMPORT, 0)?;
                    write_device(&mut stream)?;
                    reader.get_mut().deadline = None;
                    if self.verbose {
                        eprintln!("[usbip] Imported {BUS_ID}");
                    }
                    self.urbs(reader, stream)
                })();
                self.set_active(false);
                self.imported.store(false, Ordering::Release);
                super::CONNECTED.store(false, Ordering::Relaxed);
                if self.verbose {
                    eprintln!("[usbip] Disconnected {BUS_ID}");
                }
                result
            }
            opcode => Err(invalid(format!(
                "unsupported USB/IP operation {opcode:#06x}"
            ))),
        }
    }

    fn urbs(
        &self,
        mut reader: BufReader<ConnectionReader<'_>>,
        stream: TcpStream,
    ) -> io::Result<()> {
        let connection = Connection {
            closed: reader.get_ref().closed,
            state: Mutex::new(ConnectionState {
                writer: stream,
                device: Device::default(),
                pending: VecDeque::new(),
                timeline: Timeline::default(),
                stopping: false,
            }),
            changed: Condvar::new(),
        };
        thread::scope(|scope| {
            let worker = thread::Builder::new()
                .name("usbip-iso".into())
                .spawn_scoped(scope, || {
                    connection.complete_iso(self);
                })?;
            let result = connection.read_urbs(&mut reader, self);
            connection.state.lock().unwrap().stopping = true;
            connection.changed.notify_one();
            let _ = worker.join();
            result
        })
    }
}

// A shutdown on a duplicated Winsock handle can leave a blocking recv pending.
// Periodic read timeouts let shutdown interrupt that recv without losing partial frames.
struct ConnectionReader<'a> {
    stream: TcpStream,
    stop: &'a AtomicBool,
    closed: &'a AtomicBool,
    deadline: Option<Instant>,
}

impl Read for ConnectionReader<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
                return Ok(0);
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            match self.stream.read(data) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) => {}
                result => return result,
            }
        }
    }
}

fn write_device(writer: &mut impl Write) -> io::Result<()> {
    let mut wire = [0; 312];
    let path = "/sys/devices/platform/roommic/1-1";
    wire[..path.len()].copy_from_slice(path.as_bytes());
    wire[256..256 + BUS_ID.len()].copy_from_slice(BUS_ID.as_bytes());
    wire[288..292].copy_from_slice(&(DEVICE_ID >> 16).to_be_bytes());
    wire[292..296].copy_from_slice(&(DEVICE_ID & 0xffff).to_be_bytes());
    wire[296..300].copy_from_slice(&SPEED_FULL.to_be_bytes());
    for (field, usb_bytes) in wire[300..306]
        .chunks_exact_mut(2)
        .zip(DEVICE_DESCRIPTOR[8..14].chunks_exact(2))
    {
        field.copy_from_slice(&[usb_bytes[1], usb_bytes[0]]);
    }
    wire[306..309].copy_from_slice(&DEVICE_DESCRIPTOR[4..7]);
    wire[309] = 1; // configuration value
    wire[310] = DEVICE_DESCRIPTOR[17];
    wire[311] = configuration_descriptor()[4];
    writer.write_all(&wire)
}

pub(super) fn write_device_list(writer: &mut impl Write) -> io::Result<()> {
    write_op(writer, OP_REP_DEVLIST, 0)?;
    writer.write_all(&1u32.to_be_bytes())?;
    write_device(writer)?;
    writer.write_all(&[1, 1, 0, 0, 1, 2, 0, 0])
}

#[derive(Default)]
pub(super) struct Timeline(HashMap<u32, Instant>);

impl Timeline {
    pub(super) fn reserve(&mut self, endpoint: u32, packets: u32, now: Instant) -> Instant {
        if packets == 0 {
            return now;
        }
        // Every packet is one USB full-speed frame. Reserve successive slots
        // even when Windows submits several URBs at once.
        let next = self.0.entry(endpoint).or_insert(now);
        *next = now.max(*next) + Duration::from_millis(u64::from(packets.min(250)));
        *next
    }
}

struct IsoJob {
    request: Submit,
    packets: Vec<IsoPacket>,
    deadline: Instant,
}

struct Connection<'a> {
    closed: &'a AtomicBool,
    state: Mutex<ConnectionState>,
    changed: Condvar,
}

struct ConnectionState {
    writer: TcpStream,
    device: Device,
    pending: VecDeque<IsoJob>,
    timeline: Timeline,
    stopping: bool,
}

impl Connection<'_> {
    fn read_urbs(&self, reader: &mut impl Read, shared: &Shared) -> io::Result<()> {
        let mut urb_count = 0u64;
        while !shared.stop.load(Ordering::Acquire) {
            let basic = Basic::read(reader)?;
            match basic.command {
                CMD_SUBMIT => {
                    let req = Submit::read(reader, basic)?;
                    if req.basic.direction > DIRECTION_IN {
                        return Err(invalid("invalid USB/IP direction"));
                    }
                    let mut out = Vec::new();
                    if req.basic.direction == DIRECTION_OUT {
                        out.resize(req.length, 0);
                        reader.read_exact(&mut out)?;
                    }
                    let mut packets = read_iso(reader, req.packet_count)?;
                    let mut state = self.state.lock().unwrap();
                    let endpoint = req.basic.endpoint;
                    let sequence = req.basic.sequence;
                    if state
                        .pending
                        .iter()
                        .any(|job| job.request.basic.sequence == sequence)
                    {
                        return Err(invalid("duplicate sequence in USB/IP submit queue"));
                    }

                    if shared.verbose {
                        if endpoint == 0 {
                            eprintln!("[usbip] CTRL seq={sequence} setup={:02x?}", req.setup);
                        } else {
                            urb_count += 1;
                            if urb_count <= 20 || urb_count.is_multiple_of(500) {
                                eprintln!(
                                    "[usbip] URB #{urb_count} seq={sequence} ep={endpoint} dir={} bytes={} packets={} flags={:#x} interval={}",
                                    req.basic.direction,
                                    req.length,
                                    req.packet_count,
                                    req.transfer_flags,
                                    req.interval,
                                );
                            }
                        }
                    }

                    if req.basic.device_id != DEVICE_ID {
                        state.reject_submit(&req, &mut packets, STATUS_INVALID)?;
                    } else if endpoint == 0 {
                        if packets.is_empty() {
                            state.control(shared, &req, &out)?;
                        } else {
                            state.reject_submit(&req, &mut packets, STATUS_INVALID)?;
                        }
                    } else if endpoint != CAPTURE_EP_NUMBER || req.basic.direction != DIRECTION_IN {
                        state.reject_submit(&req, &mut packets, STATUS_PIPE)?;
                    } else if packets.is_empty() {
                        state.capture(shared, &req, &mut packets)?;
                    } else {
                        let deadline =
                            state
                                .timeline
                                .reserve(endpoint, req.packet_count, Instant::now());
                        state.pending.push_back(IsoJob {
                            request: req,
                            packets,
                            deadline,
                        });
                        self.changed.notify_one();
                    }
                }
                CMD_UNLINK => {
                    let mut wire = [0; 28];
                    reader.read_exact(&mut wire)?;
                    let target = be_word(&wire, 0);
                    let mut state = self.state.lock().unwrap();
                    let status = if let Some(index) = state
                        .pending
                        .iter()
                        .position(|job| job.request.basic.sequence == target)
                    {
                        state.pending.remove(index);
                        if state.pending.is_empty() {
                            state.timeline.0.clear();
                        }
                        self.changed.notify_one();
                        STATUS_CONN_RESET
                    } else {
                        STATUS_OK
                    };
                    if shared.verbose {
                        eprintln!(
                            "[usbip] UNLINK seq={} target={target} status={status}",
                            basic.sequence
                        );
                    }
                    write_unlink(&mut state.writer, basic.sequence, status)?;
                }
                command => {
                    return Err(invalid(format!(
                        "unsupported USB/IP command {command:#010x}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn complete_iso(&self, shared: &Shared) {
        let mut state = self.state.lock().unwrap();
        while !state.stopping {
            if let Some(job) = state.pending.front() {
                let wait = job.deadline.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    state = self.changed.wait_timeout(state, wait).unwrap().0;
                    continue;
                }
                let mut job = state.pending.pop_front().unwrap();
                if let Err(error) = state.capture(shared, &job.request, &mut job.packets) {
                    if shared.verbose {
                        eprintln!("[usbip] ISO completion failed: {error}");
                    }
                    self.closed.store(true, Ordering::Release);
                    let _ = state.writer.shutdown(Shutdown::Both);
                    return;
                }
                // Give control and unlink traffic a chance between queued completions.
                drop(state);
                state = self.state.lock().unwrap();
            } else {
                state = self.changed.wait(state).unwrap();
            }
        }
    }
}

impl ConnectionState {
    fn reject_submit(
        &mut self,
        req: &Submit,
        packets: &mut [IsoPacket],
        status: i32,
    ) -> io::Result<()> {
        for packet in packets.iter_mut() {
            packet.actual = 0;
            packet.status = status;
        }
        write_submit(
            &mut self.writer,
            req,
            status,
            0,
            &[],
            packets,
            packets.len() as u32,
        )
    }

    fn control(&mut self, shared: &Shared, req: &Submit, out: &[u8]) -> io::Result<()> {
        let setup_direction = u32::from(req.setup[0] >> 7);
        if req.basic.direction != setup_direction {
            return self.reject_submit(req, &mut [], STATUS_INVALID);
        }
        match self.device.control(req.setup, out) {
            Ok(mut data) => {
                shared.set_active(self.device.capture_active());
                data.truncate(req.length);
                let actual = if req.basic.direction == DIRECTION_OUT {
                    out.len()
                } else {
                    data.len()
                };
                write_submit(
                    &mut self.writer,
                    req,
                    STATUS_OK,
                    actual as u32,
                    &data,
                    &[],
                    0,
                )
            }
            Err(()) => self.reject_submit(req, &mut [], STATUS_PIPE),
        }
    }

    fn capture(
        &mut self,
        shared: &Shared,
        req: &Submit,
        packets: &mut [IsoPacket],
    ) -> io::Result<()> {
        let mut remaining = if req.length == 0 && !packets.is_empty() {
            packets.len() * PACKET_BYTES
        } else {
            req.length
        };
        let mut length = 0;
        for packet in packets.iter_mut() {
            let count = (packet.length as usize).min(PACKET_BYTES).min(remaining) & !1;
            packet.actual = count as u32;
            packet.status = STATUS_OK;
            remaining -= count;
            length += count;
        }
        if packets.is_empty() {
            length = remaining & !1;
        }
        let mut data = vec![0; length];
        if self.device.capture_active() {
            shared.sink.lock().unwrap().read(&mut data);
            let gain = self.device.gain();
            if gain != 1.0 {
                for sample in data.chunks_exact_mut(2) {
                    let pcm = i16::from_le_bytes([sample[0], sample[1]]);
                    sample.copy_from_slice(&((f32::from(pcm) * gain) as i16).to_le_bytes());
                }
            }
        }
        write_submit(
            &mut self.writer,
            req,
            STATUS_OK,
            length as u32,
            &data,
            packets,
            0,
        )
    }
}
