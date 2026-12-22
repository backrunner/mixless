use crate::{constraints::user_range, grid::Grid};
use mixless_protocol::{Cue, CueKind, TrackAnalysis};

/// An overlap-friendly passage is not permission to abandon a musical phrase.
/// Zero-novelty periodic markers are timing hypotheses, not observed endings.
pub(crate) fn exit_boundary(t: &TrackAnalysis, sec: f32) -> bool {
    if sec >= t.duration_sec - 0.001 {
        return true;
    }
    t.sections
        .iter()
        .any(|s| (s.start_sec - sec).abs() < 0.08 || (s.end_sec - sec).abs() < 0.08)
        || t.phrase_boundaries
            .iter()
            .any(|p| (p.time_sec - sec).abs() < 0.08 && p.confidence >= 0.5 && p.novelty >= 0.15)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn periodic_or_recovery_markers_never_authorize_abandoning_a_phrase() {
        for bpm in [90., 120., 175.] {
            let mut t = crate::tests::track(
                1,
                bpm,
                "8A",
                mixless_protocol::SectionLabel::Outro,
                32,
                0.8,
                0.2,
            );
            let interior = t.bars[16].start_sec;
            assert!(
                !exit_boundary(&t, interior),
                "missing evidence is not an automatic eight-bar exit"
            );
            assert!(exit_boundary(&t, t.duration_sec));
            for novelty in [0., 0.05, 0.14] {
                t.phrase_boundaries = vec![mixless_protocol::PhraseBoundary {
                    time_sec: interior,
                    confidence: 0.9,
                    novelty,
                }];
                assert!(!exit_boundary(&t, interior));
                assert!(!points(&t, &[], true, 0.)
                    .iter()
                    .any(|p| (Grid(&t).sec(*p) - interior).abs() < 0.08));
            }
            for novelty in [0.16, 0.3, 0.8] {
                t.phrase_boundaries[0].novelty = novelty;
                assert!(exit_boundary(&t, interior));
                assert!(!exit_boundary(&t, interior + 0.5));
            }
            t.phrase_boundaries[0].confidence = 0.3;
            assert!(!exit_boundary(&t, interior));
        }
    }
}

/// A sung line that runs to a measured release is a musical ending. In the
/// middle of a section it is still a place the voice finishes, so it is a
/// legitimate exit and the point a long vocal carry hands the floor over on.
pub(crate) fn vocal_release(t: &TrackAnalysis, sec: f32) -> bool {
    let g = Grid(t);
    // The end of the file stops a voice; it is not the voice finishing.
    if sec >= t.duration_sec - 0.5 || !crate::continuity::voice_released(t, sec) {
        return false;
    }
    (1..=2).any(|bars| {
        let lookback = g.sec((g.beat(sec) - bars as f32 * g.meter()).max(0.));
        crate::continuity::voice_active(t, lookback) > 0.35
    })
}

#[derive(Clone, Copy)]
pub(crate) struct OuterBoundaries {
    points: [f32; 5],
    len: u8,
}

impl OuterBoundaries {
    fn new(t: &TrackAnalysis) -> Self {
        let g = Grid(t);
        let mut points = [0f32; 5];
        let mut len = 0usize;
        if let Some(s) = t
            .sections
            .iter()
            .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
        {
            points[len] = s.start_sec;
            len += 1;
            points[len] = g.sec(g.beat(s.start_sec));
            len += 1;
            let d0 = g.sec(g.ceil_bar(s.start_sec));
            if d0 < s.end_sec - 0.08 {
                points[len] = d0;
                len += 1;
            }
        }
        if let Some(s) = t
            .sections
            .iter()
            .rev()
            .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
        {
            points[len] = s.end_sec;
            len += 1;
            let d1 = g.sec(g.floor_bar(s.end_sec));
            if d1 > s.start_sec + 0.08 {
                points[len] = d1;
                len += 1;
            }
        }
        Self {
            points,
            len: len as u8,
        }
    }

    #[inline]
    fn contains(self, sec: f32) -> bool {
        self.points[..self.len as usize]
            .iter()
            .any(|&p| (sec - p).abs() < 0.08)
    }
}

