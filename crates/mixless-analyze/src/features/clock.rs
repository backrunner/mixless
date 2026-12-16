//! Refine a coarse clock against measured attacks in overlapping phrases.
//! Small tempo changes matter: one percent drift is a whole beat in 100 beats.
use super::{tempo, Frame};

fn score(frames: &[Frame], bpm: f32, phase: f32) -> f32 {
    let period = 60. / bpm;
    let period_f64 = period as f64;
    let inv_period = 1.0f64 / period_f64;
    let half = period * 0.5;
    let offset = half - phase;
    let inv_win = 1. / 0.035;
    let mut sum = 0f32;
    for f in frames {
        let x = (f.time + offset) as f64;
        let q = (x * inv_period).floor();
        let rem = (x - q * period_f64) as f32;
        let distance = rem - half;
        let w = 1. - distance.abs() * inv_win;
        if w > 0. {
            sum += f.onset * w;
        }
    }
    sum
}

/// Keep supported anchors only. Interpolated spans must prove their own
/// confidence, recomputed from the resulting timestamps by the caller.
pub(super) fn refine(frames: &[Frame], beats: &mut [f32], bpms: &mut [f32]) {
    if beats.len() < 32 {
        return;
    }
    let original = beats.to_vec();
    let mut models = Vec::new();
    for i in (0..beats.len()).step_by(16) {
        let lo = i.saturating_sub(16);
        let hi = (i + 32).min(beats.len() - 1);
        let start = frames.partition_point(|f| f.time < original[lo]);
        let end = frames.partition_point(|f| f.time < original[hi]);
        let local = &frames[start..end];
        if local.len() < 128 {
            continue;
        }
        let base = bpms[(i / 16).min(bpms.len() - 1)];
        let mut best = (0., base, original[i]);
        // Search close periods, not metrical aliases. Broad tempo changes are
        // still owned by the coarse estimator, and need its independent proof.
        for j in -80..=80 {
            let bpm = base * (1. + j as f32 * 0.0005);
            let (_, bin) = tempo::fold(local, bpm);
            let phase = (bin as f32 + 0.5) / 64. * 60. / bpm;
            let value = score(local, bpm, phase);
            if value > best.0 {
                best = (value, bpm, phase);
            }
        }
        let (_, bpm, phase) = best;
        let support = tempo::alignment_confidence(local, bpm, phase);
        // Both halves must support this same pulse. A single fill or a chord
        // change cannot move the clock for the rest of a recording.
        let middle = local.len() / 2;
        if support < 0.25
            || tempo::alignment_confidence(&local[..middle], bpm, phase) < 0.2
            || tempo::alignment_confidence(&local[middle..], bpm, phase) < 0.2
        {
            continue;
        }
        models.push((i, bpm, phase));
    }
    // Successive overlapping windows must agree in both period and phase.
    // This rejects one-off fills and a dense but unmeasured synthesized clock.
    let mut trusted = vec![false; models.len()];
    for (i, w) in models.windows(3).enumerate() {
        if w.windows(2).all(|p| {
            let period = 60. / p[0].1;
            let time = original[p[1].0];
            let a = (time - p[0].2) * p[0].1 / 60.;
            let b = (time - p[1].2) * p[1].1 / 60.;
            p[1].0 - p[0].0 == 16
                && (p[1].1 / p[0].1 - 1.).abs() < 0.003
                && ((a - b + 0.5).rem_euclid(1.) - 0.5).abs() * period < 0.035
        }) {
            trusted[i..i + 3].fill(true);
        }
    }
    let mut anchors = Vec::new();
    for ((i, bpm, phase), trusted) in models.into_iter().zip(trusted) {
        if !trusted {
            continue;
        }
        let period = 60. / bpm;
        let predicted = anchors.last().map_or(
            original[i],
            |&(index, sec, previous): &(usize, f32, f32)| {
                sec + (i - index) as f32 * 120. / (previous + bpm)
            },
        );
        let sec = phase + ((predicted - phase) / period).round() * period;
        // Alternating kick/snare accents can choose the opposite half-beat
        // in another window. Do not turn that metrical ambiguity into a
        // fabricated tempo excursion between two otherwise steady phrases.
        if !anchors.is_empty() && (sec - predicted).abs() > period * 0.2 {
            continue;
        }
        anchors.push((i, sec, bpm));
    }
    // Do not replace a stable global clock for sub-hop local improvements.
    // Three overlapping phrases must agree on a material period correction.
    let sustained = anchors.windows(3).any(|w| {
        w.windows(2)
            .all(|p| p[1].0 - p[0].0 == 16 && (p[1].2 / p[0].2 - 1.).abs() < 0.002)
            && w.iter()
                .all(|a| (a.2 / bpms[(a.0 / 16).min(bpms.len() - 1)] - 1.).abs() >= 0.003)
    });
    if !sustained {
        return;
    }
    for pair in anchors.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        // Interpolate the clock only; each passage must still prove its own
        // pulse confidence. A long unmeasured span cannot inherit confidence.
        if b.1 <= a.1 {
            continue;
        }
        let period = (b.1 - a.1) / (b.0 - a.0) as f32;
        if (period * a.2 / 60. - 1.).abs() > 0.04 || (period * b.2 / 60. - 1.).abs() > 0.04 {
            continue;
        }
        for (j, beat) in beats.iter_mut().enumerate().take(b.0 + 1).skip(a.0) {
            *beat = a.1 + (j - a.0) as f32 * period;
        }
    }
    let first = anchors[0];
    let last = anchors[anchors.len() - 1];
    for (i, beat) in beats.iter_mut().enumerate() {
        if i < first.0 {
            *beat = first.1 - (first.0 - i) as f32 * 60. / first.2;
        }
        if i > last.0 {
            *beat = last.1 + (i - last.0) as f32 * 60. / last.2;
        }
    }
    if beats[0] < 0. || beats.windows(2).any(|w| w[1] <= w[0]) {
        beats.copy_from_slice(&original);
        return;
    }
    for (i, bpm) in bpms.iter_mut().enumerate() {
        let lo = i * 16;
        let hi = (lo + 16).min(beats.len() - 1);
        if hi > lo {
            *bpm = 60. * (hi - lo) as f32 / (beats[hi] - beats[lo]);
        }
    }
}

