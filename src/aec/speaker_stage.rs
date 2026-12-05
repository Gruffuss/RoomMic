//! The speaker canceller measured on its own (the near-end voice came out flat
//! at this stage). Variants of the stage are chosen with `STAGE`: `none`, `hpf`, `aec` (the app's
//! speaker canceller), `aec_nohpf`, and `v0`..`v5`, AEC3 tunings set through sonora's own
//! `echo_canceller3_config` (see `variant`).

use super::{canceller, tuned_aec3, EchoCanceller3Config, FRAME_SIZE, SAMPLE_RATE};
use sonora::config::HighPassFilter;
use sonora::{AudioProcessing, Config, StreamConfig};

/// AEC3 tunings measured on this stage. V0: the library default. V1: the app's speaker tuning
/// (`tuned_aec3`). The rest add more of what WebRTC's makers set in their newest mode
/// (NeuralResidualEchoEstimatorImpl::AdjustConfig, webrtc commit e10cd19640) or in their field
/// trials: V2 = V1 + nearend_average_blocks 1; V3 = V2 + dominant_nearend_detection.enr_threshold
/// 0.5; V4 = V3 + masks 0.0/1.0/0.3 for lf and hf in both tunings + high_frequency_suppression
/// limiting_gain_band 24, bands_in_limiting_gain 3 (their whole set: it assumes their neural
/// residual echo estimator, which sonora does not have); V5 = V2 + the field trials
/// "EnforceMoreTransparentNormalSuppressorHfTuning" (normal mask_hf 0.3/0.4) and
/// "EnforceMoreTransparentNearendSuppressorHfTuning" (nearend mask_hf 1.09/1.1).
pub(crate) fn variant(i: usize) -> EchoCanceller3Config {
    let mut c = if i == 0 { EchoCanceller3Config::default() } else { tuned_aec3() };
    let s = &mut c.suppressor;
    if i >= 2 {
        s.nearend_average_blocks = 1;
    }
    if i == 3 || i == 4 {
        s.dominant_nearend_detection.enr_threshold = 0.5;
    }
    if i == 4 {
        for t in [&mut s.normal_tuning, &mut s.nearend_tuning] {
            for m in [&mut t.mask_lf, &mut t.mask_hf] {
                (m.enr_transparent, m.enr_suppress, m.emr_transparent) = (0.0, 1.0, 0.3);
            }
        }
        s.high_frequency_suppression.limiting_gain_band = 24;
        s.high_frequency_suppression.bands_in_limiting_gain = 3;
    }
    if i == 5 {
        (s.normal_tuning.mask_hf.enr_transparent, s.normal_tuning.mask_hf.enr_suppress) = (0.3, 0.4);
        (s.nearend_tuning.mask_hf.enr_transparent, s.nearend_tuning.mask_hf.enr_suppress) = (1.09, 1.1);
    }
    c
}

/// One variant of the first stage, by name.
fn stage(name: &str) -> AudioProcessing {
    let mono = StreamConfig::new(SAMPLE_RATE as u32, 1);
    let build = |config: Config| AudioProcessing::builder().config(config).capture_config(mono).render_config(mono).build();
    match name {
        "none" => build(Config::default()),
        "hpf" => build(Config { high_pass_filter: Some(HighPassFilter::default()), ..Default::default() }),
        "aec" => canceller(true, Some(tuned_aec3())),
        "aec_nohpf" => canceller(false, Some(tuned_aec3())),
        "v0" => canceller(true, None),
        v if v.starts_with('v') => canceller(true, Some(variant(v[1..].parse().expect("STAGE v<0-5>")))),
        _ => panic!("unknown STAGE {name}"),
    }
}

/// Runs `apm` over the whole signal, frame by frame: render = `speaker`, capture = `mic`.
fn run(apm: &mut AudioProcessing, mic: &[f32], speaker: &[f32]) -> Vec<f32> {
    let mut out = vec![0.0f32; mic.len()];
    let mut render_out = [0.0f32; FRAME_SIZE];
    for f in 0..mic.len().min(speaker.len()) / FRAME_SIZE {
        let r = f * FRAME_SIZE..(f + 1) * FRAME_SIZE;
        apm.process_render_f32(&[&speaker[r.clone()]], &mut [&mut render_out]).unwrap();
        apm.process_capture_f32(&[&mic[r.clone()]], &mut [&mut out[r]]).unwrap();
    }
    out
}

fn load(path: &std::path::Path) -> Vec<f32> {
    std::fs::read(path).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
}

