// AEC processing engine using sonora (pure Rust WebRTC AEC3 port).

pub mod align;

use anyhow::Result;
use sonora::config::EchoCanceller;
use sonora::{AudioProcessing, Config, StreamConfig};

/// Frame size in samples at 48kHz (10ms).
pub const FRAME_SIZE: usize = 480;
/// Number of audio channels.
pub const NUM_CHANNELS: usize = 1;
/// Reference channels: speaker loopback and the partner's mic.
pub const NUM_REF_CHANNELS: usize = 2;
/// Sample rate in Hz.
pub const SAMPLE_RATE: usize = 48_000;

pub struct AecProcessor {
    apm: AudioProcessing,
    render_buf: [Vec<f32>; NUM_REF_CHANNELS],
    aligner: align::Aligner,
    aligned: [Vec<f32>; NUM_REF_CHANNELS],
}

impl AecProcessor {
    /// Current delay added to each reference, in ms.
    pub fn ref_delays_ms(&self) -> [f32; NUM_REF_CHANNELS] {
        self.aligner.delays_ms()
    }

    /// The mic is now held `delta` samples longer: see `Aligner::shift`.
    pub fn shift(&mut self, delta: i32) {
        self.aligner.shift(delta);
    }

    /// The partner reference's lead, known from the hold controller.
    pub fn set_partner_lead(&mut self, lead: i32) {
        self.aligner.set_lead(1, lead);
    }

    pub fn align_diag_ms(&self) -> [(Option<f32>, Option<f32>); NUM_REF_CHANNELS] {
        self.aligner.diag_ms()
    }

    pub fn new() -> Result<Self> {
        let stream_config = StreamConfig::new(SAMPLE_RATE as u32, NUM_CHANNELS as u16);
        let render_config = StreamConfig::new(SAMPLE_RATE as u32, NUM_REF_CHANNELS as u16);
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            ..Default::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(stream_config)
            .render_config(render_config)
            .build();
        Ok(Self {
            apm,
            render_buf: [vec![0.0f32; FRAME_SIZE], vec![0.0f32; FRAME_SIZE]],
            aligner: align::Aligner::new(),
            aligned: [vec![0.0f32; FRAME_SIZE], vec![0.0f32; FRAME_SIZE]],
        })
    }