fn outer_section_boundary(t: &TrackAnalysis, sec: f32) -> bool {
    crate::memo::outer_boundaries(t, OuterBoundaries::new).contains(sec)
}

pub(crate) fn boundary_quality(t: &TrackAnalysis, sec: f32) -> f32 {
    if !t.phrase_boundaries.is_empty() {
        let recorded = t
            .phrase_boundaries
            .iter()
            .filter(|p| (p.time_sec - sec).abs() < 0.08)
            .map(|p| (p.confidence + p.novelty.min(1.) * 0.1).min(1.))
            .fold(0., f32::max);
        if recorded >= 0.65 {
            return recorded;
        }
        return if outer_section_boundary(t, sec) {
            recorded.max(0.65)
        } else {
            recorded
        };
    }
    // Legacy/hand-annotated analyses: infer metrical phrases relative to a
    // section's first downbeat, never from the bar feature's array index.
    let g = Grid(t);
    t.sections
        .iter()
        .map(|s| {
            if (s.start_sec - sec).abs() < 0.08 || (s.end_sec - sec).abs() < 0.08 {
                return 0.75;
            }
            if sec < s.start_sec || sec > s.end_sec {
                return 0.;
            }
            let bars = (g.beat(sec) - g.ceil_bar(s.start_sec)) / g.meter();
            if (bars / 8. - (bars / 8.).round()).abs() < 0.01 {
                0.6
            } else {
                0.
            }
        })
        .fold(0., f32::max)
}

/// A part-by-part entrance may follow a quiet pickup by a few downbeats.
/// This is not a new phrase boundary and never authorizes a full-mix cut.
pub(crate) fn layer_entry(t: &TrackAnalysis, sec: f32) -> bool {
    let g = Grid(t);
    let beat = g.beat(sec);
    t.stems.is_some()
        && t.sections.iter().any(|s| {
            matches!(
                s.label,
                mixless_protocol::SectionLabel::Intro
                    | mixless_protocol::SectionLabel::Unknown
                    | mixless_protocol::SectionLabel::Break
                    | mixless_protocol::SectionLabel::Breakdown
            ) && sec > s.start_sec + 0.05
                && beat - g.ceil_bar(s.start_sec) <= 4. * g.meter() + 0.01
                && g.sec(beat + 4. * g.meter()) <= s.end_sec + 0.05
                && (g.sec(g.floor_bar(sec)) - sec).abs() < 0.01
                && boundary_quality(t, s.start_sec) >= 0.5
                && crate::smooth::grid_reliable(t, sec, g.sec(beat + 4. * g.meter()))
        })
}

pub(crate) fn points(t: &TrackAnalysis, cues: &[Cue], out: bool, earliest: f32) -> Vec<f32> {
    search_points(t, cues, out, earliest, true)
}

// Offline reference search keeps every evidence-generated anchor. Musical
// eligibility and explicit cues are deliberately identical to production.
#[cfg(test)]
pub(crate) fn audit_points(t: &TrackAnalysis, cues: &[Cue], out: bool, earliest: f32) -> Vec<f32> {
    search_points(t, cues, out, earliest, false)
}