fn save(path: &std::path::Path, x: &[f32]) {
    std::fs::write(path, x.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
}

/// Replays a recording through one variant of the first stage alone (no hold):
/// STAGE_DIR=<dir with mic.f32, speaker.f32> STAGE=<variant> OUT=<name>
/// writes <dir>/<name>.f32.
#[test]
#[ignore]
fn speaker_stage_replay() {
    let dir = std::path::PathBuf::from(std::env::var("STAGE_DIR").unwrap());
    let name = std::env::var("STAGE").unwrap();
    let (mic, speaker) = (load(&dir.join("mic.f32")), load(&dir.join("speaker.f32")));
    let t = std::time::Instant::now();
    let out = run(&mut stage(&name), &mic, &speaker);
    println!("stage {name}: {:.2} s for {:.0} s audio", t.elapsed().as_secs_f64(), mic.len() as f64 / SAMPLE_RATE as f64);
    save(&dir.join(format!("{}.f32", std::env::var("OUT").unwrap())), &out);
}

/// Deterministic uniform numbers in [0, 1).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// A speech-like near-end voice of `n` samples: voiced syllables (a glottal-like harmonic series
/// up to 8 kHz on a gliding 100-180 Hz pitch, two moving formants) and fricatives (noise above
/// 3 kHz), each at its own level, uniformly spread over -40..-12 dBFS rms, with pauses between.
/// Its syllables cover the level range of his speech (p10..p95 13 dB) and more.
pub(crate) fn speech(n: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut v = vec![0.0f32; n];
    let tau = 2.0 * std::f32::consts::PI;
    let mut i = SAMPLE_RATE / 2;
    let mut phase = 0.0f32;
    while i < n {
        let len = (0.12 + 0.25 * rng.next()) * SAMPLE_RATE as f32;
        let len = (len as usize).min(n - i);
        let level_db = -40.0 + 28.0 * rng.next();
        let fricative = rng.next() < 0.25;
        let (f0a, f0b) = (100.0 + 80.0 * rng.next(), 100.0 + 80.0 * rng.next());
        let (f1, f2) = (350.0 + 450.0 * rng.next(), 900.0 + 1400.0 * rng.next());
        let mut syl = vec![0.0f32; len];
        let mut prev = 0.0f32;
        for (j, s) in syl.iter_mut().enumerate() {
            let x = j as f32 / len as f32;
            if fricative {
                // First difference of white noise: rising with frequency, most energy above 3 kHz.
                let w = rng.next() * 2.0 - 1.0;
                *s = w - prev;
                prev = w;
            } else {
                let f0 = f0a + (f0b - f0a) * x;
                phase += tau * f0 / SAMPLE_RATE as f32;
                let mut acc = 0.0;
                let mut k = 1;
                while k as f32 * f0 < 8000.0 {
                    let f = k as f32 * f0;
                    let formant = 1.0 + 4.0 * (-((f - f1) / 150.0).powi(2)).exp() + 2.5 * (-((f - f2) / 250.0).powi(2)).exp();
                    acc += formant * (k as f32 * phase).sin() / k as f32;
                    k += 1;
                }
                *s = acc;
            }
        }
        // Raised-cosine envelope over the syllable, then the syllable's level.
        for (j, s) in syl.iter_mut().enumerate() {
            *s *= (std::f32::consts::PI * j as f32 / len as f32).sin().powi(2);
        }
        let rms = (syl.iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt().max(1e-9);
        let g = 10f32.powf(level_db / 20.0) / rms;
        for (j, s) in syl.iter().enumerate() {
            v[i + j] = s * g;
        }
        i += len + ((0.03 + 0.35 * rng.next()) * SAMPLE_RATE as f32) as usize;
    }
    v
}

/// An echo path: 6 ms of flight, then an exponentially decaying noise tail (T60 200 ms) cut at
/// 150 ms, scaled to `gain_db` of total energy gain.
pub(crate) fn echo_path(gain_db: f32, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let delay = 6 * SAMPLE_RATE / 1000;
    let len = 150 * SAMPLE_RATE / 1000;
    let mut h = vec![0.0f32; delay + len];
    for k in 0..len {
        let t = k as f32 / SAMPLE_RATE as f32;
        h[delay + k] = (rng.next() * 2.0 - 1.0) * 10f32.powf(-3.0 * t / 0.2);
    }
    h[delay] = 1.0;
    let e = h.iter().map(|x| x * x).sum::<f32>().sqrt();
    let g = 10f32.powf(gain_db / 20.0) / e;
    h.iter().map(|x| x * g).collect()
}

pub(crate) fn convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
    let mut y = vec![0.0f32; x.len()];
    let nz: Vec<(usize, f32)> = h.iter().copied().enumerate().filter(|(_, v)| *v != 0.0).collect();
    for (n, yn) in y.iter_mut().enumerate() {
        let mut acc = 0.0f64;
        for &(k, hk) in &nz {
            if k > n { break; }
            acc += (hk * x[n - k]) as f64;
        }
        *yn = acc as f32;
    }
    y
}

/// The lag (samples, 0..max) at which `y` best matches `x`, by cross-correlation.
pub(crate) fn lag_of(x: &[f32], y: &[f32], max: usize) -> usize {
    (0..max)
        .max_by(|&a, &b| {
            let c = |l: usize| x.iter().zip(&y[l..]).map(|(p, q)| (p * q) as f64).sum::<f64>();
            c(a).total_cmp(&c(b))
        })
        .unwrap()
}

/// The known answer: how much of the voice `v` comes out in `out` (already aligned).
/// Coherent gain (the part of `out` that is a scaled copy of `v`), per 20 ms frame grouped by
/// the voice's level, and per band over the voice frames. Residual echo is uncorrelated with
/// `v` and does not count as voice.
pub(crate) struct Kept {
    /// (level from, level to, frames, mean coherent gain dB) per 5 dB step of the voice level.
    pub by_level: Vec<(i32, i32, usize, f64)>,
    /// (band low Hz, band high Hz, coherent gain dB).
    pub by_band: Vec<(f32, f32, f64)>,
}

pub(crate) const BAND_EDGES: [f32; 9] = [80., 200., 400., 800., 1600., 3200., 6400., 9600., 16000.];

pub(crate) fn kept(v: &[f32], out: &[f32]) -> Kept {
    // Frames of 1024 samples (21 ms), Hann window, half overlap. First the stage's transfer per
    // bin over all voiced frames, C_k = sum A_k* B_k; its phase is the stage's phase response
    // (filter banks and the high-pass are not linear phase), so a frame's coherent gain is
    // sum_k Re(A_k* B_k e^{-i arg C_k}) / sum_k |A_k|^2: the part of the output that is the voice
    // through the stage's own phase. Per band: sum_k |C_k| / sum_k sum_f |A_kf|^2.
    let n = 1024;
    let fft = sonora_fft::fft4g::Fft4g::new(n);
    let win: Vec<f32> = (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos()).collect();
    let len = v.len().min(out.len());
    let frames: Vec<(f64, Vec<f32>, Vec<f32>)> = (0..len.saturating_sub(n))
        .step_by(n / 2)
        .filter_map(|s| {
            let e = v[s..s + n].iter().zip(&win).map(|(x, w)| ((x * w) as f64).powi(2)).sum::<f64>() / (n as f64 * 0.375);
            let lvl = 10.0 * (e + 1e-30).log10();
            if lvl < -70.0 {
                return None;
            }
            let mut a: Vec<f32> = (0..n).map(|i| v[s + i] * win[i]).collect();
            let mut b: Vec<f32> = (0..n).map(|i| out[s + i] * win[i]).collect();
            fft.rdft(&mut a);
            fft.rdft(&mut b);
            Some((lvl, a, b))
        })
        .collect();
    let bins = n / 2;
    let (mut cr, mut ci, mut aa) = (vec![0.0f64; bins], vec![0.0f64; bins], vec![0.0f64; bins]);
    for (_, a, b) in &frames {
        for k in 1..bins {
            let (ar, ai, br, bi) = (a[2 * k] as f64, a[2 * k + 1] as f64, b[2 * k] as f64, b[2 * k + 1] as f64);
            cr[k] += ar * br + ai * bi;
            ci[k] += ar * bi - ai * br;
            aa[k] += ar * ar + ai * ai;
        }
    }
    let unit: Vec<(f64, f64)> = (0..bins).map(|k| { let m = (cr[k] * cr[k] + ci[k] * ci[k]).sqrt().max(1e-30); (cr[k] / m, ci[k] / m) }).collect();
    let hz = |k: usize| k as f32 * SAMPLE_RATE as f32 / n as f32;
    let speech_bins = |k: usize| hz(k) >= 80.0 && hz(k) < 16000.0;
    let mut groups: Vec<Vec<f64>> = vec![Vec::new(); 14];
    for (lvl, a, b) in &frames {
        let (mut num, mut den) = (0.0f64, 0.0f64);
        for k in (1..bins).filter(|&k| speech_bins(k)) {
            let (ar, ai, br, bi) = (a[2 * k] as f64, a[2 * k + 1] as f64, b[2 * k] as f64, b[2 * k + 1] as f64);
            let (xr, xi) = (ar * br + ai * bi, ar * bi - ai * br);
            num += xr * unit[k].0 + xi * unit[k].1;
            den += ar * ar + ai * ai;
        }
        if *lvl < 0.0 {
            groups[((lvl + 70.0) / 5.0) as usize].push(num / den);
        }
    }
    let by_level = groups
        .iter()
        .enumerate()
        .filter(|(_, g)| g.len() >= 5)
        .map(|(i, g)| {
            let lo = -70 + 5 * i as i32;
            // Mean of the amplitude gains, then in dB: a frame whose voice is gone counts as 0.
            let m = g.iter().sum::<f64>() / g.len() as f64;
            (lo, lo + 5, g.len(), 20.0 * m.max(1e-6).log10())
        })
        .collect();
    let by_band = (0..BAND_EDGES.len() - 1)
        .map(|i| {
            let ks = (1..bins).filter(|&k| hz(k) >= BAND_EDGES[i] && hz(k) < BAND_EDGES[i + 1]);
            let (num, den) = ks.fold((0.0, 0.0), |(p, q), k| (p + (cr[k] * cr[k] + ci[k] * ci[k]).sqrt(), q + aa[k]));
            (BAND_EDGES[i], BAND_EDGES[i + 1], 20.0 * (num / den).max(1e-6).log10())
        })
        .collect();
    Kept { by_level, by_band }
}

/// Per band, the voice kept in each speech frame: 20 ms frames (960 samples, Hann, zero-padded
/// to 1024) where the voice is above the 60th percentile of the voiced frames' levels (as dr.exe
/// picks speech frames on the mic). In each band of each frame, the coherent gain on the voice:
/// sum_k Re(A_k* B_k e^{-i arg C_k}) / sum_k |A_k|^2, with C_k the stage's transfer over all those
/// frames (its phase response). Band-frames where the voice's band energy is more than 60 dB under
/// the frame's strongest band are skipped (no voice there to keep). Returns per band
/// (p10, p50, p95) of the gains in dB (floor -60) and how many band-frames counted.
pub(crate) fn kept_frames(v: &[f32], out: &[f32]) -> Vec<(f64, f64, f64, usize)> {
    let (hop, n) = (960, 1024);
    let fft = sonora_fft::fft4g::Fft4g::new(n);
    let win: Vec<f32> = (0..hop).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / hop as f32).cos()).collect();
    let len = v.len().min(out.len());
    let lvl: Vec<f64> = (0..len / hop).map(|f| v[f * hop..(f + 1) * hop].iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / hop as f64).collect();
    let mut voiced: Vec<f64> = lvl.iter().copied().filter(|&e| e > 1e-7).collect();
    voiced.sort_by(f64::total_cmp);
    let th = voiced[(voiced.len() as f64 * 0.6) as usize];
    let spec = |x: &[f32]| { let mut a = vec![0.0f32; n]; a[..hop].iter_mut().zip(x).zip(&win).for_each(|((d, s), w)| *d = s * w); fft.rdft(&mut a); a };
    let frames: Vec<(Vec<f32>, Vec<f32>)> = (0..len / hop).filter(|&f| lvl[f] >= th).map(|f| (spec(&v[f * hop..(f + 1) * hop]), spec(&out[f * hop..(f + 1) * hop]))).collect();
    let bins = n / 2;
    let (mut cr, mut ci) = (vec![0.0f64; bins], vec![0.0f64; bins]);
    for (a, b) in &frames {
        for k in 1..bins {
            let (ar, ai, br, bi) = (a[2 * k] as f64, a[2 * k + 1] as f64, b[2 * k] as f64, b[2 * k + 1] as f64);
            cr[k] += ar * br + ai * bi;
            ci[k] += ar * bi - ai * br;
        }
    }
    let hz = |k: usize| k as f32 * SAMPLE_RATE as f32 / n as f32;
    let nb = BAND_EDGES.len() - 1;
    let band_of = |k: usize| (0..nb).find(|&i| hz(k) >= BAND_EDGES[i] && hz(k) < BAND_EDGES[i + 1]);
    let mut gains: Vec<Vec<f64>> = vec![Vec::new(); nb];
    for (a, b) in &frames {
        let (mut num, mut den) = (vec![0.0f64; nb], vec![0.0f64; nb]);
        for k in 1..bins {
            let Some(i) = band_of(k) else { continue };
            let (ar, ai, br, bi) = (a[2 * k] as f64, a[2 * k + 1] as f64, b[2 * k] as f64, b[2 * k + 1] as f64);
            let m = (cr[k] * cr[k] + ci[k] * ci[k]).sqrt().max(1e-30);
            num[i] += ((ar * br + ai * bi) * cr[k] + (ar * bi - ai * br) * ci[k]) / m;
            den[i] += ar * ar + ai * ai;
        }
        let top = den.iter().copied().fold(0.0, f64::max);
        for i in 0..nb {
            if den[i] > top * 1e-6 {
                gains[i].push(20.0 * (num[i] / den[i]).max(1e-3).log10());
            }
        }
    }
    gains
        .iter_mut()
        .map(|g| {
            g.sort_by(f64::total_cmp);
            let p = |q: f64| if g.is_empty() { f64::NAN } else { g[((g.len() - 1) as f64 * q).round() as usize] };
            (p(0.1), p(0.5), p(0.95), g.len())
        })
        .collect()
}

