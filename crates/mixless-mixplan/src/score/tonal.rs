use super::{compatibility, shifted_camelot};
use mixless_protocol::{tonal_harmonic_summary, tonal_intervals, TrackAnalysis};

/// How much tonal overlap a pair's measured evidence permits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tonality {
    /// Confident compatible keys: tonal parts may layer freely.
    Compatible,
    /// Weak labels without measured conflict: a quiet tail may overlap, and
    /// both foregrounds share at most one bar above -12 dB.
    Unknown,
    /// Confident or measured conflict: one bar of complementary exchange.
    Conflict,
}

/// Semitone and tritone collisions between two pitch-class distributions,
/// independent of level. Compatible material measures about 0.14 and
/// conflicting keys about 0.22 on real chroma; scales still share notes.
pub(crate) fn dissonance(x: &[f32; 12], y: &[f32; 12]) -> Option<f32> {
    let (sx, sy) = (x.iter().sum::<f32>(), y.iter().sum::<f32>());
    if !(sx > 1e-8 && sy > 1e-8) {
        return None;
    }
    let mut total = 0.;
    for i in 0..12 {
        // Visit the 3 non-zero intervals in ascending `j` order to preserve
        // exact floating-point addition order while skipping the 9 zero terms.
        let mut js = [(i + 1) % 12, (i + 6) % 12, (i + 11) % 12];
        if js[0] > js[1] {
            js.swap(0, 1);
        }
        if js[1] > js[2] {
            js.swap(1, 2);
        }
        if js[0] > js[1] {
            js.swap(0, 1);
        }
        for j in js {
            let w = if (i + 12 - j) % 12 == 6 { 0.5 } else { 1. };
            total += x[i] * y[j] * w;
        }
    }
    Some(total / (sx * sy))
}

/// Above this, simultaneous local chroma is treated as a measured conflict.
pub(crate) const DISSONANT: f32 = 0.15;