fn search_points(
    t: &TrackAnalysis,
    cues: &[Cue],
    out: bool,
    earliest: f32,
    bounded: bool,
) -> Vec<f32> {
    let g = Grid(t);
    let explicit: Vec<_> = cues
        .iter()
        .filter(|c| c.user_set && c.kind != CueKind::Hot)
        .collect();
    let role = if out { CueKind::Out } else { CueKind::In };
    if explicit.len() == 1 && explicit[0].kind == role {
        let sec = explicit[0].frame as f32 / t.sample_rate.max(1) as f32;
        let reliable =
            t.tempo.beats.len() >= 8 && t.tempo.segments.iter().any(|s| s.confidence >= 0.65);
        let snapped = if out {
            g.ceil_bar(sec)
        } else {
            g.floor_bar(sec)
        };
        // An uncertain grid (or a final pickup beyond its last full bar)
        // cannot move a manual marker outside the audio. Use a native bridge.
        return vec![if reliable && g.sec(snapped) <= t.duration_sec {
            snapped
        } else {
            g.beat(sec)
        }];
    }
    let audible_end = t
        .bars
        .iter()
        .rev()
        .find(|b| b.rms > 0.001 && b.section != mixless_protocol::SectionLabel::Silence)
        .map_or(t.duration_sec, |b| b.end_sec.min(t.duration_sec));
    let mut result: Vec<_> = t
        .phrase_boundaries
        .iter()
        .filter(|p| p.confidence >= 0.5)
        .map(|p| g.beat(p.time_sec))
        .collect();
    if out {
        if let Some(s) = t
            .sections
            .iter()
            .rev()
            .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
        {
            result.push(g.beat(s.end_sec));
        }
    } else if let Some(s) = t
        .sections
        .iter()
        .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
    {
        result.push(g.beat(s.start_sec));
    }
    let kind = if out {
        mixless_protocol::MixRegionKind::Out
    } else {
        mixless_protocol::MixRegionKind::In
    };
    result.extend(
        t.mix_regions
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| g.beat(r.anchor_sec)),
    );
    for s in &t.sections {
        if out {
            result.push(g.floor_bar(s.end_sec));
        } else {
            result.push(g.ceil_bar(s.start_sec));
        }
        if t.phrase_boundaries.is_empty() {
            let mut beat = g.ceil_bar(s.start_sec);
            while g.sec(beat) < s.end_sec {
                result.push(beat);
                beat += 8. * g.meter();
            }
        }
    }
    if out {
        result.push(g.floor_bar(audible_end));
    } else {
        result.push(
            g.ceil_bar(
                t.bars
                    .iter()
                    .find(|b| b.rms > 0.001)
                    .map_or(0., |b| b.start_sec),
            ),
        );
    }
    let mut window_points = vec![];
    if !out && t.stems.is_some() && explicit.is_empty() {
        // A quiet pickup can occupy the weak edge of a grid-analysis window.
        // Offer the first measured downbeat inside that introductory phrase,
        // rather than either trusting the weak clock or missing the entire
        // tempo-matched entrance. Final voice/peak guards still apply.
        for s in &t.sections {
            if !matches!(
                s.label,
                mixless_protocol::SectionLabel::Intro
                    | mixless_protocol::SectionLabel::Unknown
                    | mixless_protocol::SectionLabel::Break
                    | mixless_protocol::SectionLabel::Breakdown
            ) {
                continue;
            }
            let begin = g.ceil_bar(s.start_sec);
            for bar in 1..=4 {
                let beat = begin + bar as f32 * g.meter();
                let sec = g.sec(beat);
                let end = g.sec(beat + 4. * g.meter());
                if end > s.end_sec + 0.05 {
                    break;
                }
                if sec < t.duration_sec * 0.5 && layer_entry(t, sec) {
                    window_points.push(beat);
                    break;
                }
            }
        }
        result.extend(&window_points);
    }
    if out {
        for (start, end) in crate::recovery::windows(t) {
            let mut beat = g.ceil_bar(start);
            while g.sec(beat) <= end + 0.05 {
                if g.sec(beat) >= earliest.max((t.duration_sec * 0.25).min(60.)) {
                    window_points.push(beat);
                }
                beat += g.meter();
            }
        }
        result.extend(&window_points);
    }
    let manual = crate::cue_policy::auto_anchors(t, cues, out);
    result.extend(&manual);
    // Where a sung line finishes is a musical ending even inside a section.
    // A long carry hands the floor over there, so it must be a candidate.
    let mut vocal_ends = vec![];
    if out && t.stems.is_some() {
        for (_, phrase_end) in crate::vocals::phrases(t) {
            // A phrase ends at the last bar that still had a voice, so that
            // bar line is usually still mid-syllable and the release sits a
            // little after it. Walk to the first downbeat the voice has
            // actually let go on — where a long carry can take the floor.
            let mut beat = g.ceil_bar(phrase_end);
            let limit = beat + 4. * g.meter();
            while beat < limit && !crate::continuity::voice_released(t, g.sec(beat)) {
                beat += g.meter();
            }
            if g.sec(beat) >= earliest && g.sec(beat) <= audible_end + 0.001 {
                for end in [beat, beat + g.meter()] {
                    if g.sec(end) <= audible_end + 0.001 && vocal_release(t, g.sec(end)) {
                        vocal_ends.push(end);
                        result.push(end);
                    }
                }
            }
        }
    }
    // Bar-level voice phrases can span several actual sung lines. Include
    // rests measured in the fine stem frames, allowing a voice to finish over
    // the next bed and leave on the following downbeat inside that rest.
    if out {
        if let Some(stems) = &t.stems {
            let mut rest = None;
            for f in &stems.frames {
                if f.vocal_activity < 0.2 {
                    let start = *rest.get_or_insert(f.start_sec);
                    let beat = g.ceil_bar(start + 0.2);
                    let sec = g.sec(beat);
                    if f.end_sec >= sec
                        && sec >= earliest
                        && sec <= audible_end
                        && vocal_release(t, sec)
                        && !crate::vocals::held_note(t, sec)
                        && !vocal_ends.contains(&beat)
                    {
                        vocal_ends.push(beat);
                        result.push(beat);
                    }
                } else {
                    rest = None;
                }
            }
        }
    }
    result.retain(|b| {
        let is_manual = manual.iter().any(|m| (*m - *b).abs() < 0.01);
        let sec = g.sec(*b);
        b.is_finite()
            && sec >= 0.
            && sec <= audible_end + 0.001
            && (!out
                || is_manual
                || exit_boundary(t, sec)
                || vocal_release(t, sec)
                || crate::recovery::relative(t, sec))
            && if out {
                sec + 0.001 >= earliest && (is_manual || sec >= (t.duration_sec * 0.25).min(60.))
            } else {
                is_manual || sec < t.duration_sec * 0.5
            }
    });
    let merit = |beat: f32| {
        let sec = g.sec(beat);
        // Entry checks the incoming phrase, not the previous one.
        let probe = if out { sec - 0.01 } else { sec + 0.01 };
        let bar = t
            .bars
            .iter()
            .find(|b| probe >= b.start_sec && probe < b.end_sec);
        let vocal = bar.map_or(0.6, |b| b.vocal_presence);
        let silence = bar.is_some_and(|b| b.rms <= 0.001);
        let position = if out {
            0.5 - crate::drops::penalty(t, sec, 0.)
        } else {
            1. - sec / t.duration_sec
        };
        let hot = cues.iter().any(|c| {
            c.kind == CueKind::Hot
                && c.user_set
                && (c.frame as f32 / t.sample_rate as f32 - sec).abs()
                    <= 2. * g.meter() * 60. / g.bpm(beat)
        });
        let window = t
            .mix_regions
            .iter()
            .filter(|r| r.kind == kind && (r.anchor_sec - sec).abs() < 0.15)
            .map(|r| r.confidence)
            .fold(0., f32::max);
        boundary_quality(t, sec).max(crate::cue_policy::manual_quality(t, cues, sec, out)) * 0.8
            + window * 0.4
            + position * 0.3
            - vocal * 0.5
            + if hot { 0.3 } else { 0. }
            - if silence { 2. } else { 0. }
    };
    result.sort_by(|a, b| merit(*b).total_cmp(&merit(*a)).then(a.total_cmp(b)));
    if let Some((start, end)) = user_range(cues, t.sample_rate) {
        result.insert(
            0,
            if out {
                g.ceil_bar(end)
            } else {
                g.floor_bar(start)
            },
        );
    }
    let mut unique = Vec::new();
    for beat in result {
        if !unique.iter().any(|b: &f32| (*b - beat).abs() < 0.01) {
            unique.push(beat);
        }
    }
    let peak_starts = if out { vec![] } else { crate::drops::peaks(t) };
    let peak_entries: Vec<_> = unique
        .iter()
        .copied()
        .filter(|beat| {
            peak_starts
                .iter()
                .any(|p| (p.0 - g.sec(*beat)).abs() < 0.05)
        })
        .collect();
    // Keep structural recovery exits even if a dense drop has eight louder,
    // higher-confidence phrase candidates. Safety gates run after enumeration.
    let recovery: Vec<_> = unique
        .iter()
        .copied()
        .filter(|beat| {
            out && t.sections.iter().any(|s| {
                crate::drops::recovery(s.label)
                    && g.sec(*beat) > s.start_sec
                    && g.sec(*beat) <= s.end_sec + 0.05
            })
        })
        .collect();
    // Keep quiet instrumental entry phrases; loud drop anchors must not crowd
    // every usable intro out of the bounded search.
    let rhythm_entries: Vec<_> = if out {
        vec![]
    } else {
        unique
            .iter()
            .copied()
            .filter(|beat| {
                let sec = g.sec(*beat);
                crate::vocals::safe_entry(t, sec)
                    && t.bars
                        .iter()
                        .filter(|b| b.start_sec < sec + 8. * 60. / g.bpm(*beat) && b.end_sec > sec)
                        .all(|b| crate::vocals::risk(b) < 0.45)
            })
            .take(16)
            .collect()
    };
    if bounded {
        unique.truncate(8);
    }
    // A vocal release is exactly where the merit score is worst (a sounding
    // voice is penalized), so keep it out of the truncation: it is the point
    // a long carry hands over on, and it is not replaceable by a louder one.
    for beat in vocal_ends {
        if !unique.contains(&beat) {
            unique.push(beat);
        }
    }
    for beat in window_points.into_iter().chain(rhythm_entries) {
        if (!out || exit_boundary(t, g.sec(beat)) || crate::recovery::relative(t, g.sec(beat)))
            && !unique.contains(&beat)
        {
            unique.push(beat);
        }
    }
    for beat in peak_entries {
        if !unique.contains(&beat) {
            unique.push(beat);
        }
    }
    for beat in recovery.into_iter().take(24) {
        if !unique.contains(&beat) {
            unique.push(beat);
        }
    }
    if !out && explicit.is_empty() && t.stems.is_some() {
        // Preserve the ordinary candidates. A later recovery with a complete
        // peak ahead is an additional option, never a replacement for the intro
        // merely because it scores better before part fitting has run.
        for (start, end) in t
            .sections
            .iter()
            .filter(|s| {
                matches!(
                    s.label,
                    mixless_protocol::SectionLabel::Break
                        | mixless_protocol::SectionLabel::Breakdown
                )
            })
            .map(|s| (s.start_sec, s.end_sec))
            .chain(crate::recovery::windows(t))
        {
            if end < t.duration_sec * 0.5 {
                continue;
            }
            let first = g.ceil_bar(start.max(t.duration_sec * 0.5));
            let mut offered = 0;
            for bar in 0..=4 {
                let beat = first + bar as f32 * g.meter();
                let sec = g.sec(beat);
                if sec >= end - 0.05 {
                    break;
                }
                if crate::drops::entry_allowed(t, sec)
                    && (boundary_quality(t, sec) >= 0.5 || layer_entry(t, sec))
                    && !unique.iter().any(|old| (*old - beat).abs() < 0.01)
                {
                    unique.push(beat);
                    offered += 1;
                    if offered == 2 {
                        break;
                    }
                }
            }
        }
    }
    unique
}

