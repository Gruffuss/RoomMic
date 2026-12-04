// Per-reference alignment. sonora estimates one delay for all reference
// channels (it was built for stereo playback from one set of speakers), but
// the speaker loopback and the partner's mic reach the mic with different
// delays. Each reference's delay against the mic is measured here, and each
// reference is delayed so both lead their echo by the same amount.

use super::{FRAME_SIZE, NUM_REF_CHANNELS};

use std::collections::VecDeque;

/// Decimation 48 kHz -> 4 kHz: 0.25 ms lag resolution, enough for speech.
const DECIM: usize = 12;
/// Correlation window: 1 s at 4 kHz.
const WINDOW: usize = 4000;
/// Lags searched, in 4 kHz samples: the reference 300 ms late to 300 ms early
/// (measured 2026-12-04: a wireless headset's mic reached the other PC 57-87 ms
/// after its wearer's voice reached that PC's mic through the air).
const MIN_LAG: i32 = -1200;
const MAX_LAG: i32 = 1200;
/// Peak must beat the best lag more than 1 ms away by this factor.
const PEAK_RATIO: f64 = 1.5;
/// Lags correlated per 10 ms push: a window's 2401 lags spread over 89 of
/// the 100 pushes before the next window, instead of one burst.
const LAGS_PER_PUSH: i32 = 27;
/// Below this mean power the (decimated, differenced) reference is silent.
const SILENT_POWER: f64 = 1e-8;

/// Measures how far one reference leads its echo in the mic: normalized
/// time-domain cross-correlation over 1 s windows of 4 kHz, first-difference
/// whitened signals.
pub struct DelayEstimator {
    mic: VecDeque<f32>,
    reference: VecDeque<f32>,
    /// Last decimated sample of each, for the first difference.
    prev: (f32, f32),
    since_window: usize,
    last: Option<i32>,
    /// Count of windows that gave a confident estimate.
    windows: u64,
    /// Multiply-adds done by the last push (cost check).
    work: usize,
    /// The window being correlated, a few lags per push.
    snap_mic: Vec<f32>,
    snap_ref: Vec<f32>,
    corr: Vec<f64>,
    next_lag: Option<i32>,
}

fn decimate(frame: &[f32], prev: &mut f32, out: &mut VecDeque<f32>) {
    for chunk in frame.chunks_exact(DECIM) {
        let v = chunk.iter().sum::<f32>() / DECIM as f32;
        out.push_back(v - *prev);
        *prev = v;
    }
}

impl DelayEstimator {
    pub fn new() -> Self {
        Self {
            mic: VecDeque::new(),
            reference: VecDeque::new(),
            prev: (0.0, 0.0),
            since_window: 0,
            last: None,
            windows: 0,
            work: 0,
            snap_mic: Vec::with_capacity(WINDOW),
            snap_ref: Vec::with_capacity(WINDOW + (MAX_LAG - MIN_LAG) as usize),
            corr: Vec::with_capacity((MAX_LAG - MIN_LAG + 1) as usize),
            next_lag: None,
        }
    }

    /// One 10 ms frame of the (held) mic and of the raw reference.
    pub fn push(&mut self, mic: &[f32], reference: &[f32]) {
        decimate(mic, &mut self.prev.0, &mut self.mic);
        decimate(reference, &mut self.prev.1, &mut self.reference);
        // The mic window ends -MIN_LAG samples before the newest reference
        // sample, so a late reference can still be found.
        let keep = WINDOW + (MAX_LAG - MIN_LAG) as usize;
        while self.reference.len() > keep {
            self.reference.pop_front();
            self.mic.pop_front();
        }
        self.work = 0;
        self.since_window += FRAME_SIZE / DECIM;
        if self.since_window >= WINDOW && self.reference.len() == keep {
            self.since_window = 0;
            self.start_window();
        }
        self.correlate_some();
    }

