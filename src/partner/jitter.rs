// Partner audio buffer: places packets by sequence number and reads them
// out through an adaptive resampler that holds the fill at a target, so the
// two PCs' slightly different sound-card clocks never fill or drain it
// (the method of zita-ajbridge / zita-njbridge and PulseAudio's loopback).

use std::time::Instant;

use super::protocol::SAMPLES;

/// Target fill: 20 ms at 48 kHz.
pub const TARGET_SAMPLES: usize = 960;

/// A packet more than this many behind the expected one means the sender
/// restarted (late reordered packets are only a few behind).
const RESTART_PACKETS: i32 = 8;
/// Pops further apart than this mean this side was paused.
const POP_GAP: std::time::Duration = std::time::Duration::from_millis(100);
/// Fill above this (100 ms) drops the oldest audio back down to the target.
const MAX_SAMPLES: usize = 4800;
/// Resampling ratio correction per sample of fill error (proportional gain).
/// Loop time constant 1 / (48000 * K) is about 4 s, slower than the 1 s
/// fill smoothing, so the loop does not oscillate.
const K: f64 = 5e-6;
/// Largest ratio correction: 500 ppm, far beyond real sound-card drift.
const MAX_CORRECTION: f64 = 500e-6;
/// Fill smoothing per popped frame: 100 frames = about 1 s.
const SMOOTHING: f64 = 1.0 / 100.0;

pub struct PartnerBuffer {
    target: usize,
    queue: std::collections::VecDeque<f32>,
    /// Sequence number the next packet should carry.
    next_seq: Option<u32>,
    /// Fractional read position into `queue`.
    pos: f64,
    smoothed_fill: f64,
    /// False until the target fill is reached (again, after an underrun).
    playing: bool,
    last_arrival: Option<Instant>,
    last_pop: Option<Instant>,
}

impl PartnerBuffer {
    pub fn new(target_samples: usize) -> Self {
        Self {
            target: target_samples,
            queue: std::collections::VecDeque::with_capacity(MAX_SAMPLES + SAMPLES),
            next_seq: None,
            pos: 0.0,
            smoothed_fill: target_samples as f64,
            playing: false,
            last_arrival: None,
            last_pop: None,
        }
    }

    pub fn push_packet(&mut self, seq: u32, samples: &[i16; SAMPLES]) {
        self.push_packet_at(seq, samples, Instant::now());
    }

    /// Smoothed fill in ms (diagnostics).
    pub fn fill_ms(&self) -> f64 {
        self.smoothed_fill / 48.0
    }

    pub fn pop_frame(&mut self, out: &mut [f32; SAMPLES]) {
        self.pop_frame_at(out, Instant::now());
    }

    /// Fill plus the audio the partner has produced since its last packet.
    /// Packets arrive 480 samples at a time, so the plain fill seen at pop
    /// time jumps by a whole packet even when the delay is steady; adding the
    /// time since the last arrival removes that sawtooth from the control.
    fn virtual_fill(&self, now: Instant) -> f64 {
        let pending = self.last_arrival.map_or(0.0, |t| {
            (now.saturating_duration_since(t).as_secs_f64() * 48_000.0).min(SAMPLES as f64)
        });
        self.fill() as f64 + pending
    }

    pub fn push_packet_at(&mut self, seq: u32, samples: &[i16; SAMPLES], now: Instant) {
        let mut next = self.next_seq.unwrap_or(seq);
        if (seq.wrapping_sub(next) as i32) < -RESTART_PACKETS {
            // Far behind what we expect: the partner app restarted and
            // numbers from 0 again. Start a new stream.
            self.reset();
            next = seq;
        }
        self.last_arrival = Some(now);
        let ahead = seq.wrapping_sub(next) as i32;
        if ahead < 0 {
            return; // late: its slot already played or was filled with silence
        }
        // Lost packets become silence; a long gap is capped by the trim below.
        let gap = (ahead as usize).min(MAX_SAMPLES / SAMPLES + 1);
        self.queue.extend(std::iter::repeat_n(0.0, gap * SAMPLES));
        self.queue.extend(samples.iter().map(|&s| s as f32 / 32768.0));
        self.next_seq = Some(seq.wrapping_add(1));
        if self.queue.len() > MAX_SAMPLES {
            let excess = self.queue.len() - self.target;
            self.queue.drain(..excess);
            self.pos = 0.0;
            self.smoothed_fill = self.target as f64;
        }
    }

