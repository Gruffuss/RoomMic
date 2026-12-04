// The partner link: finds other RoomMic copies on the LAN (Hello broadcast
// every second), pairs with one after the user confirms, streams this side's
// raw mic to it and buffers its mic for the echo canceller.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::Sender;

use super::jitter::{PartnerBuffer, TARGET_SAMPLES};
use super::protocol::{PORT, Packet, SAMPLES, decode, encode};

#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    PeersChanged(Vec<(u64, String)>),
    PairAsked { id: u64, name: String },
    /// This side asked a copy to pair and waits for its accept; None once
    /// paired or after the request expires unanswered.
    Asking(Option<(u64, String)>),
    /// The copy that asked us to pair cancelled its request.
    AskWithdrawn,
    Paired { id: u64, name: String },
    Unpaired,
    Online(bool),
}

/// Where the link listens and where it announces itself. Tests use loopback
/// ports; the app uses `LinkConfig::default()`.
pub struct LinkConfig {
    pub bind: SocketAddr,
    pub announce: SocketAddr,
    /// An unanswered pair request is dropped after this long.
    pub ask_expiry: Duration,
}

/// The partner counts as offline after this long without a packet from it.
const OFFLINE_AFTER: Duration = Duration::from_secs(3);
/// A found copy drops off the list after this long without a Hello.
const PEER_EXPIRY: Duration = Duration::from_secs(5);
const HELLO_EVERY: Duration = Duration::from_secs(1);
/// How often the housekeeping thread wakes (online checks, hellos).
const TICK: Duration = Duration::from_millis(250);

struct Peer {
    name: String,
    addr: SocketAddr,
    seen: Instant,
}

struct Shared {
    partner: Option<u64>,
    /// The copy we asked to pair with, and when, waiting for its accept.
    asked: Option<(u64, Instant)>,
    /// The copy that asked us, waiting for our accept.
    asked_by: Option<(u64, String, SocketAddr)>,
    partner_addr: Option<SocketAddr>,
    partner_seen: Option<Instant>,
    online: bool,
    peers: HashMap<u64, Peer>,
    buffer: PartnerBuffer,
    seq: u32,
}

struct Inner {
    socket: UdpSocket,
    announce: SocketAddr,
    ask_expiry: Duration,
    self_id: u64,
    name: String,
    events: Sender<LinkEvent>,
    shared: Mutex<Shared>,
    stop: AtomicBool,
}

pub struct Link {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
}

