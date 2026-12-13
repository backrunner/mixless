mod clock;
mod meter;
mod moments;
mod tempo;
mod tonal;
pub(crate) use tonal::bar_chord;
#[cfg(test)]
mod validation;
use tempo::tempo;

use mixless_protocol::{
    BarFeature, SectionLabel as S, TempoMap, TempoSegment, TrackAnalysis, TrackId,
};
use rustfft::{num_complex::Complex, FftPlanner};
const SR: f32 = 22050.;
const FFT: usize = 2048;
const HOP: usize = 256;
// Bump whenever bar structure labels or cue-facing features change; cached
// analyses from older classifiers must not drive Automix.
pub const ANALYSIS_VERSION: u32 = 33;

#[derive(Default, Clone)]
struct Frame {
    time: f32,
    rms: f32,
    peak: f32,
    band: [f32; 3],
    chroma: [f32; 12],
    onset: f32,
    low_onset: f32,
    tonal_risk: f32,
    pitch_midi: Option<f32>,
}

#[cfg(test)]
pub(crate) fn analyze(id: TrackId, stereo: &[f32], sr: u32) -> TrackAnalysis {
    analyze_with_structure(id, stereo, sr, true)
}

pub(crate) fn analyze_with_structure(
    id: TrackId,
    stereo: &[f32],
    sr: u32,
    run_structure: bool,
) -> TrackAnalysis {
    let duration = stereo.len() as f32 / 2. / sr.max(1) as f32;
    let mut mono = Vec::with_capacity((duration * SR) as usize);
    let (mut left, mut right, mut combined) = (0f64, 0f64, 0f64);
    for frame in stereo.chunks_exact(2) {
        left += (frame[0] as f64).powi(2);
        right += (frame[1] as f64).powi(2);
        combined += ((frame[0] as f64 + frame[1] as f64) * 0.5).powi(2);
    }
    let dominant = (combined < left.max(right) * 0.01).then_some(if left >= right { 0 } else { 1 });
    // Area downsampling averages each source interval, preserving DC and RMS
    // envelopes; spectral features above 8 kHz are deliberately discarded.
    let out_len = (duration * SR) as usize;
    let total_frames = stereo.len() / 2;
    if sr == 44_100 && out_len * 2 <= total_frames {
        match dominant {
            None => {
                for i in 0..out_len {
                    let j = i * 4;
                    let s0 = (stereo[j] + stereo[j + 1]) * 0.5;
                    let s1 = (stereo[j + 2] + stereo[j + 3]) * 0.5;
                    mono.push((s0 + s1) * 0.5);
                }
            }
            Some(c) => {
                for i in 0..out_len {
                    let j = i * 4 + c;
                    mono.push((stereo[j] + stereo[j + 2]) * 0.5);
                }
            }
        }
    } else if sr == 22_050 && out_len <= total_frames {
        match dominant {
            None => {
                for i in 0..out_len {
                    mono.push((stereo[i * 2] + stereo[i * 2 + 1]) * 0.5);
                }
            }
            Some(c) => {
                for i in 0..out_len {
                    mono.push(stereo[i * 2 + c]);
                }
            }
        }
    } else {
        match dominant {
            None => {
                for i in 0..out_len {
                    let a = (i as f64 * sr as f64 / SR as f64) as usize;
                    let b = (((i + 1) as f64 * sr as f64 / SR as f64) as usize)
                        .max(a + 1)
                        .min(total_frames);
                    let mut sum = 0.;
                    for j in a..b {
                        sum += (stereo[j * 2] + stereo[j * 2 + 1]) * 0.5;
                    }
                    mono.push(if b > a { sum / (b - a) as f32 } else { 0. });
                }
            }
            Some(c) => {
                for i in 0..out_len {
                    let a = (i as f64 * sr as f64 / SR as f64) as usize;
                    let b = (((i + 1) as f64 * sr as f64 / SR as f64) as usize)
                        .max(a + 1)
                        .min(total_frames);
                    let mut sum = 0.;
                    for j in a..b {
                        sum += stereo[j * 2 + c];
                    }
                    mono.push(if b > a { sum / (b - a) as f32 } else { 0. });
                }
            }
        }
    }
    let mut planner = FftPlanner::new();
    let fft = planner.plan_fft_forward(FFT);
    let window: Vec<_> = (0..FFT)
        .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / FFT as f32).cos())
        .collect();
    let mut complex = vec![Complex::new(0., 0.); FFT];
    let mut scratch = vec![Complex::new(0., 0.); fft.get_inplace_scratch_len()];
    let mut previous = vec![0.; FFT / 2];
    let mut previous_low = 0.;
    let limit = mono.len().saturating_sub(FFT);
    let num_frames = if limit == 0 { 0 } else { (limit - 1) / HOP + 1 };
    let mut frames = Vec::with_capacity(num_frames);
    let bins: Vec<_> = (2..FFT / 2 - 1)
        .map(|k| {
            let hz = k as f32 * SR / FFT as f32;
            (
                k,
                hz,
                if hz < 150. {
                    0
                } else if hz < 2000. {
                    1
                } else {
                    2
                },
                ((69. + 12. * (hz / 440.).log2()).round() as i32).rem_euclid(12) as usize,
            )
        })
        .take_while(|(_, hz, _, _)| *hz <= 8000.)
        .collect();
    let max_k = bins.last().map_or(0, |b| b.0) + 1;
    let mut spec0 = vec![Complex::new(0f32, 0f32); max_k + 1];
    let mut spec1 = vec![Complex::new(0f32, 0f32); max_k + 1];
    let mut finish_frame = |mut frame: Frame, spec: &[Complex<f32>]| {
        let mut harmonic = 0.;
        let mut ridge_power = 0.;
        let mut total = 0.;
        for &(k, hz, band, pc) in &bins {
            let power = spec[k].norm_sqr();
            let mag = power.sqrt();
            frame.band[band] += power;
            total += power;
            frame.onset += (mag - previous[k]).max(0.);
            previous[k] = mag;
            if (100.0..4000.0).contains(&hz)
                && power > spec[k - 1].norm_sqr() * 1.5
                && power > spec[k + 1].norm_sqr() * 1.5
            {
                frame.chroma[pc] += power;
                if hz >= 180. && hz <= 2500. && power > ridge_power {
                    ridge_power = power;
                    let l = spec[k - 1].norm().max(1e-12).ln();
                    let c = mag.max(1e-12).ln();
                    let r = spec[k + 1].norm().max(1e-12).ln();
                    let delta = (0.5 * (l - r) / (l - 2. * c + r).min(-1e-6)).clamp(-0.5, 0.5);
                    frame.pitch_midi =
                        Some(69. + 12. * (((k as f32 + delta) * SR / FFT as f32) / 440.).log2());
                }
                if hz > 180. && hz < 3000. {
                    harmonic += power;
                }
            }
        }
        let low_mag = frame.band[0].sqrt();
        frame.low_onset = (low_mag - previous_low).max(0.);
        previous_low = low_mag;
        // Risk of sustained foreground (voice OR lead instrument), not a claim
        // of source separation. False positives intentionally shorten overlaps.
        frame.tonal_risk = (harmonic / total.max(1e-12) * 2.).clamp(0., 1.);
        let total_chroma = frame.chroma.iter().sum::<f32>();
        if total_chroma > 0. {
            for c in &mut frame.chroma {
                *c /= total_chroma;
            }
        }
        frames.push(frame);
    };
    // Pack two consecutive real STFT frames into the real and imaginary parts
    // of a single complex FFT, halving FFT work with mathematically exact output.
    let mut start = 0usize;
    while start < limit {
        let next = start + HOP;
        if next < limit {
            let mut f0 = Frame {
                time: (start + FFT / 2) as f32 / SR,
                ..Default::default()
            };
            let mut f1 = Frame {
                time: (next + FFT / 2) as f32 / SR,
                ..Default::default()
            };
            let s0 = &mono[start..start + FFT];
            let s1 = &mono[next..next + FFT];
            for n in 0..FFT {
                let x = s0[n];
                let y = s1[n];
                let w = window[n];
                f0.rms += x * x;
                f0.peak = f0.peak.max(x.abs());
                f1.rms += y * y;
                f1.peak = f1.peak.max(y.abs());
                complex[n] = Complex::new(x * w, y * w);
            }
            f0.rms = (f0.rms / FFT as f32).sqrt();
            f1.rms = (f1.rms / FFT as f32).sqrt();
            fft.process_with_scratch(&mut complex, &mut scratch);
            for k in 1..=max_k {
                let a = complex[k];
                let b = complex[FFT - k].conj();
                spec0[k] = Complex::new(0.5 * (a.re + b.re), 0.5 * (a.im + b.im));
                spec1[k] = Complex::new(0.5 * (a.im - b.im), 0.5 * (b.re - a.re));
            }
            finish_frame(f0, &spec0);
            finish_frame(f1, &spec1);
            start += HOP * 2;
        } else {
            let mut f0 = Frame {
                time: (start + FFT / 2) as f32 / SR,
                ..Default::default()
            };
            let s0 = &mono[start..start + FFT];
            for n in 0..FFT {
                let x = s0[n];
                f0.rms += x * x;
                f0.peak = f0.peak.max(x.abs());
                complex[n] = Complex::new(x * window[n], 0.);
            }
            f0.rms = (f0.rms / FFT as f32).sqrt();
            fft.process_with_scratch(&mut complex, &mut scratch);
            finish_frame(f0, &complex[..=max_k]);
            start += HOP;
        }
    }
    let (bpm, phase, confidence) = tempo(&frames, duration);
    let tonal = tonal::analyze(&mono);
    let (key, camelot, key_confidence) = tonal.key.clone();
    // Estimate tempo independently for each phrase. A single global BPM is
    // retained as a fallback, while the beat timestamps follow the local
    // periods so accelerando/section changes do not accumulate phase error.
    let phrase_beats = 16usize;
    let low_mean = frames.iter().map(|f| f.low_onset).sum::<f32>() / frames.len().max(1) as f32;
    let mut local_bpms = Vec::new();
    let mut local_confs = Vec::new();
    let mut probe = phase;
    while probe < duration {
        let end = (probe + phrase_beats as f32 * 60.0 / bpm).min(duration);
        let start = frames.partition_point(|f| f.time < probe);
        let stop = frames.partition_point(|f| f.time < end);
        let local = &frames[start..stop];
        let (estimate, local_phase, local_confidence) = if local.len() >= 32 {
            tempo(local, (end - probe).max(1.0))
        } else {
            (bpm, phase, 0.)
        };
        let norm_conf = local_confidence / ((end - probe) / 16.).clamp(0.01, 1.);
        let local_bpm = if estimate.is_finite() {
            // Autocorrelation can select a metrical alias in a short phrase.
            // Snap extreme outliers to the closest sub/harmonic of the global
            // fit while preserving genuine local changes such as 100 -> 80 BPM.
            let corrected = if estimate < bpm * 0.6 || estimate > bpm * 1.6 {
                [0.5, 2., 2.5, 3., 4.]
                    .iter()
                    .map(|f| estimate * f)
                    .min_by(|a, b| (a / bpm - 1.).abs().total_cmp(&(b / bpm - 1.).abs()))
                    .unwrap_or(estimate)
            } else {
                estimate
            };
            // Arpeggios and pads in a kick-less intro can fold onto a nearby
            // false period; without low-band attacks there is no evidence
            // that the drums will follow any tempo but the global one.
            let drumless = local.iter().map(|f| f.low_onset).sum::<f32>()
                < local.len() as f32 * low_mean * 0.35;
            // A local period must explain this window's onsets better than
            // simply continuing the global grid through it.
            let global_fits = || {
                tempo::alignment_confidence(local, bpm, phase)
                    >= tempo::alignment_confidence(local, corrected, local_phase) - 0.05
            };
            if norm_conf < 0.55 || drumless || (corrected / bpm - 1.).abs() < 0.015 || global_fits()
            {
                bpm
            } else {
                corrected.clamp(tempo::MIN_BPM, tempo::MAX_BPM)
            }
        } else {
            bpm
        };
        local_bpms.push(local_bpm);
        local_confs.push(norm_conf);
        // Keep the next analysis window on the same phrase boundary as the
        // generated beat grid. This prevents a tempo change from shifting the
        // segment-to-source mapping after the first phrase.
        probe += phrase_beats as f32 * 60.0 / local_bpm;
    }
    if local_bpms.is_empty() {
        local_bpms.push(bpm);
        local_confs.push(0.);
    }
    // A lone 16-beat estimate that disagrees with its neighbours is an
    // autocorrelation artifact, not a musical change: one wrong period
    // phase-shifts every later beat. Keep a deviation only when at least two
    // adjacent windows agree on it with measured confidence. Metrical aliases
    // of the global tempo are never sustained changes.
    let len = local_bpms.len();
    let mut reverted = vec![false; len];
    for i in 0..len {
        let v = local_bpms[i];
        if (v / bpm - 1.).abs() < 0.015 {
            continue;
        }
        let ratio = v / bpm;
        let alias = [2. / 3., 0.75, 4. / 3., 1.5]
            .iter()
            .any(|r| (ratio / r - 1.).abs() < 0.04);
        let sustained = [i.wrapping_sub(1), i + 1].iter().any(|&j| {
            j < len
                && j != i
                && (local_bpms[j] / v - 1.).abs() < 0.015
                && local_confs[i] >= 0.55
                && local_confs[j] >= 0.55
        });
        reverted[i] = alias || !sustained;
    }
    for i in 0..len {
        if !reverted[i] {
            continue;
        }
        // A rejected window between two regions that agree with each other
        // belongs to their shared tempo; otherwise the global fit is the
        // safest reading.
        let left = (0..i).rev().find(|&j| !reverted[j]).map(|j| local_bpms[j]);
        let right = (i + 1..len).find(|&j| !reverted[j]).map(|j| local_bpms[j]);
        local_bpms[i] = match (left, right) {
            (Some(l), Some(r)) if (l / r - 1.).abs() < 0.015 => l,
            _ => bpm,
        };
    }
    // When the filtered estimates all agree with the global fit the track is
    // constant-tempo: one period and one phase, so neither a confident
    // outlier nor a drum-less break can phase-shift the rest of the grid.
    let constant = local_bpms.iter().all(|&v| (v / bpm - 1.).abs() < 0.015);
    if constant {
        local_bpms.iter_mut().for_each(|v| *v = bpm);
    }
    let mut beats = Vec::new();
    let mut t = phase;
    let mut beat_index = 0usize;
    while t <= duration {
        beats.push(t);
        let phrase = (beat_index / phrase_beats).min(local_bpms.len() - 1);
        t += 60.0 / local_bpms[phrase];
        beat_index += 1;
    }
    clock::refine(&frames, &mut beats, &mut local_bpms);
    beats.retain(|sec| *sec <= duration);
    let mut ref_bpm = local_bpms.first().copied().unwrap_or(bpm);
    let mut ref_phase = beats.first().copied().unwrap_or(phase);
    let mut constant = local_bpms
        .iter()
        .all(|&v| (v / ref_bpm - 1.).abs() < 0.0015);
    let pre_pulse = constant.then(|| tempo::pulse_confidence(&frames, ref_bpm, ref_phase));
    let elastic_refined = if !(constant && pre_pulse.is_some_and(|p| p >= 0.58)) {
        clock::refine_elastic(&frames, &mut beats, &mut local_bpms)
    } else {
        false
    };
    if elastic_refined {
        beats.retain(|sec| *sec <= duration);
        ref_bpm = local_bpms.first().copied().unwrap_or(bpm);
        ref_phase = beats.first().copied().unwrap_or(phase);
        constant = local_bpms
            .iter()
            .all(|&v| (v / ref_bpm - 1.).abs() < 0.0015);
    }
    // Downbeat phase is estimated from the strongest recurring low-frequency
    // accent (compensated for the 30 ms sub-150 Hz window lag). When a 4/4
    // track has uniform four-on-the-floor kicks, disambiguate beat 1 using
    // harmonic/chord change, spectral novelty, and 2/4-beat snare backbeats.
    let mut accents = Vec::with_capacity(beats.len());
    for &beat in &beats {
        let shifted = beat + tempo::LOW_ONSET_LAG;
        let start = frames.partition_point(|f| f.time < shifted - 0.045);
        let end = frames.partition_point(|f| f.time <= shifted + 0.045);
        accents.push(
            frames[start..end]
                .iter()
                .map(|f| f.low_onset)
                .fold(0., f32::max),
        );
    }
    let mut meter = meter::detect(&accents);
    // Precompute per-beat chroma once when low-band kicks leave meter uncertain,
    // avoiding 2-4x repeated binary searches and averaging across the two passes below.
    let beat_chroma: Vec<[f32; 12]> = if meter.confidence < 0.45 && beats.len() >= 16 {
        let mut out = Vec::with_capacity(beats.len() - 1);
        let mut t_first = 0usize;
        for w in beats.windows(2) {
            let (b0, b1) = (w[0], w[1]);
            while t_first < tonal.frames.len() && tonal.frames[t_first].0 < b0 {
                t_first += 1;
            }
            let mut t_last = t_first;
            while t_last < tonal.frames.len() && tonal.frames[t_last].0 < b1 {
                t_last += 1;
            }
            let mut chroma = [0f32; 12];
            let count = (t_last - t_first) as f32;
            for (_, frame) in &tonal.frames[t_first..t_last] {
                for k in 0..12 {
                    chroma[k] += frame[k] / count;
                }
            }
            out.push(chroma);
        }
        out
    } else {
        Vec::new()
    };
    // Country/folk/ballad waltzes (3/4 or 6/8) often mark bar 1 by strummed
    // chord changes rather than heavy bass-drum kicks. Test harmonic-fused
    // accents when low-band kicks alone leave bar-one meter uncertain.
    if meter.confidence < 0.45 && beats.len() >= 24 {
        let mut harm_accents = accents.clone();
        for i in 1..beats.len().saturating_sub(1) {
            let c_prev = &beat_chroma[i - 1];
            let c_next = &beat_chroma[i];
            let c_diff: f32 = c_prev.iter().zip(c_next).map(|(a, b)| (a - b).abs()).sum();
            harm_accents[i] += 0.35 * c_diff;
        }
        let harm_meter = meter::detect(&harm_accents);
        if harm_meter.beats == 3 && harm_meter.confidence >= 0.68 {
            meter = harm_meter;
        }
    }
    if meter.beats == 4 && meter.confidence < 0.45 && beats.len() >= 16 {
        let mut cue_sum = [0.0f32; 4];
        let mut cue_cnt = [0u32; 4];
        let mut mid_hi = [0.0f32; 4];
        let mut f_lo = 0usize;
        for i in 1..beats.len().saturating_sub(1) {
            let b1 = beats[i];
            // 1. Harmonic/chroma change landing on beat i (chords change on beat 1).
            let c_prev = &beat_chroma[i - 1];
            let c_next = &beat_chroma[i];
            let chroma_diff: f32 = c_prev.iter().zip(c_next).map(|(a, b)| (a - b).abs()).sum();
            // 2. Spectral novelty / crash / phrase restart on beat i.
            while f_lo < frames.len() && frames[f_lo].time < b1 - 0.04 {
                f_lo += 1;
            }
            let mut f_hi = f_lo;
            while f_hi < frames.len() && frames[f_hi].time <= b1 + 0.04 {
                f_hi += 1;
            }
            let hi_onset = frames[f_lo..f_hi]
                .iter()
                .map(|f| f.onset)
                .fold(0.0f32, f32::max);
            let slot = i % 4;
            cue_sum[slot] += chroma_diff;
            mid_hi[slot] += hi_onset;
            cue_cnt[slot] += 1;
        }
        let avg_cue: [f32; 4] = std::array::from_fn(|k| cue_sum[k] / cue_cnt[k].max(1) as f32);
        let avg_mh: [f32; 4] = std::array::from_fn(|k| mid_hi[k] / cue_cnt[k].max(1) as f32);
        // Combine chord-change salience with 2/4-beat snare/clap backbeat support.
        let mut score = [0.0f32; 4];
        for k in 0..4 {
            let backbeat = 0.5 * (avg_mh[(k + 1) % 4] + avg_mh[(k + 3) % 4]);
            let onbeat = 0.5 * (avg_mh[k] + avg_mh[(k + 2) % 4]);
            let backbeat_bonus = ((backbeat - onbeat) / backbeat.max(1e-6)).clamp(0.0, 0.5);
            score[k] = avg_cue[k] * (1.0 + 0.4 * backbeat_bonus);
        }
        let best_k = (0..4)
            .max_by(|a, b| score[*a].total_cmp(&score[*b]))
            .unwrap_or(meter.phase);
        let runner = score
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != best_k)
            .map(|(_, &v)| v)
            .fold(0.0f32, f32::max);
        let contrast = ((score[best_k] - runner) / score[best_k].max(1e-6)).clamp(0.0, 1.0);
        if contrast >= 0.18 && avg_cue[best_k] > 0.08 {
            meter.phase = best_k;
            meter.confidence = meter.confidence.max((contrast / 0.35).clamp(0.0, 0.72));
        }
    }
    let mut downbeats: Vec<_> = beats
        .iter()
        .skip(meter.phase)
        .step_by(meter.beats)
        .copied()
        .collect();
    if downbeats.is_empty() {
        downbeats.push(phase.min(duration));
    }
    let accent_confidence = meter.confidence;
    // A regular click alone cannot identify bar one. Also validate alignment
    // locally so a constant grid fitted to a tempo-changing song is never
    // advertised as reliable throughout that song.
    let mut segments = Vec::new();
    let mut pulse_confidence = Vec::new();
    // Constant-tempo grids validate alignment once, globally: a quiet break
    // then reports the measured global pulse instead of a meaningless local
    // zero, and per-window alignment cannot veto an already fitted grid.
    let global_pulse = if !elastic_refined {
        pre_pulse
    } else {
        constant.then(|| tempo::pulse_confidence(&frames, ref_bpm, ref_phase))
    };
    for first in (0..beats.len()).step_by(phrase_beats) {
        let last = (first + phrase_beats).min(beats.len());
        let local_bpm = local_bpms[(first / phrase_beats).min(local_bpms.len() - 1)];
        let local_phase = beats[first];
        let start = frames.partition_point(|f| f.time < beats[first]);
        let end_time = beats.get(last).copied().unwrap_or(duration);
        let end = frames.partition_point(|f| f.time < end_time);
        let local = &frames[start..end];
        let rigid_pulse = tempo::pulse_confidence(local, local_bpm, local_phase);
        let elastic_pulse = if !constant {
            clock::elastic_pulse_confidence(local, &beats[first..last])
        } else {
            0.
        };
        let pulse = rigid_pulse.max(elastic_pulse * 0.92);
        pulse_confidence.push(global_pulse.map_or(pulse, |g| pulse.max(g)));
        let mut conf = confidence.min(accent_confidence);
        if !constant {
            let align = tempo::alignment_confidence(local, local_bpm, local_phase)
                .max(elastic_pulse * 0.90);
            conf = conf.min(align);
        }
        segments.push(TempoSegment {
            start_beat: first as f32,
            end_beat: last as f32,
            bpm: local_bpm,
            confidence: conf,
        });
    }
    if segments.is_empty() {
        segments.push(TempoSegment {
            start_beat: 0.,
            end_beat: 1.,
            bpm,
            confidence: 0.,
        });
    }
    let mut bars = Vec::new();
    let mut boundaries = downbeats.clone();
    if boundaries.first().is_some_and(|v| *v > 0.) {
        boundaries.insert(0, 0.);
    }
    if boundaries.last().is_none_or(|v| *v < duration) {
        boundaries.push(duration);
    }
    let onset_max = frames.iter().map(|f| f.onset).fold(0., f32::max).max(1e-6);
    let low_max = frames
        .iter()
        .map(|f| f.low_onset)
        .fold(0., f32::max)
        .max(1e-6);
    let mut cursor = 0;
    for (index, p) in boundaries.windows(2).enumerate() {
        while cursor < frames.len() && frames[cursor].time < p[0] {
            cursor += 1;
        }
        let first = cursor;
        while cursor < frames.len() && frames[cursor].time < p[1] {
            cursor += 1;
        }
        let selected = &frames[first..cursor];
        let count = selected.len().max(1) as f32;
        let rms = (selected.iter().map(|f| f.rms * f.rms).sum::<f32>() / count).sqrt();
        let peak = selected.iter().map(|f| f.peak).fold(0., f32::max);
        let mut band = [0.; 3];
        let chroma = tonal.chroma(p[0], p[1]);
        for f in selected {
            for i in 0..3 {
                band[i] += f.band[i];
            }
        }
        let total = band.iter().sum::<f32>().max(1e-12);
        let db = |share: f32| 10. * (rms * rms * share / total).max(1e-12).log10();
        let attacks = selected
            .iter()
            .filter(|f| f.onset > onset_max * 0.12)
            .count() as f32;
        let risk = selected.iter().filter(|f| f.tonal_risk > 0.3).count() as f32 / count;
        let low_db = db(band[0]);
        let mid_db = db(band[1]);
        let high_db = db(band[2]);
        let chord = if mid_db > low_db - 18.0 {
            tonal::bar_chord(&chroma)
        } else {
            None
        };
        let sustain_mean = selected
            .iter()
            .map(|f| {
                (1. - (f.onset / onset_max).clamp(0., 1.))
                    * (0.5 + 0.5 * f.tonal_risk.clamp(0., 1.))
            })
            .sum::<f32>()
            / count;
        let kick_sal = (selected.iter().map(|f| f.low_onset / low_max).sum::<f32>()
            / meter.beats as f32)
            .clamp(0., 1.);
        let crest_val = peak / rms.max(1e-6);
        let acoustic_proxy = if rms > 0.002 && mid_db > low_db - 4.0 && crest_val > 3.2 {
            ((crest_val - 3.2) / 5.0).clamp(0., 0.35)
        } else {
            0.
        };
        let ambient_proxy =
            if rms > 0.002 && kick_sal < 0.18 && attacks / (p[1] - p[0]).max(0.01) < 1.8 {
                ((sustain_mean - 0.45) / 0.45).clamp(0., 0.55)
            } else {
                0.
            };
        bars.push(BarFeature {
            bar_index: index as u32,
            start_sec: p[0],
            end_sec: p[1],
            rms,
            crest: crest_val,
            low_db,
            mid_db,
            high_db,
            chroma,
            chord,
            local_key: None,
            onset_density: attacks / (p[1] - p[0]).max(0.01),
            kick_salience: kick_sal,
            hat_salience: (band[2] / total).sqrt(),
            vocal_presence: risk,
            vocal_confidence: None,
            acoustic_live: acoustic_proxy,
            ambient_sustained: ambient_proxy,
            energy_slope: 0.,
            section: S::Unknown,
        });
    }
    let (sections, phrase_boundaries) = if run_structure {
        crate::structure::detect(&mut bars, if confidence >= 0.1 { &downbeats } else { &[] })
    } else {
        (vec![], vec![])
    };
    TrackAnalysis {
        track_id: id,
        duration_sec: duration,
        sample_rate: sr,
        tempo: TempoMap {
            // Keep the globally fitted BPM stable for library display and
            // fallback consumers. Runtime timing uses the local grid segments.
            global_bpm: bpm,
            meter_num: meter.beats as u8,
            meter_den: 4,
            segments,
            pulse_confidence,
            // A fallback BPM is useful to the conservative mix planner, but
            // silence/aperiodic audio must not advertise an invented beat grid
            // to the waveform or Beat Sync. Bar-one confidence is independent.
            beats: if confidence >= 0.1 { beats } else { vec![] },
            downbeats: if confidence >= 0.1 { downbeats } else { vec![] },
        },
        key,
        camelot,
        key_confidence,
        sections,
        bars,
        phrase_boundaries,
        mix_regions: vec![],
        tonal_frames: tonal.into_frames(duration),
        moments: moments::extract(&frames, duration),
        stems: None,
        waveform_path: None,
        partial: true,
    }
}

pub(crate) use mixless_protocol::estimate_key as key;

#[cfg(test)]
mod tests;
