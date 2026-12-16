//! Independent attack-time check for passages whose broad-band autocorrelation
//! is diluted by syncopation. Never grants confidence from a generated grid alone.
use mixless_protocol::TrackAnalysis;

pub(crate) fn supports_grid(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    let grid = crate::grid::Grid(t);
    let period = 60. / grid.bpm(grid.beat(start));
    let first = t.moments.partition_point(|m| m.end_sec <= start);
    let last = t.moments.partition_point(|m| m.start_sec < end);
    let mut evidence = [0f32; 3];
    let mut eighth_evidence = 0f32;
    let mut sub16_on = 0f32;
    let mut sub16_off = 0f32;
    let sub_tol = (0.10 * period).clamp(0.02, 0.045);
    let mut hits = 0;
    let mut covered = [false; 4];
    let mut error = 0.;
    let mut weight = 0.;
    let mut previous = -1.;
    for m in &t.moments[first..last] {
        if m.low_onset < 0.45 || m.attack_sec - previous < 0.09 {
            continue;
        }
        previous = m.attack_sec;
        // MusicalMoment stores the low-band rise, whose analysis window
        // peaks about 30 ms after the broad-band attack used by the grid.
        let beat = grid.beat(m.attack_sec - 0.03);
        let offset = (beat - beat.round()) * period;
        for (i, shift) in [0., -0.25, 0.25].into_iter().enumerate() {
            let distance =
                (offset - shift * period + period * 0.5).rem_euclid(period) - period * 0.5;
            evidence[i] += m.low_onset * (1. - distance.abs() / 0.05).max(0.);
        }
        let eighth_dist = ((beat - 0.5) - (beat - 0.5).round()).abs() * period;
        eighth_evidence += m.low_onset * (1. - eighth_dist / 0.05).max(0.);
        let on16_dist = ((beat * 4.) - (beat * 4.).round()).abs() * (period * 0.25);
        let off16_dist = ((beat * 4. - 0.5) - (beat * 4. - 0.5).round()).abs() * (period * 0.25);
        sub16_on += m.low_onset * (1. - on16_dist / sub_tol).max(0.);
        sub16_off += m.low_onset * (1. - off16_dist / sub_tol).max(0.);
        if offset.abs() <= 0.045 {
            hits += 1;
            error += offset.abs() * m.low_onset;
            weight += m.low_onset;
            covered[(((m.attack_sec - start) / (end - start) * 4.) as usize).min(3)] = true;
        }
    }
    let quarter_dominant = evidence[0] > 1.4 * evidence[1].max(evidence[2]).max(0.1);
    let sixteenth_locked = evidence[0] >= 0.75 * evidence[1].max(evidence[2]).max(0.1)
        && eighth_evidence >= 0.35 * evidence[0]
        && sub16_on > 2.0 * sub16_off.max(0.15);
    hits >= 4
        && covered.iter().filter(|x| **x).count() >= 3
        && error / weight.max(1e-6) < 0.03
        && (quarter_dominant || sixteenth_locked)
}

