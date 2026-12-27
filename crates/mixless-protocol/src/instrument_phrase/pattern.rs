use super::{pulse, pulse_with_hint, InstrumentBoundary, InstrumentBoundaryKind};
use crate::{StemNote, TrackAnalysis};

// Match polyphonic notes one-to-one: duplicated harmonics cannot explain every
// note in a different melody. Absolute pitches retain harmonic identity;
// transposing the whole recording preserves the result.
fn similarity(a: &[StemNote], b: &[StemNote], lag: f32, pulse: f32) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.;
    }
    let mut stack_used = [false; 64];
    let mut heap_used = Vec::new();
    let used: &mut [bool] = if b.len() <= stack_used.len() {
        &mut stack_used[..b.len()]
    } else {
        heap_used.resize(b.len(), false);
        &mut heap_used
    };
    let mut matched = 0.;
    for n in a {
        let candidate = b
            .iter()
            .enumerate()
            .filter(|(i, m)| {
                !used[*i]
                    && m.midi == n.midi
                    && (m.start_sec - n.start_sec - lag).abs() <= pulse * 0.15
                    && ((m.end_sec - m.start_sec) - (n.end_sec - n.start_sec)).abs()
                        <= pulse * 0.25 + (n.end_sec - n.start_sec) * 0.15
            })
            .min_by(|(_, x), (_, y)| {
                (x.start_sec - n.start_sec - lag)
                    .abs()
                    .total_cmp(&(y.start_sec - n.start_sec - lag).abs())
            });
        if let Some((i, m)) = candidate {
            used[i] = true;
            matched += n.confidence.min(m.confidence);
        }
    }
    2. * matched / a.iter().chain(b).map(|n| n.confidence).sum::<f32>()
}

// Keep simultaneous notes together; do not turn a chord's arbitrary storage
// ordering into an ascending melody. This is a pitch-centroid contour, not a
// claim to have separated the lead from accompaniment.
fn contour(notes: &[StemNote], pulse: f32) -> Vec<(f32, f32)> {
    let mut groups: Vec<(f32, f32, f32)> = vec![];
    for n in notes {
        if let Some(g) = groups
            .last_mut()
            .filter(|g| n.start_sec - g.0 <= pulse * 0.15)
        {
            g.1 += n.midi as f32 * n.confidence;
            g.2 += n.confidence;
        } else {
            groups.push((n.start_sec, n.midi as f32 * n.confidence, n.confidence));
        }
    }
    groups.into_iter().map(|(s, p, w)| (s, p / w)).collect()
}
fn contour_similarity(a: &[StemNote], b: &[StemNote], lag: f32, pulse: f32) -> f32 {
    let (a, b) = (contour(a, pulse), contour(b, pulse));
    let mut pairs = vec![];
    let mut next = 0;
    for &(time, pitch) in &a {
        if let Some((index, &(_, other))) = b
            .iter()
            .enumerate()
            .skip(next)
            .filter(|(_, v)| (v.0 - time - lag).abs() <= pulse * 0.15)
            .min_by(|(_, x), (_, y)| {
                (x.0 - time - lag)
                    .abs()
                    .total_cmp(&(y.0 - time - lag).abs())
            })
        {
            pairs.push((pitch, other));
            next = index + 1;
        }
    }
    // A missing transcription onset should not erase an otherwise observed
    // contour. Compare intervals between matched attack groups, not indices.
    if pairs.len() < 3 || pairs.len() as f32 / (a.len().max(b.len()) as f32) < 0.85 {
        return 0.;
    }
    let mut movement = 0.;
    let mut error = 0.;
    for pair in pairs.windows(2) {
        let (x, y) = (pair[1].0 - pair[0].0, pair[1].1 - pair[0].1);
        movement += x.abs().max(y.abs());
        error += (x - y).abs();
    }
    // A repeated single held pitch, tremolo or stable pad is not a sequence
    // with a demonstrated melodic cycle ending.
    if movement < 2. {
        0.
    } else {
        (1. - error / movement).max(0.)
    }
}

/// A supporting voice can repeat a rhythmic pitch without melodic motion.
/// It cannot itself nominate a melodic ending, and a held crossing note still
/// prevents moving the shared instrument lane through this cycle.
pub(super) fn supports_cycle(t: &TrackAnalysis, notes: &[StemNote], at: f32, period: f32) -> bool {
    let Some(pulse) = pulse(t, at) else {
        return false;
    };
    let tolerance = pulse * 0.15;
    let lo_a = notes.partition_point(|n| n.start_sec < at - 2. * period - tolerance);
    let lo_b = notes.partition_point(|n| n.start_sec < at - period - tolerance);
    let lo_c = notes.partition_point(|n| n.start_sec < at - tolerance);
    let hi_c = notes.partition_point(|n| n.start_sec < at + period - tolerance);
    if lo_a >= lo_b || lo_b >= lo_c || lo_c >= hi_c {
        return false;
    }
    let a = &notes[lo_a..lo_b];
    let b = &notes[lo_b..lo_c];
    let c = &notes[lo_c..hi_c];
    similarity(a, b, period, pulse) >= 0.85
        && similarity(b, c, period, pulse) >= 0.85
        && !notes[..lo_c].iter().any(|n| n.end_sec > at + pulse * 0.25)
}

