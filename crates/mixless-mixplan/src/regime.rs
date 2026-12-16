//! Acoustic regime routing across genres without metadata tags.
//!
//! Electronic and quantized dance-pop windows stay in `QuantizedPulse` with zero
//! relaxation of DJ beat-lock or stem rules. Live-drummer / organic band windows
//! route to `ElasticGroove`, and beatless ambient / orchestral windows route to
//! `BeatlessFlow`.
use crate::musical::beatless;
use mixless_protocol::{SectionLabel, TrackAnalysis};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcousticRegime {
    /// Quantized electronic, house, techno, DnB, melodic dubstep, modern dance-pop/K-pop.
    QuantizedPulse,
    /// Live drummer, rock, country, funk, indie band, or variable-tempo recording.
    ElasticGroove,
    /// Beatless ambient, soundtrack, drone, or drumless rubato intro/outro pair.
    BeatlessFlow,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowProfile {
    pub mean_kick: f32,
    pub mean_onset: f32,
    pub mean_acoustic: f32,
    pub mean_ambient: f32,
    pub bpm_spread: f32,
}

pub(crate) fn window_profile(t: &TrackAnalysis, start: f32, end: f32) -> WindowProfile {
    let lo = start.min(end);
    let hi = end.max(lo + 0.05);
    let mut kick = 0f32;
    let mut onset = 0f32;
    let mut acoustic = 0f32;
    let mut ambient = 0f32;
    let mut weight = 0f32;
    for b in &t.bars {
        if b.end_sec <= lo || b.start_sec >= hi || b.rms <= 0.001 {
            continue;
        }
        let w = (b.end_sec.min(hi) - b.start_sec.max(lo)).max(0.);
        kick += b.kick_salience * w;
        onset += b.onset_density * w;
        acoustic += b.acoustic_live * w;
        ambient += b.ambient_sustained * w;
        weight += w;
    }
    let inv = if weight > 1e-4 { 1. / weight } else { 0. };
    let g = crate::grid::Grid(t);
    let (b0, b1) = (g.beat(start), g.beat(end));
    let seg_spread = |min_conf: f32| -> Option<f32> {
        let mut lo = f32::INFINITY;
        let mut hi = 0f32;
        for (i, s) in t.tempo.segments.iter().enumerate() {
            let conf = t
                .tempo
                .pulse_confidence
                .get(i)
                .copied()
                .unwrap_or(s.confidence);
            if s.bpm.is_finite()
                && s.bpm > 0.
                && s.end_beat > b0 - 0.5
                && s.start_beat < b1 + 0.5
                && conf >= min_conf
            {
                lo = lo.min(s.bpm);
                hi = hi.max(s.bpm);
            }
        }
        (lo.is_finite() && lo > 0. && hi >= lo).then(|| hi / lo - 1.)
    };
    let bpm_spread = seg_spread(0.50).or_else(|| seg_spread(0.)).unwrap_or(0.);
    WindowProfile {
        mean_kick: kick * inv,
        mean_onset: onset * inv,
        mean_acoustic: acoustic * inv,
        mean_ambient: ambient * inv,
        bpm_spread,
    }
}

pub(crate) fn classify_pair(
    a: &TrackAnalysis,
    ra: (f32, f32),
    b: &TrackAnalysis,
    rb: (f32, f32),
) -> AcousticRegime {
    let pa = window_profile(a, ra.0, ra.1);
    let pb = window_profile(b, rb.0, rb.1);

    let a_beatless = beatless(a, ra.0, ra.1)
        && pa.mean_kick < 0.22
        && (pa.mean_ambient >= 0.28 || pa.mean_onset < 2.4);
    let b_beatless = beatless(b, rb.0, rb.1)
        && pb.mean_kick < 0.22
        && (pb.mean_ambient >= 0.28 || pb.mean_onset < 2.4);
    if a_beatless && b_beatless {
        return AcousticRegime::BeatlessFlow;
    }

    let elastic_a = pa.bpm_spread > 0.0035 || pa.mean_acoustic >= 0.34;
    let elastic_b = pb.bpm_spread > 0.0035 || pb.mean_acoustic >= 0.34;
    if elastic_a || elastic_b {
        return AcousticRegime::ElasticGroove;
    }

    AcousticRegime::QuantizedPulse
}

pub(crate) fn audible_end_and_usual(t: &TrackAnalysis) -> (f32, Option<f32>) {
    crate::memo::fade_stats(t, |t| {
        let audible_end = t
            .bars
            .iter()
            .rev()
            .find(|b| b.rms > 0.001 && b.section != SectionLabel::Silence)
            .map_or(t.duration_sec, |b| b.end_sec.min(t.duration_sec));
        let mut levels: Vec<f32> = t
            .bars
            .iter()
            .filter(|b| b.rms > 0.001 && b.section != SectionLabel::Silence)
            .map(|b| b.rms)
            .collect();
        let usual = if levels.len() < 12 {
            None
        } else {
            let idx = (levels.len() - 1) * 4 / 5;
            Some(*levels.select_nth_unstable_by(idx, f32::total_cmp).1)
        };
        (audible_end, usual)
    })
}

/// True when `[start, end]` covers a mastered studio fade-out tail near the end
/// of a pop, K-pop, rock, or country track (monotonically decaying master level).
/// Electronic DJ outros hold constant drum level and therefore return `false`.
pub(crate) fn mastered_fade_out(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    if start < t.duration_sec * 0.72 || end - start < 5.0 {
        return false;
    }
    let (audible_end, usual) = audible_end_and_usual(t);
    if end < audible_end - 1.2 {
        return false;
    }
    let Some(usual) = usual else {
        return false;
    };
    let window: Vec<f32> = t
        .bars
        .iter()
        .filter(|b| b.end_sec > start + 0.05 && b.start_sec < end - 0.05 && b.rms > 0.0005)
        .map(|b| b.rms)
        .collect();
    if window.len() < 4 {
        return false;
    }
    let q = (window.len() / 3).max(1);
    let head = window[..q].iter().sum::<f32>() / q as f32;
    let tail = window[window.len() - q..].iter().sum::<f32>() / q as f32;
    if head < usual * 0.25 || tail > usual * 0.36 || head < tail * 1.65 {
        return false;
    }
    let monotonic = window.windows(2).filter(|w| w[1] <= w[0] * 1.08).count();
    monotonic * 4 >= (window.len() - 1) * 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn electronic_tracks_stay_quantized_while_live_and_ambient_route_cleanly() {
        let edm_a = crate::tests::track(1, 128., "8A", SectionLabel::Outro, 32, 0.9, 0.25);
        let edm_b = crate::tests::track(2, 128., "8A", SectionLabel::Intro, 32, 0.9, 0.20);
        assert_eq!(
            classify_pair(&edm_a, (40., 60.), &edm_b, (0., 20.)),
            AcousticRegime::QuantizedPulse
        );

        let mut rock = edm_a.clone();
        for b in &mut rock.bars {
            b.acoustic_live = 0.65;
        }
        assert_eq!(
            classify_pair(&rock, (40., 60.), &edm_b, (0., 20.)),
            AcousticRegime::ElasticGroove
        );

        let mut amb_a = crate::tests::track(3, 90., "8A", SectionLabel::Outro, 16, 0.0, 0.12);
        let mut amb_b = crate::tests::track(4, 110., "8A", SectionLabel::Intro, 16, 0.0, 0.10);
        for b in amb_a.bars.iter_mut().chain(&mut amb_b.bars) {
            b.hat_salience = 0.1;
            b.onset_density = 0.4;
            b.ambient_sustained = 0.7;
        }
        assert_eq!(
            classify_pair(&amb_a, (10., 30.), &amb_b, (0., 20.)),
            AcousticRegime::BeatlessFlow
        );
    }

    #[test]
    fn mastered_fade_out_distinguishes_pop_decay_from_flat_dj_outro() {
        let mut pop = crate::tests::track(1, 124., "8A", SectionLabel::Outro, 48, 0.6, 0.30);
        for (k, bar) in pop.bars[38..48].iter_mut().enumerate() {
            bar.rms = 0.30 * (1. - k as f32 * 0.085).max(0.03);
        }
        let start = pop.bars[38].start_sec;
        let end = pop.bars[47].end_sec;
        assert!(mastered_fade_out(&pop, start, end));

        let dj = crate::tests::track(2, 124., "8A", SectionLabel::Outro, 48, 0.8, 0.25);
        assert!(!mastered_fade_out(&dj, start, end));
    }

    #[test]
    fn window_profile_ignores_distant_tempo_shifts_and_weak_breakdowns_but_detects_local_drift() {
        use mixless_protocol::TempoSegment;
        for scale in [0.75, 1.0, 1.25] {
            let bpm = 128. * scale;
            let bar = 240. / bpm;
            let mut t = crate::tests::track(1, bpm, "8A", SectionLabel::Outro, 64, 0.72, 0.25);
            for b in &mut t.bars {
                b.acoustic_live = 0.28;
            }
            t.tempo.segments = vec![
                TempoSegment {
                    start_beat: 0.,
                    end_beat: 64.,
                    bpm,
                    confidence: 0.92,
                },
                // Sparse breakdown with unreliable local tempo estimate inside the window.
                TempoSegment {
                    start_beat: 64.,
                    end_beat: 96.,
                    bpm: bpm * 0.82,
                    confidence: 0.90,
                },
                TempoSegment {
                    start_beat: 96.,
                    end_beat: 192.,
                    bpm,
                    confidence: 0.92,
                },
                // Confident tempo change far outside [8..32] bars.
                TempoSegment {
                    start_beat: 192.,
                    end_beat: 256.,
                    bpm: bpm * 1.10,
                    confidence: 0.92,
                },
            ];
            t.tempo.pulse_confidence = vec![0.92, 0.15, 0.92, 0.92];

            let steady = window_profile(&t, 8. * bar, 32. * bar);
            assert!(
                steady.bpm_spread < 1e-4,
                "scale={scale}: unexpected spread {}",
                steady.bpm_spread
            );
            assert_eq!(
                classify_pair(&t, (8. * bar, 32. * bar), &t, (8. * bar, 32. * bar)),
                AcousticRegime::QuantizedPulse
            );

            // Counterexample: a window genuinely straddling the confident tempo shift
            // at bar 48 (beat 192) measures real local bpm_spread and routes to ElasticGroove.
            let shifting = window_profile(&t, 44. * bar, 56. * bar);
            assert!(shifting.bpm_spread > 0.08);
            assert_eq!(
                classify_pair(&t, (44. * bar, 56. * bar), &t, (8. * bar, 32. * bar)),
                AcousticRegime::ElasticGroove
            );
        }
    }
}