impl Inner {
    fn send(&self, p: &Packet, to: SocketAddr) {
        // One buffer per thread: the engine sends 100 packets a second.
        thread_local!(static BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::with_capacity(16 + SAMPLES * 2)));
        BUF.with_borrow_mut(|buf| {
            buf.clear();
            encode(p, buf);
            let _ = self.socket.send_to(buf, to);
        });
    }

    fn emit(&self, e: LinkEvent) {
        let _ = self.events.send(e);
    }

    fn peer_list(peers: &HashMap<u64, Peer>) -> Vec<(u64, String)> {
        let mut v: Vec<(u64, String)> = peers.iter().map(|(id, p)| (*id, p.name.clone())).collect();
        v.sort();
        v
    }

    fn receive_loop(&self) {
        let mut buf = [0u8; 2048];
        while !self.stop.load(Ordering::Relaxed) {
            let Ok((n, from)) = self.socket.recv_from(&mut buf) else { continue };
            let Some(p) = decode(&buf[..n]) else { continue };
            self.handle(p, from);
        }
    }

    fn handle(&self, p: Packet, from: SocketAddr) {
        let mut sh = self.shared.lock().unwrap();
        let id = match &p {
            Packet::Hello { id, .. }
            | Packet::PairRequest { id, .. }
            | Packet::PairAccept { id }
            | Packet::Unpair { id }
            | Packet::Audio { id, .. } => *id,
        };
        if id == self.self_id {
            return; // our own broadcast
        }
        if sh.partner == Some(id) {
            sh.partner_addr = Some(from);
            sh.partner_seen = Some(Instant::now());
            if !sh.online {
                // Back after being offline: whatever was queued is stale.
                sh.buffer.reset();
                sh.online = true;
                self.emit(LinkEvent::Online(true));
            }
        }
        // A copy with no name shows as its id.
        let shown = |name: String| if name.trim().is_empty() { format!("{id:016x}") } else { name };
        match p {
            Packet::Hello { name, paired_with, .. } => {
                let name = shown(name);
                let fresh = sh.peers.insert(id, Peer { name: name.clone(), addr: from, seen: Instant::now() }).is_none();
                if fresh {
                    self.emit(LinkEvent::PeersChanged(Self::peer_list(&sh.peers)));
                }
                // The copy we asked already counts us as its partner (its
                // PairAccept was lost): that is the accept.
                if sh.partner.is_none() && sh.asked.is_some_and(|(a, _)| a == id) && paired_with == Some(self.self_id) {
                    sh.asked = None;
                    self.emit(LinkEvent::Asking(None));
                    self.set_partner(&mut sh, id, name, from);
                }
            }
            // Our partner asks again: it missed our accept.
            Packet::PairRequest { .. } if sh.partner == Some(id) => {
                self.send(&Packet::PairAccept { id: self.self_id }, from);
            }
            // A pending request from a PC still around is not replaced.
            Packet::PairRequest { .. }
                if sh.asked_by.as_ref().is_some_and(|(a, _, _)| *a != id && sh.peers.contains_key(a)) => {}
            Packet::PairRequest { name, .. } if sh.partner.is_none() => {
                let name = shown(name);
                sh.asked_by = Some((id, name.clone(), from));
                self.emit(LinkEvent::PairAsked { id, name });
            }
            Packet::PairAccept { .. } if sh.partner.is_none() && sh.asked.is_some_and(|(a, _)| a == id) => {
                sh.asked = None;
                self.emit(LinkEvent::Asking(None));
                let name = sh.peers.get(&id).map_or_else(|| format!("{id:016x}"), |p| p.name.clone());
                self.set_partner(&mut sh, id, name, from);
            }
            // Unpair before pairing withdraws a request (Cancel) or answers
            // one (Decline).
            Packet::Unpair { .. } if sh.asked_by.as_ref().is_some_and(|(a, _, _)| *a == id) => {
                sh.asked_by = None;
                self.emit(LinkEvent::AskWithdrawn);
            }
            Packet::Unpair { .. } if sh.asked.is_some_and(|(a, _)| a == id) => {
                sh.asked = None;
                self.emit(LinkEvent::Asking(None));
            }
            Packet::Unpair { .. } if sh.partner == Some(id) => {
                Self::clear_partner(&mut sh);
                self.emit(LinkEvent::Unpaired);
            }
            Packet::Audio { seq, samples, .. } if sh.partner == Some(id) => {
                sh.buffer.push_packet(seq, &samples);
            }
            _ => {}
        }
    }

    fn set_partner(&self, sh: &mut Shared, id: u64, name: String, addr: SocketAddr) {
        sh.partner = Some(id);
        sh.partner_addr = Some(addr);
        sh.partner_seen = Some(Instant::now());
        sh.online = true;
        self.emit(LinkEvent::Paired { id, name });
        self.emit(LinkEvent::Online(true));
    }

    fn clear_partner(sh: &mut Shared) {
        sh.partner = None;
        sh.partner_addr = None;
        sh.partner_seen = None;
        sh.online = false;
        sh.buffer = PartnerBuffer::new(TARGET_SAMPLES);
    }

    fn housekeeping_loop(&self) {
        let mut last_hello = Instant::now() - HELLO_EVERY;
        while !self.stop.load(Ordering::Relaxed) {
            if last_hello.elapsed() >= HELLO_EVERY {
                last_hello = Instant::now();
                let paired_with = self.shared.lock().unwrap().partner;
                let hello = Packet::Hello { id: self.self_id, name: self.name.clone(), paired_with };
                self.send(&hello, self.announce);
            }
            let mut sh = self.shared.lock().unwrap();
            let before = sh.peers.len();
            sh.peers.retain(|_, p| p.seen.elapsed() < PEER_EXPIRY);
            if sh.peers.len() != before {
                self.emit(LinkEvent::PeersChanged(Self::peer_list(&sh.peers)));
            }
            if sh.asked.is_some_and(|(_, t)| t.elapsed() >= self.ask_expiry) {
                sh.asked = None;
                self.emit(LinkEvent::Asking(None));
            }
            if sh.online && sh.partner_seen.is_none_or(|t| t.elapsed() >= OFFLINE_AFTER) {
                sh.online = false;
                self.emit(LinkEvent::Online(false));
            }
            drop(sh);
            std::thread::sleep(TICK);
        }
    }
}

