//! Perceptual rendered-PCM benchmark for AutoMix transitions.
//!
//! Reads a rendered stereo float WAV together with `render-set` metadata
//! (`audit.json`, `routing.jsonl`), track analyses and plans, then measures
//! physical audio smoothness, 7-band spectral balance/masking, PCM beat-transient
//! alignment (anti-flam & punch retention), control-to-audio lag, FX tail
//! roughness and limiter activity.
//!
//! Usage:
//!   perceptual-bench WAV AUDIT.json ROUTING.jsonl ANALYSES.json PLANS.json OUTPUT.json [--clips-dir DIR]

#[path = "perceptual/continuity.rs"]
mod continuity;
#[path = "perceptual/profile.rs"]
mod profile;

use mixless_protocol::{MixPlan, TrackAnalysis};
use rustfft::{num_complex::Complex, FftPlanner};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    f32::consts::PI,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

struct AuditFile {
    sample_rate: u32,
    frames: u64,
    sample_peak: f32,
    transitions: Vec<AuditTransition>,
}

struct AuditTransition {
    pair: [i64; 2],
    launch: f64,
    preparation_seconds: f64,
    available_lead_seconds: f64,
}

struct RoutingRow {
    frame: u64,
    stems: [[f32; 4]; 2],
    eq: [[f32; 3]; 2],
    limiter_gr_db: f32,
    compressor_gr_db: f32,
}

