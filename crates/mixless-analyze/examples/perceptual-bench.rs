//! Perceptual rendered-PCM benchmark for AutoMix transitions.
//!
//! Reads a rendered stereo float WAV together with `render-set` metadata
//! (`audit.json`, `routing.jsonl`), track analyses and plans, then measures
//! physical audio smoothness, 7-band spectral balance/masking, PCM beat-transient
//! alignment (anti-flam & punch retention), control-to-audio lag, FX tail
//! roughness and limiter activity.
//!
//! Usage:
//!   perceptual-bench WAV AUDIT.json ROUTING.jsonl ANALYSES.json PLANS.json OUTPUT.json [--sources PATHS.json] [--clips-dir DIR]

#[path = "perceptual/continuity.rs"]
mod continuity;
#[path = "perceptual/dsp.rs"]
mod dsp;
#[path = "perceptual/originals.rs"]
mod originals;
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
    position: Option<originals::Position>,
    frame: u64,
    xfader: f32,
    playing: [bool; 2],
    faders: [f32; 2],
    gain_db: [f32; 2],
    stems: [[f32; 6]; 2],
    eq: [[f32; 3]; 2],
    limiter_gr_db: f32,
    compressor_gr_db: f32,
}

impl RoutingRow {
    fn deck_audible_gain(&self, d: usize) -> f32 {
        if !self.playing[d] {
            return 0.0;
        }
        let xf = if d == 0 {
            ((1.0 - self.xfader) * 0.5).clamp(0.0, 1.0).sqrt()
        } else {
            ((1.0 + self.xfader) * 0.5).clamp(0.0, 1.0).sqrt()
        };
        xf * self.faders[d].clamp(0.0, 1.0) * 10.0f32.powf(self.gain_db[d] / 20.0)
    }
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
    let mut stems = [[1.0f32; 6]; 2];
    if let Some(arr) = v["stems"].as_array() {
        for (d, deck) in arr.iter().take(2).enumerate() {
            if let Some(vals) = deck.as_array() {
                for (s, val) in vals.iter().take(6).enumerate() {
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
    let mut playing = [true; 2];
    if let Some(arr) = v["playing"].as_array() {
        for (d, val) in arr.iter().take(2).enumerate() {
            playing[d] = val.as_bool().unwrap_or(true);
        }
    }
    let mut faders = [1.0f32; 2];
    if let Some(arr) = v["faders"].as_array() {
        for (d, val) in arr.iter().take(2).enumerate() {
            faders[d] = val.as_f64().unwrap_or(1.0) as f32;
        }
    }
    let mut gain_db = [0.0f32; 2];
    if let Some(arr) = v["gain"].as_array() {
        for (d, val) in arr.iter().take(2).enumerate() {
            gain_db[d] = val.as_f64().unwrap_or(0.0) as f32;
        }
    }
    RoutingRow {
        position: originals::Position::parse(v),
        frame: v["frame"].as_u64().unwrap_or(0),
        xfader: v["xfader"].as_f64().unwrap_or(0.0) as f32,
        playing,
        faders,
        gain_db,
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

    /// 2nd-order Butterworth high-pass for transient band isolation.
    fn highpass(sr: f64, cutoff: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * cutoff / sr;
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let cos = w0.cos();
        let a0 = 1.0 + alpha;
        Self::new(
            (1.0 + cos) * 0.5 / a0,
            -(1.0 + cos) / a0,
            (1.0 + cos) * 0.5 / a0,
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
            "Usage: perceptual-bench WAV AUDIT.json ROUTING.jsonl ANALYSES.json PLANS.json OUTPUT.json [--sources PATHS.json] [--clips-dir DIR]"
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
            if audit_val["six_stems"] == true
                && !v["stems"].as_array().is_some_and(|decks| {
                    decks.len() == 2
                        && decks.iter().all(|d| {
                            d.as_array()
                                .is_some_and(|g| g.len() == 6 && g.iter().all(Value::is_number))
                        })
                })
            {
                return Err("Expected six gains per deck in routing log".into());
            }
            routing.push(parse_routing(&v));
        }
    }
    let analysis_bytes = std::fs::read(&args[3])?;
    let analyses_sha256 = sha256(&analysis_bytes);
    let analyses: Vec<TrackAnalysis> = serde_json::from_slice(&analysis_bytes)?;
    if analyses.iter().any(|a| {
        a.stems.as_ref().is_some_and(|s| s.six_lanes()) != (audit_val["six_stems"] == true)
    }) {
        return Err("Rendered layout and analyses differ".into());
    }
    drop(analysis_bytes);
    let plan_bytes = std::fs::read(&args[4])?;
    let plans_sha256 = sha256(&plan_bytes);
    let plans: Vec<MixPlan> = serde_json::from_slice(&plan_bytes)?;
    let out_path = Path::new(&args[5]);
    let mut sources = None;
    let mut clips_dir = None;
    for flag in args[6..].chunks(2) {
        match flag {
            [key, path] if key == "--sources" && sources.is_none() => {
                sources = Some(Path::new(path))
            }
            [key, path] if key == "--clips-dir" && clips_dir.is_none() => {
                clips_dir = Some(Path::new(path))
            }
            _ => return Err("Unknown, duplicated or incomplete measurement option".into()),
        }
    }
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
        let pre_med = percentile(pre_m, 0.5);
        let post_med = percentile(post_m, 0.5);
        let pre_step_p95 = percentile(step_slice(pre_lo, pre_hi), 0.95);
        let post_step_p95 = percentile(step_slice(post_lo, post_hi), 0.95);
        let natural_step = pre_step_p95.max(post_step_p95);
        let mix_steps = step_slice(mix_lo, mix_hi);
        let max_momentary_step_lu = mix_steps.iter().copied().fold(0.0f64, f64::max);
        let excess_step_lu = (max_momentary_step_lu - natural_step).max(0.0);

        let (loudness_dip_lu, loudness_surge_lu) =
            dsp::measure_loudness_excursions_lu(&k_power, hop_at, launch, overlap_end, total_sec);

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
            let ref_hi = percentile(pre_b, 0.90).max(percentile(post_b, 0.90));
            let mix_hi = percentile(mix_b, 0.90);
            if ref_hi > -100.0 && mix_hi > -100.0 {
                (mix_hi - ref_hi).max(0.0)
            } else {
                0.0
            }
        };
        let low_doubling_db = excess_band_db(&[0, 1]);
        let mud_buildup_db = excess_band_db(&[2]);
        let solo_band4_p90 = percentile(
            band_roll_db(win_start_sec, (launch - 0.2).max(win_start_sec), &[4]),
            0.90,
        )
        .max(percentile(
            band_roll_db((overlap_end + 0.2).min(win_end_sec), win_end_sec, &[4]),
            0.90,
        ));
        let band4_win = (0.4 / spectrum.hop_sec).round().max(1.0) as usize;
        let vocal_masking_db = dsp::measure_vocal_masking_db(
            &analyses,
            &routing,
            plan,
            tr.pair,
            idx,
            tr.launch,
            launch,
            overlap_end,
            sr,
            solo_band4_p90,
            |wall_sec| {
                let end = (s_idx(wall_sec) + 1).min(spectrum.bands_pow.len());
                let start = end.saturating_sub(band4_win);
                (end > start).then(|| {
                    let avg = spectrum.bands_pow[start..end]
                        .iter()
                        .map(|row| row[4])
                        .sum::<f64>()
                        / (end - start) as f64;
                    power_db(avg)
                })
            },
        );

        let seam_spectral_jump_db = dsp::measure_seam_spectral_jump_db(
            &spectrum,
            win_start_sec,
            win_end_sec,
            launch,
            overlap_end,
        );

        // Dual-band PCM beat-transient alignment (ripple-free kick + upper percussion),
        // flamming & punch retention.
        let pre_tr = dsp::measure_transients(&samples, sr, (launch - 8.0).max(0.0), launch);
        let mix_tr = if overlap_sec >= 2.0 {
            dsp::measure_transients(&samples, sr, launch, overlap_end)
        } else {
            dsp::DualTransients::default()
        };
        let post_tr = dsp::measure_transients(
            &samples,
            sr,
            (overlap_end + 0.4).min(total_sec),
            (overlap_end + 8.4).min(total_sec),
        );
        let tr_cmp = dsp::compare_transients(pre_tr, mix_tr, post_tr);

        let control_audio_lag_ms = dsp::measure_control_audio_lag_ms(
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
                "overlap_beats": tr_cmp.overlap_beats,
                "pre_flam_ratio": tr_cmp.pre_flam_ratio,
                "overlap_flam_ratio": tr_cmp.overlap_flam_ratio,
                "flam_excess": tr_cmp.flam_excess,
                "overlap_width_ms": tr_cmp.overlap_width_ms,
                "width_excess_ms": tr_cmp.width_excess_ms,
                "pre_crest_db": tr_cmp.pre_crest_db,
                "overlap_crest_db": tr_cmp.overlap_crest_db,
                "post_crest_db": tr_cmp.post_crest_db,
                "punch_loss_db": tr_cmp.punch_loss_db,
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

    drop(samples);
    let mut report = serde_json::json!({
        "version": if sources.is_some() { 4 } else { 3 },
        "analyses_sha256": analyses_sha256,
        "plans_sha256": plans_sha256,
        "sample_rate": sr,
        "frames": audit.frames,
        "duration_seconds": total_sec,
        "sample_peak": audit.sample_peak,
        "true_peak_dbtp": set_true_peak_dbtp,
        "transitions": transition_reports,
    });
    if let Some(paths) = sources {
        let hashes = originals::attach(paths, &analyses, &routing, &audit_val, &mut report)?;
        report["source_blake3"] = serde_json::json!(hashes);
        report["source_hashes_checked"] = Value::Bool(audit_val.get("source_blake3").is_some());
    }
    std::fs::write(out_path, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "perceptual-bench: {} transitions analyzed ({:.1}s, true_peak={:.2} dBTP)",
        transition_reports.len(),
        total_sec,
        set_true_peak_dbtp
    );
    Ok(())
}
