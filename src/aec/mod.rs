// AEC processing engine using sonora (pure Rust WebRTC AEC3 port).

pub mod align;
#[cfg(test)]
mod speaker_stage;

use sonora::config::{AdaptiveDigital, EchoCanceller, EchoCanceller3Config, GainController2, NoiseSuppression, NoiseSuppressionLevel};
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

/// The speaker canceller's AEC3 tuning: the library default plus what WebRTC's makers set for the
/// suppressor's gain dynamics and its reaction to a starting near-end voice in their newest mode,
/// NeuralResidualEchoEstimatorImpl::AdjustConfig (webrtc commit e10cd19640, 2026-03-31). With the
/// default the suppression gain rises at most 2x per 4 ms block, so a word start after echo stays
/// held down: the first 20 ms of word starts lost 13.7 dB (speaker_stage known case, 0.1.0), and
/// the near-end voice came out flat and cut at word starts. Their other values there (masks,
/// nearend averaging, ENR threshold, HF limiting) assume their neural residual echo estimator and
/// are not taken; speaker_stage measures them as V2-V5.
/// Both cancellers run it. On the partner canceller it keeps the near-end voice (typical frame
/// -3 dB at 800-3200 Hz against -8 on the default) and lets about 4-5 dB more of the partner's
/// voice through, because its reference also holds the near-end voice.
pub(crate) fn tuned_aec3() -> EchoCanceller3Config {
    let mut c = EchoCanceller3Config::default();
    for t in [&mut c.suppressor.normal_tuning, &mut c.suppressor.nearend_tuning] {
        // AdjustConfig: max_inc_factor = 100.0 (default 2.0).
        t.max_inc_factor = 100.0;
        // AdjustConfig: max_dec_factor_lf = 0.0 (default 0.25).
        t.max_dec_factor_lf = 0.0;
    }
    // AdjustConfig: dominant_nearend_detection.trigger_threshold = 2 (default 12): near-end
    // dominance after 2 blocks instead of 12.
    c.suppressor.dominant_nearend_detection.trigger_threshold = 2;
    c
}

/// `high_pass`: only the first canceller filters; filtering twice cost the
/// own voice (keeps_near_end_voice: 0.47 -> 0.50). `aec3`: AEC3's tuning, None for the library's default.
fn canceller(high_pass: bool, aec3: Option<EchoCanceller3Config>) -> AudioProcessing {
    let mono = StreamConfig::new(SAMPLE_RATE as u32, NUM_CHANNELS as u16);
    let builder = AudioProcessing::builder()
        .config(Config { echo_canceller: Some(EchoCanceller { enforce_high_pass_filtering: high_pass, ..Default::default() }), ..Default::default() })
        .capture_config(mono)
        .render_config(mono);
    match aec3 {
        Some(c) => builder.echo_canceller3_config(c).build(),
        None => builder.build(),
    }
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
            speaker: canceller(true, Some(tuned_aec3())),
            partner: canceller(false, Some(tuned_aec3())),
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
    /// The mic's Windows volume (0-255), every frame: a change tells both cancellers
    /// that the echo path's gain changed (WebRTC's own signal for it).
    pub fn set_mic_volume(&mut self, level: i32) {
        self.speaker.set_stream_analog_level(level);
        self.partner.set_stream_analog_level(level);
    }

    pub fn process_frame(&mut self, mic_frame: &[f32], speaker_ref: &[f32], partner_ref: &[f32], hold: &mut align::MicHold, out: &mut [f32]) -> i32 {
        cancel(&mut self.speaker, mic_frame, speaker_ref, &mut self.render_out, &mut self.mid);
        let moved = hold.process(mic_frame, &mut self.mid, partner_ref);
        cancel(&mut self.partner, &self.mid, partner_ref, &mut self.render_out, out);
        moved
    }
}

/// Noise suppression choices, by index: what `noise` settings mean.
pub const NOISE_LEVELS: [&str; 6] = ["Off", "Low", "Moderate", "High", "Very high", "RNNoise"];
/// Moderate: the mic is captured raw, without whatever Windows or its
/// driver did to the hiss (his floor rose ~30 dB).
pub const DEFAULT_NOISE: u8 = 2;
/// The index of RNNoise in NOISE_LEVELS.
pub const RNNOISE: u8 = 5;