fn parse_audit(v: &Value) -> Result<AuditFile, Box<dyn Error>> {
    let transitions = v["transitions"]
        .as_array()
        .ok_or("missing transitions")?
        .iter()
        .map(|t| {
            let p = t["pair"].as_array().ok_or("missing pair")?;
            Ok(AuditTransition {
                pair: [p[0].as_i64().unwrap_or(0), p[1].as_i64().unwrap_or(0)],
                launch: t["launch"].as_f64().ok_or("missing plan launch")?,
                preparation_seconds: t["preparation_seconds"].as_f64().unwrap_or(0.0),
                available_lead_seconds: t["available_lead_seconds"].as_f64().unwrap_or(0.0),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    Ok(AuditFile {
        sample_rate: v["sample_rate"].as_u64().ok_or("missing sample_rate")? as u32,
        frames: v["frames"].as_u64().unwrap_or(0),
        sample_peak: v["sample_peak"].as_f64().unwrap_or(0.0) as f32,
        transitions,
    })
}

fn parse_routing(v: &Value) -> RoutingRow {
    let mut stems = [[1.0f32; 4]; 2];
    if let Some(arr) = v["stems"].as_array() {
        for (d, deck) in arr.iter().take(2).enumerate() {
            if let Some(vals) = deck.as_array() {
                for (s, val) in vals.iter().take(4).enumerate() {
                    stems[d][s] = val.as_f64().unwrap_or(1.0) as f32;
                }
            }
        }
    }
    let mut eq = [[0.0f32; 3]; 2];
    if let Some(arr) = v["eq"].as_array() {
        for (d, deck) in arr.iter().take(2).enumerate() {
            if let Some(vals) = deck.as_array() {
                for (b, val) in vals.iter().take(3).enumerate() {
                    eq[d][b] = val.as_f64().unwrap_or(0.0) as f32;
                }
            }
        }
    }
    RoutingRow {
        frame: v["frame"].as_u64().unwrap_or(0),
        stems,
        eq,
        limiter_gr_db: v["master"]["limiter"]["reduction_db"]
            .as_f64()
            .unwrap_or(0.0) as f32,
        compressor_gr_db: v["master"]["compressor"]["reduction_db"]
            .as_f64()
            .unwrap_or(0.0) as f32,
    }
}

/// Standard 2nd-order biquad (Direct Form II transposed).
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// ITU-R BS.1770-4 K-weighting stage 1 (high-shelf pre-filter) at 48 kHz.
    fn k_shelf_48k() -> Self {
        Self::new(
            1.53512485958697,
            -2.69169618940638,
            1.19839281085285,
            -1.69065929318241,
            0.73248077421585,
        )
    }

    /// ITU-R BS.1770-4 K-weighting stage 2 (RLB high-pass) at 48 kHz.
    fn k_hp_48k() -> Self {
        Self::new(1.0, -2.0, 1.0, -1.99004745483398, 0.99007225036621)
    }

    /// 2nd-order Butterworth low-pass for sub/kick transient tracking.
    fn lowpass(sr: f64, cutoff: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * cutoff / sr;
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let cos = w0.cos();
        let a0 = 1.0 + alpha;
        Self::new(
            (1.0 - cos) * 0.5 / a0,
            (1.0 - cos) / a0,
            (1.0 - cos) * 0.5 / a0,
            -2.0 * cos / a0,
            (1.0 - alpha) / a0,
        )
    }
}

/// 4x cubic Catmull-Rom oversampled true peak estimator on stereo float frames.
fn true_peak_dbtp(samples: &[f32], start_frame: usize, end_frame: usize) -> f32 {
    let total = samples.len() / 2;
    let s = start_frame.min(total);
    let e = end_frame.min(total);
    if e <= s + 3 {
        return -120.0;
    }
    let mut peak = 0.0f32;
    for ch in 0..2 {
        for i in s + 1..e.saturating_sub(2) {
            let p0 = samples[(i - 1) * 2 + ch];
            let p1 = samples[i * 2 + ch];
            let p2 = samples[(i + 1) * 2 + ch];
            let p3 = samples[(i + 2) * 2 + ch];
            peak = peak.max(p1.abs());
            for step in 1..4 {
                let t = step as f32 * 0.25;
                let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
                let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                let c = -0.5 * p0 + 0.5 * p2;
                let y = ((a * t + b) * t + c) * t + p1;
                peak = peak.max(y.abs());
            }
        }
    }
    if peak <= 1e-12 {
        -120.0
    } else {
        20.0 * peak.log10()
    }
}

/// K-weighted stereo energy for consecutive, non-overlapping windows.
/// Keep the filter state across boundaries, including the last pre-drop beat.
fn k_windows(samples: &[f32], lengths: impl IntoIterator<Item = usize>) -> Vec<f64> {
    let mut s1 = [Biquad::k_shelf_48k(); 2];
    let mut s2 = [Biquad::k_hp_48k(); 2];
    let mut audio = samples.chunks_exact(2);
    lengths
        .into_iter()
        .map(|len| {
            let mut energy = 0.;
            for frame in audio.by_ref().take(len) {
                let l = s2[0].process(s1[0].process(frame[0] as f64));
                let r = s2[1].process(s1[1].process(frame[1] as f64));
                energy += l * l + r * r;
            }
            energy / len.max(1) as f64
        })
        .collect()
}

fn compute_k_power_50ms(samples: &[f32], sr: u32) -> Vec<f64> {
    let hop = (sr / 20) as usize;
    k_windows(samples, std::iter::repeat_n(hop, samples.len() / 2 / hop))
}

fn lufs_from_power(p: f64) -> f64 {
    if p <= 1e-12 {
        -120.0
    } else {
        -0.691 + 10.0 * p.log10()
    }
}

fn window_lufs(k_power: &[f64], hop_idx: usize, win_hops: usize) -> f64 {
    if k_power.is_empty() || win_hops == 0 {
        return -120.0;
    }
    let end = (hop_idx + 1).min(k_power.len());
    let start = end.saturating_sub(win_hops);
    if end <= start {
        return -120.0;
    }
    let mean = k_power[start..end].iter().sum::<f64>() / (end - start) as f64;
    lufs_from_power(mean)
}

fn percentile(mut values: Vec<f64>, pct: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let idx = ((values.len() - 1) as f64 * pct.clamp(0.0, 1.0)).round() as usize;
    values[idx]
}

const BAND_EDGES_HZ: [(f32, f32); 7] = [
    (20.0, 80.0),      // 0: Sub
    (80.0, 160.0),     // 1: Bass
    (160.0, 400.0),    // 2: Low-Mid / Mud
    (400.0, 1000.0),   // 3: Body
    (1000.0, 3500.0),  // 4: Vocal Presence
    (3500.0, 8000.0),  // 5: Brilliance
    (8000.0, 16000.0), // 6: Air
];

struct SpectrumTrack {
    hop_sec: f64,
    bands_pow: Vec<[f64; 7]>,
    spectral_flatness: Vec<f64>,
}

fn compute_7band_spectrum(
    samples: &[f32],
    sr: u32,
    start_frame: usize,
    end_frame: usize,
) -> SpectrumTrack {
    const N: usize = 2048;
    const HOP: usize = 512; // 10.67 ms at 48 kHz
    let total = samples.len() / 2;
    let s = start_frame.min(total);
    let e = end_frame.min(total);
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(N);
    let hann: Vec<f32> = (0..N)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / N as f32).cos()))
        .collect();
    let bin_hz = sr as f32 / N as f32;
    let bin_ranges: [(usize, usize); 7] = BAND_EDGES_HZ.map(|(lo, hi)| {
        (
            ((lo / bin_hz).ceil() as usize).max(1),
            ((hi / bin_hz).ceil() as usize).min(N / 2),
        )
    });
    let mut buf = vec![Complex::new(0.0f32, 0.0); N];
    let mut bands_pow = Vec::new();
    let mut spectral_flatness = Vec::new();
    let mut pos = s;
    while pos + N <= e {
        for i in 0..N {
            let idx = (pos + i) * 2;
            // Pack L and R in one complex transform. Even power below
            // cancels cross terms, retaining out-of-phase stereo content.
            buf[i] = Complex::new(samples[idx], samples[idx + 1]) * hann[i];
        }
        fft.process(&mut buf);
        let power =
            |k: usize| 0.25 * (f64::from(buf[k].norm_sqr()) + f64::from(buf[N - k].norm_sqr()));
        let mut p = [0.0f64; 7];
        for (b, &(lo, hi)) in bin_ranges.iter().enumerate() {
            let mut sum = 0.0f64;
            for k in lo..hi {
                sum += power(k);
            }
            p[b] = sum / (N as f64 * N as f64);
        }
        // Spectral flatness in 300 Hz - 6000 Hz (reverb comb-ringing detector).
        let f_lo = (300.0 / bin_hz).ceil() as usize;
        let f_hi = (6000.0 / bin_hz).floor() as usize;
        let mut log_sum = 0.0f64;
        let mut arith_sum = 0.0f64;
        let count = (f_hi.saturating_sub(f_lo)).max(1);
        for k in f_lo..f_hi.min(N / 2) {
            let mag2 = power(k).max(1e-18);
            log_sum += mag2.ln();
            arith_sum += mag2;
        }
        let geom = (log_sum / count as f64).exp();
        let arith = (arith_sum / count as f64).max(1e-18);
        spectral_flatness.push((geom / arith).clamp(0.0, 1.0));
        bands_pow.push(p);
        pos += HOP;
    }
    SpectrumTrack {
        hop_sec: HOP as f64 / sr as f64,
        bands_pow,
        spectral_flatness,
    }
}

