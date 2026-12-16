//! Onset autocorrelation and phase refinement.
use super::*;

pub(super) const MIN_BPM: f32 = 70.;
pub(super) const MAX_BPM: f32 = 240.;

pub(super) fn tempo(frames: &[Frame], duration: f32) -> (f32, f32, f32) {
    if frames.len() < 128 {
        return (120., 0., 0.);
    }
    let mut flux: Vec<_> = frames.iter().map(|f| f.onset).collect();
    let dt = HOP as f32 / SR;
    // Onset flux is all-positive, so the raw autocorrelation is dominated by
    // the DC component and favours metrical aliases. Centre it first.
    let mean = flux.iter().sum::<f32>() / flux.len() as f32;
    flux.iter_mut().for_each(|v| *v -= mean);
    let norm = flux.iter().map(|v| v * v).sum::<f32>();
    if norm < 1e-6 {
        return (120., 0., 0.);
    }
    let corr = |lag: usize| {
        flux.iter()
            .skip(lag)
            .zip(&flux)
            .map(|(a, b)| a * b)
            .sum::<f32>()
            / (norm * (1. - lag as f32 / flux.len() as f32)).max(1e-6)
    };
    let min = (60. / MAX_BPM / dt) as usize;
    let max = (60. / MIN_BPM / dt).ceil() as usize;
    // Compute each autocorrelation once, including across phrase probes and
    // the 2x/4x harmonic lags the comb scorer below consults. Never narrow
    // the range below `max + 1`: the peak search and interpolation index it
    // directly.
    let hi = (4 * max + 1).min((flux.len() / 2).max(max + 1));
    let correlations: Vec<_> = (min - 1..=hi).map(corr).collect();
    let corr_at = |lag: usize| {
        lag.checked_sub(min - 1)
            .and_then(|i| correlations.get(i))
            .copied()
            .unwrap_or(0.)
    };
    let comb = |bpm: f32| {
        let lag = 60. / bpm / dt;
        let at = |lag: f32| {
            let lo = lag.floor() as usize;
            let w = lag.fract();
            corr_at(lo) * (1. - w) + corr_at(lo + 1) * w
        };
        // Interpolate each harmonic's actual lag. Multiplying a rounded
        // fundamental accumulates the rounding error: 175 BPM has lags
        // 29.5/59/118 frames, not 30/60/120. The latter rewards dotted aliases.
        at(lag) + 0.6 * at(2. * lag) + 0.4 * at(4. * lag)
    };
    let best = (min..=max)
        .max_by(|a, b| correlations[*a - min + 1].total_cmp(&correlations[*b - min + 1]))
        .unwrap_or(min);
    let at = best - min + 1;
    let (left, mid, right) = (correlations[at - 1], correlations[at], correlations[at + 1]);
    let offset = (0.5 * (left - right) / (left - 2. * mid + right).min(-1e-6)).clamp(-0.5, 0.5);
    let center = 60. / ((best as f32 + offset) * dt);
    // Search plausible metrical aliases as well as the largest lag peak. A
    // dotted-note autocorrelation (e.g. 116 vs 174) is not a tempo change.
    let mut centers = vec![center];
    for factor in [0.5, 2., 2. / 3., 1.5, 0.75, 4. / 3.] {
        let candidate = center * factor;
        if (MIN_BPM..=MAX_BPM).contains(&candidate) {
            centers.push(candidate);
        }
    }
    let original_count = centers.len();
    // Search peaks of the multi-lag comb itself. A broad/syncopated onset
    // pattern can move the strongest fundamental lag away from the beat,
    // while its second/fourth harmonics still identify the correct period.
    let coarse: Vec<_> = (0..=((MAX_BPM - MIN_BPM) * 10.) as usize)
        .map(|i| {
            let bpm = MIN_BPM + i as f32 * 0.1;
            (bpm, comb(bpm))
        })
        .collect();
    let mut peaks: Vec<_> = (1..coarse.len() - 1)
        .filter(|&i| coarse[i].1 >= coarse[i - 1].1 && coarse[i].1 > coarse[i + 1].1)
        .collect();
    peaks.sort_by(|&a, &b| coarse[b].1.total_cmp(&coarse[a].1));
    for i in peaks.into_iter().take(12) {
        let candidate = coarse[i].0;
        if !centers.iter().any(|b| (b - candidate).abs() < 0.5) {
            centers.push(candidate);
        }
    }
    // A true tempo still correlates at its harmonic lags; a 3/4 or 4/3 alias
    // does not. Gate and rank candidates on that comb evidence.
    let best_comb = centers
        .iter()
        .flat_map(|&center| (-12..=12).map(move |step| center + step as f32 * 0.05))
        .filter(|candidate| (MIN_BPM..=MAX_BPM).contains(candidate))
        .map(comb)
        .fold(0f32, f32::max);
    let mut bpm = center;
    let mut fit = 0.;
    let mut phase = 0.;
    let mut selected_mid = mid;
    for (index, center) in centers.into_iter().enumerate() {
        if index == original_count {
            let support = alignment_confidence(frames, bpm, phase);
            // Keep an already evidenced grid. Broader searches are a repair
            // for weak phase support, not permission to re-meter a good song.
            if support >= 0.65 {
                break;
            }
            fit *= 0.15 + 0.85 * support.powi(2);
        }
        for step in -12..=12 {
            let candidate = center + step as f32 * 0.05;
            if !(MIN_BPM..=MAX_BPM).contains(&candidate) {
                continue;
            }
            let period = 60. / candidate;
            let strength = comb(candidate);
            if strength < best_comb * 0.45 {
                continue;
            }
            let weight = strength / best_comb.max(1e-6);
            let (score, j) = fold(frames, candidate);
            let score = score
                * if index < original_count {
                    1.
                } else {
                    let phase_support =
                        alignment_confidence(frames, candidate, (j as f32 + 0.5) / 64. * period);
                    0.15 + 0.85 * phase_support.powi(2)
                };
            // Keep the original metrical interpretation for near-ties.
            if score * weight > fit * 1.005 {
                fit = score * weight;
                bpm = candidate;
                phase = (j as f32 + 0.5) / 64. * period;
                // Scale the comb evidence back to a single-lag magnitude:
                // a pick held up only by harmonic lags reports less
                // periodic support than its fundamental correlation.
                selected_mid = strength * 0.5;
            }
        }
    }
    // The 0.05 BPM search above leaves a residual period error that a whole
    // track accumulates: 0.05 BPM over 650 beats is a fifth of a beat, so the
    // grid drifts off the later phrases and their local alignment fails.
    // Over a long excerpt, pick the period that folds onsets most sharply.
    if duration >= 60. {
        (bpm, phase) = refine(frames, bpm, phase);
    }
    if duration >= 16. {
        phase = snap_phase(frames, bpm, phase);
    }
    // Autocorrelation magnitude depends on arrangement and transient density;
    // it is not a probability. Use prominence above other lags, then verify
    // that the measured phase beats displaced control grids locally.
    let mut background = correlations.clone();
    background.sort_by(f32::total_cmp);
    let median = background[background.len() / 2];
    let mut deviations: Vec<_> = background.iter().map(|v| (v - median).abs()).collect();
    deviations.sort_by(f32::total_cmp);
    let mad = deviations[deviations.len() / 2];
    let periodicity = ((selected_mid - median) / (6. * mad).max(0.025)).clamp(0., 1.);
    let confidence =
        periodicity.min(alignment_confidence(frames, bpm, phase)) * (duration / 16.).min(1.);
    (bpm, phase, confidence)
}