pub(super) fn good_beat_prefix(t: &TrackAnalysis) -> Vec<u32> {
    let s = &t.tempo;
    let mut prefix = Vec::with_capacity(s.beats.len() + 1);
    prefix.push(0);
    let mut acc = 0u32;
    for beat in 0..s.beats.len() {
        let b = beat as f32;
        let ok = s.segments.iter().enumerate().any(|(j, seg)| {
            b >= seg.start_beat
                && b < seg.end_beat
                && s.pulse_confidence.get(j).copied().unwrap_or(seg.confidence) >= 0.65
        });
        acc += u32::from(ok);
        prefix.push(acc);
    }
    prefix
}

pub(super) fn boundaries_with_beats(
    t: &TrackAnalysis,
    notes: &[StemNote],
    good_beats: &[u32],
) -> Vec<InstrumentBoundary> {
    // Each of the three disjoint cycles below needs at least three notes.
    // Most separated trajectories are short fragments, so reject them before
    // repeatedly walking the complete track clock for every fragment.
    if notes.len() < 9 {
        return vec![];
    }
    let mut result = vec![];
    let mut beat_hint = 0usize;
    // Downbeats select the phase of a repeated motif. Recurrence alone is
    // equally true at every cyclic rotation and cannot locate its beginning.
    for (i, &at) in t.tempo.downbeats.iter().enumerate() {
        let Some(pulse) = pulse_with_hint(t, at, &mut beat_hint) else {
            continue;
        };
        for bars in [1, 2, 4, 8] {
            if i < bars * 2 || i + bars >= t.tempo.downbeats.len() {
                continue;
            }
            let (a, b, c) = (
                t.tempo.downbeats[i - bars * 2],
                t.tempo.downbeats[i - bars],
                t.tempo.downbeats[i + bars],
            );
            let period = at - b;
            if period < 2. * pulse
                || period > 32. * pulse
                || ((b - a) / period - 1.).abs() > 0.05
                || ((c - at) / period - 1.).abs() > 0.05
            {
                continue;
            }
            let tolerance = pulse * 0.15;
            if notes[notes.len() - 3].start_sec < at - tolerance
                || notes[2].start_sec >= b - tolerance
            {
                continue;
            }
            let lo_prev = notes.partition_point(|n| n.start_sec < a - tolerance);
            let lo_mid = notes.partition_point(|n| n.start_sec < b - tolerance);
            if lo_mid < lo_prev + 3 {
                continue;
            }
            let lo_next = notes.partition_point(|n| n.start_sec < at - tolerance);
            if lo_next < lo_mid + 3 {
                continue;
            }
            let hi_next = notes.partition_point(|n| n.start_sec < c - tolerance);
            if hi_next < lo_next + 3 {
                continue;
            }
            let s = &t.tempo;
            let first = s.beats.partition_point(|v| *v < a);
            let last = s.beats.partition_point(|v| *v < c);
            if first >= last
                || last >= s.beats.len()
                || (good_beats[last] - good_beats[first]) as usize != last - first
            {
                continue;
            }
            let previous = &notes[lo_prev..lo_mid];
            let middle = &notes[lo_mid..lo_next];
            let next = &notes[lo_next..hi_next];
            let sim_ab = similarity(previous, middle, b - a, pulse);
            if sim_ab < 0.85 {
                continue;
            }
            let sim_bc = similarity(middle, next, period, pulse);
            if sim_bc < 0.85 {
                continue;
            }
            let con_ab = contour_similarity(previous, middle, b - a, pulse);
            if con_ab < 0.85 {
                continue;
            }
            let con_bc = contour_similarity(middle, next, period, pulse);
            if con_bc < 0.85 {
                continue;
            }
            let similarity = sim_ab.min(sim_bc);
            let contour = con_ab.min(con_bc);
            // A new note group must actually begin on this cycle. Retain the
            // previous group's release separately, including its short tail.
            let attack = next[0].start_sec;
            let release = middle.iter().map(|n| n.end_sec).fold(0., f32::max);
            if (attack - at).abs() > tolerance
                || release > attack + 0.25 * pulse
                || notes[..lo_next]
                    .iter()
                    .any(|n| n.end_sec > attack + 0.25 * pulse)
            {
                continue;
            }
            result.push(InstrumentBoundary {
                kind: InstrumentBoundaryKind::Motif,
                start_sec: middle[0].start_sec,
                release_sec: release,
                next_attack_sec: attack,
                period_sec: Some(period),
                note_similarity: similarity,
                contour_similarity: contour,
            });
            // Prefer the shortest demonstrated complete cycle. Longer spans
            // made of the same motif do not add distinct musical evidence.
            break;
        }
    }
    result
}