fn power_db(p: f64) -> f64 {
    if p <= 1e-14 {
        -140.0
    } else {
        10.0 * p.log10()
    }
}

/// Measure PCM beat-transient alignment (anti-flam), attack sharpness (FWHM)
/// and beat crest factor (punch) directly on rendered 48 kHz audio.
struct TransientStats {
    beat_count: usize,
    flam_sidelobe_ratio: f64,
    transient_width_ms: f64,
    crest_db: f64,
}

fn measure_transients(samples: &[f32], sr: u32, start_sec: f64, end_sec: f64) -> TransientStats {
    let hop = 128usize; // 2.667 ms at 48 kHz
    let total = samples.len() / 2;
    let s = ((start_sec * sr as f64).round() as usize).min(total);
    let e = ((end_sec * sr as f64).round() as usize).min(total);
    if e <= s + hop * 20 {
        return TransientStats {
            beat_count: 0,
            flam_sidelobe_ratio: 0.0,
            transient_width_ms: 0.0,
            crest_db: 0.0,
        };
    }
    let mut lp = Biquad::lowpass(sr as f64, 180.0);
    let n_hops = (e - s) / hop;
    let mut low_env = Vec::with_capacity(n_hops);
    let mut full_peak = Vec::with_capacity(n_hops);
    let mut full_rms2 = Vec::with_capacity(n_hops);
    for h in 0..n_hops {
        let base = s + h * hop;
        let mut le = 0.0f64;
        let mut fp = 0.0f64;
        let mut fr = 0.0f64;
        for f in 0..hop {
            let idx = (base + f) * 2;
            let mono = 0.5 * (samples[idx] as f64 + samples[idx + 1] as f64);
            let low = lp.process(mono);
            le += low * low;
            fp = fp
                .max(samples[idx].abs() as f64)
                .max(samples[idx + 1].abs() as f64);
            fr += mono * mono;
        }
        low_env.push((le / hop as f64).sqrt());
        full_peak.push(fp);
        full_rms2.push(fr / hop as f64);
    }
    // Positive half-wave flux of low-band amplitude envelope.
    let mut flux = vec![0.0f64; n_hops];
    for i in 1..n_hops {
        flux[i] = (low_env[i] - low_env[i - 1]).max(0.0);
    }
    // Find prominent beat attack peaks (refractory >= 200 ms = 75 hops).
    let hop_ms = hop as f64 * 1000.0 / sr as f64; // 2.667 ms
    let refractory = (200.0 / hop_ms).round() as usize;
    let side_lo = (12.0 / hop_ms).round() as usize; // ~4 hops (10.7 ms)
    let side_hi = (45.0 / hop_ms).round() as usize; // ~17 hops (45.3 ms)
    let local_win = (400.0 / hop_ms).round() as usize;

    let mut median_flux = flux
        .iter()
        .copied()
        .filter(|&v| v > 1e-6)
        .collect::<Vec<_>>();
    let thresh = if median_flux.is_empty() {
        1e9
    } else {
        median_flux.sort_by(f64::total_cmp);
        let med = median_flux[median_flux.len() / 2];
        let p90 = median_flux[(median_flux.len() - 1) * 9 / 10];
        (med * 3.0).max(p90 * 0.45)
    };

    let mut flams = Vec::new();
    let mut widths = Vec::new();
    let mut crests = Vec::new();
    let mut last_peak = 0usize;
    for i in side_hi..n_hops.saturating_sub(side_hi) {
        if flux[i] < thresh {
            continue;
        }
        if flux[i] < flux[i - 1] || flux[i] <= flux[i + 1] {
            continue;
        }
        if !flams.is_empty() && i < last_peak + refractory {
            continue;
        }
        // Confirm local maximum inside ±25 ms before declaring primary beat peak.
        let win_check = (25.0 / hop_ms).round() as usize;
        let max_near = flux[i.saturating_sub(win_check)..=(i + win_check).min(n_hops - 1)]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        if flux[i] + 1e-12 < max_near {
            continue;
        }
        last_peak = i;
        // Measure secondary sidelobe peak in [12 ms, 45 ms] on either side (catches flamming!).
        let mut sidelobe = 0.0f64;
        for d in side_lo..=side_hi {
            if i >= d {
                let j = i - d;
                if flux[j] >= flux[j.saturating_sub(1)] && flux[j] >= flux[(j + 1).min(n_hops - 1)]
                {
                    sidelobe = sidelobe.max(flux[j]);
                }
            }
            let j = i + d;
            if j + 1 < n_hops && flux[j] >= flux[j - 1] && flux[j] >= flux[j + 1] {
                sidelobe = sidelobe.max(flux[j]);
            }
        }
        flams.push((sidelobe / flux[i].max(1e-9)).clamp(0.0, 1.0));

        // Measure FWHM of the flux impulse (catches STFT smearing or close micro-drift).
        let half = flux[i] * 0.5;
        let mut left = i;
        while left > 0 && flux[left] >= half && i - left < side_hi {
            left -= 1;
        }
        let mut right = i;
        while right + 1 < n_hops && flux[right] >= half && right - i < side_hi {
            right += 1;
        }
        widths.push((right - left) as f64 * hop_ms);

        // Beat crest factor: 15 ms local peak vs 400 ms local RMS.
        let pk_lo = i.saturating_sub(2);
        let pk_hi = (i + 4).min(n_hops);
        let pk = full_peak[pk_lo..pk_hi]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        let rms_lo = i.saturating_sub(local_win / 2);
        let rms_hi = (i + local_win / 2).min(n_hops);
        let rms = (full_rms2[rms_lo..rms_hi].iter().sum::<f64>() / (rms_hi - rms_lo).max(1) as f64)
            .sqrt()
            .max(1e-9);
        if pk > 1e-6 {
            crests.push(20.0 * (pk / rms).log10());
        }
    }

    let mean = |v: &[f64]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    TransientStats {
        beat_count: flams.len(),
        flam_sidelobe_ratio: mean(&flams),
        transient_width_ms: mean(&widths),
        crest_db: mean(&crests),
    }
}