fn print_kept(name: &str, k: &Kept) {
    println!("{name}");
    println!("  voice kept by band:   {}", k.by_band.iter().map(|(lo, hi, g)| format!("{lo:.0}-{hi:.0} {g:+.2}  ")).collect::<String>());
    println!("  voice kept by level:  {}", k.by_level.iter().map(|(lo, hi, n, g)| format!("[{lo}..{hi} n{n} {g:+.2}] ")).collect::<String>());
}

/// The far end of the known case.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Far {
    /// One speech-like voice over a faint noise bed: it pauses, so the echo stops often.
    Talker,
    /// Three speech-like voices at once over the same bed: it plays nearly throughout, like the
    /// loopback of the recordings, with no file needed.
    Talkers,
    /// A real speaker loopback from 20 s on, the 48 kHz mono f32 file named by `KNOWN_FAR_FILE`; it should play
    /// through all of it.
    Real,
}

/// The synthetic known-answer case: 40 s of the far end (`Far`), its echo through a known
/// path (20 dB echo loss), a speech-like near-end voice from 10 s on, and a -70 dBFS hiss.
/// Returns (voice, mic, speaker).
pub(crate) fn known_case(far: Far) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    known_case_with(far, true)
}

pub(crate) fn known_case_with(far: Far, with_echo: bool) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let n = 40 * SAMPLE_RATE;
    let mut r = Rng(77);
    let bed = |x: f32, r: &mut Rng| x + 0.003 * (r.next() * 2.0 - 1.0);
    let speaker: Vec<f32> = match far {
        Far::Real => load(std::path::Path::new(&std::env::var("KNOWN_FAR_FILE").expect("KNOWN_FAR_FILE: a 48 kHz mono f32 loopback file")))[20 * SAMPLE_RATE..20 * SAMPLE_RATE + n].to_vec(),
        Far::Talker => speech(n, 21).into_iter().map(|x| bed(x, &mut r)).collect(),
        Far::Talkers => {
            let (a, b, c) = (speech(n, 21), speech(n, 22), speech(n, 23));
            (0..n).map(|i| bed(a[i] + b[i] + c[i], &mut r)).collect()
        }
    };
    let echo = convolve(&speaker, &echo_path(-20.0, 5));
    let v: Vec<f32> = speech(n, 9).into_iter().enumerate().map(|(i, x)| if i >= 10 * SAMPLE_RATE { x } else { 0.0 }).collect();
    let mut r = Rng(3);
    let ge = if with_echo { 1.0 } else { 0.0 };
    let mic: Vec<f32> = (0..n).map(|i| v[i] + ge * echo[i] + 3.16e-4 * (r.next() * 2.0 - 1.0) * 1.73).collect();
    (v, mic, speaker)
}

