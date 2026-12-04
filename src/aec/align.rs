// The partner's delay, measured (GCC-PHAT), and the mic hold set from it.
// Each reference has its own canceller (see AecProcessor), so references
// need no common delay.


use std::collections::VecDeque;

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

    /// Measures with the raw mic, then replaces `frame` (the same mic, maybe
    /// already cleaned of the speaker) with its held copy.
    /// Returns how many samples the hold just grew (negative: shrank).
    pub fn process(&mut self, raw_mic: &[f32], frame: &mut [f32], partner: &[f32]) -> i32 {
        let before = self.buf.len();
        if let Some(hold) = self.ctl.push(raw_mic, partner) {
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
}

/// Lateness readings kept.
const HOLD_KEEP: usize = 5;
/// Readings of the partner's voice needed before the hold first moves.
const HOLD_MIN_READINGS: usize = 3;
/// The reference leads the partner's latest voice by this much: her wireless
/// headset's delay wandered +-15 ms; replays removed most at 40 ms, no more at 60.
const HOLD_MARGIN: i32 = 40 * 48;
/// Earliest believable lateness of the partner's copy: half the receive
/// buffer's target fill.
const MIN_LATE: i32 = crate::partner::jitter::TARGET_SAMPLES as i32 / 2;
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
        self.reading(late)
    }

    fn reading(&mut self, late: i32) -> Option<usize> {
        // Her copy waits in our receive buffer (20 ms), so it cannot arrive
        // sooner than about that after her voice through the air. Readings
        // under half of it are wrong: four of 0 ms during loud double talk
        // (rec4, 148 s; the lag tool read ~50 ms there) pulled the hold
        // 90 -> 40 ms and removal fell to 2-8 dB.
        if late < MIN_LATE {
            return None;
        }
        self.theirs.push_back(late);
        if self.theirs.len() > HOLD_KEEP {
            self.theirs.pop_front();
        }
        if self.theirs.len() < HOLD_MIN_READINGS {
            return None;
        }
        // The second-latest reading: a lone stray one (277 ms among 29-55
        // in rec3) must be seen twice before it can add delay to our voice.
        let mut sorted: Vec<i32> = self.theirs.iter().copied().collect();
        sorted.sort_unstable();
        let target = (sorted[sorted.len() - 2] + HOLD_MARGIN).max(0) as usize;
        if (target as i32 - self.hold as i32).abs() <= HOLD_STEP {
            return None;
        }
        self.hold = target;
        Some(target)
    }

    pub fn hold(&self) -> usize {
        self.hold
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{delayed, noise};
    use super::*;
    use super::super::FRAME_SIZE;

    const MS: usize = 48;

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

    /// rec3, 105.7 s: one stray reading of 277 ms among 29-55 ms set the
    /// hold to 317 ms, ~200 ms more delay on our voice in the call.
    #[test]
    fn one_stray_reading_does_not_move_the_hold() {
        let mut c = HoldController::new();
        for late in [40, 30, 55, 277] {
            c.reading(late * MS as i32);
        }
        let h = c.hold() as f32 / MS as f32;
        assert!(h < 110.0, "hold {h} ms after one stray 277 ms reading");
    }

    /// rec4, 148 s: four readings of 0 ms among a steady 47-61 ms pulled
    /// the hold from 90 to 40 ms; removal fell to 2-8 dB for ~5 s.
    #[test]
    fn a_burst_of_early_readings_does_not_shrink_the_hold() {
        let mut c = HoldController::new();
        for late in [50, 51, 47, 50, 47, 0, 0, 0, 0] {
            c.reading(late * MS as i32);
        }
        let h = c.hold() as f32 / MS as f32;
        assert!(h > 85.0, "hold {h} ms after a burst of 0 ms readings");
    }

    #[test]
    fn no_hold_while_only_we_talk() {
        assert_eq!(holds(0, 10), Vec::<usize>::new());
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

}
