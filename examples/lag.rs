//! Diagnostic: per 1 s window, the lag of the partner and speaker references
//! behind the raw mic (positive = reference leads), from a ROOMMIC_RECORD folder.
//! cargo run --release --example lag -- <dir>
fn load(p: &std::path::Path) -> Vec<f32> {
    std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
}
// 4 kHz, first-difference whitened (as the aligner does).
fn dec(x: &[f32]) -> Vec<f32> {
    let d: Vec<f32> = x.chunks_exact(12).map(|c| c.iter().sum::<f32>() / 12.0).collect();
    d.windows(2).map(|w| w[1] - w[0]).collect()
}
fn db(x: &[f32]) -> f32 { 10.0 * (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32 + 1e-20).log10() }
fn lag(r: &[f32], m: &[f32], i: usize) -> (f32, f32) {
    const W: usize = 4000; const MAX: i64 = 1200; // +-300 ms
    let mut best = (0i64, f32::MIN); let mut c = Vec::new();
    for l in -MAX..=MAX {
        let mut s = 0.0f32;
        for k in 0..W { let j = i as i64 + k as i64 - l; if j >= 0 && (j as usize) < r.len() { s += m[i + k] * r[j as usize]; } }
        let en: f32 = r[(i as i64 - l).max(0) as usize..((i + W) as i64 - l).clamp(0, r.len() as i64) as usize].iter().map(|x| x * x).sum();
        let v = s / (en.sqrt() + 1e-12); c.push(v); if v > best.1 { best = (l, v); }
    }
    let k = (best.0 + MAX) as usize;
    let side = c.iter().enumerate().filter(|(j, _)| j.abs_diff(k) > 8).map(|(_, v)| *v).fold(f32::MIN, f32::max);
    (best.0 as f32 / 4.0, best.1 / side)
}
fn main() {
    let d = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let (mic, spk, par) = (load(&d.join("mic.f32")), load(&d.join("speaker.f32")), load(&d.join("partner.f32")));
    let n = mic.len().min(spk.len()).min(par.len());
    let (m4, s4, p4) = (dec(&mic[..n]), dec(&spk[..n]), dec(&par[..n]));
    println!("  t  mic_dB par_dB spk_dB | par_lag_ms ratio | spk_lag_ms ratio");
    for t in 1..n / 48000 - 1 {
        let r = t * 48000..(t + 1) * 48000;
        let (pd, sd) = (db(&par[r.clone()]), db(&spk[r.clone()]));
        let (pl, pr) = if pd > -60.0 { lag(&p4, &m4, t * 4000) } else { (f32::NAN, 0.0) };
        let (sl, sr) = if sd > -60.0 { lag(&s4, &m4, t * 4000) } else { (f32::NAN, 0.0) };
        println!("{t:3} {:6.1} {pd:6.1} {sd:6.1} | {pl:8.2} {pr:5.2} | {sl:8.2} {sr:5.2}", db(&mic[r]));
    }
}