/// Runs the known case through STAGE (default `aec`), prints how much voice is kept and the
/// residual echo, and writes voice/mic/out to KNOWN_DIR when set.
#[test]
#[ignore]
fn speaker_stage_known_answer() {
    let far = if std::env::var_os("KNOWN_REAL").is_some() { Far::Real } else { Far::Talker };
    let (v, mic, speaker) = known_case_with(far, std::env::var_os("KNOWN_NOECHO").is_none());
    let name = std::env::var("STAGE").unwrap_or_else(|_| "aec".into());
    let out = run(&mut stage(&name), &mic, &speaker);
    // The stage's latency, from the voice itself.
    let from = 12 * SAMPLE_RATE;
    let lag = lag_of(&v[from..from + 2 * SAMPLE_RATE], &out[from..from + 2 * SAMPLE_RATE + 2000], 1000);
    println!("stage {name}: latency {lag} samples ({:.2} ms)", lag as f32 / 48.0);
    let aligned = &out[lag..];
    let k = kept(&v[from..v.len() - lag], &aligned[from..v.len() - lag]);
    print_kept(&name, &k);
    let kf = kept_frames(&v[from..v.len() - lag], &aligned[from..v.len() - lag]);
    println!("  voice kept per frame p10/p50/p95: {}", kf.iter().map(|(a, b, c, n)| format!("{a:.0}/{b:.0}/{c:.0}(n{n})  ")).collect::<String>());
    let e = |x: &[f32]| x.iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
    let r = 6 * SAMPLE_RATE..10 * SAMPLE_RATE;
    println!("  echo removed (6-10 s, no voice): {:.1} dB", 10.0 * (e(&mic[r.clone()]) / e(&out[r])).log10());
    if let Ok(dir) = std::env::var("KNOWN_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        save(&dir.join("voice.f32"), &v);
        save(&dir.join("mic.f32"), &mic);
        save(&dir.join("speaker.f32"), &speaker);
        save(&dir.join(format!("{}.f32", std::env::var("OUT").unwrap_or_else(|_| name.clone()))), &out);
    }
}