/// Viterbi dynamic-programming elastic beat tracker for live drummers (rock,
/// country, funk, acoustic pop) and multi-tempo tracks whose local tempo
/// breathes beyond the 0.3% quantized lock. Never touches already-locked
/// constant electronic clocks, diffuse noise, or sparse non-percussive tracks.
pub(super) fn refine_elastic(frames: &[Frame], beats: &mut [f32], bpms: &mut [f32]) -> bool {
    let n = beats.len();
    if n < 24 || frames.len() < 128 {
        return false;
    }
    let mut onsets_sorted: Vec<f32> = frames.iter().map(|f| f.onset).collect();
    let idx90 = onsets_sorted.len() * 9 / 10;
    let q90 = *onsets_sorted
        .select_nth_unstable_by(idx90, f32::total_cmp)
        .1;
    let idx50 = onsets_sorted.len() / 2;
    let med = *onsets_sorted[..idx90]
        .select_nth_unstable_by(idx50, f32::total_cmp)
        .1;
    // Diffuse flat flux or near-silence carries no transient attacks to track.
    if q90 - med < 0.05 {
        return false;
    }
    let scale = (q90 - med).max(1e-4);
    let inv_scale = 1. / scale;
    let inv_low_scale = 1. / scale.max(0.1);
    let mut hint = 0usize;
    let mut attack_at = |t: f32| -> f32 {
        let lo_t = t - 0.024;
        let hi_t = t + 0.024;
        while hint > 0 && frames[hint - 1].time >= lo_t {
            hint -= 1;
        }
        while hint < frames.len() && frames[hint].time < lo_t {
            hint += 1;
        }
        let mut best = 0f32;
        for f in &frames[hint..] {
            if f.time > hi_t {
                break;
            }
            let d = (f.time - t).abs();
            let w = (1. - d / 0.024).max(0.);
            let prom = ((f.onset - med) * inv_scale).clamp(0., 3.);
            let low_d = (f.time - super::tempo::LOW_ONSET_LAG - t).abs();
            let low_w = (1. - low_d / 0.028).max(0.);
            let low_prom = (f.low_onset * inv_low_scale).clamp(0., 2.);
            best = best.max(w * prom + 0.45 * low_w * low_prom);
        }
        best
    };

    const K: usize = 17; // -8..=8 steps covering ±18% of beat period
    let mut cands = vec![[0f32; K]; n];
    let mut raw_attacks = vec![[0f32; K]; n];
    let mut obs = vec![[0f32; K]; n];
    let mut rigid_score = 0f32;
    let mut active_beats = 0usize;
    for k in 0..n {
        let base_bpm = bpms[(k / 16).min(bpms.len() - 1)].clamp(40., 260.);
        let period = 60. / base_bpm;
        let max_off = (0.18 * period).min(0.09);
        let base_t = beats[k];
        let mut row_max = 0f32;
        for s in 0..K {
            let frac = (s as f32 - (K / 2) as f32) / (K / 2) as f32;
            let cand_t = (base_t + frac * max_off).max(0.);
            cands[k][s] = cand_t;
            let raw = attack_at(cand_t);
            raw_attacks[k][s] = raw;
            // Small prior toward the coarse trajectory prevents drift in rests.
            let val = raw - 0.12 * frac * frac;
            obs[k][s] = val;
            row_max = row_max.max(val);
        }
        rigid_score += if base_t >= 0. {
            raw_attacks[k][K / 2]
        } else {
            attack_at(base_t)
        };
        if row_max > 0.35 {
            active_beats += 1;
        }
    }
    if active_beats * 2 < n {
        return false;
    }

    let mut dp = vec![[f32::NEG_INFINITY; K]; n];
    let mut back = vec![[0u8; K]; n];
    dp[0] = obs[0];
    for k in 1..n {
        let base_bpm = bpms[(k / 16).min(bpms.len() - 1)].clamp(40., 260.);
        let expected = 60. / base_bpm;
        for s in 0..K {
            let t_cur = cands[k][s];
            let mut best_val = f32::NEG_INFINITY;
            let mut best_prev = (K / 2) as u8;
            for p in 0..K {
                let dt = t_cur - cands[k - 1][p];
                if dt <= expected * 0.88 || dt >= expected * 1.12 {
                    continue;
                }
                let rel = (dt - expected) / expected;
                let penalty = 95.0 * rel * rel;
                let score = dp[k - 1][p] + obs[k][s] - penalty;
                if score > best_val {
                    best_val = score;
                    best_prev = p as u8;
                }
            }
            dp[k][s] = best_val;
            back[k][s] = best_prev;
        }
    }

    let (best_end, &best_dp) = dp[n - 1]
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();
    if !best_dp.is_finite() {
        return false;
    }
    let mut path = vec![0usize; n];
    path[n - 1] = best_end;
    for k in (1..n).rev() {
        path[k - 1] = back[k][path[k]] as usize;
    }
    let mut elastic_raw = 0f32;
    let mut proposed = Vec::with_capacity(n);
    for k in 0..n {
        let chosen = path[k];
        let t = cands[k][chosen];
        elastic_raw += raw_attacks[k][chosen];
        proposed.push(t);
    }
    if proposed.first().is_some_and(|t| *t < 0.)
        || proposed.windows(2).any(|w| w[1] <= w[0] + 0.08)
        || elastic_raw < rigid_score * 1.10
    {
        return false;
    }
    // Light 3-tap binomial smoothing on local beat intervals keeps live-drummer
    // groove organic without single-beat transient jitter.
    let mut smoothed = proposed.clone();
    for k in 1..n - 1 {
        smoothed[k] = 0.2 * proposed[k - 1] + 0.6 * proposed[k] + 0.2 * proposed[k + 1];
    }
    if smoothed.windows(2).any(|w| w[1] <= w[0] + 0.08) {
        return false;
    }
    beats.copy_from_slice(&smoothed);
    for (i, bpm) in bpms.iter_mut().enumerate() {
        let lo = i * 16;
        let hi = (lo + 16).min(beats.len() - 1);
        if hi > lo {
            *bpm = 60. * (hi - lo) as f32 / (beats[hi] - beats[lo]);
        }
    }
    true
}