    /// Process one 10ms frame. All slices are exactly FRAME_SIZE samples.
    /// `speaker_ref` is the speaker loopback, `partner_ref` the partner's mic
    /// (zeros without a partner). Writes the echo-cancelled mic to `out`.
    pub fn process_frame(
        &mut self,
        mic_frame: &[f32],
        speaker_ref: &[f32],
        partner_ref: &[f32],
        out: &mut [f32],
    ) {
        // Even out the two references' leads, then feed them, one channel each.
        let [a0, a1] = &mut self.aligned;
        self.aligner.process(mic_frame, [speaker_ref, partner_ref], [a0.as_mut_slice(), a1.as_mut_slice()]);
        let [b0, b1] = &mut self.render_buf;
        if let Err(e) = self
            .apm
            .process_render_f32(&[a0.as_slice(), a1.as_slice()], &mut [b0.as_mut_slice(), b1.as_mut_slice()])
        {
            eprintln!("[aec] process_render error: {e}");
        }

        // Process near-end (microphone) signal — echo cancellation applied here.
        if let Err(e) = self.apm.process_capture_f32(&[mic_frame], &mut [out]) {
            eprintln!("[aec] process_capture error: {e}");
            // Passthrough mic audio on error.
            out.copy_from_slice(mic_frame);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Diagnostic replay of a ROOMMIC_RECORD folder through the engine's path
    /// (measured hold, aligner, canceller); not a regression test.
    /// ROOMMIC_REPLAY=<dir> [FIXED_HOLD_MS=<ms>] cargo test --release replay_recording -- --ignored --nocapture
    #[test]
    #[ignore]
    fn replay_recording() {
        let dir = std::path::PathBuf::from(std::env::var("ROOMMIC_REPLAY").unwrap());
        let load = |n: &str| -> Vec<f32> {
            std::fs::read(dir.join(format!("{n}.f32"))).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
        };
        let fixed = std::env::var("FIXED_HOLD_MS").ok().map(|v| v.parse::<usize>().unwrap() * 48);
        let (raw, spk, par) = (load("mic"), load("speaker"), load("partner"));
        let n = raw.len().min(spk.len()).min(par.len()) / FRAME_SIZE;
        let mut p = AecProcessor::new().unwrap();
        let mut hold = align::MicHold::new();
        let mut fixed_buf: std::collections::VecDeque<f32> = std::iter::repeat_n(0.0, fixed.unwrap_or(0)).collect();
        let (mut mic, mut out) = (vec![0.0f32; FRAME_SIZE], vec![0.0f32; FRAME_SIZE]);
        let db = |e: f64| 10.0 * (e / 48000.0 + 1e-20).log10();
        let (mut e_raw, mut e_in, mut e_out, mut e_par) = (0.0f64, 0.0, 0.0, 0.0);
        let (mut her, mut his) = (Vec::new(), Vec::new());
        for f in 0..n {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            mic.copy_from_slice(&raw[r.clone()]);
            if fixed.is_some() {
                fixed_buf.extend(mic.iter());
                for d in mic.iter_mut() { *d = fixed_buf.pop_front().unwrap(); }
            } else {
                let delta = hold.process(&mut mic, &par[r.clone()]);
                if delta != 0 {
                    p.shift(delta);
                    println!("{:6.1}s hold -> {:.1} ms", f as f32 / 100.0, hold.hold_ms());
                }
                if let Some(lead) = hold.partner_lead() {
                    p.set_partner_lead(lead);
                }
            }
            p.process_frame(&mic, &spk[r.clone()], &par[r.clone()], &mut out);
            let en = |x: &[f32]| x.iter().map(|&v| (v * v) as f64).sum::<f64>();
            e_raw += en(&raw[r.clone()]); e_in += en(&mic); e_out += en(&out); e_par += en(&par[r]);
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
        println!("final hold {:.1} ms, align (est,lead) ms: {:?}", hold.hold_ms(), p.align_diag_ms());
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
        let mut p = AecProcessor::new().unwrap();
        let mut out = vec![0f32; mic.len()];
        for f in 0..mic.len() / FRAME_SIZE {
            let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
            p.process_frame(&mic[r.clone()], &speaker[r.clone()], &partner[r.clone()], &mut out[r]);
        }
        out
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
        // Equal leads: sonora shares one delay estimate (mismatch is Task 4's aligner).
        let (dp, ds) = (delayed(&p, 10 * MS), delayed(&s, 10 * MS));
        let mic: Vec<f32> = dp.iter().zip(&ds).map(|(a, b)| 0.3 * a + 0.3 * b).collect();
        let out = run(&mic, &s, &p);
        for (name, from, to) in [("both", 6, 8), ("speaker only", 8, 10), ("partner only", 10, 12)] {
            let r = from * SAMPLE_RATE + SAMPLE_RATE / 4..to * SAMPLE_RATE;
            let db = 10.0 * (energy(&mic[r.clone()]) / energy(&out[r])).log10();
            assert!(db >= 20.0, "{name}: only {db:.1} dB below the mic");
        }
    }

    /// The speaker echo leads by 45 ms, the partner's by 3 ms: far apart for
    /// sonora's one shared delay estimate until the aligner evens them out.
    #[test]
    fn aligned_cancels_mismatched_delays() {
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
            assert!(db >= 45.0, "{name}: only {db:.1} dB below the mic");
        }
    }

    #[test]
    fn keeps_near_end_voice() {
        let n = 16 * SAMPLE_RATE;
        let p = noise(5, n);
        let v = noise(6, n);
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
        assert!(kept >= 0.5, "kept only {kept:.2} of the own voice");
    }
}