/// Measure acoustic timing lag between sharp bass/stem control handoffs and
/// actual low-band energy inflection in the rendered WAV.
fn measure_control_audio_lag_ms(
    routing: &[RoutingRow],
    spec: &SpectrumTrack,
    spec_origin_sec: f64,
    sr: u32,
    launch: f64,
    overlap_end: f64,
) -> Option<f64> {
    if overlap_end - launch < 2.0 || spec.bands_pow.len() < 40 {
        return None;
    }
    let rows: Vec<&RoutingRow> = routing
        .iter()
        .filter(|r| {
            let t = r.frame as f64 / sr as f64;
            t >= launch && t <= overlap_end
        })
        .collect();
    if rows.len() < 8 {
        return None;
    }
    // Find largest single-deck bass stem or low-EQ transition inside overlap.
    let mut best_t = None;
    let mut best_mag = 0.0f64;
    for w in rows.windows(2) {
        let (a, b) = (w[0], w[1]);
        let dt = (b.frame - a.frame) as f64 / sr as f64;
        if dt <= 0.0 {
            continue;
        }
        for d in 0..2 {
            let stem_diff = (b.stems[d][3] - a.stems[d][3]).abs() as f64;
            let eq_diff = ((b.eq[d][0] - a.eq[d][0]).abs() / 24.0) as f64;
            let mag = stem_diff.max(eq_diff);
            if mag > best_mag && mag >= 0.12 {
                best_mag = mag;
                best_t = Some(0.5 * (a.frame + b.frame) as f64 / sr as f64);
            }
        }
    }
    let control_t = best_t?;
    // Locate nearest acoustic low-band (Sub+Bass) spectral flux peak in [-150ms, +300ms].
    let center_idx = ((control_t - spec_origin_sec) / spec.hop_sec).round() as isize;
    let lo_off = (-0.15 / spec.hop_sec).round() as isize;
    let hi_off = (0.30 / spec.hop_sec).round() as isize;
    let mut best_diff = 0.0f64;
    let mut best_off = 0isize;
    for off in lo_off..=hi_off {
        let idx = center_idx + off;
        if idx < 4 || (idx as usize) + 4 >= spec.bands_pow.len() {
            continue;
        }
        let i = idx as usize;
        let before: f64 = spec.bands_pow[i - 4..i]
            .iter()
            .map(|b| b[0] + b[1])
            .sum::<f64>()
            / 4.0;
        let after: f64 = spec.bands_pow[i..i + 4]
            .iter()
            .map(|b| b[0] + b[1])
            .sum::<f64>()
            / 4.0;
        let diff = (power_db(after) - power_db(before)).abs();
        if diff > best_diff {
            best_diff = diff;
            best_off = off;
        }
    }
    if best_diff < 1.5 {
        return None;
    }
    Some(best_off as f64 * spec.hop_sec * 1000.0)
}