/// Cross-track 16th-note groove compatibility in `[0, 1]`.
/// Folds measured transient onsets onto a 12-bin beat phase grid (capturing both
/// straight 16ths at 0/3/6/9 and triplet/swung subdivisions at 4/8) so straight
/// 4/4 drums are distinguished from heavily swung or triplet grooves. Returns
/// `1.0` when either side is sparse/beatless or lacks moments.
pub(crate) fn groove_compatibility(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
) -> f32 {
    fn profile(t: &TrackAnalysis, lo: f32, hi: f32) -> Option<([f32; 12], f32)> {
        if t.moments.is_empty() || hi <= lo + 0.5 {
            return None;
        }
        let beats = &t.tempo.beats;
        let first = t.moments.partition_point(|m| m.end_sec <= lo);
        let last = t.moments.partition_point(|m| m.start_sec < hi);
        let mut bins = [0.0f32; 12];
        let mut total = 0.0f32;
        if beats.len() >= 2 {
            // Walk the sorted beat array with a monotonic cursor rather than
            // repeating a binary search per moment inside candidate scoring.
            let mut bi = beats.partition_point(|&b| b <= lo).saturating_sub(1);
            let max_bi = beats.len() - 2;
            for m in &t.moments[first..last] {
                let w = m.onset.max(0.0) + 0.6 * m.low_onset.max(0.0);
                if w < 0.25 {
                    continue;
                }
                let sec = if m.low_onset >= 0.45 && m.attack_sec > 0.0 {
                    (m.attack_sec - 0.03).max(0.0)
                } else {
                    0.5 * (m.start_sec + m.end_sec)
                };
                while bi < max_bi && beats[bi + 1] <= sec {
                    bi += 1;
                }
                while bi > 0 && beats[bi] > sec {
                    bi -= 1;
                }
                let span = (beats[bi + 1] - beats[bi]).max(1e-4);
                let phase = ((sec - beats[bi]) / span).rem_euclid(1.0);
                let idx = ((phase * 12.0).round() as usize) % 12;
                bins[idx] += w;
                total += w;
            }
        } else {
            let grid = crate::grid::Grid(t);
            for m in &t.moments[first..last] {
                let w = m.onset.max(0.0) + 0.6 * m.low_onset.max(0.0);
                if w < 0.25 {
                    continue;
                }
                let sec = if m.low_onset >= 0.45 && m.attack_sec > 0.0 {
                    (m.attack_sec - 0.03).max(0.0)
                } else {
                    0.5 * (m.start_sec + m.end_sec)
                };
                let phase = grid.beat(sec).rem_euclid(1.0);
                let idx = ((phase * 12.0).round() as usize) % 12;
                bins[idx] += w;
                total += w;
            }
        }
        if total < 2.0 {
            return None;
        }
        let norm = bins.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        for v in &mut bins {
            *v /= norm;
        }
        // Triplet/swing ratio: energy on 1/3 & 2/3 beat (bins 4, 8) vs straight 16th offbeats (bins 3, 6, 9).
        let swing_e = bins[4] + bins[8];
        let straight_e = bins[3] + bins[6] + bins[9];
        let swing_ratio = swing_e / (swing_e + straight_e).max(1e-4);
        Some((bins, swing_ratio))
    }
    let (Some((pa, sa)), Some((pb, sb))) = (
        crate::memo::groove(a, ra, profile),
        crate::memo::groove(b, rb, profile),
    ) else {
        return 1.0;
    };
    let cosine: f32 = pa
        .iter()
        .zip(&pb)
        .map(|(x, y)| x * y)
        .sum::<f32>()
        .clamp(0.0, 1.0);
    let swing_gap = (sa - sb).abs();
    // Penalize straight-vs-triplet clashes while tolerating normal kick/hat density differences.
    (0.65 * cosine + 0.35 * (1.0 - (swing_gap / 0.65).min(1.0))).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn low_band_measurement_lag_is_not_a_beat_offset() {
        let mut t = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Intro,
            32,
            0.5,
            0.1,
        );
        for shift in [0., 0.125] {
            t.moments = (0..24)
                .map(|i| {
                    let sec = i as f32 * 0.5 + 0.03 + shift;
                    mixless_protocol::MusicalMoment {
                        start_sec: sec,
                        end_sec: sec + 0.05,
                        rms: 0.2,
                        band_db: [-20.; 3],
                        chroma: [0.; 12],
                        onset: 1.,
                        attack_sec: sec,
                        low_onset: 1.,
                        sustain: 0.,
                        pitch_midi: None,
                        vocal_confidence: Some(0.),
                    }
                })
                .collect();
            assert_eq!(supports_grid(&t, 0., 12.), shift == 0.);
        }
        t.moments.truncate(2);
        assert!(!supports_grid(&t, 0., 12.));
    }

    #[test]
    fn groove_compatibility_separates_straight_and_triplet_feels() {
        let make_groove = |id: i64, sub_offsets: &[f32]| {
            let mut t = crate::tests::track(
                id,
                120.,
                "8A",
                mixless_protocol::SectionLabel::Drop,
                16,
                0.8,
                0.1,
            );
            let mut moments = Vec::new();
            for beat in 0..32 {
                let base = beat as f32 * 0.5;
                for &sub in sub_offsets {
                    let sec = base + sub * 0.5;
                    moments.push(mixless_protocol::MusicalMoment {
                        start_sec: sec,
                        end_sec: sec + 0.04,
                        rms: 0.25,
                        band_db: [-18.; 3],
                        chroma: [0.; 12],
                        onset: 0.9,
                        attack_sec: sec + 0.03,
                        low_onset: if sub == 0.0 { 0.8 } else { 0.1 },
                        sustain: 0.,
                        pitch_midi: None,
                        vocal_confidence: Some(0.),
                    });
                }
            }
            t.moments = moments;
            t
        };
        let straight_a = make_groove(1, &[0.0, 0.25, 0.5, 0.75]);
        let straight_b = make_groove(2, &[0.0, 0.25, 0.5, 0.75]);
        let triplet = make_groove(3, &[0.0, 1.0 / 3.0, 2.0 / 3.0]);
        let sparse = crate::tests::track(
            4,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Breakdown,
            16,
            0.2,
            0.0,
        );

        let same = groove_compatibility(&straight_a, &straight_b, (0., 16.), (0., 16.));
        let clash = groove_compatibility(&straight_a, &triplet, (0., 16.), (0., 16.));
        let beatless = groove_compatibility(&straight_a, &sparse, (0., 16.), (0., 16.));
        assert!(
            same > 0.95,
            "matching straight grooves should score near 1.0: {same}"
        );
        assert!(
            clash < 0.65,
            "straight vs triplet groove should be clearly penalized: {clash}"
        );
        assert_eq!(
            beatless, 1.0,
            "sparse/beatless passages must not be penalized"
        );
    }

    #[test]
    fn rolling_sixteenth_low_onsets_support_grid_only_when_aligned() {
        for bpm in [95., 145., 174.] {
            let period = 60. / bpm;
            let mut t = crate::tests::track(
                1,
                bpm,
                "5A",
                mixless_protocol::SectionLabel::Drop,
                16,
                0.8,
                0.1,
            );
            for (phase_shift, expected) in [(0.0, true), (0.125, false)] {
                let mut moments = Vec::new();
                for beat in 0..24 {
                    for sub in [0.0, 0.25, 0.5, 0.75] {
                        let sec = (beat as f32 + sub + phase_shift) * period + 0.03;
                        moments.push(mixless_protocol::MusicalMoment {
                            start_sec: sec,
                            end_sec: sec + 0.04,
                            rms: 0.25,
                            band_db: [-18.; 3],
                            chroma: [0.; 12],
                            onset: 0.9,
                            attack_sec: sec,
                            low_onset: 0.85,
                            sustain: 0.,
                            pitch_midi: None,
                            vocal_confidence: Some(0.),
                        });
                    }
                }
                t.moments = moments;
                assert_eq!(
                    supports_grid(&t, 0., 24. * period),
                    expected,
                    "bpm={bpm} phase_shift={phase_shift}"
                );
            }
        }
    }
}
