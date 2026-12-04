// AEC processing engine using sonora (pure Rust WebRTC AEC3 port).

pub mod align;

use sonora::config::{AdaptiveDigital, EchoCanceller, GainController2, NoiseSuppression, NoiseSuppressionLevel};
use sonora::{AudioProcessing, Config, StreamConfig};

/// Frame size in samples at 48kHz (10ms).
pub const FRAME_SIZE: usize = 480;
/// Number of audio channels.
pub const NUM_CHANNELS: usize = 1;
/// Sample rate in Hz.
pub const SAMPLE_RATE: usize = 48_000;

/// Two cancellers in series, one per reference: the speaker's echo first,
/// then the partner's voice. Each finds its own delay. One canceller with
/// both references follows one shared delay, and the two never share one:
/// replayed on the live recording of 2026-12-04 (rec3) it removed 4.7 dB of
/// the partner's voice, two in series 22.1 dB.
pub struct AecProcessor {
    speaker: AudioProcessing,
    partner: AudioProcessing,
    render_out: Vec<f32>,
    mid: Vec<f32>,
}

/// `high_pass`: only the first canceller filters; filtering twice cost the
/// own voice (keeps_near_end_voice: 0.47 -> 0.50).
fn canceller(high_pass: bool) -> AudioProcessing {
    let mono = StreamConfig::new(SAMPLE_RATE as u32, NUM_CHANNELS as u16);
    AudioProcessing::builder()
        .config(Config { echo_canceller: Some(EchoCanceller { enforce_high_pass_filtering: high_pass, ..Default::default() }), ..Default::default() })
        .capture_config(mono)
        .render_config(mono)
        .build()
}

fn cancel(apm: &mut AudioProcessing, mic: &[f32], reference: &[f32], render_out: &mut [f32], out: &mut [f32]) {
    if let Err(e) = apm.process_render_f32(&[reference], &mut [render_out]) {
        eprintln!("[aec] process_render error: {e}");
    }
    if let Err(e) = apm.process_capture_f32(&[mic], &mut [&mut *out]) {
        eprintln!("[aec] process_capture error: {e}");
        out.copy_from_slice(mic);
    }
}

impl AecProcessor {
    pub fn new() -> Self {
        Self {
            speaker: canceller(true),
            partner: canceller(false),
            render_out: vec![0.0; FRAME_SIZE],
            mid: vec![0.0; FRAME_SIZE],
        }
    }

    /// Process one 10ms frame. All slices are exactly FRAME_SIZE samples.
    /// `speaker_ref` is the speaker loopback, `partner_ref` the partner's mic
    /// (zeros without a partner). Writes the echo-cancelled mic to `out`.
    /// The speaker's echo is removed before the hold: a hold that moves after
    /// it shifts the echo path the speaker canceller learned, and its removal
    /// fell for seconds (hold_change_keeps_speaker_removal: 12.1 dB).
    /// Returns how far the hold just moved, in samples.
    pub fn process_frame(&mut self, mic_frame: &[f32], speaker_ref: &[f32], partner_ref: &[f32], hold: &mut align::MicHold, out: &mut [f32]) -> i32 {
        cancel(&mut self.speaker, mic_frame, speaker_ref, &mut self.render_out, &mut self.mid);
        let moved = hold.process(mic_frame, &mut self.mid, partner_ref);
        cancel(&mut self.partner, &self.mid, partner_ref, &mut self.render_out, out);
        moved
    }
}

/// Noise suppression choices, by index: what `noise` settings mean.
pub const NOISE_LEVELS: [&str; 5] = ["Off", "Low", "Moderate", "High", "Very high"];
/// Moderate: the mic is captured raw, without whatever Windows or its
/// driver did to the hiss (his floor rose ~30 dB).
pub const DEFAULT_NOISE: u8 = 2;

/// After both cancellers: WebRTC's noise suppressor, then its adaptive gain
/// with a limiter (auto volume), in WebRTC's own order. A unit of their own,
/// so switching either never restarts a canceller. Placement measured
/// 2026-12-04 against the suppressor inside the partner canceller (WebRTC's
/// place, noise estimated before the echo is removed): every difference
/// within 1.6 dB on three recordings.
pub struct Cleanup {
    apm: AudioProcessing,
    noise: u8,
    auto_volume: bool,
}