    /// Snapshots the window to correlate, unless the reference is silent.
    fn start_window(&mut self) {
        let len = self.reference.len();
        let power = self.reference.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / len as f64;
        if power < SILENT_POWER {
            self.next_lag = None;
            return;
        }
        // Mic window: [start, start + WINDOW), ending -MIN_LAG before the end.
        let start = len - WINDOW - (-MIN_LAG) as usize;
        self.snap_mic.clear();
        self.snap_mic.extend(self.mic.range(start..start + WINDOW));

        self.snap_ref.clear();
        self.snap_ref.extend(self.reference.iter());
        self.corr.clear();
        self.next_lag = Some(MIN_LAG);
    }

    /// Correlates the next few lags; after the last one, takes the estimate.
    fn correlate_some(&mut self) {
        let Some(first) = self.next_lag else { return };
        // The snapshot's mic window starts MAX_LAG into its reference.
        let start = MAX_LAG as usize;
        let last = (first + LAGS_PER_PUSH - 1).min(MAX_LAG);
        for lag in first..=last {
            let c: f64 = self
                .snap_mic
                .iter()
                .enumerate()
                .map(|(i, &m)| m as f64 * self.snap_ref[((start + i) as i32 - lag) as usize] as f64)
                .sum();
            self.corr.push(c.abs());
        }
        self.work = WINDOW * (last - first + 1) as usize;
        if last < MAX_LAG {
            self.next_lag = Some(last + 1);
            return;
        }
        self.next_lag = None;
        if let Some(lag) = self.peak() {
            self.last = Some(lag * DECIM as i32);
            self.windows += 1;
        }
    }

    /// Best lag in 4 kHz samples, or None when no lag stands out.
    fn peak(&self) -> Option<i32> {
        let corr = &self.corr;
        let (best, &peak) = corr.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
        let runner_up = corr
            .iter()
            .enumerate()
            .filter(|(i, _)| i.abs_diff(best) > 4)
            .map(|(_, &c)| c)
            .fold(0.0, f64::max);
        (peak > PEAK_RATIO * runner_up).then_some(best as i32 + MIN_LAG)
    }

    /// Samples at 48 kHz by which the reference leads its echo in the mic;
    /// negative when the reference arrives late. None until measured.
    pub fn estimate(&self) -> Option<i32> {
        self.last
    }

}

/// Who dominated a block: the partner (their mic louder) or us (ours louder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Talker {
    Partner,
    Us,
}

/// 48 kHz -> 8 kHz.
const P_DECIM: usize = 6;
/// Block of 512 ms at 8 kHz, zero-padded to twice that for the FFT.
const P_BLOCK: usize = 4096;
const P_FFT: usize = 2 * P_BLOCK;
/// A block every 250 ms.
const P_HOP_FRAMES: usize = 25;
/// Lateness searched: +-300 ms at 8 kHz.
const P_MAX_LAG: usize = 2400;
/// Weight kept by the running cross-spectrum per new block of the same talker.
const P_FORGET: f32 = 0.9;
/// Blocks of a talker before its first reading.
const P_MIN_BLOCKS: usize = 4;
/// Peak must beat the best lag more than 1 ms away by this factor...
const P_RATIO: f32 = 1.1;
/// ... and sit within 2 ms (8 kHz samples) of the previous block's peak.
const P_STABLE: u32 = 16;
/// One side louder than the other by this many dB decides the talker.
const P_TALKER_DB: f32 = 3.0;
/// Reference blocks quieter than this are not measured.
const P_SILENT_DB: f32 = -70.0;

/// How late a reference arrives against the mic: GCC-PHAT (Knapp & Carter,
/// 1976), the cross-spectrum of each block normalised to unit magnitude and
/// averaged over recent blocks, kept separately for blocks where the partner
/// talks and blocks where we do. Speech that comes and goes, under steady
/// speaker echo, still gives one sharp peak.
pub struct PhatEstimator {
    fft: sonora_fft::fft4g::Fft4g,
    mic: VecDeque<f32>,
    reference: VecDeque<f32>,
    frames: usize,
    acc: [Vec<f32>; 2],
    blocks: [usize; 2],
    last_best: [Option<i32>; 2],
    m: Vec<f32>,
    r: Vec<f32>,
}

