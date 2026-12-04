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
/// Lags searched, in 4 kHz samples: the reference 30 ms late to 150 ms early.
const MIN_LAG: i32 = -120;
const MAX_LAG: i32 = 600;
/// Peak must beat the best lag more than 1 ms away by this factor.
const PEAK_RATIO: f64 = 1.5;
/// Lags correlated per 10 ms push: a window's 721 lags spread over 91 of
/// the 100 pushes before the next window, instead of one 5 ms burst.
const LAGS_PER_PUSH: i32 = 8;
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
        }
    }

    /// Measures each raw reference against `mic` and writes each reference,
    /// delayed so both lead their echo equally, to `out`.
    pub fn process(&mut self, mic: &[f32], refs: [&[f32]; NUM_REF_CHANNELS], out: [&mut [f32]; NUM_REF_CHANNELS]) {
        let mut changed = false;
        for ch in 0..NUM_REF_CHANNELS {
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
                // Channel 1 is the partner; the speaker loopback always leads.
                if lead < 0 && ch == 1 {
                    crate::live::event("Partner audio arrives too late: raise MIC_HOLD", true);
                }
                self.lead[ch] = Some(lead);
                changed = true;
            }
        }
        if changed {
            // A late reference cannot be made earlier: it gets no delay and
            // does not hold the others back.
            let min = self.lead.iter().flatten().filter(|&&l| l >= 0).min().copied().unwrap_or(0);
            for ch in 0..NUM_REF_CHANNELS {
                self.delay[ch] = self.lead[ch].map_or(0, |l| (l - min).max(0) as usize);
            }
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
        assert!(worst <= 10 * WINDOW, "worst push did {worst} multiply-adds");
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

    #[test]
    fn late_ref_is_negative() {
        let n = 3 * 48_000;
        let x: Vec<f32> = noise(16, n).iter().map(|v| v * 0.3).collect();
        assert_near(estimate_after(&x, &delayed(&x, 8 * MS)), -8.0);
    }
}