/// A transposition for B, within the automatic limit, that measured simultaneous
/// chroma supports when key labels are too weak to choose one. It must reach
/// the compatible range and clearly improve on the native pitch. Pitch
/// recovery may later restore B's original key in a solo window.
pub(crate) fn measured_shift(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<f32> {
    let native = overlap_dissonance(a, b, ra, rb, pa, pb)?;
    let detune = pa - pa.round();
    (-6..=6)
        .filter_map(|n| {
            let target = n as f32 + detune;
            let shift = target - pb;
            (shift.abs() > 0.5 && target.abs() <= super::MAX_KEY_SHIFT)
                .then(|| overlap_dissonance(a, b, ra, rb, pa, target).map(|d| (shift, d)))
                .flatten()
        })
        .filter(|(_, d)| {
            (*d <= DISSONANT - 0.02 && native - *d >= 0.03)
                || (native >= 0.20 && *d <= DISSONANT && native - *d >= 0.06)
        })
        .min_by(|x, y| (x.1 + 0.005 * x.0.abs()).total_cmp(&(y.1 + 0.005 * y.0.abs())))
        .map(|(shift, _)| shift)
}

/// Confident incompatible labels stay a conflict whatever the chroma says.
/// Weak labels need low measured collision before any tonal layering, and a
/// measured transposition reaches only that bounded tier.
pub(crate) fn tonality(harmonic: bool, reliable: bool, dissonance: Option<f32>) -> Tonality {
    if harmonic {
        Tonality::Compatible
    } else if !reliable && dissonance.is_some_and(|d| d <= DISSONANT) {
        Tonality::Unknown
    } else {
        Tonality::Conflict
    }
}

/// Time-aligned local chroma collision across the two overlap ranges, after
/// the sounding pitch offsets. Each instant compares what plays together;
/// one averaged profile would hide a conflicting half under a matching one.
pub(crate) fn overlap_dissonance(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<f32> {
    if a.tonal_frames.is_empty() || b.tonal_frames.is_empty() || ra.1 <= ra.0 || rb.1 <= rb.0 {
        return None;
    }
    let shift = ((pb - pa).round() as i32).rem_euclid(12) as usize;
    let mut ia = a.tonal_frames.partition_point(|f| f.end_sec <= ra.0);
    let mut ib = b.tonal_frames.partition_point(|f| f.end_sec <= rb.0);
    let at = |frames: &[mixless_protocol::TonalFrame], idx: &mut usize, sec: f32| {
        while *idx < frames.len() && frames[*idx].end_sec <= sec {
            *idx += 1;
        }
        frames
            .get(*idx)
            .filter(|f| f.start_sec <= sec)
            .map(|f| f.chroma)
    };
    let mut sum = 0f32;
    let mut count = 0usize;
    for k in 0..32 {
        let x = (k as f32 + 0.5) / 32.;
        let (Some(ca), Some(cb)) = (
            at(&a.tonal_frames, &mut ia, ra.0 + (ra.1 - ra.0) * x),
            at(&b.tonal_frames, &mut ib, rb.0 + (rb.1 - rb.0) * x),
        ) else {
            continue;
        };
        let cb: [f32; 12] = std::array::from_fn(|i| cb[(i + 12 - shift) % 12]);
        if let Some(d) = dissonance(&ca, &cb) {
            sum += d;
            count += 1;
        }
    }
    // Half the window must be observed; silence cannot certify a blend.
    (count >= 16).then(|| sum / count as f32)
}

/// Allow a quiet pitched release only with measured support at the actual
/// sounding offsets. A missing frame is not a low dissonance measurement.
/// A confident local key conflict cannot be excused by a shared chord.
pub(crate) fn tonal_tail_supported(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> bool {
    if crate::musical::percussion_only(a, ra.0, ra.1)
        || crate::musical::percussion_only(b, rb.0, rb.1)
    {
        return true;
    }
    if !overlap_dissonance(a, b, ra, rb, pa, pb).is_some_and(|d| d <= DISSONANT) {
        return false;
    }
    !matches!(overlap_key_match(a,b,ra,rb,pa,pb), Some((key,shift,true)) if key < 0.85 || shift != 0.)
}

/// Compare simultaneous local contexts, splitting at boundaries on either
/// source clock. A single pitch correction must fit every part of the overlap;
/// averaging a modulation into a third key cannot authorize that correction.
pub(crate) fn overlap_key_match(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<(f32, f32, bool)> {
    if ![ra.0, ra.1, rb.0, rb.1, pa, pb]
        .iter()
        .all(|v| v.is_finite())
        || ra.1 <= ra.0
        || rb.1 <= rb.0
    {
        return Some((0., 0., false));
    }
    // Legacy analyses without any local pitch observations can still use the
    // existing region fallback. A measured but unpitched window cannot.
    let has_local = |t: &TrackAnalysis| {
        !t.tonal_frames.is_empty() || t.bars.iter().any(|bar| bar.chroma.iter().any(|v| *v > 0.))
    };
    if !has_local(a) && !has_local(b) {
        return None;
    }
    if !has_local(a) || !has_local(b) {
        return Some((0., 0., false));
    }
    let mut edges = vec![0., 1.];
    for (t, range) in [(a, ra), (b, rb)] {
        edges.extend(
            tonal_intervals(t, range.0, range.1)
                .into_iter()
                .flat_map(|(start, end)| [start, end])
                .map(|sec| ((sec - range.0) / (range.1 - range.0)).clamp(0., 1.)),
        );
    }
    edges.sort_by(f32::total_cmp);
    edges.dedup_by(|a, b| (*a - *b).abs() < 0.0001);
    let cache_a = crate::memo::tonal_cache(a);
    let cache_b = crate::memo::tonal_cache(b);
    let mut pieces: Vec<(Option<&'static str>, Option<&'static str>, f32, f32)> =
        Vec::with_capacity(edges.len().saturating_sub(1));
    let mut reliable = true;
    for edge in edges.windows(2) {
        let sa = ra.0 + (ra.1 - ra.0) * edge[0];
        let ea = ra.0 + (ra.1 - ra.0) * edge[1];
        let (ka, ca) = tonal_harmonic_summary(a, cache_a.as_deref(), sa, ea);
        let sb = rb.0 + (rb.1 - rb.0) * edge[0];
        let eb = rb.0 + (rb.1 - rb.0) * edge[1];
        let (kb, cb) = tonal_harmonic_summary(b, cache_b.as_deref(), sb, eb);
        let certainty = ca.min(cb);
        reliable &= certainty >= 0.55;
        pieces.push((ka, kb, certainty, edge[1] - edge[0]));
    }
    let fit = |pitch: f32| {
        let mut score = 0.;
        let mut all = true;
        for &(ka, kb, certainty, weight) in &pieces {
            let c = ka
                .zip(kb)
                .and_then(|(ka, kb)| {
                    shifted_camelot(ka, pa.round()).zip(shifted_camelot(kb, pitch.round()))
                })
                .map_or(0., |(a, b)| compatibility(a, b));
            all &= c >= 0.85;
            score += weight * (certainty * c + (1. - certainty) * 0.5);
        }
        (score, all)
    };
    let (native, compatible) = fit(pb);
    if !reliable {
        return Some((native, 0., false));
    }
    let detune = pa - pa.round();
    if compatible && (detune - (pb - pb.round())).abs() <= 0.005 {
        // Preserve the established score scale for confident matches.
        let exact = pieces.iter().all(|&(x, y, _, _)| {
            x.zip(y).is_some_and(|(x, y)| {
                shifted_camelot(x, pa.round()) == shifted_camelot(y, pb.round())
            })
        });
        return Some((if exact { 1. } else { 0.85 }, 0., true));
    }
    let shift = (-6..=6)
        .filter_map(|n| {
            let target = n as f32 + detune;
            (target.abs() <= super::MAX_KEY_SHIFT && fit(target).1).then_some(target - pb)
        })
        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
    Some(match shift {
        Some(shift) => (0.5 / shift.abs().max(1.), shift, true),
        None => (0., 0., true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{tonal_profile, tonal_windows, Section, SectionLabel as S, TonalFrame};

    fn chroma(root: usize) -> [f32; 12] {
        let c = [
            6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
        ];
        std::array::from_fn(|i| c[(i + 12 - root) % 12])
    }
    fn track(keys: &[usize]) -> TrackAnalysis {
        let mut t = crate::tests::track(1, 120., "8B", S::Intro, 32, 0.8, 0.2);
        t.sections.clear();
        t.tonal_frames = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                t.sections.push(Section {
                    start_sec: i as f32 * 8.,
                    end_sec: (i + 1) as f32 * 8.,
                    label: S::Verse,
                });
                TonalFrame {
                    start_sec: i as f32 * 8.,
                    end_sec: (i + 1) as f32 * 8.,
                    chroma: chroma(*k),
                }
            })
            .collect();
        t
    }
    #[test]
    fn local_overlap_overrides_identical_global_tags_and_cannot_average_away_modulation() {
        let a = track(&[0, 0]);
        let b = track(&[0, 6]);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 8.), (0., 8.), 0., 0.),
            Some((1., 0., true))
        );
        let tail = overlap_key_match(&a, &b, (8., 16.), (8., 16.), 0., 0.).unwrap();
        assert!(tail.1 != 0. && tail.2);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.),
            Some((0., 0., true))
        );
    }
    #[test]
    fn unobserved_and_flat_parts_never_borrow_the_global_key_or_prepare_pitch() {
        let a = track(&[0, 0]);
        let mut b = track(&[2, 2]);
        b.tonal_frames[1].chroma = [1.; 12];
        let p = overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.).unwrap();
        assert_eq!(p.1, 0.);
        assert!(!p.2);
        b.tonal_frames.pop();
        let p = overlap_key_match(&a, &b, (8., 16.), (8., 16.), 0., 0.).unwrap();
        assert_eq!(p.1, 0.);
        assert!(!p.2);
    }

    #[test]
    fn a_short_conflicting_tail_cannot_hide_in_a_confident_average() {
        let a = track(&[0, 0]);
        let mut b = track(&[0, 6]);
        b.tonal_frames[0].end_sec = 14.4;
        b.tonal_frames[1].start_sec = 14.4;
        b.sections[0].end_sec = 14.4;
        b.sections[1].start_sec = 14.4;
        let average = tonal_profile(&b, 0., 16.);
        assert_eq!(average.candidates[0].camelot, "8B");
        assert!(average.harmonic_confidence > 0.55);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.),
            Some((0., 0., true))
        );
    }
    #[test]
    fn matched_modulations_survive_time_gain_and_grid_transformations() {
        for speed in [0.8, 1., 1.2] {
            for gain in [0.01, 1., 100.] {
                for shift in [0., 31.] {
                    let mut a = track(&[0, 6]);
                    let mut b = track(&[0, 6]);
                    for t in [&mut a, &mut b] {
                        for f in &mut t.tonal_frames {
                            f.start_sec = f.start_sec / speed + shift;
                            f.end_sec = f.end_sec / speed + shift;
                            f.chroma = f.chroma.map(|v| v * gain);
                        }
                        for s in &mut t.sections {
                            s.start_sec = s.start_sec / speed + shift;
                            s.end_sec = s.end_sec / speed + shift;
                        }
                    }
                    b.tempo.global_bpm *= 0.5;
                    assert_eq!(
                        overlap_key_match(
                            &a,
                            &b,
                            (shift, shift + 16. / speed),
                            (shift, shift + 16. / speed),
                            0.35,
                            0.35
                        ),
                        Some((1., 0., true))
                    );
                }
            }
        }
    }
    #[test]
    fn sections_keep_distinct_keys_and_candidates_without_inventing_an_average_key() {
        let t = track(&[0, 6]);
        let windows = tonal_windows(&t, 0., 16.);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].profile.candidates[0].camelot, "8B");
        assert_eq!(windows[1].profile.candidates[0].camelot, "2B");
        let (_, cam, confidence) = mixless_protocol::local_tonality(&t, 0., 16.);
        assert!(["8B", "2B"].contains(&cam.as_deref().unwrap()));
        assert!(confidence <= 0.5);
        let exact = tonal_profile(&t, 8.1, 15.9);
        assert_eq!(exact.candidates[0].camelot, "2B");
        assert_eq!(exact.candidates.len(), 3);
    }

    #[test]
    fn measured_shift_rescues_severe_carried_pitch_clash_within_dissonant_ceiling() {
        // Energy-domain diatonic chroma (realistic sparse scale energy, where
        // compatible keys measure ~0.14 — between 0.13 and DISSONANT=0.15 — and
        // a carried-pitch tritone collision measures >0.25).
        let diatonic = [
            6.0, 0.45, 2.4, 0.45, 4.2, 3.1, 0.4, 5.1, 0.45, 2.6, 0.45, 1.9,
        ];
        let rot =
            |root: usize| -> [f32; 12] { std::array::from_fn(|i| diatonic[(i + 12 - root) % 12]) };
        let mut a = track(&[0, 0]);
        let mut b = track(&[7, 7]);
        for f in &mut a.tonal_frames {
            f.chroma = rot(0); // +1 carried => sounding C#/Db (root 1)
        }
        for f in &mut b.tonal_frames {
            f.chroma = rot(7); // native G (root 7, tritone against C#/Db)
        }
        let native_d = overlap_dissonance(&a, &b, (0., 16.), (0., 16.), 1., 0.).unwrap();
        assert!(
            native_d >= 0.20,
            "expected severe tritone clash, got {native_d}"
        );
        let shift = measured_shift(&a, &b, (0., 16.), (0., 16.), 1., 0.);
        assert!(
            shift.is_some(),
            "expected measured_shift to rescue clash (native={native_d})"
        );
        let target = shift.unwrap();
        let shifted_d = overlap_dissonance(&a, &b, (0., 16.), (0., 16.), 1., target).unwrap();
        assert!(
            shifted_d > DISSONANT - 0.02 && shifted_d <= DISSONANT && native_d - shifted_d >= 0.06,
            "expected rescue inside (0.13, 0.15], got shifted_d={shifted_d} from native_d={native_d}"
        );
    }
}