/// RBJ biquad band 800-6400 Hz: two high-pass and two low-pass sections (Q 0.707), applied the
/// same way to both signals compared, so a ratio between them is unaffected by the filter.
fn band_800_6400(x: &[f32]) -> Vec<f32> {
    let section = |x: &[f32], f0: f64, high: bool| -> Vec<f32> {
        let w = 2.0 * std::f64::consts::PI * f0 / SAMPLE_RATE as f64;
        let (c, a) = (w.cos(), w.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2));
        let (b0, b1) = if high { ((1.0 + c) / 2.0, -(1.0 + c)) } else { ((1.0 - c) / 2.0, 1.0 - c) };
        let (a0, a1, a2) = (1.0 + a, -2.0 * c, 1.0 - a);
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        x.iter().map(|&v| {
            let v = v as f64;
            let y = (b0 * v + b1 * x1 + b0 * x2 - a1 * y1 - a2 * y2) / a0;
            (x2, x1, y2, y1) = (x1, v, y1, y);
            y as f32
        }).collect()
    };
    let mut y = x.to_vec();
    for _ in 0..2 { y = section(&y, 800.0, true); y = section(&y, 6400.0, false); }
    y
}

/// Starts of speech in `x`: the first 10 ms frame at or above `off_db` after at least 150 ms of
/// frames below it, when a frame at or above `on_db` follows within 100 ms. Sample indices.
fn starts(x: &[f32], off_db: f64, on_db: f64) -> Vec<usize> {
    let lvl: Vec<f64> = x.chunks_exact(480).map(|c| 10.0 * (c.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / 480.0 + 1e-20).log10()).collect();
    let (mut quiet, mut out) = (0usize, Vec::new());
    for (f, &l) in lvl.iter().enumerate() {
        if l >= off_db && quiet >= 15 && lvl[f..(f + 10).min(lvl.len())].iter().any(|&m| m >= on_db) {
            out.push(f * 480);
        }
        quiet = if l < off_db { quiet + 1 } else { 0 };
    }
    out
}