impl PhatEstimator {
    pub fn new() -> Self {
        Self {
            fft: sonora_fft::fft4g::Fft4g::new(P_FFT),
            mic: VecDeque::new(),
            reference: VecDeque::new(),
            frames: 0,
            acc: [vec![0.0; P_FFT], vec![0.0; P_FFT]],
            blocks: [0; 2],
            last_best: [None; 2],
            m: vec![0.0; P_FFT],
            r: vec![0.0; P_FFT],
        }
    }

    /// One 10 ms frame of the raw mic and the reference. Every 250 ms, a
    /// reading: who talked and how many samples (48 kHz) the reference
    /// arrives after the same sound in the mic (negative: before).
    pub fn push(&mut self, mic: &[f32], reference: &[f32]) -> Option<(Talker, i32)> {
        for (src, dst) in [(mic, &mut self.mic), (reference, &mut self.reference)] {
            dst.extend(src.chunks_exact(P_DECIM).map(|c| c.iter().sum::<f32>() / P_DECIM as f32));
            while dst.len() > P_BLOCK {
                dst.pop_front();
            }
        }
        self.frames += 1;
        if self.frames % P_HOP_FRAMES != 0 || self.mic.len() < P_BLOCK {
            return None;
        }
        let db = |v: &VecDeque<f32>| 10.0 * (v.iter().map(|x| x * x).sum::<f32>() / P_BLOCK as f32 + 1e-20).log10();
        let (mic_db, ref_db) = (db(&self.mic), db(&self.reference));
        if ref_db < P_SILENT_DB {
            return None;
        }
        let talker = if ref_db - mic_db > P_TALKER_DB {
            Talker::Partner
        } else if mic_db - ref_db > P_TALKER_DB {
            Talker::Us
        } else {
            return None;
        };
        self.m.fill(0.0);
        self.r.fill(0.0);
        self.m.iter_mut().zip(&self.mic).for_each(|(d, s)| *d = *s);
        self.r.iter_mut().zip(&self.reference).for_each(|(d, s)| *d = *s);
        self.fft.rdft(&mut self.m);
        self.fft.rdft(&mut self.r);
        let c = talker as usize;
        let acc = &mut self.acc[c];
        acc[0] = 0.0;
        acc[1] = 0.0;
        for k in 1..P_FFT / 2 {
            let (mr, mi, rr, ri) = (self.m[2 * k], self.m[2 * k + 1], self.r[2 * k], self.r[2 * k + 1]);
            let (xr, xi) = (mr * rr + mi * ri, mi * rr - mr * ri);
            let mag = (xr * xr + xi * xi).sqrt() + 1e-20;
            acc[2 * k] = P_FORGET * acc[2 * k] + xr / mag;
            acc[2 * k + 1] = P_FORGET * acc[2 * k + 1] + xi / mag;
        }
        self.blocks[c] += 1;
        if self.blocks[c] < P_MIN_BLOCKS {
            return None;
        }
        let corr = &mut self.m;
        corr.copy_from_slice(acc);
        self.fft.irdft(corr);
        // Index i is lag i, or i - P_FFT past the middle.
        let at = |lag: i32| corr[lag.rem_euclid(P_FFT as i32) as usize];
        let lags = -(P_MAX_LAG as i32)..=P_MAX_LAG as i32;
        let best = lags.clone().max_by(|&a, &b| at(a).total_cmp(&at(b)))?;
        let runner_up = lags.filter(|l| l.abs_diff(best) > 8).map(at).fold(f32::MIN, f32::max);
        // Voice harmonics leave side peaks a few ms away, so a single peak's
        // height says little; a peak that stays put from block to block does.
        let stable = self.last_best[c].is_some_and(|l: i32| l.abs_diff(best) <= P_STABLE);
        self.last_best[c] = Some(best);
        if !stable || at(best) < P_RATIO * runner_up {
            return None;
        }
        Some((talker, -best * P_DECIM as i32))
    }
}

/// How much the mic must be held back so the partner's mic reference arrives
/// before the partner's voice does, measured on the fly from the raw mic.
///
/// The partner's mic also carries our own voice, a little later still; a hold
/// that makes that faint copy lead too was measured harmless (replays of
/// 2026-12-04: our talking windows lost 0.4-2 dB at a hold 30 ms past it), so
/// only the partner's own voice sets the hold.
pub struct HoldController {
    est: PhatEstimator,
    /// Recent lateness (samples) of the partner's voice.
    theirs: VecDeque<i32>,
    hold: usize,
}