impl Cleanup {
    pub fn new(noise: u8, auto_volume: bool) -> Self {
        let mono = StreamConfig::new(SAMPLE_RATE as u32, NUM_CHANNELS as u16);
        let apm = AudioProcessing::builder().config(Self::config(noise, auto_volume)).capture_config(mono).render_config(mono).build();
        Self { apm, noise, auto_volume }
    }

    fn config(noise: u8, auto_volume: bool) -> Config {
        let level = [NoiseSuppressionLevel::Low, NoiseSuppressionLevel::Moderate, NoiseSuppressionLevel::High, NoiseSuppressionLevel::VeryHigh];
        Config {
            noise_suppression: noise.checked_sub(1).and_then(|i| level.get(i as usize)).map(|&level| NoiseSuppression { level, ..Default::default() }),
            gain_controller2: auto_volume.then(|| GainController2 { adaptive_digital: Some(AdaptiveDigital::default()), ..Default::default() }),
            ..Default::default()
        }
    }

    pub fn set_noise(&mut self, noise: u8) {
        self.noise = noise;
        self.apm.apply_config(Self::config(noise, self.auto_volume));
    }

    pub fn set_auto_volume(&mut self, on: bool) {
        self.auto_volume = on;
        self.apm.apply_config(Self::config(self.noise, on));
    }