/// After both cancellers: the noise remover (WebRTC's suppressor at a level, or RNNoise),
/// then WebRTC's adaptive gain with a limiter (auto volume), in WebRTC's own order. A unit of their own,
/// so switching either never restarts a canceller. Placement measured
/// 2026-12-04 against the suppressor inside the partner canceller (WebRTC's
/// place, noise estimated before the echo is removed): every difference
/// within 1.6 dB on three recordings.
pub struct Cleanup {
    apm: AudioProcessing,
    noise: u8,
    auto_volume: bool,
    /// RNNoise's state, present while it is the chosen noise remover; it runs before `apm`.
    rnnoise: Option<Box<nnnoiseless::DenoiseState<'static>>>,
}

impl Cleanup {
    pub fn new(noise: u8, auto_volume: bool) -> Self {
        let mono = StreamConfig::new(SAMPLE_RATE as u32, NUM_CHANNELS as u16);
        let apm = AudioProcessing::builder().config(Self::config(noise, auto_volume)).capture_config(mono).render_config(mono).build();
        Self { apm, noise, auto_volume, rnnoise: (noise == RNNOISE).then(nnnoiseless::DenoiseState::new) }
    }

    fn config(noise: u8, auto_volume: bool) -> Config {
        let level = [NoiseSuppressionLevel::Low, NoiseSuppressionLevel::Moderate, NoiseSuppressionLevel::High, NoiseSuppressionLevel::VeryHigh];
        Config {
            noise_suppression: noise.checked_sub(1).and_then(|i| level.get(i as usize)).map(|&level| NoiseSuppression { level, ..Default::default() }),
            // Auto volume is the whole of AGC2 as WebRTC designs it: the input volume controller sets the
            // mic's own (Windows) volume, the adaptive digital controller makes up what is left, then the
            // fixed digital stage and limiter. All three at WebRTC's defaults.
            gain_controller2: auto_volume.then(|| GainController2 { input_volume_controller: true, adaptive_digital: Some(AdaptiveDigital::default()), ..Default::default() }),
            ..Default::default()
        }
    }

    pub fn set_noise(&mut self, noise: u8) {
        self.noise = noise;
        // A fresh state each time RNNoise is picked: it must not start from a stale history.
        self.rnnoise = (noise == RNNOISE).then(nnnoiseless::DenoiseState::new);
        self.apm.apply_config(Self::config(noise, self.auto_volume));
    }

    pub fn set_auto_volume(&mut self, on: bool) {
        self.auto_volume = on;
        self.apm.apply_config(Self::config(self.noise, on));
    }