fn export_clip(
    samples: &[f32],
    sr: u32,
    start_sec: f64,
    end_sec: f64,
    path: &Path,
) -> Result<(), Box<dyn Error>> {
    let total = samples.len() / 2;
    let s = ((start_sec.max(0.0) * sr as f64).round() as usize).min(total);
    let e = ((end_sec * sr as f64).round() as usize).min(total);
    let mut writer = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )?;
    for f in s..e {
        writer.write_sample(samples[f * 2])?;
        writer.write_sample(samples[f * 2 + 1])?;
    }
    writer.finalize()?;
    Ok(())
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 6 {
        return Err(
            "Usage: perceptual-bench WAV AUDIT.json ROUTING.jsonl ANALYSES.json PLANS.json OUTPUT.json [--clips-dir DIR]"
                .into(),
        );
    }
    let wav_path = Path::new(&args[0]);
    let audit_val: Value = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let audit = parse_audit(&audit_val)?;
    let routing_file = BufReader::new(File::open(&args[2])?);
    let mut routing = Vec::new();
    for line in routing_file.lines() {
        let line = line?;
        if !line.trim().is_empty() {
            let v: Value = serde_json::from_str(&line)?;
            routing.push(parse_routing(&v));
        }
    }
    let analysis_bytes = std::fs::read(&args[3])?;
    let analyses_sha256 = sha256(&analysis_bytes);
    let _: Vec<TrackAnalysis> = serde_json::from_slice(&analysis_bytes)?;
    drop(analysis_bytes);
    let plan_bytes = std::fs::read(&args[4])?;
    let plans_sha256 = sha256(&plan_bytes);
    let plans: Vec<MixPlan> = serde_json::from_slice(&plan_bytes)?;
    let out_path = Path::new(&args[5]);
    let clips_dir = args
        .windows(2)
        .find(|w| w[0] == "--clips-dir")
        .map(|w| Path::new(&w[1]).to_path_buf());
    if let Some(dir) = &clips_dir {
        std::fs::create_dir_all(dir)?;
    }

    let mut reader = hound::WavReader::open(wav_path)?;
    let spec = reader.spec();
    if spec.channels != 2 || spec.sample_rate != 48000 || spec.sample_rate != audit.sample_rate {
        return Err("Expected 48 kHz stereo WAV matching audit sample_rate".into());
    }
    let samples: Vec<f32> = reader.samples::<f32>().collect::<Result<_, _>>()?;
    if samples.iter().any(|s| !s.is_finite()) {
        return Err("Non-finite rendered sample".into());
    }
    let sr = spec.sample_rate;
    let total_sec = (samples.len() / 2) as f64 / sr as f64;

    let k_power = compute_k_power_50ms(&samples, sr);
    let set_true_peak_dbtp = true_peak_dbtp(&samples, 0, samples.len() / 2);

    if plans.len() != audit.transitions.len() || audit.frames != (samples.len() / 2) as u64 {
        return Err("Mismatched plans, audit or PCM".into());
    }
    let intervals: Vec<_> = audit
        .transitions
        .iter()
        .zip(&plans)
        .map(|(t, p)| continuity::interval(t.launch, p))
        .collect();
    let mut transition_reports = Vec::new();
    for (idx, tr) in audit.transitions.iter().enumerate() {
        let plan = &plans[idx];
        if !plan
            .summary
            .as_ref()
            .is_some_and(|s| [s.pair.0 .0 as i64, s.pair.1 .0 as i64] == tr.pair)
        {
            return Err("Plan pair does not match audit".into());
        }
        // Reconstruct both boundaries even for older audit files: "launch"
        // may begin with A alone and the filter-swap release can outlast n.
        let (launch, overlap_end) = intervals[idx];
        if !(0.0..=total_sec).contains(&launch)
            || !(launch..=total_sec + 0.01).contains(&overlap_end)
        {
            return Err("Transition outside rendered audio".into());
        }
        let overlap_sec = (overlap_end - launch).max(0.0);

        let hop_at = |sec: f64| -> usize {
            ((sec * 20.0).round().max(0.0) as usize).min(k_power.len().saturating_sub(1))
        };
        let pre_lo = hop_at((launch - 4.0).max(0.0));
        let pre_hi = hop_at((launch - 0.2).max(0.0));
        let post_lo = hop_at((overlap_end + 0.2).min(total_sec));
        let post_hi = hop_at((overlap_end + 4.0).min(total_sec));
        let mix_lo = hop_at((launch - 0.5).max(0.0));
        let mix_hi = hop_at((overlap_end + 0.5).min(total_sec));

        let momentary_slice = |lo: usize, hi: usize| -> Vec<f64> {
            (lo..hi)
                .map(|h| window_lufs(&k_power, h, 8)) // 8 * 50 ms = 400 ms
                .filter(|v| *v > -70.0)
                .collect()
        };
        let step_slice = |lo: usize, hi: usize| -> Vec<f64> {
            // 200 ms step (4 hops) of 400 ms momentary LUFS
            (lo..hi.saturating_sub(4))
                .map(|h| {
                    let a = window_lufs(&k_power, h, 8);
                    let b = window_lufs(&k_power, h + 4, 8);
                    if a > -70.0 && b > -70.0 {
                        (b - a).abs()
                    } else {
                        0.0
                    }
                })
                .collect()
        };

        let pre_m = momentary_slice(pre_lo, pre_hi);
        let post_m = momentary_slice(post_lo, post_hi);
        let mix_m = momentary_slice(mix_lo, mix_hi);
        let pre_med = percentile(pre_m.clone(), 0.5);
        let post_med = percentile(post_m.clone(), 0.5);
        let pre_step_p95 = percentile(step_slice(pre_lo, pre_hi), 0.95);
        let post_step_p95 = percentile(step_slice(post_lo, post_hi), 0.95);
        let natural_step = pre_step_p95.max(post_step_p95);
        let mix_steps = step_slice(mix_lo, mix_hi);
        let max_momentary_step_lu = mix_steps.iter().copied().fold(0.0f64, f64::max);
        let excess_step_lu = (max_momentary_step_lu - natural_step).max(0.0);

        let mix_min = mix_m.iter().copied().fold(f64::INFINITY, f64::min);
        let mix_max = mix_m.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let loudness_dip_lu = if mix_min.is_finite() && pre_med > -70.0 && post_med > -70.0 {
            (pre_med.min(post_med) - mix_min).max(0.0)
        } else {
            0.0
        };
        let loudness_surge_lu = if mix_max.is_finite() && pre_med > -70.0 && post_med > -70.0 {
            (mix_max - pre_med.max(post_med)).max(0.0)
        } else {
            0.0
        };

        // 3s short-term LUFS range across transition ±2s.
        let st_lo = hop_at((launch - 2.0).max(0.0));
        let st_hi = hop_at((overlap_end + 2.0).min(total_sec));
        let st_vals: Vec<f64> = (st_lo..st_hi)
            .map(|h| window_lufs(&k_power, h, 60)) // 60 * 50ms = 3s
            .filter(|v| *v > -70.0)
            .collect();
        let short_term_range_lu = if st_vals.len() >= 2 {
            let mn = st_vals.iter().copied().fold(f64::INFINITY, f64::min);
            let mx = st_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (mx - mn).max(0.0)
        } else {
            0.0
        };

        // 7-band perceptual spectrum on [launch - 4s, overlap_end + 4s].
        let win_start_sec = (launch - 4.0).max(0.0);
        let win_end_sec = (overlap_end + 4.0).min(total_sec);
        let spectrum = compute_7band_spectrum(
            &samples,
            sr,
            (win_start_sec * sr as f64).round() as usize,
            (win_end_sec * sr as f64).round() as usize,
        );
        let s_idx = |sec: f64| -> usize {
            (((sec - win_start_sec) / spectrum.hop_sec).round().max(0.0) as usize)
                .min(spectrum.bands_pow.len().saturating_sub(1))
        };
        let band_roll_db = |lo_s: f64, hi_s: f64, band_mask: &[usize]| -> Vec<f64> {
            let a = s_idx(lo_s);
            let b = s_idx(hi_s);
            let win = (0.4 / spectrum.hop_sec).round().max(1.0) as usize;
            let mut vals = Vec::new();
            for i in a..b {
                let end = (i + 1).min(spectrum.bands_pow.len());
                let start = end.saturating_sub(win);
                if end <= start {
                    continue;
                }
                let avg: f64 = spectrum.bands_pow[start..end]
                    .iter()
                    .map(|row| band_mask.iter().map(|&m| row[m]).sum::<f64>())
                    .sum::<f64>()
                    / (end - start) as f64;
                vals.push(power_db(avg));
            }
            vals
        };

        let excess_band_db = |mask: &[usize]| -> f64 {
            let pre_b = band_roll_db(win_start_sec, (launch - 0.2).max(win_start_sec), mask);
            let post_b = band_roll_db((overlap_end + 0.2).min(win_end_sec), win_end_sec, mask);
            let mix_b = band_roll_db(launch, overlap_end.max(launch + 0.4), mask);
            let ref_hi = percentile(pre_b, 0.85).max(percentile(post_b, 0.85));
            let mix_hi = percentile(mix_b, 0.95);
            if ref_hi > -100.0 && mix_hi > -100.0 {
                (mix_hi - ref_hi).max(0.0)
            } else {
                0.0
            }
        };
        let low_doubling_db = excess_band_db(&[0, 1]);
        let mud_buildup_db = excess_band_db(&[2]);
        let vocal_masking_db = excess_band_db(&[4]);

        // Spectral seam discontinuity at launch & overlap_end vs solo baseline.
        let seam_jump = |at_sec: f64| -> f64 {
            let half = (0.2 / spectrum.hop_sec).round().max(1.0) as usize;
            let c = s_idx(at_sec);
            let mut max_d = 0.0f64;
            let lo = c.saturating_sub(half * 2).max(half);
            let hi = (c + half * 2).min(spectrum.bands_pow.len().saturating_sub(half + 1));
            for i in lo..=hi {
                let mut sq = 0.0f64;
                for b in 0..7 {
                    let p0: f64 = spectrum.bands_pow[i - half..i]
                        .iter()
                        .map(|r| r[b])
                        .sum::<f64>()
                        / half as f64;
                    let p1: f64 = spectrum.bands_pow[i..i + half]
                        .iter()
                        .map(|r| r[b])
                        .sum::<f64>()
                        / half as f64;
                    let d = (power_db(p1).max(-80.0) - power_db(p0).max(-80.0)).abs();
                    sq += d * d;
                }
                max_d = max_d.max((sq / 7.0).sqrt());
            }
            max_d
        };
        let seam_spectral_jump_db = seam_jump(launch).max(seam_jump(overlap_end));

        // PCM beat-transient alignment, flamming & punch retention.
        let pre_tr = measure_transients(&samples, sr, (launch - 8.0).max(0.0), launch);
        let mix_tr = if overlap_sec >= 2.0 {
            measure_transients(&samples, sr, launch, overlap_end)
        } else {
            TransientStats {
                beat_count: 0,
                flam_sidelobe_ratio: 0.0,
                transient_width_ms: 0.0,
                crest_db: 0.0,
            }
        };
        let post_tr = measure_transients(
            &samples,
            sr,
            (overlap_end + 0.4).min(total_sec),
            (overlap_end + 8.4).min(total_sec),
        );
        let flam_excess = if mix_tr.beat_count >= 3 && pre_tr.beat_count >= 3 {
            (mix_tr.flam_sidelobe_ratio
                - pre_tr.flam_sidelobe_ratio.max(post_tr.flam_sidelobe_ratio))
            .max(0.0)
        } else {
            0.0
        };
        let width_excess_ms = if mix_tr.beat_count >= 3 && pre_tr.beat_count >= 3 {
            (mix_tr.transient_width_ms - pre_tr.transient_width_ms.max(post_tr.transient_width_ms))
                .max(0.0)
        } else {
            0.0
        };
        let punch_loss_db = if mix_tr.beat_count >= 3 && pre_tr.beat_count >= 3 {
            (pre_tr.crest_db.min(post_tr.crest_db) - mix_tr.crest_db).max(0.0)
        } else {
            0.0
        };

        let control_audio_lag_ms = measure_control_audio_lag_ms(
            &routing,
            &spectrum,
            win_start_sec,
            sr,
            launch,
            overlap_end,
        );

        // FX tail flatness / smoothness (higher flatness = smoother diffused reverb, less comb ringing).
        let fx_tail_flatness = if plan.send_fx.is_some() {
            let a = s_idx(overlap_end);
            let b = s_idx((overlap_end + 1.5).min(win_end_sec));
            if b > a + 4 {
                let sum: f64 = spectrum.spectral_flatness[a..b].iter().sum();
                Some(sum / (b - a) as f64)
            } else {
                None
            }
        } else {
            None
        };

        // Limiter & compressor GR during overlap.
        let mut lim_max = 0.0f32;
        let mut lim_sum = 0.0f64;
        let mut comp_max = 0.0f32;
        let mut lim_cnt = 0usize;
        for row in &routing {
            let t = row.frame as f64 / sr as f64;
            if t >= launch - 0.25 && t <= overlap_end + 0.25 {
                lim_max = lim_max.max(row.limiter_gr_db);
                comp_max = comp_max.max(row.compressor_gr_db);
                lim_sum += row.limiter_gr_db as f64;
                lim_cnt += 1;
            }
        }
        let tp = true_peak_dbtp(
            &samples,
            ((launch - 1.0).max(0.0) * sr as f64).round() as usize,
            ((overlap_end + 1.0).min(total_sec) * sr as f64).round() as usize,
        );

        if let Some(dir) = &clips_dir {
            let clip_path = dir.join(format!("t{:02}_{}_{}.wav", idx, tr.pair[0], tr.pair[1]));
            export_clip(
                &samples,
                sr,
                (launch - 3.0).max(0.0),
                (overlap_end + 3.0).min(total_sec),
                &clip_path,
            )?;
        }

        let mut continuity =
            continuity::report(&spectrum, win_start_sec, &k_power, launch, overlap_end);
        continuity["landing"] = continuity::landing(&samples, sr, tr.launch, plan);
        let profile = profile::measure(&spectrum, win_start_sec, &k_power, &intervals, idx, plan);
        transition_reports.push(serde_json::json!({
            "index": idx,
            "pair": tr.pair,
            "strategy": plan.summary.as_ref().map(|s| format!("{:?}", s.strategy)),
            "length_bars": plan.summary.as_ref().map_or(0, |s| s.length_bars),
            "overlap_seconds": overlap_sec,
            "incoming_start": launch,
            "overlap_end": overlap_end,
            "continuity": continuity,
            "profile": profile,
            "preparation_seconds": tr.preparation_seconds,
            "available_lead_seconds": tr.available_lead_seconds,
            "has_send_fx": plan.send_fx.is_some(),
            "loudness": {
                "pre_median_lufs": pre_med,
                "post_median_lufs": post_med,
                "max_momentary_step_lu": max_momentary_step_lu,
                "natural_step_p95_lu": natural_step,
                "excess_step_lu": excess_step_lu,
                "loudness_dip_lu": loudness_dip_lu,
                "loudness_surge_lu": loudness_surge_lu,
                "short_term_range_lu": short_term_range_lu,
                "true_peak_dbtp": tp,
            },
            "spectrum": {
                "low_doubling_db": low_doubling_db,
                "mud_buildup_db": mud_buildup_db,
                "vocal_masking_db": vocal_masking_db,
                "seam_spectral_jump_db": seam_spectral_jump_db,
            },
            "transients": {
                "overlap_beats": mix_tr.beat_count,
                "pre_flam_ratio": pre_tr.flam_sidelobe_ratio,
                "overlap_flam_ratio": mix_tr.flam_sidelobe_ratio,
                "flam_excess": flam_excess,
                "overlap_width_ms": mix_tr.transient_width_ms,
                "width_excess_ms": width_excess_ms,
                "pre_crest_db": pre_tr.crest_db,
                "overlap_crest_db": mix_tr.crest_db,
                "post_crest_db": post_tr.crest_db,
                "punch_loss_db": punch_loss_db,
            },
            "timing": {
                "control_audio_lag_ms": control_audio_lag_ms,
            },
            "fx": {
                "tail_flatness": fx_tail_flatness,
            },
            "dynamics": {
                "limiter_gr_max_db": lim_max,
                "limiter_gr_mean_db": if lim_cnt > 0 { lim_sum / lim_cnt as f64 } else { 0.0 },
                "compressor_gr_max_db": comp_max,
            },
        }));
    }

    let report = serde_json::json!({
        "version": 3,
        "analyses_sha256": analyses_sha256,
        "plans_sha256": plans_sha256,
        "sample_rate": sr,
        "frames": audit.frames,
        "duration_seconds": total_sec,
        "sample_peak": audit.sample_peak,
        "true_peak_dbtp": set_true_peak_dbtp,
        "transitions": transition_reports,
    });
    std::fs::write(out_path, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "perceptual-bench: {} transitions analyzed ({:.1}s, true_peak={:.2} dBTP)",
        transition_reports.len(),
        total_sec,
        set_true_peak_dbtp
    );
    Ok(())
}