    /// One FRAME_SIZE frame, in place.
    pub fn process(&mut self, frame: &mut [f32]) {
        if self.noise == 0 && !self.auto_volume {
            return;
        }
        let input = frame.to_vec();
        if let Err(e) = self.apm.process_capture_f32(&[&input], &mut [frame]) {
            eprintln!("[aec] cleanup error: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    /// Diagnostic replay of a ROOMMIC_RECORD folder through the engine's path
    /// (measured hold, the two cancellers); not a regression test.
    /// ROOMMIC_REPLAY=<dir> cargo test --release replay_recording -- --ignored --nocapture
    #[test]
    #[ignore]
    fn replay_recording() {
        let dir = std::path::PathBuf::from(std::env::var("ROOMMIC_REPLAY").unwrap());
        let load = |n: &str| -> Vec<f32> {
            std::fs::read(dir.join(format!("{n}.f32"))).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
        };
        let (raw, spk, par) = (load("mic"), load("speaker"), load("partner"));
        let n = raw.len().min(spk.len()).min(par.len()) / FRAME_SIZE;
        let mut p = AecProcessor::new();
        let mut cleanup = Cleanup::new(DEFAULT_NOISE, false);
        let mut hold = align::MicHold::new();
        let mut out = vec![0.0f32; FRAME_SIZE];
        let db = |e: f64| 10.0 * (e / 48000.0 + 1e-20).log10();
        let (mut e_raw, mut e_in, mut e_out, mut e_par) = (0.0f64, 0.0, 0.0, 0.0);
        let (mut her, mut his) = (Vec::new(), Vec::new());
        // DUMP=1: the held mic (speaker removed) and the output, next to the recording.
        let mut dump = std::env::var_os("DUMP").map(|_| {
            ["held.f32", "out.f32"].map(|n| std::io::BufWriter::new(std::fs::File::create(dir.join(n)).unwrap()))
        });
        for f in 0..n {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            if p.process_frame(&raw[r.clone()], &spk[r.clone()], &par[r.clone()], &mut hold, &mut out) != 0 {
                println!("{:6.1}s hold -> {:.1} ms", f as f32 / 100.0, hold.hold_ms());
            }
            cleanup.process(&mut out);
            let mic = &p.mid;
            if let Some([h, o]) = dump.as_mut() {
                use std::io::Write;
                for (w, x) in [(h, mic), (o, &out)] {
                    for v in x.iter() { w.write_all(&v.to_le_bytes()).unwrap(); }
                }
            }
            let en = |x: &[f32]| x.iter().map(|&v| (v * v) as f64).sum::<f64>();
            e_raw += en(&raw[r.clone()]); e_in += en(mic); e_out += en(&out); e_par += en(&par[r]);
            if f % 100 == 99 {
                let (m, pp, removed) = (db(e_raw), db(e_par), db(e_in) - db(e_out));
                if pp - m > 3.0 { her.push(removed); } else if m - pp > 3.0 { his.push(removed); }
                if std::env::var_os("PRINT_WINDOWS").is_some() { println!("W {:3} raw {:6.1} par {:6.1} removed {:5.1}", f / 100, m, pp, removed); }
                (e_raw, e_in, e_out, e_par) = (0.0, 0.0, 0.0, 0.0);
            }
        }
        if std::env::var_os("SHOW_READINGS").is_some() {
            let mut e = align::PhatEstimator::new();
            for f in 0..n {
                let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
                if let Some((t, late)) = e.push(&raw[r.clone()], &par[r]) {
                    println!("{:5.1}s {:?} late {:6.1} ms", f as f32 / 100.0, t, late as f32 / 48.0);
                }
            }
        }
                let med = |v: &mut Vec<f64>| { v.sort_by(f64::total_cmp); if v.is_empty() { f64::NAN } else { v[v.len() / 2] } };
        println!("her windows {}: removed median {:.1} dB", her.len(), med(&mut her));
        println!("his windows {}: removed median {:.1} dB (his voice must stay: low is good)", his.len(), med(&mut his));
        println!("final hold {:.1} ms", hold.hold_ms());
    }

    use super::*;

    const MS: usize = 48;

    /// Deterministic noise in [-1, 1).
    pub(super) fn noise(seed: u64, n: usize) -> Vec<f32> {
        let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((x >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
            })
            .collect()
    }

    pub(super) fn delayed(x: &[f32], d: usize) -> Vec<f32> {
        (0..x.len()).map(|n| if n >= d { x[n - d] } else { 0.0 }).collect()
    }

    fn energy(x: &[f32]) -> f64 {
        x.iter().map(|&v| (v as f64).powi(2)).sum()
    }

    /// Runs the processor frame by frame and returns its output.
    fn run(mic: &[f32], speaker: &[f32], partner: &[f32]) -> Vec<f32> {
        run_held(mic, speaker, partner).0
    }

    fn db_below(mic: &[f32], out: &[f32], last_secs: usize) -> f64 {
        let from = mic.len() - last_secs * SAMPLE_RATE;
        10.0 * (energy(&mic[from..]) / energy(&out[from..])).log10()
    }

    #[test]
    fn cancels_partner_direct_voice() {
        let n = 10 * SAMPLE_RATE;
        let p: Vec<f32> = noise(1, n).iter().map(|v| v * 0.3).collect();
        let hiss = noise(2, n);
        // The partner's voice reaches the mic after 4 ms, the mic is held 30 ms,
        // and the network copy arrives 24 ms after the partner spoke.
        let mic: Vec<f32> = delayed(&p, 34 * MS)
            .iter()
            .zip(&hiss)
            .map(|(e, h)| 0.3 * e + 0.01 * h)
            .collect();
        let out = run(&mic, &vec![0.0; n], &delayed(&p, 24 * MS));
        let db = db_below(&mic, &out, 2);
        assert!(db >= 20.0, "only {db:.1} dB below the mic");
    }

    /// Both references live for 8 s, then each alone for 2 s. Every stretch
    /// is checked on its own: while one echo is loud the suppressor mutes
    /// everything, which would hide a reference the canceller never got.
    #[test]
    fn cancels_both_references_together() {
        let n = 12 * SAMPLE_RATE;
        let sec = |i: usize| i / SAMPLE_RATE;
        let p: Vec<f32> = noise(3, n).iter().enumerate().map(|(i, v)| if sec(i) < 8 || sec(i) >= 10 { v * 0.3 } else { 0.0 }).collect();
        let s: Vec<f32> = noise(4, n).iter().enumerate().map(|(i, v)| if sec(i) < 10 { v * 0.3 } else { 0.0 }).collect();
        // Equal leads here; different leads: cancels_mismatched_delays.
        let (dp, ds) = (delayed(&p, 10 * MS), delayed(&s, 10 * MS));
        let mic: Vec<f32> = dp.iter().zip(&ds).map(|(a, b)| 0.3 * a + 0.3 * b).collect();
        let out = run(&mic, &s, &p);
        for (name, from, to) in [("both", 6, 8), ("speaker only", 8, 10), ("partner only", 10, 12)] {
            let r = from * SAMPLE_RATE + SAMPLE_RATE / 4..to * SAMPLE_RATE;
            let db = 10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10();
            assert!(db >= 20.0, "{name}: only {db:.1} dB below the mic");
        }
    }

    /// The speaker echo leads by 45 ms, the partner's by 3 ms; each canceller
    /// finds its own. 33.8 dB on this steady noise (the old shared canceller
    /// with an aligner: 53.3); on the live recordings two in series won.
    /// Bar: what two in series reach here, so a loss shows.
    #[test]
    fn cancels_mismatched_delays() {
        let n = 15 * SAMPLE_RATE;
        let sec = |i: usize| i / SAMPLE_RATE;
        let s: Vec<f32> = noise(7, n).iter().enumerate().map(|(i, v)| if sec(i) < 13 { v * 0.3 } else { 0.0 }).collect();
        let p: Vec<f32> = noise(8, n).iter().map(|v| v * 0.3).collect();
        let (ds, dp) = (delayed(&s, 45 * MS), delayed(&p, 3 * MS));
        let mic: Vec<f32> = ds.iter().zip(&dp).map(|(a, b)| 0.3 * a + 0.3 * b).collect();
        let out = run(&mic, &s, &p);
        for (name, from, to) in [("both", 11, 13), ("partner only", 13, 15)] {
            let r = from * SAMPLE_RATE + SAMPLE_RATE / 4..to * SAMPLE_RATE;
            let db = 10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10();
            assert!(db >= 32.0, "{name}: only {db:.1} dB below the mic");
        }
    }

    /// The engine's path: the measured mic hold, the cancellers, the cleanup.
    fn run_held(mic: &[f32], speaker: &[f32], partner: &[f32]) -> (Vec<f32>, Vec<usize>) {
        let mut p = AecProcessor::new();
        let mut cleanup = Cleanup::new(DEFAULT_NOISE, false);
        let mut hold = align::MicHold::new();
        let mut out = vec![0f32; mic.len()];
        let mut moved = Vec::new();
        for f in 0..mic.len() / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            if p.process_frame(&mic[r.clone()], &speaker[r.clone()], &partner[r.clone()], &mut hold, &mut out[r.clone()]) != 0 {
                moved.push(f * FRAME_SIZE);
            }
            cleanup.process(&mut out[r]);
        }
        (out, moved)
    }

    /// The speaker plays throughout; the partner talks from 6 to 8 s, which
    /// moves the mic hold. The speaker's echo path did not change, so its
    /// removal must not fall after the hold moves. Live (rec-noraw, 22-26 s)
    /// the hold went 0 -> 100 ms and speaker removal fell for about 4 s.
    #[test]
    fn hold_change_keeps_speaker_removal() {
        let n = 10 * SAMPLE_RATE;
        let sec = |i: usize| i / SAMPLE_RATE;
        let s: Vec<f32> = noise(9, n).iter().map(|v| v * 0.3).collect();
        let p: Vec<f32> = noise(10, n).iter().enumerate().map(|(i, v)| if (6..8).contains(&sec(i)) { v * 0.5 } else { 0.0 }).collect();
        // Her voice reaches the mic 5 ms after she spoke, her copy 60 ms after.
        let (ds, dp) = (delayed(&s, 20 * MS), delayed(&p, 5 * MS));
        let mic: Vec<f32> = ds.iter().zip(&dp).map(|(a, b)| 0.2 * a + 0.5 * b).collect();
        let (out, moved) = run_held(&mic, &s, &delayed(&p, 60 * MS));
        assert!(!moved.is_empty(), "the hold never moved");
        let r = 8 * SAMPLE_RATE + SAMPLE_RATE / 4..9 * SAMPLE_RATE;
        let db = 10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10();
        assert!(db >= 30.0, "speaker only {db:.1} dB below the mic after the hold moved at {:?}", moved);
    }

    /// A raw mic's steady hiss (RAW capture: his Trust mic's floor rose about
    /// 30 dB) must come out well below the mic between words, with no echo.
    #[test]
    fn suppresses_steady_hiss() {
        let n = 8 * SAMPLE_RATE;
        let hiss = noise(11, n);
        let v = noise(12, n);
        let mic: Vec<f32> = (0..n).map(|i| 0.01 * hiss[i] + if (i / SAMPLE_RATE) % 2 == 0 { 0.3 * v[i] } else { 0.0 }).collect();
        let out = run(&mic, &vec![0.0; n], &vec![0.0; n]);
        let r = 7 * SAMPLE_RATE + SAMPLE_RATE / 4..8 * SAMPLE_RATE;
        let db = 10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10();
        assert!(db >= 10.0, "hiss only {db:.1} dB below the mic");
    }

    /// A 150 Hz voice with 20 harmonics in 5 Hz syllables, at `amp`.
    fn voice(n: usize, amp: f32) -> Vec<f32> {
        let tau = 2.0 * std::f32::consts::PI;
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                amp * (1..=20).map(|k| (tau * 150.0 * k as f32 * t).sin() / k as f32).sum::<f32>() * (tau * 2.5 * t).sin().abs()
            })
            .collect()
    }