/// The mic held back by the measured hold. Raw mic in, held mic out.
pub struct MicHold {
    buf: VecDeque<f32>,
    ctl: HoldController,
}

impl MicHold {
    pub fn new() -> Self {
        Self { buf: VecDeque::new(), ctl: HoldController::new() }
    }

    /// Measures with the raw `frame`, then replaces it with the held mic.
    /// Returns how many samples the hold just grew (negative: shrank).
    pub fn process(&mut self, frame: &mut [f32], partner: &[f32]) -> i32 {
        let before = self.buf.len();
        if let Some(hold) = self.ctl.push(frame, partner) {
            // Growing inserts silence once; shrinking skips audio once.
            while self.buf.len() < hold {
                self.buf.push_front(0.0);
            }
            self.buf.drain(..self.buf.len() - hold);
        }
        let delta = self.buf.len() as i32 - before as i32;
        self.buf.extend(frame.iter());
        for d in frame.iter_mut() {
            *d = self.buf.pop_front().expect("hold plus this frame");
        }
        delta
    }

    /// Stale audio from before a pause must not play out.
    pub fn clear(&mut self) {
        self.buf.iter_mut().for_each(|s| *s = 0.0);
    }

    pub fn hold_ms(&self) -> f32 {
        self.ctl.hold() as f32 / 48.0
    }

    pub fn partner_lead(&self) -> Option<i32> {
        self.ctl.partner_lead()
    }
}

/// Lateness readings kept.
const HOLD_KEEP: usize = 5;
/// Readings of the partner's voice needed before the hold first moves.
const HOLD_MIN_READINGS: usize = 3;
/// The reference leads the partner's latest voice by this much: her wireless
/// headset's delay wandered +-15 ms; replays removed most at 40 ms, no more at 60.
const HOLD_MARGIN: i32 = 40 * 48;
/// The hold moves only when the target is further than this from it.
const HOLD_STEP: i32 = 8 * 48;

impl HoldController {
    pub fn new() -> Self {
        Self { est: PhatEstimator::new(), theirs: VecDeque::new(), hold: 0 }
    }

    /// One frame of the raw (unheld) mic and the partner's mic. Returns the
    /// new hold in samples when it changes.
    pub fn push(&mut self, raw_mic: &[f32], partner: &[f32]) -> Option<usize> {
        // Blocks where we talk measure our own voice's copy: not used.
        let (Talker::Partner, late) = self.est.push(raw_mic, partner)? else { return None };
        self.theirs.push_back(late);
        if self.theirs.len() > HOLD_KEEP {
            self.theirs.pop_front();
        }
        if self.theirs.len() < HOLD_MIN_READINGS {
            return None;
        }
        let target = (self.theirs.iter().max().unwrap() + HOLD_MARGIN).max(0) as usize;
        if (target as i32 - self.hold as i32).abs() <= HOLD_STEP {
            return None;
        }
        self.hold = target;
        Some(target)
    }

    pub fn hold(&self) -> usize {
        self.hold
    }

    /// How far the partner's reference now leads the partner's voice in the
    /// held mic, from the latest reading.
    pub fn partner_lead(&self) -> Option<i32> {
        self.theirs.back().map(|late| self.hold as i32 - late)
    }
}

/// A new lead is taken only after this many windows agree.
const AGREE_WINDOWS: usize = 3;
/// ... within 1 ms of each other,
const AGREE_SAMPLES: i32 = 48;
/// ... and only when it moved more than 2 ms from the lead in use.
const MOVE_SAMPLES: i32 = 96;

pub struct Aligner {
    estimators: [DelayEstimator; NUM_REF_CHANNELS],
    seen_windows: [u64; NUM_REF_CHANNELS],
    recent: [VecDeque<i32>; NUM_REF_CHANNELS],
    lead: [Option<i32>; NUM_REF_CHANNELS],
    lines: [VecDeque<f32>; NUM_REF_CHANNELS],
    delay: [usize; NUM_REF_CHANNELS],
    /// Leads given from outside (the partner's, by the hold controller), not measured here.
    external: [bool; NUM_REF_CHANNELS],
}