const ONSET_WINDOWS_MS: [(usize, usize); 5] = [(0, 20), (20, 40), (40, 80), (80, 160), (160, 320)];

/// Per window after each start: (broadband, 800-6400 Hz) gain in dB, pooled over the starts.
/// `projection`: gain = sum <out, ref> / sum <ref, ref> (amplitude, the part of out that is ref);
/// otherwise the energy ratio sum |out|^2 / sum |ref|^2.
fn onset_gains(out: &[f32], reference: &[f32], st: &[usize], projection: bool) -> Vec<(f64, f64)> {
    let (ob, rb) = (band_800_6400(out), band_800_6400(reference));
    let g = |o: &[f32], r: &[f32], a: usize, b: usize| {
        let (mut num, mut den) = (0.0f64, 0.0f64);
        for &s in st {
            let (from, to) = (s + a * 48, (s + b * 48).min(o.len()).min(r.len()));
            for i in from..to {
                num += if projection { o[i] as f64 * r[i] as f64 } else { (o[i] as f64).powi(2) };
                den += (r[i] as f64).powi(2);
            }
        }
        if projection { 20.0 * (num / den).max(1e-4).log10() } else { 10.0 * (num / den).log10() }
    };
    ONSET_WINDOWS_MS.iter().map(|&(a, b)| (g(out, reference, a, b), g(&ob, &rb, a, b))).collect()
}