#[inline]
fn rem_euclid_fast(x: f32, period: f32, inv_period: f64) -> f32 {
    let q = (x as f64 * inv_period).floor();
    let r = (x as f64 - q * period as f64) as f32;
    if r < 0. {
        r + period
    } else if r >= period {
        r - period
    } else {
        r
    }
}

/// Onset weight above a uniform phase background, and its best phase bin.
pub(super) fn fold(frames: &[Frame], bpm: f32) -> (f32, usize) {
    let period = 60. / bpm;
    let inv_period = 1. / period;
    let mut histogram = [0.; 64];
    for f in frames {
        let p = ((f.time * inv_period).fract() * 64.) as usize;
        histogram[p.min(63)] += f.onset;
    }
    // A fixed time window treats 87 and 174 BPM equally. A fixed number of
    // phase bins made the fast grid's tolerance half as wide and rejected
    // real DnB kick/snare onsets as "off grid".
    let radius = (0.022 / period * 64.).max(1.);
    let r_ceil = radius.ceil() as i32;
    let inv_r1 = 1. / (radius + 1.);
    let mut weights = Vec::with_capacity((2 * r_ceil + 1) as usize);
    let mut kernel = 0f32;
    for offset in -r_ceil..=r_ceil {
        let w = (1. - (offset as f32).abs() * inv_r1).max(0.);
        weights.push((offset, w));
        kernel += w;
    }
    let mut best = (0f32, 0);
    for j in 0..64 {
        let mut score = 0f32;
        for &(offset, w) in &weights {
            score += histogram[((j as i32 + offset) & 63) as usize] * w;
        }
        if score > best.0 {
            best = (score, j);
        }
    }
    // A faster grid has more attack windows per second and therefore catches
    // more unrelated flux. Subtract the uniform-phase expectation before
    // comparing different periods; otherwise extending the BPM range rewards
    // dense hats and dotted-note aliases simply for being faster.
    best.0 = (best.0 - histogram.iter().sum::<f32>() * kernel / 64.).max(0.);
    best
}