impl Aligner {
    pub fn new() -> Self {
        Self {
            estimators: [DelayEstimator::new(), DelayEstimator::new()],
            seen_windows: [0; NUM_REF_CHANNELS],
            recent: [VecDeque::new(), VecDeque::new()],
            lead: [None; NUM_REF_CHANNELS],
            lines: [VecDeque::new(), VecDeque::new()],
            delay: [0; NUM_REF_CHANNELS],
            external: [false; NUM_REF_CHANNELS],
        }
    }

    /// Measures each raw reference against `mic` and writes each reference,
    /// delayed so both lead their echo equally, to `out`.
    pub fn process(&mut self, mic: &[f32], refs: [&[f32]; NUM_REF_CHANNELS], out: [&mut [f32]; NUM_REF_CHANNELS]) {
        let mut changed = false;
        for ch in 0..NUM_REF_CHANNELS {
            if self.external[ch] {
                continue;
            }
            let est = &mut self.estimators[ch];
            est.push(mic, refs[ch]);
            if est.windows == self.seen_windows[ch] {
                continue;
            }
            self.seen_windows[ch] = est.windows;
            let recent = &mut self.recent[ch];
            recent.push_back(est.estimate().expect("a counted window has a lag"));
            if recent.len() > AGREE_WINDOWS {
                recent.pop_front();
            }
            let (lo, hi) = (recent.iter().min().unwrap(), recent.iter().max().unwrap());
            if recent.len() < AGREE_WINDOWS || hi - lo > AGREE_SAMPLES {
                continue;
            }
            let lead = recent.iter().sum::<i32>() / AGREE_WINDOWS as i32;
            if self.lead[ch].is_none_or(|l| (l - lead).abs() > MOVE_SAMPLES) {
                self.lead[ch] = Some(lead);
                changed = true;
            }
        }
        if changed {
            self.update_delays();
        }
        for (ch, out) in out.into_iter().enumerate() {
            let line = &mut self.lines[ch];
            line.extend(refs[ch].iter());
            let want = self.delay[ch] + FRAME_SIZE;
            while line.len() < want {
                line.push_front(0.0);
            }
            if line.len() > want {
                line.drain(..line.len() - want);
            }
            for (o, s) in out.iter_mut().zip(line.drain(..FRAME_SIZE)) {
                *o = s;
            }
        }
    }

    /// Latest single-window estimate and the lead in use, per reference, in ms.
    pub fn diag_ms(&self) -> [(Option<f32>, Option<f32>); NUM_REF_CHANNELS] {
        std::array::from_fn(|ch| (self.estimators[ch].estimate().map(|l| l as f32 / 48.0), self.lead[ch].map(|l| l as f32 / 48.0)))
    }

    /// The mic was held back `delta` samples more (negative: less): every
    /// reference now leads by that much more, so the leads move with it and
    /// the speaker stays cancelled without re-measuring.
    pub fn shift(&mut self, delta: i32) {
        for ch in (0..NUM_REF_CHANNELS).filter(|&ch| !self.external[ch]) {
            self.recent[ch].iter_mut().for_each(|l| *l += delta);
            if let Some(l) = &mut self.lead[ch] {
                *l += delta;
            }
        }
        self.update_delays();
    }

    /// Sets a reference's lead from outside; it is no longer measured here.
    pub fn set_lead(&mut self, ch: usize, lead: i32) {
        self.external[ch] = true;
        if self.lead[ch].is_none_or(|l| l.abs_diff(lead) > 48) {
            self.lead[ch] = Some(lead);
            self.update_delays();
        }
    }

    fn update_delays(&mut self) {
        // A late reference cannot be made earlier: it gets no delay and
        // does not hold the others back.
        let min = self.lead.iter().flatten().filter(|&&l| l >= 0).min().copied().unwrap_or(0);
        for ch in 0..NUM_REF_CHANNELS {
            self.delay[ch] = self.lead[ch].map_or(0, |l| (l - min).max(0) as usize);
        }
    }