#[cfg(test)]
mod entry_tests {
    use super::*;
    #[test]
    fn late_recovery_adds_an_entry_without_crowding_out_the_intro() {
        use mixless_protocol::{Section, SectionLabel as S};
        for tempo in [90., 120., 174.] {
            let mut t = crate::stem_regressions::with_stems(crate::tests::track(
                1,
                tempo,
                "8A",
                S::Intro,
                128,
                0.8,
                0.2,
            ));
            let bar = 240. / tempo;
            t.sections = [
                (0., 16., S::Intro),
                (16., 48., S::Drop),
                (48., 72., S::Verse),
                (72., 88., S::Breakdown),
                (88., 112., S::Drop),
                (112., 128., S::Outro),
            ]
            .into_iter()
            .map(|(a, b, label)| Section {
                start_sec: a * bar,
                end_sec: b * bar,
                label,
            })
            .collect();
            let g = Grid(&t);
            let points: Vec<_> = points(&t, &[], false, 0.)
                .into_iter()
                .map(|b| g.sec(b))
                .collect();
            assert!(points.iter().any(|s| *s < 16. * bar));
            assert!(
                points.iter().any(|s| (*s - 72. * bar).abs() < 0.05),
                "{tempo}: {points:?}"
            );
            assert!(!points.iter().any(|s| *s >= 112. * bar - 0.05));
            let cue = Cue {
                index: 0,
                frame: (8. * bar * t.sample_rate as f32) as u64,
                kind: CueKind::In,
                user_set: true,
            };
            assert_eq!(super::points(&t, &[cue], false, 0.).len(), 1);
        }
    }
    #[test]
    fn layered_pickup_requires_a_measured_clock_and_keeps_manual_entry() {
        let mut t = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Intro,
            32,
            0.8,
            0.2,
        );
        t.phrase_boundaries.push(mixless_protocol::PhraseBoundary {
            time_sec: 0.,
            confidence: 0.9,
            novelty: 0.5,
        });
        t.stems = Some(mixless_protocol::StemAnalysis {
            version: 2,
            separator_sha256: String::new(),
            notes_sha256: String::new(),
            duration_sec: t.duration_sec,
            residual_rms: 0.,
            notes: vec![],
            frames: vec![],
        });
        assert!(layer_entry(&t, 2.));
        assert!(
            !layer_entry(&t, 2.5),
            "an off-downbeat pickup is not an entry"
        );
        assert!(
            !layer_entry(&t, 10.),
            "do not skip arbitrarily far into a phrase"
        );
        let cue = Cue {
            index: 0,
            frame: 16 * 48000,
            kind: CueKind::In,
            user_set: true,
        };
        assert_eq!(points(&t, &[cue], false, 0.), vec![32.]);
        t.tempo.pulse_confidence = vec![0.2];
        assert!(!layer_entry(&t, 2.));
        t.tempo.pulse_confidence = vec![1.];
        t.sections[0].label = mixless_protocol::SectionLabel::Drop;
        assert!(!layer_entry(&t, 2.), "a partial drop is not a quiet pickup");
        t.sections[0].label = mixless_protocol::SectionLabel::Intro;
        t.stems = None;
        assert!(!layer_entry(&t, 2.));
    }

    #[test]
    fn outer_non_silence_sections_keep_boundary_quality_without_padding_silence() {
        use mixless_protocol::{PhraseBoundary, Section, SectionLabel as S};
        for bpm in [90., 128., 175.] {
            let mut t = crate::stem_regressions::with_stems(crate::tests::track(
                1,
                bpm,
                "5B",
                S::Intro,
                32,
                0.6,
                0.0,
            ));
            let bar = 240. / bpm;
            t.sections = vec![
                Section {
                    start_sec: 0.,
                    end_sec: 8. * bar,
                    label: S::Intro,
                },
                Section {
                    start_sec: 8. * bar,
                    end_sec: 24. * bar,
                    label: S::Drop,
                },
                Section {
                    start_sec: 24. * bar,
                    end_sec: 32. * bar,
                    label: S::Outro,
                },
            ];
            t.phrase_boundaries = vec![
                PhraseBoundary {
                    time_sec: 8. * bar,
                    confidence: 0.8,
                    novelty: 0.5,
                },
                PhraseBoundary {
                    time_sec: 24. * bar,
                    confidence: 0.8,
                    novelty: 0.5,
                },
            ];
            assert!(boundary_quality(&t, 0.) >= 0.65);
            assert!(boundary_quality(&t, 32. * bar) >= 0.65);
            assert_eq!(boundary_quality(&t, 4. * bar), 0.);
            assert!(layer_entry(&t, bar));
        }
    }
}