    pub fn pop_frame_at(&mut self, out: &mut [f32; SAMPLES], now: Instant) {
        // A gap in popping (this side was paused) restarts at the target.
        if self.last_pop.is_some_and(|t| now.saturating_duration_since(t) > POP_GAP) {
            self.playing = false;
        }
        self.last_pop = Some(now);
        if !self.playing {
            if self.queue.len() < self.target {
                out.fill(0.0);
                return;
            }
            // Start at the target, keeping the newest audio: what piled up
            // during a stall or a pause would otherwise stay as extra delay
            // that the resampler drains only over minutes.
            let excess = self.queue.len() - self.target;
            self.queue.drain(..excess);
            self.pos = 0.0;
            self.playing = true;
            self.smoothed_fill = self.virtual_fill(now);
        }
        let error = self.smoothed_fill - self.target as f64;
        let ratio = 1.0 + (K * error).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        for (i, o) in out.iter_mut().enumerate() {
            let idx = self.pos as usize;
            if idx + 1 >= self.queue.len() {
                // Underrun: silence, and wait for the target fill again.
                out[i..].fill(0.0);
                self.queue.clear();
                self.pos = 0.0;
                self.playing = false;
                return;
            }
            let frac = (self.pos - idx as f64) as f32;
            *o = self.queue[idx] + (self.queue[idx + 1] - self.queue[idx]) * frac;
            self.pos += ratio;
        }
        let used = self.pos as usize;
        self.queue.drain(..used);
        self.pos -= used as f64;
        self.smoothed_fill += (self.virtual_fill(now) - self.smoothed_fill) * SMOOTHING;
    }

    /// Drops everything queued; the next packet starts a new stream.
    pub fn reset(&mut self) {
        self.queue.clear();
        self.next_seq = None;
        self.pos = 0.0;
        self.smoothed_fill = self.target as f64;
        self.playing = false;
        self.last_arrival = None;
        self.last_pop = None;
    }