impl Link {
    pub fn start(self_id: u64, name: String, partner: Option<u64>, events: Sender<LinkEvent>) -> Result<Link> {
        Self::start_with(LinkConfig::default(), self_id, name, partner, events)
    }

    pub fn start_with(
        cfg: LinkConfig,
        self_id: u64,
        name: String,
        partner: Option<u64>,
        events: Sender<LinkEvent>,
    ) -> Result<Link> {
        let socket = UdpSocket::bind(cfg.bind).with_context(|| format!("bind partner port {}", cfg.bind))?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(TICK))?;
        let inner = Arc::new(Inner {
            socket,
            announce: cfg.announce,
            ask_expiry: cfg.ask_expiry,
            self_id,
            name,
            events,
            shared: Mutex::new(Shared {
                partner,
                asked: None,
                asked_by: None,
                partner_addr: None,
                partner_seen: None,
                online: false,
                peers: HashMap::new(),
                buffer: PartnerBuffer::new(TARGET_SAMPLES),
                seq: 0,
            }),
            stop: AtomicBool::new(false),
        });
        let rx = inner.clone();
        let hk = inner.clone();
        let threads = vec![
            std::thread::Builder::new().name("partner-rx".into()).spawn(move || rx.receive_loop())?,
            std::thread::Builder::new().name("partner-hello".into()).spawn(move || hk.housekeeping_loop())?,
        ];
        Ok(Link { inner, threads })
    }

    /// Sends one 10 ms frame of this side's raw mic to the partner.
    pub fn send_mic(&self, frame: &[f32]) {
        let mut sh = self.inner.shared.lock().unwrap();
        let Some(addr) = sh.partner_addr.filter(|_| sh.online) else { return };
        let seq = sh.seq;
        sh.seq = seq.wrapping_add(1);
        drop(sh);
        let samples: [i16; SAMPLES] = std::array::from_fn(|i| (frame[i].clamp(-1.0, 1.0) * 32767.0) as i16);
        self.inner.send(&Packet::Audio { id: self.inner.self_id, seq, samples }, addr);
    }

    /// The partner's mic for the next 10 ms; silence without a partner.
    pub fn partner_frame(&self, out: &mut [f32; SAMPLES]) {
        self.inner.shared.lock().unwrap().buffer.pop_frame(out);
    }

    pub fn fill_ms(&self) -> f64 {
        self.inner.shared.lock().unwrap().buffer.fill_ms()
    }

    pub fn request_pair(&self, peer: u64) {
        let mut sh = self.inner.shared.lock().unwrap();
        let Some((addr, name)) = sh.peers.get(&peer).map(|p| (p.addr, p.name.clone())) else { return };
        sh.asked = Some((peer, Instant::now()));
        drop(sh);
        self.inner.emit(LinkEvent::Asking(Some((peer, name))));
        let req = Packet::PairRequest { id: self.inner.self_id, name: self.inner.name.clone() };
        self.inner.send(&req, addr);
    }

    pub fn accept_pair(&self, peer: u64) {
        let mut sh = self.inner.shared.lock().unwrap();
        let Some((id, name, addr)) = sh.asked_by.take().filter(|(id, _, _)| *id == peer) else { return };
        self.inner.set_partner(&mut sh, id, name, addr);
        drop(sh);
        self.inner.send(&Packet::PairAccept { id: self.inner.self_id }, addr);
    }

    /// Declines a pending request and tells the asker.
    pub fn decline_pair(&self) {
        let asker = self.inner.shared.lock().unwrap().asked_by.take();
        if let Some((_, _, addr)) = asker {
            self.inner.send(&Packet::Unpair { id: self.inner.self_id }, addr);
            self.inner.emit(LinkEvent::AskWithdrawn);
        }
    }

    /// Withdraws this side's pending request and tells the other copy.
    pub fn cancel_pair(&self) {
        let mut sh = self.inner.shared.lock().unwrap();
        let Some((peer, _)) = sh.asked.take() else { return };
        let addr = sh.peers.get(&peer).map(|p| p.addr);
        drop(sh);
        if let Some(addr) = addr {
            self.inner.send(&Packet::Unpair { id: self.inner.self_id }, addr);
        }
        self.inner.emit(LinkEvent::Asking(None));
    }

    pub fn unpair(&self) {
        let mut sh = self.inner.shared.lock().unwrap();
        let addr = sh.partner_addr;
        if sh.partner.is_none() {
            return;
        }
        Inner::clear_partner(&mut sh);
        drop(sh);
        if let Some(addr) = addr {
            self.inner.send(&Packet::Unpair { id: self.inner.self_id }, addr);
        }
        self.inner.emit(LinkEvent::Unpaired);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], PORT)),
            announce: SocketAddr::from(([255, 255, 255, 255], PORT)),
            ask_expiry: Duration::from_secs(30),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{Packet, encode};
    use super::*;
    use crossbeam_channel::{Receiver, unbounded};
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};

    fn cfg(port: u16, peer_port: u16) -> LinkConfig {
        LinkConfig {
            bind: format!("127.0.0.1:{port}").parse().unwrap(),
            announce: format!("127.0.0.1:{peer_port}").parse().unwrap(),
            ..LinkConfig::default()
        }
    }

    #[track_caller]
    fn wait_for(rx: &Receiver<LinkEvent>, secs: u64, want: impl Fn(&LinkEvent) -> bool) -> LinkEvent {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let ev = rx.recv_timeout(left).expect("event did not come in time");
            if want(&ev) {
                return ev;
            }
        }
    }

    fn sine_frame(k: usize) -> [f32; SAMPLES] {
        std::array::from_fn(|i| ((k * SAMPLES + i) as f32 * 0.13).sin() * 0.5)
    }

    #[test]
    fn two_links_pair_and_stream() {
        let (ta, ra) = unbounded();
        let (tb, rb) = unbounded();
        let a = Link::start_with(cfg(3291, 3292), 1, "A".into(), None, ta).unwrap();
        let b = Link::start_with(cfg(3292, 3291), 2, "B".into(), None, tb).unwrap();
        wait_for(&ra, 3, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(2, "B".into()))));
        a.request_pair(2);
        wait_for(&rb, 3, |e| *e == LinkEvent::PairAsked { id: 1, name: "A".into() });
        b.accept_pair(1);
        wait_for(&ra, 3, |e| *e == LinkEvent::Paired { id: 2, name: "B".into() });
        wait_for(&rb, 3, |e| *e == LinkEvent::Paired { id: 1, name: "A".into() });
        let mut out = [0f32; SAMPLES];
        let mut heard = None;
        for k in 0..30 {
            a.send_mic(&sine_frame(k));
            std::thread::sleep(Duration::from_millis(10));
            b.partner_frame(&mut out);
            if out.iter().any(|&x| x.abs() > 0.1) {
                heard = Some(k);
                break;
            }
        }
        let k = heard.expect("B never heard A");
        assert!(k <= 10, "first audio after {k} frames");
    }

    /// B never hears A's Hello (A announces to a dead port), so B knows A's
    /// name only from the pair request.
    #[test]
    fn paired_name_comes_from_request() {
        let (ta, ra) = unbounded();
        let (tb, rb) = unbounded();
        let a = Link::start_with(cfg(3297, 3399), 1, "A".into(), None, ta).unwrap();
        let b = Link::start_with(cfg(3298, 3297), 2, "B".into(), None, tb).unwrap();
        wait_for(&ra, 3, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(2, "B".into()))));
        a.request_pair(2);
        wait_for(&rb, 3, |e| matches!(e, LinkEvent::PairAsked { .. }));
        b.accept_pair(1);
        let paired = wait_for(&rb, 3, |e| matches!(e, LinkEvent::Paired { .. }));
        assert_eq!(paired, LinkEvent::Paired { id: 1, name: "A".into() });
    }

    /// The asking side shows "waiting for B"; with no answer it gives up.
    #[test]
    fn asking_shows_and_expires() {
        let (ta, ra) = unbounded();
        let (tb, _rb) = unbounded();
        let mut ca = cfg(3301, 3302);
        ca.ask_expiry = Duration::from_secs(1);
        let a = Link::start_with(ca, 1, "A".into(), None, ta).unwrap();
        let _b = Link::start_with(cfg(3302, 3301), 2, "B".into(), None, tb).unwrap();
        wait_for(&ra, 3, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(2, "B".into()))));
        a.request_pair(2);
        wait_for(&ra, 2, |e| *e == LinkEvent::Asking(Some((2, "B".into()))));
        wait_for(&ra, 3, |e| *e == LinkEvent::Asking(None));
    }

    fn asked_pair(pa: u16, pb: u16) -> (Link, Receiver<LinkEvent>, Link, Receiver<LinkEvent>) {
        let (ta, ra) = unbounded();
        let (tb, rb) = unbounded();
        let a = Link::start_with(cfg(pa, pb), 1, "A".into(), None, ta).unwrap();
        let b = Link::start_with(cfg(pb, pa), 2, "B".into(), None, tb).unwrap();
        wait_for(&ra, 3, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(2, "B".into()))));
        a.request_pair(2);
        wait_for(&rb, 3, |e| matches!(e, LinkEvent::PairAsked { .. }));
        (a, ra, b, rb)
    }

    /// Cancel on the asking PC clears its wait and withdraws the request on
    /// the other PC.
    #[test]
    fn cancel_withdraws_request() {
        let (a, ra, _b, rb) = asked_pair(3303, 3304);
        a.cancel_pair();
        wait_for(&ra, 1, |e| *e == LinkEvent::Asking(None));
        wait_for(&rb, 1, |e| *e == LinkEvent::AskWithdrawn);
    }

    /// Decline tells the asker at once (well before the 30 s expiry).
    #[test]
    fn decline_tells_asker() {
        let (_a, ra, b, _rb) = asked_pair(3305, 3306);
        b.decline_pair();
        wait_for(&ra, 1, |e| *e == LinkEvent::Asking(None));
    }

    /// Decline clears the prompt on the declining PC too.
    #[test]
    fn decline_clears_own_prompt() {
        let (_a, _ra, b, rb) = asked_pair(3307, 3308);
        b.decline_pair();
        wait_for(&rb, 1, |e| *e == LinkEvent::AskWithdrawn);
    }

    /// B is already paired with A (A's PairAccept was lost, or A forgot):
    /// A's request is answered and A pairs.
    #[test]
    fn half_pairing_heals() {
        let (ta, ra) = unbounded();
        let (tb, _rb) = unbounded();
        let a = Link::start_with(cfg(3309, 3310), 1, "A".into(), None, ta).unwrap();
        let _b = Link::start_with(cfg(3310, 3309), 2, "B".into(), Some(1), tb).unwrap();
        wait_for(&ra, 3, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(2, "B".into()))));
        a.request_pair(2);
        wait_for(&ra, 3, |e| *e == LinkEvent::Paired { id: 2, name: "B".into() });
    }

    fn raw_send(sock: &UdpSocket, p: &Packet, to: u16) {
        let mut buf = Vec::new();
        encode(p, &mut buf);
        sock.send_to(&buf, ("127.0.0.1", to)).unwrap();
    }

    /// A second PC asking while a first one's request is pending does not
    /// replace it: Accept still pairs with the first.
    #[test]
    fn stranger_request_keeps_pending_one() {
        let (tb, rb) = unbounded();
        let b = Link::start_with(cfg(3311, 3312), 2, "B".into(), None, tb).unwrap();
        let first = UdpSocket::bind("127.0.0.1:0").unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        raw_send(&first, &Packet::Hello { id: 1, name: "A".into(), paired_with: None }, 3311);
        raw_send(&first, &Packet::PairRequest { id: 1, name: "A".into() }, 3311);
        wait_for(&rb, 2, |e| *e == LinkEvent::PairAsked { id: 1, name: "A".into() });
        raw_send(&other, &Packet::Hello { id: 3, name: "C".into(), paired_with: None }, 3311);
        raw_send(&other, &Packet::PairRequest { id: 3, name: "C".into() }, 3311);
        std::thread::sleep(Duration::from_millis(200));
        b.accept_pair(1);
        wait_for(&rb, 2, |e| *e == LinkEvent::Paired { id: 1, name: "A".into() });
    }

    /// A copy with an empty name shows as its id.
    #[test]
    fn empty_name_shows_id() {
        let (tb, rb) = unbounded();
        let _b = Link::start_with(cfg(3313, 3314), 2, "B".into(), None, tb).unwrap();
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        raw_send(&s, &Packet::Hello { id: 5, name: String::new(), paired_with: None }, 3313);
        raw_send(&s, &Packet::PairRequest { id: 5, name: "  ".into() }, 3313);
        let id = format!("{:016x}", 5);
        wait_for(&rb, 2, |e| matches!(e, LinkEvent::PeersChanged(p) if p.contains(&(5, id.clone()))));
        wait_for(&rb, 2, |e| *e == LinkEvent::PairAsked { id: 5, name: id.clone() });
    }

    /// Nothing is sent to a partner that went offline.
    #[test]
    fn no_audio_to_offline_partner() {
        let (ta, ra) = unbounded();
        let a = Link::start_with(cfg(3315, 3316), 1, "A".into(), Some(2), ta).unwrap();
        let partner = UdpSocket::bind("127.0.0.1:0").unwrap();
        partner.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        raw_send(&partner, &Packet::Hello { id: 2, name: "B".into(), paired_with: Some(1) }, 3315);
        wait_for(&ra, 2, |e| *e == LinkEvent::Online(true));
        wait_for(&ra, 5, |e| *e == LinkEvent::Online(false));
        let mut buf = [0u8; 2048];
        while partner.recv(&mut buf).is_ok() {}
        for k in 0..10 {
            a.send_mic(&sine_frame(k));
        }
        let mut audio = 0;
        while let Ok(n) = partner.recv(&mut buf) {
            audio += matches!(super::super::protocol::decode(&buf[..n]), Some(Packet::Audio { .. })) as usize;
        }
        assert_eq!(audio, 0, "audio packets sent to an offline partner");
    }

    #[test]
    fn stranger_audio_ignored() {
        let (tb, _rb) = unbounded();
        let b = Link::start_with(cfg(3294, 3293), 2, "B".into(), Some(1), tb).unwrap();
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut buf = Vec::new();
        for seq in 0..20 {
            encode(&Packet::Audio { id: 99, seq, samples: [10_000; SAMPLES] }, &mut buf);
            stranger.send_to(&buf, "127.0.0.1:3294").unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        let mut out = [0f32; SAMPLES];
        for _ in 0..5 {
            b.partner_frame(&mut out);
            assert!(out.iter().all(|&x| x == 0.0));
        }
    }

    #[test]
    fn offline_after_3s() {
        let (ta, ra) = unbounded();
        let (tb, _rb) = unbounded();
        let a = Link::start_with(cfg(3295, 3296), 1, "A".into(), Some(2), ta).unwrap();
        let b = Link::start_with(cfg(3296, 3295), 2, "B".into(), Some(1), tb).unwrap();
        wait_for(&ra, 3, |e| *e == LinkEvent::Online(true));
        drop(b);
        wait_for(&ra, 4, |e| *e == LinkEvent::Online(false));
        drop(a);
    }
}