fn print_onsets(name: &str, n: usize, g: &[(f64, f64)]) {
    println!("{name} onsets n{n}: broadband {}| 800-6400 {}", g.iter().map(|x| format!("{:+.1} ", x.0)).collect::<String>(), g.iter().map(|x| format!("{:+.1} ", x.1)).collect::<String>());
}

/// Gain on speech starts, windows 0-20, 20-40, 40-80, 80-160, 160-320 ms after each start.
/// Known case (default): starts of the known voice (-60 / -45 dBFS); the reference is the voice
/// run alone through the same stage with a silent far end, so the stage's fixed filters and delay
/// cancel; gain by projection, so residual echo does not count. ONSET_REC=<dir>: rec's raw mic
/// (starts -42 / -35 dBFS, over the whole recording), out against the mic delayed by the stage's
/// latency, energy ratio (his voice dominates the mic at his starts, echo is ~30 dB under).
#[test]
#[ignore]
fn speaker_stage_onsets() {
    let name = std::env::var("STAGE").unwrap_or_else(|_| "aec".into());
    if let Ok(dir) = std::env::var("ONSET_REC") {
        let dir = std::path::PathBuf::from(dir);
        let (mic, speaker) = (load(&dir.join("mic.f32")), load(&dir.join("speaker.f32")));
        let out = run(&mut stage(&name), &mic, &speaker);
        let from = 48 * SAMPLE_RATE;
        let lag = lag_of(&mic[from..from + 2 * SAMPLE_RATE], &out[from..from + 2 * SAMPLE_RATE + 2000], 1000);
        let st = starts(&mic, -42.0, -35.0);
        let g = onset_gains(&out[lag..], &mic[..mic.len() - lag], &st, false);
        print_onsets(&format!("rec {name} lag {lag}"), st.len(), &g);
        if let Ok(o) = std::env::var("OUT") { save(&dir.join(format!("{o}.f32")), &out); }
    } else {
        // KNOWN_FAR=talker|talkers|real (default real).
        let far = match std::env::var("KNOWN_FAR").as_deref() { Ok("talker") => Far::Talker, Ok("talkers") => Far::Talkers, _ => Far::Real };
        let m = measure_known(&mut || stage(&name), far);
        print_onsets(&format!("known {far:?} {name}"), m.starts, &m.onsets);
        println!("  echo removed (6-10 s, no voice): {:.1} dB; in the voice's pauses after 12 s: {:.1} dB", m.echo_before, m.echo_gaps);
        println!("  voice kept per frame p10/p50/p95: {}", m.kept.iter().map(|(a, b, c, _)| format!("{a:.0}/{b:.0}/{c:.0}  ")).collect::<String>());
    }
}

/// What the known case measures on one stage.
pub(crate) struct Known {
    pub starts: usize,
    /// Per onset window (broadband, 800-6400 Hz) gain in dB, as `onset_gains` with projection.
    pub onsets: Vec<(f64, f64)>,
    /// dB of echo removed at 6-10 s, before the voice starts.
    pub echo_before: f64,
    /// dB of echo removed in the voice's pauses after 12 s (`echo_in_gaps`).
    pub echo_gaps: f64,
    /// Per band (p10, p50, p95, n) of the voice kept per frame (`kept_frames`).
    pub kept: Vec<(f64, f64, f64, usize)>,
}

/// Runs the known case through two fresh copies of a stage: once with the echo, once with the
/// voice alone over a silent far end (the onset reference, so the stage's fixed filters and delay
/// cancel).
pub(crate) fn measure_known(make: &mut dyn FnMut() -> AudioProcessing, far: Far) -> Known {
    let (v, mic, speaker) = known_case(far);
    let out = run(&mut make(), &mic, &speaker);
    let reference = run(&mut make(), &v, &vec![0.0; v.len()]);
    let st: Vec<usize> = starts(&v, -60.0, -45.0).into_iter().filter(|&s| s >= 12 * SAMPLE_RATE).collect();
    let onsets = onset_gains(&out, &reference, &st, true);
    let e = |x: &[f32]| x.iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
    let r = 6 * SAMPLE_RATE..10 * SAMPLE_RATE;
    let echo_before = 10.0 * (e(&mic[r.clone()]) / e(&out[r])).log10();
    let lag = lag_of(&v[12 * SAMPLE_RATE..14 * SAMPLE_RATE], &out[12 * SAMPLE_RATE..14 * SAMPLE_RATE + 2000], 1000);
    let echo_gaps = echo_in_gaps(&v, &mic, &out, lag);
    let kept = kept_frames(&v[12 * SAMPLE_RATE..v.len() - lag], &out[12 * SAMPLE_RATE + lag..]);
    Known { starts: st.len(), onsets, echo_before, echo_gaps, kept }
}