/// Alignment confidence of an explicit (potentially elastic) beat slice against
/// local transient attacks, comparing on-beat energy to mid-beat off-phase energy.
pub(super) fn elastic_pulse_confidence(frames: &[Frame], segment_beats: &[f32]) -> f32 {
    if segment_beats.len() < 4 || frames.len() < 16 {
        return 0.;
    }
    let sample_at = |t: f32| -> f32 {
        let lo = frames.partition_point(|f| f.time < t - 0.025);
        let hi = frames.partition_point(|f| f.time <= t + 0.025);
        frames[lo..hi]
            .iter()
            .map(|f| f.onset * (1. - (f.time - t).abs() / 0.025).max(0.))
            .fold(0f32, f32::max)
    };
    let mut on_sum = 0f32;
    let mut ctrl_sum = 0f32;
    for w in segment_beats.windows(2) {
        let span = (w[1] - w[0]).max(0.1);
        on_sum += sample_at(w[0]);
        // Compare against 1/3-beat and 32nd-note off-grid controls so both
        // quarter-note and straight 8th/16th grooves score cleanly when aligned.
        let c1 = sample_at(w[0] + 0.375 * span);
        let c2 = sample_at(w[0] + 0.625 * span);
        ctrl_sum += 0.5 * (c1 + c2);
    }
    if on_sum <= 1e-5 {
        return 0.;
    }
    ((on_sum - ctrl_sum) / on_sum).clamp(0., 1.)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_small_tempo_change_keeps_the_observed_beat_phase() {
        for (gain, shift) in [(0.1, 0.), (1., 0.173), (4., 0.61)] {
            let mut truth = vec![0.08f32 + shift];
            while *truth.last().unwrap() < 100. {
                let last = *truth.last().unwrap();
                truth.push(last + 60. / if last < 48. + shift { 180. } else { 178. });
            }
            let frames: Vec<_> = (0..10000)
                .map(|i| {
                    let time = i as f32 * 0.01;
                    let distance = truth
                        .iter()
                        .map(|b| (time - b).abs())
                        .fold(f32::INFINITY, f32::min);
                    Frame {
                        time,
                        onset: gain * (1. - distance / 0.025).max(0.),
                        ..Default::default()
                    }
                })
                .collect();
            let mut beats: Vec<_> = (0..290)
                .map(|i| 0.08 + shift + i as f32 * 60. / 178.2)
                .collect();
            let mut bpms = vec![178.2; beats.len().div_ceil(16)];
            refine(&frames, &mut beats, &mut bpms);
            for i in 16..270 {
                assert!(
                    (beats[i] - truth[i]).abs() < 0.065,
                    "beat {i}: {} vs {}",
                    beats[i],
                    truth[i]
                );
            }
        }
    }

    #[test]
    fn a_short_fill_or_diffuse_flux_cannot_retime_the_recording() {
        for diffuse in [false, true] {
            let frames: Vec<_> = (0..10000)
                .map(|i| {
                    let time = i as f32 * 0.01;
                    Frame {
                        time,
                        onset: if diffuse {
                            1.
                        } else if (20. ..21.).contains(&time) {
                            (1. - (time * 2.).fract() / 0.05).max(0.)
                        } else {
                            0.
                        },
                        ..Default::default()
                    }
                })
                .collect();
            let original: Vec<_> = (0..190).map(|i| 0.08 + i as f32 * 60. / 119.).collect();
            let mut beats = original.clone();
            let mut bpms = vec![119.; beats.len().div_ceil(16)];
            refine(&frames, &mut beats, &mut bpms);
            assert_eq!(beats, original);
            assert!(bpms.iter().all(|b| *b == 119.));
        }
    }
}