/// Fine period search within ±0.3 BPM. The coarse fit stays unless a finer
/// period folds the onsets at least 5% more sharply: a grid that already
/// fits must not move by a few milliseconds for a marginal gain.
fn refine(frames: &[Frame], bpm: f32, phase: f32) -> (f32, f32) {
    let mut best = (bpm, fold(frames, bpm).0, phase);
    let base = best.1;
    for step in -150..=150 {
        let candidate = bpm + step as f32 * 0.002;
        let (score, j) = fold(frames, candidate);
        if score > best.1.max(base * 1.05) {
            best = (candidate, score, (j as f32 + 0.5) / 64. * 60. / candidate);
        }
    }
    (best.0, best.2)
}

/// Sub-hop transient attack alignment (±24 ms in 2 ms steps). Reduces the
/// 10–13 ms 64-bin quantization bias so beat ticks lock directly onto crisp
/// kick/snare attacks instead of the broad window centroid.
fn snap_phase(frames: &[Frame], bpm: f32, phase: f32) -> f32 {
    let period = 60. / bpm;
    if period <= 0.14 {
        return phase;
    }
    let inv_period = 1.0f64 / period as f64;
    let half = 0.5 * period;
    // All 25 candidates shift `phase` by at most ±24 ms; fold each frame's
    // signed phase offset once and retain only frames that can ever fall
    // within ±16 ms (onset) or ±18 ms (low_onset) of any candidate.
    let mut onset_near: Vec<(f32, f32)> = Vec::with_capacity(frames.len() / 4);
    let mut low_near: Vec<(f32, f32)> = Vec::with_capacity(frames.len() / 4);
    for f in frames {
        let base_p = rem_euclid_fast(f.time - phase, period, inv_period);
        let sp = if base_p > half {
            base_p - period
        } else {
            base_p
        };
        if sp.abs() <= 0.041 {
            onset_near.push((sp, f.onset));
        }
        let mut base_pl = base_p - LOW_ONSET_LAG;
        if base_pl < 0. {
            base_pl += period;
        }
        let spl = if base_pl > half {
            base_pl - period
        } else {
            base_pl
        };
        if spl.abs() <= 0.043 {
            low_near.push((spl, f.low_onset));
        }
    }
    let score_delta = |delta: f32| -> f32 {
        let mut onset_num = 0f32;
        let mut onset_den = 0f32;
        for &(sp, onset) in &onset_near {
            let d = (sp - delta).abs();
            if d <= 0.016 {
                let w = 1. - d / 0.016;
                onset_num += onset * w;
                onset_den += w;
            }
        }
        let mut low_num = 0f32;
        let mut low_den = 0f32;
        for &(spl, low_onset) in &low_near {
            let dl = (spl - delta).abs();
            if dl <= 0.018 {
                let w = 1. - dl / 0.018;
                low_num += low_onset * w;
                low_den += w;
            }
        }
        let onset_avg = if onset_den > 1e-6 {
            onset_num / onset_den
        } else {
            0.0
        };
        let low_avg = if low_den > 1e-6 {
            low_num / low_den
        } else {
            0.0
        };
        onset_avg + 0.5 * low_avg
    };
    let base = score_delta(0.);
    let mut best = (phase, base);
    for step in -12..=12 {
        if step == 0 {
            continue;
        }
        let delta = step as f32 * 0.002;
        let s = score_delta(delta);
        if s > best.1 * 1.01 {
            let cand = (phase + delta).rem_euclid(period);
            best = (cand, s);
        }
    }
    best.0
}