    pub fn delays_ms(&self) -> [f32; NUM_REF_CHANNELS] {
        self.delay.map(|d| d as f32 / 48.0)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{delayed, noise};
    use super::*;

    const MS: usize = 48;

    fn estimate_after(mic: &[f32], reference: &[f32]) -> Option<i32> {
        let mut e = DelayEstimator::new();
        for f in 0..mic.len() / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            e.push(&mic[r.clone()], &reference[r]);
        }
        e.estimate()
    }

    fn assert_near(got: Option<i32>, want_ms: f32) {
        let got = got.expect("no estimate");
        let want = (want_ms * MS as f32) as i32;
        assert!((got - want).abs() <= 24, "got {} ms, want {want_ms} ms", got as f32 / MS as f32);
    }

    #[test]
    fn estimates_known_lag() {
        let n = 3 * 48_000;
        let x: Vec<f32> = noise(11, n).iter().map(|v| v * 0.3).collect();
        let hiss = noise(12, n);
        let mic: Vec<f32> = delayed(&x, 17 * MS).iter().zip(&hiss).map(|(e, h)| 0.3 * e + 0.009 * h).collect();
        assert_near(estimate_after(&mic, &x), 17.0);
    }

    #[test]
    fn estimates_each_ref_with_both_active() {
        let n = 3 * 48_000;
        let a: Vec<f32> = noise(13, n).iter().map(|v| v * 0.3).collect();
        let b: Vec<f32> = noise(14, n).iter().map(|v| v * 0.3).collect();
        let (da, db) = (delayed(&a, 45 * MS), delayed(&b, 6 * MS));
        let mic: Vec<f32> = da.iter().zip(&db).map(|(x, y)| 0.3 * x + 0.3 * y).collect();
        assert_near(estimate_after(&mic, &a), 45.0);
        assert_near(estimate_after(&mic, &b), 6.0);
    }

    #[test]
    fn silent_ref_gives_none() {
        let n = 3 * 48_000;
        let mic = noise(15, n);
        assert_eq!(estimate_after(&mic, &vec![0.0; n]), None);
    }