    pub fn fill(&self) -> usize {
        self.queue.len().saturating_sub(self.pos as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Sender clock runs at 48 kHz * (1 + drift) and sends a ramp; the
    /// receiver pops every 10 ms. Returns, per pop after `settle` seconds,
    /// how many samples the middle of the popped frame lags the sender.
    fn run_drift(drift: f64, seconds: usize, settle: usize) -> Vec<f64> {
        const WRAP: i64 = 16_000;
        let t0 = Instant::now();
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        let rate = 48_000.0 * (1.0 + drift);
        let mut sent = 0i64;
        let mut seq = 0u32;
        let mut out = [0f32; SAMPLES];
        let mut lags = Vec::new();
        for pop in 0..seconds * 100 {
            let now = pop as f64 * 0.01;
            // A packet goes out once its last sample exists on the sender.
            while (sent + SAMPLES as i64) as f64 / rate <= now {
                let mut pkt = [0i16; SAMPLES];
                for (i, s) in pkt.iter_mut().enumerate() {
                    *s = ((sent + i as i64) % WRAP) as i16;
                }
                let at = t0 + Duration::from_secs_f64((sent + SAMPLES as i64) as f64 / rate);
                b.push_packet_at(seq, &pkt, at);
                seq = seq.wrapping_add(1);
                sent += SAMPLES as i64;
            }
            b.pop_frame_at(&mut out, t0 + Duration::from_secs_f64(now));
            if pop < settle * 100 {
                continue;
            }
            let (a, m, c) = (out[239] * 32768.0, out[240] * 32768.0, out[241] * 32768.0);
            if (c - a).abs() > 4.0 {
                continue; // the ramp wraps inside this frame
            }
            let sender_now = (now * rate) as i64;
            let guess = sender_now - TARGET_SAMPLES as i64;
            let k = ((guess - m as i64) as f64 / WRAP as f64).round() as i64;
            let index = m as f64 + (k * WRAP) as f64;
            lags.push(sender_now as f64 - index);
        }
        lags
    }

    #[test]
    fn holds_target_under_drift() {
        for drift in [150e-6, -150e-6] {
            let lags = run_drift(drift, 600, 30);
            let mean = lags.iter().sum::<f64>() / lags.len() as f64;
            let (lo, hi) = lags
                .iter()
                .fold((f64::MAX, f64::MIN), |(l, h), &x| (l.min(x), h.max(x)));
            // The delay sits near the target and wobbles under 2 ms.
            assert!((mean - TARGET_SAMPLES as f64).abs() <= 480.0, "drift {drift}: mean lag {mean}");
            assert!(hi - lo <= 96.0, "drift {drift}: lag swings {lo}..{hi}");
        }
    }

    #[test]
    fn gap_is_silence_and_late_is_dropped() {
        // Target = all four packets, so starting at the target keeps them all.
        let mut b = PartnerBuffer::new(4 * SAMPLES);
        let p = |v: i16| [v; SAMPLES];
        b.push_packet(0, &p(100));
        b.push_packet(1, &p(200));
        b.push_packet(3, &p(400));
        b.push_packet(2, &p(300)); // late: its slot was already filled with silence
        let mut out = [0f32; SAMPLES];
        let expect = [100.0, 200.0, 0.0, 400.0];
        for (i, e) in expect.iter().enumerate() {
            b.pop_frame(&mut out);
            let want = e / 32768.0;
            // The first and last samples may blend with a neighbour by a hair.
            for &x in &out[1..SAMPLES - 1] {
                assert!((x - want).abs() < 1e-4, "frame {i}: got {x}, want {want}");
            }
        }
    }

    fn feed(b: &mut PartnerBuffer, seqs: std::ops::Range<u32>, v: i16) {
        for seq in seqs {
            b.push_packet(seq, &[v; SAMPLES]);
        }
    }

    /// The partner app restarted: its numbering starts again at 0.
    #[test]
    fn sender_restart_resyncs() {
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        let mut out = [0f32; SAMPLES];
        for seq in 0..1000u32 {
            b.push_packet(seq, &[500; SAMPLES]);
            b.pop_frame(&mut out);
        }
        feed(&mut b, 0..4, 1000);
        let heard = (0..4).any(|_| {
            b.pop_frame(&mut out);
            out[SAMPLES / 2] > 900.0 / 32768.0
        });
        assert!(heard, "restarted sender not heard");
    }

    /// After an underrun, a burst of late packets must not stay queued as
    /// extra delay: playback restarts at the target fill.
    #[test]
    fn burst_after_underrun_starts_at_target() {
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        let mut out = [0f32; SAMPLES];
        feed(&mut b, 0..3, 100);
        for _ in 0..6 {
            b.pop_frame(&mut out); // runs dry
        }
        feed(&mut b, 3..11, 100); // 80 ms burst
        b.pop_frame(&mut out);
        assert!(b.fill() <= TARGET_SAMPLES + SAMPLES, "fill {} after the burst", b.fill());
    }

    /// While this side is paused nothing pops but the partner keeps sending;
    /// the first pop after the pause starts again at the target.
    #[test]
    fn pause_restarts_at_target() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        let mut out = [0f32; SAMPLES];
        for seq in 0..10u32 {
            b.push_packet_at(seq, &[100; SAMPLES], at(seq as u64 * 10));
            b.pop_frame_at(&mut out, at(seq as u64 * 10 + 1));
        }
        for seq in 10..700u32 {
            b.push_packet_at(seq, &[100; SAMPLES], at(seq as u64 * 10)); // paused: no pops
        }
        b.pop_frame_at(&mut out, at(7001));
        assert!(b.fill() <= TARGET_SAMPLES + SAMPLES, "fill {} after the pause", b.fill());
    }

    #[test]
    fn reset_empties() {
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        feed(&mut b, 0..8, 100);
        b.reset();
        assert_eq!(b.fill(), 0);
        feed(&mut b, 0..2, 100); // numbering may start anew after a reset
        assert_eq!(b.fill(), 2 * SAMPLES);
    }

    #[test]
    fn sine_survives_resampler() {
        let mut b = PartnerBuffer::new(TARGET_SAMPLES);
        let mut out = [0f32; SAMPLES];
        let (mut in_sq, mut out_sq, mut n) = (0.0f64, 0.0f64, 0usize);
        let mut phase = 0usize;
        for seq in 0..400u32 {
            let mut pkt = [0i16; SAMPLES];
            for s in pkt.iter_mut() {
                let v = (2.0 * std::f64::consts::PI * 1000.0 * phase as f64 / 48_000.0).sin() * 16_000.0;
                *s = v as i16;
                in_sq += (v / 32768.0).powi(2);
                phase += 1;
            }
            b.push_packet(seq, &pkt);
            // Two packets per pop overfill it, so the ratio sits at its clamp.
            if seq % 2 == 0 {
                b.pop_frame(&mut out);
                if seq > 100 {
                    out_sq += out.iter().map(|&x| (x as f64).powi(2)).sum::<f64>();
                    n += SAMPLES;
                }
            }
        }
        let in_rms = (in_sq / (400 * SAMPLES) as f64).sqrt();
        let out_rms = (out_sq / n as f64).sqrt();
        assert!(out_rms >= 0.9 * in_rms, "in {in_rms} out {out_rms}");
    }
}