/// Sub-150 Hz energy needs most of the 93 ms analysis window to build up, so
/// its rise peaks about 30 ms after the broad-band flux of the same kick,
/// measured consistently from 100 to 180 BPM.
pub(super) const LOW_ONSET_LAG: f32 = 0.03;

/// Contrast the proposed pulse train with quarter-beat displaced controls.
/// Offbeat drums remain valid musical evidence; diffuse/noisy energy cannot
/// acquire confidence merely by filling every beat window.
pub(super) fn alignment_confidence(frames: &[Frame], bpm: f32, phase: f32) -> f32 {
    let period = 60. / bpm;
    let mut energy = [[0f32; 3]; 2];
    if period >= 0.15 {
        let inv_period = 1.0f64 / period as f64;
        let q1 = 0.25 * period;
        let q3 = 0.75 * period;
        let hi_edge = period - 0.035;
        for f in frames {
            let p = rem_euclid_fast(f.time - phase, period, inv_period);
            if p <= 0.035 || p >= hi_edge {
                energy[0][0] += f.onset;
            }
            if (p - q3).abs() <= 0.035 {
                energy[0][1] += f.onset;
            }
            if (p - q1).abs() <= 0.035 {
                energy[0][2] += f.onset;
            }
            let mut pl = p - LOW_ONSET_LAG;
            if pl < 0. {
                pl += period;
            }
            if pl <= 0.035 || pl >= hi_edge {
                energy[1][0] += f.low_onset;
            }
            if (pl - q3).abs() <= 0.035 {
                energy[1][1] += f.low_onset;
            }
            if (pl - q1).abs() <= 0.035 {
                energy[1][2] += f.low_onset;
            }
        }
    } else {
        for f in frames {
            for (i, shift) in [0., -0.25, 0.25].into_iter().enumerate() {
                let p = (f.time - phase - shift * period).rem_euclid(period);
                if p.min(period - p) <= 0.035 {
                    energy[0][i] += f.onset;
                }
                let p = (p - LOW_ONSET_LAG).rem_euclid(period);
                if p.min(period - p) <= 0.035 {
                    energy[1][i] += f.low_onset;
                }
            }
        }
    }
    // Dense hats/rolls may mask the broad-band pulse while low-frequency
    // transients remain locked. Require phase contrast in either measured
    // onset band; the independent autocorrelation/accent gates still apply.
    energy
        .into_iter()
        .map(|energy| {
            if energy[0] <= 1e-6 {
                return 0.;
            }
            let control = (energy[1] + energy[2]) * 0.5;
            ((energy[0] - control) / energy[0] / 0.65).clamp(0., 1.)
        })
        .fold(0., f32::max)
}