/// dB of echo removed in the voice's pauses after 12 s, while the far end plays: 10 ms frames of
/// the mic whose voice has been silent for at least 100 ms before and stays silent until the
/// stage's output of that frame (`lag` later) is over; the output compared is that frame `lag` on.
/// This is where a suppressor that opens fast for the voice could let echo through.
pub(crate) fn echo_in_gaps(v: &[f32], mic: &[f32], out: &[f32], lag: usize) -> f64 {
    let (mut em, mut eo) = (0.0f64, 0.0f64);
    let quiet = 100 * SAMPLE_RATE / 1000;
    let mut s = 12 * SAMPLE_RATE;
    while s + FRAME_SIZE + lag < v.len().min(out.len()) {
        if v[s - quiet..s + FRAME_SIZE + lag].iter().all(|&x| x == 0.0) {
            em += mic[s..s + FRAME_SIZE].iter().map(|&x| (x as f64).powi(2)).sum::<f64>();
            eo += out[s + lag..s + lag + FRAME_SIZE].iter().map(|&x| (x as f64).powi(2)).sum::<f64>();
        }
        s += FRAME_SIZE;
    }
    10.0 * (em / eo).log10()
}

/// Handing AEC3 its default tuning through sonora's `echo_canceller3_config` changes nothing:
/// the same samples as no tuning at all. (sonora validates a caller's tuning and leaves out its
/// multichannel tuning then; our render is mono, so neither may show.)
#[test]
fn default_tuning_through_the_builder_changes_nothing() {
    let (_, mic, speaker) = known_case(Far::Talker);
    let n = 20 * SAMPLE_RATE;
    let none = run(&mut canceller(true, None), &mic[..n], &speaker[..n]);
    let given = run(&mut canceller(true, Some(EchoCanceller3Config::default())), &mic[..n], &speaker[..n]);
    let worst = none.iter().zip(&given).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert_eq!(worst, 0.0, "largest difference: {worst:e}");
}

/// Every tuning measured here is inside AEC3's valid ranges: sonora would clamp one that is not,
/// and say so only through a log line tests do not see. V1 sits on two of the bounds
/// (max_inc_factor 100 is the top, max_dec_factor_lf 0 the bottom).
#[test]
fn tunings_are_inside_aec3s_ranges() {
    for i in 0..=5 {
        assert!(variant(i).validate(), "V{i} is out of AEC3's ranges");
    }
    assert!(tuned_aec3().validate());
}

/// The known answer for the speaker canceller's tuning: a speech-like voice over the echo of a far
/// end that plays nearly throughout (`Far::Talkers`). With AEC3's default tuning the suppressor
/// holds a word start down for blocks after echo: measured here, the first 20 ms of word starts
/// -27.9 dB broadband and -21.6 dB at 800-6400 Hz, and the quiet end (p10) of the voice frames
/// -23 / -18 / -23 dB in 800-1600 / 1600-3200 / 3200-6400 Hz. With the app's tuning (V1):
/// -11.3, -10.7 and -13 / -5 / -10. Each bar sits between the two with at least 5 dB on both sides.
/// Echo removed must stay within 3 dB of the default's, in the voice's pauses (default 37.6 dB,
/// V1 36.5) and before the voice starts (37.8 both).
#[test]
fn speaker_tuning_keeps_word_starts() {
    let app = measure_known(&mut || canceller(true, Some(tuned_aec3())), Far::Talkers);
    let default = measure_known(&mut || canceller(true, None), Far::Talkers);
    let (broad, band) = app.onsets[0];
    let p10 = |lo: f32| app.kept[BAND_EDGES.iter().position(|&e| e == lo).unwrap()].0;
    let report = format!(
        "first 20 ms of word starts {broad:.1} dB broadband, {band:.1} dB at 800-6400 Hz; p10 kept 800-1600 {:.1}, 1600-3200 {:.1}, 3200-6400 {:.1}; echo removed in pauses {:.1} (default {:.1}), before the voice {:.1} (default {:.1})",
        p10(800.0), p10(1600.0), p10(3200.0), app.echo_gaps, default.echo_gaps, app.echo_before, default.echo_before
    );
    assert!(broad >= -19.0 && band >= -16.0, "{report}");
    assert!(p10(800.0) >= -18.0 && p10(1600.0) >= -11.0 && p10(3200.0) >= -16.0, "{report}");
    assert!(app.echo_gaps >= default.echo_gaps - 3.0 && app.echo_before >= default.echo_before - 3.0, "{report}");
}