    fn auto_volume(x: &[f32]) -> Vec<f32> {
        let mut a = Cleanup::new(0, true);
        let mut out = x.to_vec();
        for f in out.chunks_exact_mut(FRAME_SIZE) {
            a.process(f);
        }
        out
    }

    /// Steady hiss under 1 s talk bursts, at each noise level (0 = off):
    /// dB of hiss removed in the last second.
    fn hiss_removed(level: u8) -> f64 {
        let n = 8 * SAMPLE_RATE;
        let (hiss, v) = (noise(11, n), noise(12, n));
        let mic: Vec<f32> = (0..n).map(|i| 0.01 * hiss[i] + if (i / SAMPLE_RATE) % 2 == 0 { 0.3 * v[i] } else { 0.0 }).collect();
        let mut c = Cleanup::new(level, false);
        let mut out = mic.clone();
        out.chunks_exact_mut(FRAME_SIZE).for_each(|f| c.process(f));
        let r = 7 * SAMPLE_RATE + SAMPLE_RATE / 4..8 * SAMPLE_RATE;
        10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10()
    }

    #[test]
    fn noise_levels_remove_more_as_they_rise() {
        let db: Vec<f64> = (0..=4).map(hiss_removed).collect();
        assert!(db.windows(2).all(|w| w[1] > w[0] + 1.0), "removed per level off..very high: {db:.1?}");
    }