/// Confidence of an existing clock. The bar pattern may repeat every two beats
/// in breakbeat music; evaluate those aliases without changing tempo or phase.
pub(super) fn pulse_confidence(frames: &[Frame], bpm: f32, phase: f32) -> f32 {
    if frames.len() < 128 {
        return 0.;
    }
    let mean = frames.iter().map(|f| f.onset).sum::<f32>() / frames.len() as f32;
    let norm = frames.iter().map(|f| (f.onset - mean).powi(2)).sum::<f32>();
    if norm <= 1e-6 {
        return 0.;
    }
    let dt = HOP as f32 / SR;
    let lo = (60. / MAX_BPM / dt) as usize;
    let hi = (60. / MIN_BPM / dt).ceil() as usize;
    let correlations: Vec<_> = (lo..=hi)
        .map(|lag| {
            frames
                .iter()
                .skip(lag)
                .zip(frames)
                .map(|(a, b)| (a.onset - mean) * (b.onset - mean))
                .sum::<f32>()
                / (norm * (1. - lag as f32 / frames.len() as f32)).max(1e-6)
        })
        .collect();
    // Interpolate between integer lags: at 175 BPM the beat is 29.5 frames,
    // and rounding to 30 reads the shoulder of a narrow kick peak.
    let at = |lag: f32| {
        let i = (lag - lo as f32).floor();
        if i < 0. || i as usize + 1 >= correlations.len() {
            return None;
        }
        let w = lag - lo as f32 - i;
        Some(correlations[i as usize] * (1. - w) + correlations[i as usize + 1] * w)
    };
    let supported = [0.5, 1., 2.]
        .into_iter()
        .filter_map(|factor| at(60. / (bpm * factor) / dt))
        .fold(0., f32::max);
    let mut sorted = correlations.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted[sorted.len() / 2];
    let peak = sorted[sorted.len() - 1];
    let mut deviations: Vec<_> = sorted.iter().map(|v| (v - median).abs()).collect();
    deviations.sort_by(f32::total_cmp);
    let mad = deviations[deviations.len() / 2];
    // Dense 8th/16th material makes most lags periodic, so the median and MAD
    // describe music rather than noise. Ask instead whether the clock's lag is
    // (nearly) the strongest periodicity present, and whether that strongest
    // periodicity stands out at all. Over a whole track the autocorrelation's own noise is tiny, so a strong
    // beat lag is significant even when the periodic background inflates the
    // MAD. Overlapping 2048/256 frames leave about N/8 independent samples.
    let noise = (FFT as f32 / HOP as f32 / frames.len() as f32).sqrt();
    let prominence = ((peak - median) / (6. * mad).max(0.025))
        .max((peak - median) / (6. * noise))
        .clamp(0., 1.);
    let dominance = ((supported - median) / (peak - median).max(1e-6) / 0.85).clamp(0., 1.);
    (prominence * dominance).min(alignment_confidence(frames, bpm, phase))
}

#[cfg(test)]
#[test]
fn a_broad_fundamental_peak_does_not_hide_the_measured_beat() {
    // Quantized measured onset envelopes from the reported Aeipathy recording.
    // No PCM or tonal information. Single-lag aliases previously picked 102.4.
    let rows: Vec<[f32; 2]> =
        serde_json::from_str(include_str!("fixtures/syncopated-onsets.json")).unwrap();
    let frames: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, v)| Frame {
            time: (i * HOP + FFT / 2) as f32 / SR,
            onset: v[0],
            low_onset: v[1],
            ..Default::default()
        })
        .collect();
    let (bpm, _, _) = tempo(&frames, frames.last().unwrap().time);
    assert!((bpm - 128.).abs() < 0.15, "{bpm}");
}

#[cfg(test)]
#[test]
fn snap_phase_locks_onto_transient_attacks_and_leaves_uniform_flux_unchanged() {
    let period = 0.5f32; // 120 BPM
    let true_phase = 0.137f32;
    let frames: Vec<Frame> = (0..2000)
        .map(|i| {
            let time = (i * HOP + FFT / 2) as f32 / SR;
            let dist = (time - true_phase).rem_euclid(period);
            let d = dist.min(period - dist);
            let onset = if d < 0.008 { 1.0 } else { 0.02 };
            let low_dist = (time - LOW_ONSET_LAG - true_phase).rem_euclid(period);
            let dl = low_dist.min(period - low_dist);
            let low_onset = if dl < 0.009 { 0.9 } else { 0.01 };
            Frame {
                time,
                onset,
                low_onset,
                ..Default::default()
            }
        })
        .collect();
    let biased = (true_phase + 0.014).rem_euclid(period);
    let snapped = snap_phase(&frames, 120.0, biased);
    let err = (snapped - true_phase).rem_euclid(period);
    let err = err.min(period - err);
    assert!(
        err < 0.004,
        "expected phase within 4ms, got {:.1}ms",
        err * 1000.0
    );

    // Counterexample: flat/diffuse envelope must not shift phase.
    let flat: Vec<Frame> = (0..1000)
        .map(|i| Frame {
            time: (i * HOP + FFT / 2) as f32 / SR,
            onset: 0.25,
            low_onset: 0.25,
            ..Default::default()
        })
        .collect();
    assert_eq!(snap_phase(&flat, 120.0, biased), biased);
}