    /// One FRAME_SIZE frame, in place. `mic_volume`: the mic's Windows volume now (0-255),
    /// None when it has none. Returns the volume AGC2 recommends when auto volume is on and it
    /// differs from `mic_volume`: the caller sets the mic to it.
    pub fn process(&mut self, frame: &mut [f32], mic_volume: Option<i32>) -> Option<i32> {
        if let Some(rnnoise) = &mut self.rnnoise {
            // RNNoise takes samples in the 16-bit range, not -1..1. The voice probability it returns is not used.
            let mut input = [0.0f32; FRAME_SIZE];
            input.iter_mut().zip(&*frame).for_each(|(i, s)| *i = s * 32768.0);
            rnnoise.process_frame(frame, &input);
            frame.iter_mut().for_each(|s| *s /= 32768.0);
        }
        if (self.noise == 0 || self.rnnoise.is_some()) && !self.auto_volume {
            return None;
        }
        if let (true, Some(v)) = (self.auto_volume, mic_volume) {
            self.apm.set_stream_analog_level(v);
        }
        let input = frame.to_vec();
        if let Err(e) = self.apm.process_capture_f32(&[&input], &mut [frame]) {
            eprintln!("[aec] cleanup error: {e}");
        }
        let next = self.apm.recommended_stream_analog_level();
        (self.auto_volume && mic_volume.is_some_and(|v| v != next)).then_some(next)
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
        // AUTO_VOLUME=1: auto volume on, with the Trust's volume simulated (recorded at full volume,
        // 255; 31 dB of range): the raw mic is scaled by the volume AGC2 sets. Prints it each second.
        let auto = std::env::var_os("AUTO_VOLUME").is_some();
        let mut vol = 255;
        let mut mic = vec![0.0f32; FRAME_SIZE];
        // NOISE=<0-5>: the noise choice for this replay (default: the app's default).
        let mut cleanup = Cleanup::new(std::env::var("NOISE").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_NOISE), auto);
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
            let g = 10f32.powf(31.0 * (vol as f32 / 255.0 - 1.0) / 20.0);
            mic.iter_mut().zip(&raw[r.clone()]).for_each(|(m, x)| *m = x * g);
            if auto { p.set_mic_volume(vol); }
            if p.process_frame(&mic, &spk[r.clone()], &par[r.clone()], &mut hold, &mut out) != 0 {
                println!("{:6.1}s hold -> {:.1} ms", f as f32 / 100.0, hold.hold_ms());
            }
            if let Some(next) = cleanup.process(&mut out, auto.then_some(vol)) { vol = next; }
            if auto && f % 100 == 0 { println!("V {:5.1}s volume {vol}", f as f32 / 100.0); }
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
            cleanup.process(&mut out[r], None);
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
            a.process(f, None);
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
        out.chunks_exact_mut(FRAME_SIZE).for_each(|f| { c.process(f, None); });
        let r = 7 * SAMPLE_RATE + SAMPLE_RATE / 4..8 * SAMPLE_RATE;
        10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10()
    }

    #[test]
    fn noise_levels_remove_more_as_they_rise() {
        let db: Vec<f64> = (0..=4).map(hiss_removed).collect();
        assert!(db.windows(2).all(|w| w[1] > w[0] + 1.0), "removed per level off..very high: {db:.1?}");
    }

    /// A steady hiss at -45 dBFS shaped like his Trust mic's raw floor (measured on his quiet-room
    /// recording: about 6 dB per octave down from 100 Hz, 38 dB lower by 12 kHz). White noise at
    /// the same level is not his hiss, and RNNoise treats the two differently from a cold start:
    /// his own (rec-quiet) is down from -57 to -100 dBFS within 2 s, a steady white hiss stays
    /// within 2 dB for about 10 s, is at -60 after 20 s and at -95 only after 30 s.
    fn mic_hiss(n: usize) -> Vec<f32> {
        let mut y = 0.0f32;
        let mut h: Vec<f32> = noise(11, n).iter().map(|w| { y = 0.99 * y + w; y }).collect();
        let rms = (energy(&h) / n as f64).sqrt() as f32;
        h.iter_mut().for_each(|v| *v *= 10f32.powf(-45.0 / 20.0) / rms);
        h
    }

    /// One second of the test voice, then eleven seconds without, over `mic_hiss`, through Cleanup.
    /// Returns the output and the mic. The pause is long on purpose: after this steady, fully voiced
    /// test voice RNNoise's output hiss stays near -72 dBFS for seconds and reaches -85 only after
    /// about 7 s (the library alone, `rnnoise_choice_is_the_library_alone`, gives the same samples),
    /// while on his real recordings, with real speech and pauses, its floor is -95 to -112 dBFS.
    fn talk_over_hiss(noise_level: u8, auto: bool) -> (Vec<f32>, Vec<f32>) {
        let n = 12 * SAMPLE_RATE;
        let (hiss, v) = (mic_hiss(n), voice(n, 0.1));
        let mic: Vec<f32> = (0..n).map(|i| hiss[i] + if i < SAMPLE_RATE { v[i] } else { 0.0 }).collect();
        let mut c = Cleanup::new(noise_level, auto);
        let mut out = mic.clone();
        out.chunks_exact_mut(FRAME_SIZE).for_each(|f| { c.process(f, None); });
        (out, mic)
    }

    fn dbfs(x: &[f32]) -> f64 {
        10.0 * (energy(x) / x.len() as f64 + 1e-20).log10()
    }

    /// RNNoise takes the hiss between words far lower than WebRTC's strongest level
    /// (his quiet-room recording: -111 against -70 dBFS) and leaves the voice's level alone.
    #[test]
    fn rnnoise_removes_the_hiss_and_keeps_the_voice() {
        let gap = 11 * SAMPLE_RATE + SAMPLE_RATE / 4..12 * SAMPLE_RATE;
        let word = SAMPLE_RATE / 4..SAMPLE_RATE;
        let (out, mic) = talk_over_hiss(RNNOISE, false);
        let strongest = talk_over_hiss(4, false).0;
        let (rn, very_high) = (dbfs(&out[gap.clone()]), dbfs(&strongest[gap]));
        assert!(rn < very_high - 15.0, "hiss between words: RNNoise {rn:.1} dBFS, very high {very_high:.1}");
        let lost = dbfs(&mic[word.clone()]) - dbfs(&out[word]);
        assert!(lost.abs() < 2.0, "voice level changed {lost:.1} dB");
    }

    /// The fault this choice is for: auto volume lifted the hiss until Discord's mic
    /// stayed open. With RNNoise first, the hiss stays far down under auto volume.
    #[test]
    fn rnnoise_keeps_the_hiss_down_under_auto_volume() {
        let gap = 11 * SAMPLE_RATE + SAMPLE_RATE / 4..12 * SAMPLE_RATE;
        let floor = dbfs(&talk_over_hiss(RNNOISE, true).0[gap]);
        assert!(floor < -80.0, "hiss between words with auto volume: {floor:.1} dBFS");
    }

    /// Picking RNNoise while running takes effect, and picking Off again leaves the mic untouched.
    #[test]
    fn switching_to_rnnoise_and_back_takes_effect() {
        let hiss = mic_hiss(4 * SAMPLE_RATE);
        let mut c = Cleanup::new(0, false);
        let mut run = |c: &mut Cleanup| {
            let mut out = hiss.clone();
            out.chunks_exact_mut(FRAME_SIZE).for_each(|f| { c.process(f, None); });
            dbfs(&out[3 * SAMPLE_RATE..])
        };
        let off = run(&mut c);
        c.set_noise(RNNOISE);
        let on = run(&mut c);
        assert!(on < off - 30.0, "hiss off {off:.1} dBFS, RNNoise {on:.1}");
        c.set_noise(0);
        assert_eq!(run(&mut c), off);
    }

    /// The build is the library and nothing else: the same frames through Cleanup (RNNoise, auto
    /// volume off) and through nnnoiseless' DenoiseState on its own, scaled to the 16-bit range as
    /// its documentation asks, come out sample for sample the same, first frame included.
    #[test]
    fn rnnoise_choice_is_the_library_alone() {
        let mic = talk_over_hiss(RNNOISE, false).1;
        let mut c = Cleanup::new(RNNOISE, false);
        let mut lib = nnnoiseless::DenoiseState::new();
        let (mut ours, mut theirs) = (mic.clone(), vec![0.0f32; mic.len()]);
        ours.chunks_exact_mut(FRAME_SIZE).for_each(|f| { c.process(f, None); });
        for (m, t) in mic.chunks_exact(FRAME_SIZE).zip(theirs.chunks_exact_mut(FRAME_SIZE)) {
            let input: Vec<f32> = m.iter().map(|v| v * 32768.0).collect();
            lib.process_frame(t, &input);
            t.iter_mut().for_each(|v| *v /= 32768.0);
        }
        let worst = ours.iter().zip(&theirs).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert_eq!(worst, 0.0, "largest difference between Cleanup and the library alone: {worst:e}");
    }

    #[test]
    fn rnnoise_is_the_last_noise_choice() {
        assert_eq!(NOISE_LEVELS.get(RNNOISE as usize), Some(&"RNNoise"));
        assert_eq!(RNNOISE as usize, NOISE_LEVELS.len() - 1);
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

    /// A mic whose Windows volume scales what it picks up (0-255, 31 dB of range like
    /// the Trust: 255 = +0 dB, 0 = -31 dB), run through Cleanup with auto volume on.
    /// Returns the volume after `secs` seconds of `speech`.
    fn steer_volume(speech: &[f32], start: i32) -> i32 {
        let mut a = Cleanup::new(0, true);
        let mut vol = start;
        let mut f = vec![0.0; FRAME_SIZE];
        for chunk in speech.chunks_exact(FRAME_SIZE) {
            let g = 10f32.powf(31.0 * (vol as f32 / 255.0 - 1.0) / 20.0);
            for (o, s) in f.iter_mut().zip(chunk) {
                *o = s * g;
            }
            if let Some(next) = a.process(&mut f, Some(vol)) {
                vol = next;
            }
        }
        vol
    }

    #[test]
    fn auto_volume_lowers_the_mic_for_loud_speech() {
        // At full volume this speech reaches about -6 dBFS rms, above the top of AGC2's target range (-12 dBFS).
        let v = steer_volume(&voice(20 * SAMPLE_RATE, 0.8), 255);
        assert!(v < 230, "mic volume stayed at {v}");
    }

    // The mic's volume moves only when speech is outside AGC2's target range, which since
    // sonora 0.3.0 is WebRTC's production one, -50..-12 dBFS; inside it the digital gain levels.
    #[test]
    fn auto_volume_raises_the_mic_for_speech_below_the_range() {
        // About -59 dBFS at volume 128.
        let v = steer_volume(&voice(20 * SAMPLE_RATE, 0.01), 128);
        assert!(v > 150, "mic volume stayed at {v}");
    }

    #[test]
    fn auto_volume_leaves_the_mic_alone_inside_the_range() {
        // About -45 dBFS at volume 128.
        assert_eq!(steer_volume(&voice(20 * SAMPLE_RATE, 0.05), 128), 128);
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