    #[test]
    fn work_per_push_is_bounded() {
        let n = 3 * 48_000;
        let x: Vec<f32> = noise(17, n).iter().map(|v| v * 0.3).collect();
        let mic = delayed(&x, 17 * MS);
        let mut e = DelayEstimator::new();
        let mut worst = 0;
        for f in 0..n / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            e.push(&mic[r.clone()], &x[r]);
            worst = worst.max(e.work);
        }
        assert!(worst <= 30 * WINDOW, "worst push did {worst} multiply-adds");
        assert_near(e.estimate(), 17.0);
    }

    #[test]
    fn late_ref_does_not_delay_others() {
        let n = 6 * 48_000;
        let a: Vec<f32> = noise(18, n).iter().map(|v| v * 0.3).collect();
        let b: Vec<f32> = noise(19, n).iter().map(|v| v * 0.3).collect();
        // a leads its echo by 45 ms; b's reference arrives 8 ms after its echo.
        let mic: Vec<f32> = delayed(&a, 45 * MS).iter().zip(&b).map(|(x, y)| 0.3 * x + 0.3 * y).collect();
        let b_late = delayed(&b, 8 * MS);
        let mut al = Aligner::new();
        let (mut oa, mut ob) = ([0.0; FRAME_SIZE], [0.0; FRAME_SIZE]);
        for f in 0..n / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            al.process(&mic[r.clone()], [&a[r.clone()], &b_late[r]], [&mut oa, &mut ob]);
        }
        let d = al.delays_ms();
        assert!(d[0] < 1.0 && d[1] < 1.0, "delays {d:?}: a late reference delayed the other");
    }

    /// Her voice reaches our mic 4 ms after she speaks and her mic reference
    /// 80 ms after; our voice reaches her mic 4 ms after we speak, then the
    /// same 80 ms path. Returns every hold the controller set.
    fn holds(she_s: usize, he_s: usize) -> Vec<usize> {
        let (ns, nh) = (she_s * 48_000, he_s * 48_000);
        let v: Vec<f32> = noise(20, ns).into_iter().chain(std::iter::repeat_n(0.0, nh)).collect();
        let u: Vec<f32> = std::iter::repeat_n(0.0, ns).chain(noise(21, nh)).collect();
        let mic: Vec<f32> = delayed(&v, 4 * MS).iter().zip(&u).map(|(a, b)| 0.1 * a + 0.5 * b).collect();
        let partner: Vec<f32> = delayed(&v, 80 * MS).iter().zip(delayed(&u, 84 * MS)).map(|(a, b)| 0.5 * a + 0.05 * b).collect();
        let mut c = HoldController::new();
        let mut out = Vec::new();
        for f in 0..(ns + nh) / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            out.extend(c.push(&mic[r.clone()], &partner[r]));
        }
        out
    }

    #[test]
    fn hold_makes_her_reference_lead_by_the_margin() {
        // Her voice is 76 ms late; our voice's copy (84 ms) must not pull the hold.
        let h = *holds(8, 8).last().expect("hold never set");
        assert!(h.abs_diff(116 * MS) <= MS, "hold {} ms, want 76 + 40", h as f32 / MS as f32);
    }

    #[test]
    fn no_hold_while_only_we_talk() {
        assert_eq!(holds(0, 10), Vec::<usize>::new());
    }

    #[test]
    fn shift_moves_leads_with_the_hold() {
        let n = 6 * 48_000;
        let a: Vec<f32> = noise(22, n).iter().map(|v| v * 0.3).collect();
        let mic = delayed(&a, 45 * MS);
        let mut al = Aligner::new();
        let (mut oa, mut ob) = ([0.0; FRAME_SIZE], [0.0; FRAME_SIZE]);
        for f in 0..n / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            al.process(&mic[r.clone()], [&a[r], &[0.0; FRAME_SIZE]], [&mut oa, &mut ob]);
        }
        al.shift(30 * MS as i32);
        let lead = al.lead[0].expect("lead measured");
        assert!((lead - 75 * MS as i32).abs() <= 48, "lead {} ms after a 30 ms shift", lead as f32 / MS as f32);
    }

    /// her: partner talking, ref louder; ours: mic louder. Returns the last
    /// (talker, lateness ms) reading.
    fn phat_last(her: bool, late_ms: f32) -> Option<(Talker, f32)> {
        let n = 8 * 48_000;
        let x: Vec<f32> = noise(30, n).iter().map(|v| v * 0.3).collect();
        let hiss = noise(31, n);
        let d = (late_ms.abs() * MS as f32) as usize;
        // late > 0: the reference carries x d samples after the mic does.
        let (mic, reference) = if late_ms >= 0.0 { (x.clone(), delayed(&x, d)) } else { (delayed(&x, d), x.clone()) };
        let (gm, gr) = if her { (0.1, 0.5) } else { (0.5, 0.05) };
        let mic: Vec<f32> = mic.iter().zip(&hiss).map(|(a, h)| gm * a + 0.02 * h).collect();
        let reference: Vec<f32> = reference.iter().map(|a| gr * a).collect();
        let mut e = PhatEstimator::new();
        let mut last = None;
        for f in 0..n / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            last = e.push(&mic[r.clone()], &reference[r]).or(last);
        }
        last.map(|(t, l)| (t, l as f32 / MS as f32))
    }

    #[test]
    fn phat_finds_late_partner() {
        let (t, l) = phat_last(true, 80.0).expect("no reading");
        assert_eq!(t, Talker::Partner);
        assert!((l - 80.0).abs() < 1.0, "late {l} ms, want 80");
    }

    #[test]
    fn phat_finds_early_reference_as_negative_lateness() {
        let (t, l) = phat_last(false, -20.0).expect("no reading");
        assert_eq!(t, Talker::Us);
        assert!((l + 20.0).abs() < 1.0, "late {l} ms, want -20");
    }

    #[test]
    fn late_ref_is_negative() {
        let n = 3 * 48_000;
        let x: Vec<f32> = noise(16, n).iter().map(|v| v * 0.3).collect();
        assert_near(estimate_after(&x, &delayed(&x, 8 * MS)), -8.0);
    }
}