    /// Quiet speech comes up; loud speech is not pushed into clipping.
    #[test]
    fn auto_volume_raises_quiet_speech() {
        let n = 10 * SAMPLE_RATE;
        let last = 8 * SAMPLE_RATE..n;
        let quiet = voice(n, 0.01);
        let up = 10.0 * (energy(&auto_volume(&quiet)[last.clone()]) / energy(&quiet[last.clone()])).log10();
        assert!(up >= 10.0, "quiet speech raised only {up:.1} dB");
        let loud = auto_volume(&voice(n, 0.5));
        let peak = loud[last].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak <= 1.0, "loud speech peaks at {peak}");
    }

    #[test]
    fn keeps_near_end_voice() {
        let n = 16 * SAMPLE_RATE;
        let p = noise(5, n);
        // Speech-like, not steady noise: the noise suppressor removes steady
        // noise by design (0.231 kept); on real speech it changed his voice
        // by -0.2 dB (rec-noraw) and 0.0 dB (rec4).
        let v = voice(n, 1.0);
        // Seconds 0-1 of every 4: partner talks; seconds 2-3: own voice only.
        let gate = |i: usize, on_first_half: bool| ((i / SAMPLE_RATE) % 4 < 2) == on_first_half;
        let p: Vec<f32> = (0..n).map(|i| if gate(i, true) { 0.3 * p[i] } else { 0.0 }).collect();
        let v: Vec<f32> = (0..n).map(|i| if gate(i, false) { 0.3 * v[i] } else { 0.0 }).collect();
        let dp = delayed(&p, 10 * MS);
        let mic: Vec<f32> = v.iter().zip(&dp).map(|(a, b)| a + 0.3 * b).collect();
        let out = run(&mic, &vec![0.0; n], &p);
        // The last own-voice stretch: seconds 14-15.
        let r = 14 * SAMPLE_RATE + SAMPLE_RATE / 4..16 * SAMPLE_RATE;
        let kept = energy(&out[r.clone()]) / energy(&v[r]);
        // With the noise suppressor 0.848, without 0.939 (-0.44 dB).
        assert!(kept >= 0.80, "kept only {kept:.3} of the own voice");
    }
}
