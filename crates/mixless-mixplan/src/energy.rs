//! Foreground continuity at the moment the outgoing source disappears.
//! Compare local energy to each recording's own typical active level so
//! mastering gain cannot disguise an empty intro or bias track selection.
use mixless_protocol::TrackAnalysis;

mod arrangement;
pub(crate) mod drop;
pub(crate) use arrangement::{
    arrival_loss_cost, arrival_loss_cost_at, loss_cost, loss_cost_body, loss_cost_bounded,
};

pub(crate) fn reference(t: &TrackAnalysis) -> Option<f32> {
    crate::memo::energy_reference(t, |t| {
        let mut levels: Vec<_> = t
            .bars
            .iter()
            .map(|b| b.rms)
            .filter(|r| *r > 0.001)
            .collect();
        levels.sort_by(f32::total_cmp);
        (!levels.is_empty()).then(|| levels[(levels.len() - 1) * 3 / 4])
    })
}

pub(crate) fn handoff_supported(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    out: f32,
    input: f32,
) -> bool {
    let (Some(ra), Some(rb)) = (reference(a), reference(b)) else {
        return true;
    };
    let ga = crate::grid::Grid(a);
    let gb = crate::grid::Grid(b);
    let span_a = 2. * ga.meter() * 60. / ga.bpm(ga.beat(out));
    let span_b = gb.meter() * 60. / gb.bpm(gb.beat(input));
    let Some(before) = crate::musical::average_rms(a, (out - span_a).max(0.), out) else {
        return true;
    };
    let Some(after) = crate::musical::average_rms(b, input, (input + span_b).min(b.duration_sec))
    else {
        return true;
    };
    let before = before / ra;
    let after = after / rb;
    // A source already in its own release may hand over softly. A strong
    // foreground needs the next source established before it disappears.
    // This is a measured 6 dB continuity budget, independent of section names.
    before < 0.55 || after >= before * 0.5
}

/// An incoming breakdown or sparse verse can sit below A's active foreground
/// without being an empty fade-in pickup. Stem composition may still fit a
/// continuous 4-part route (and price any arrival drop via `loss_cost`) when
/// the takeover bar already carries an authored musical body (>= -12.4 dB
/// relative to B's own active reference).
pub(crate) fn authored_handoff_body(b: &TrackAnalysis, input: f32) -> bool {
    if crate::continuity::silent(b, input, 0.5) {
        return false;
    }
    let Some(rb) = reference(b) else {
        return true;
    };
    let gb = crate::grid::Grid(b);
    let span_b = gb.meter() * 60. / gb.bpm(gb.beat(input));
    let Some(after) = crate::musical::average_rms(b, input, (input + span_b).min(b.duration_sec))
    else {
        return true;
    };
    after / rb >= 0.24
}

/// The existing ranking budget: reward matched levels, but never mistake
/// two equally quiet windows for an established handoff.
pub(crate) fn balance(levels: [Option<f32>; 2]) -> f32 {
    match levels {
        [Some(a), Some(b)] if a > 0. && b > 0. => {
            (1. - (20. * (a / b).log10()).abs() / 18.).clamp(0., 1.)
        }
        _ => 0.5,
    }
}

pub(crate) struct TrackBarEnergy {
    // `(start_sec, end_sec, body_pow, activity, drive_pow)` for bars with finite `rms`.
    bars: Vec<(f32, f32, f32, f32, f32)>,
    monotonic: bool,
}

impl TrackBarEnergy {
    fn new(track: &TrackAnalysis) -> Self {
        let reference = mixless_protocol::energy_reference(track);
        let mut bars = Vec::with_capacity(track.bars.len());
        let mut monotonic = true;
        let mut prev_start = f32::NEG_INFINITY;
        let mut prev_end = f32::NEG_INFINITY;
        for b in &track.bars {
            if !b.rms.is_finite() {
                continue;
            }
            if !(b.start_sec >= prev_start && b.end_sec >= prev_end) {
                monotonic = false;
            }
            prev_start = b.start_sec;
            prev_end = b.end_sec;
            let e = mixless_protocol::bar_energy(b, reference);
            bars.push((
                b.start_sec,
                b.end_sec,
                10f32.powf(e.body_db / 10.),
                e.activity,
                10f32.powf(e.drive_db / 10.),
            ));
        }
        Self { bars, monotonic }
    }

    fn window(&self, start: f32, end: f32) -> Option<mixless_protocol::MusicalEnergy> {
        let mut totals = [0f32; 4];
        let slice = if self.monotonic {
            let first = self.bars.partition_point(|b| b.1 <= start);
            &self.bars[first..]
        } else {
            &self.bars[..]
        };
        for &(s, e, body_pow, activity, drive_pow) in slice {
            if self.monotonic && s >= end {
                break;
            }
            let width = (end.min(e) - start.max(s)).max(0.);
            if width == 0. {
                continue;
            }
            totals[0] += width;
            totals[1] += width * body_pow;
            totals[2] += width * activity;
            totals[3] += width * drive_pow;
        }
        (totals[0] > 0.).then(|| mixless_protocol::MusicalEnergy {
            body_db: 10. * (totals[1] / totals[0]).max(1e-12).log10(),
            activity: totals[2] / totals[0],
            drive_db: 10. * (totals[3] / totals[0]).max(1e-12).log10(),
        })
    }
}

fn musical_energy_cached(
    track: &TrackAnalysis,
    start: f32,
    end: f32,
) -> Option<mixless_protocol::MusicalEnergy> {
    if let Some(cache) = crate::memo::track_bar_energy(track, TrackBarEnergy::new) {
        return cache.window(start, end);
    }
    mixless_protocol::musical_energy(track, start, end)
}

pub(crate) fn weakness(track: &TrackAnalysis, rms: Option<f32>) -> f32 {
    let avg = crate::memo::full_average_rms(track, |t| {
        crate::musical::average_rms(t, 0., t.duration_sec)
    });
    rms.zip(avg)
        .filter(|(local, reference)| *local > 0. && *reference > 0.001)
        .map_or(0., |(local, reference)| {
            ((20. * (reference / local).log10() - 3.) / 9.).clamp(0., 1.)
        })
}

/// Fallbacks still compare every safe entry with the source that is leaving.
/// Use the same phrase/energy/position terms as normal candidate ranking.
pub(crate) fn entry_score(a: &TrackAnalysis, b: &TrackAnalysis, out: f32, input: f32) -> f32 {
    let ga = crate::grid::Grid(a);
    let gb = crate::grid::Grid(b);
    let before =
        crate::musical::average_rms(a, ga.sec((ga.beat(out) - 2. * ga.meter()).max(0.)), out);
    let after = crate::musical::average_rms(
        b,
        input,
        gb.sec(gb.beat(input) + gb.meter()).min(b.duration_sec),
    );
    0.12 * crate::phrasing::boundary_quality(b, input) + 0.05 * balance([before, after])
        - 0.25 * weakness(a, before).min(weakness(b, after))
        - 0.03 * input / b.duration_sec
}

/// Ranking for an incoming start after the outgoing track has finished to its
/// own ending: when A already decayed naturally, match that quiet release and
/// favor an early authored phrase entrance rather than penalizing gentle intros
/// into jarring mid-song jumps.
pub(crate) fn terminal_entry_score(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    out: f32,
    input: f32,
) -> f32 {
    let ga = crate::grid::Grid(a);
    let gb = crate::grid::Grid(b);
    let before =
        crate::musical::average_rms(a, ga.sec((ga.beat(out) - 2. * ga.meter()).max(0.)), out);
    let out_weak = weakness(a, before);
    if out_weak < 0.45 {
        return entry_score(a, b, out, input);
    }
    let first_body = b
        .sections
        .iter()
        .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
        .map_or(0., |s| s.start_sec);
    let beat_b = (60. / gb.bpm(gb.beat(first_body)).max(30.)).max(0.2);
    let anacrusis_beats =
        if first_body > 0.1 && input >= first_body - 2.2 * beat_b && input < first_body {
            (first_body - input) / beat_b
        } else {
            0.
        };
    let eval_in = if anacrusis_beats > 0. {
        first_body
    } else {
        input
    };
    let after = crate::musical::average_rms(
        b,
        eval_in,
        gb.sec(gb.beat(eval_in) + gb.meter()).min(b.duration_sec),
    );
    // Still reject an unestablished fade-in pickup (< 0.24 * rb, -12.4 dB),
    // while avoiding penalizing an authored gentle intro/breakdown into a mid-song jump.
    let fade_in_weakness = after
        .zip(reference(b))
        .filter(|(local, rb)| *local > 0. && *rb > 0.001)
        .map_or(0., |(local, rb)| {
            (20. * (0.24 * rb / local).log10() / 9.).clamp(0., 1.)
        });
    0.12 * crate::phrasing::boundary_quality(b, eval_in) + 0.08 * balance([before, after])
        - 0.25 * out_weak.min(fade_in_weakness)
        - 0.15 * eval_in / b.duration_sec.max(1.)
        - 0.02 * anacrusis_beats
}

/// True when `out` sits on a measured retreat-to-climax drop resolution
/// (at least +4.1 dB upward surge into >= 3 bars of near-reference full-kick
/// energy), even when coarse section labeling tagged the final movement `Outro`.
pub(crate) fn resolves_into_climax(a: &TrackAnalysis, out: f32) -> bool {
    let Some(ra) = reference(a) else {
        return false;
    };
    let ga = crate::grid::Grid(a);
    let bar_sec = (ga.meter() * 60. / ga.bpm(ga.beat(out)).max(30.)).max(0.5);
    let Some(before) = crate::musical::average_rms(a, (out - 2. * bar_sec).max(0.), out) else {
        return false;
    };
    let after_bars: Vec<_> = a
        .bars
        .iter()
        .filter(|b| {
            b.start_sec >= out - 0.12
                && b.start_sec < out + 4.2 * bar_sec
                && b.end_sec <= a.duration_sec + 0.08
                && b.rms.is_finite()
        })
        .take(4)
        .collect();
    if after_bars.len() < 3 {
        return false;
    }
    let n = after_bars.len() as f32;
    let after_rms = after_bars.iter().map(|b| b.rms).sum::<f32>() / n;
    let after_kick = after_bars.iter().map(|b| b.kick_salience).sum::<f32>() / n;
    after_rms >= ra * 0.85 && after_rms >= before * 1.60 && after_kick >= 0.75
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel as L;

    #[test]
    fn weak_fade_in_cannot_replace_a_strong_phrase_but_can_be_layered_until_ready() {
        for gain_a in [0.25, 1., 2.] {
            for gain_b in [0.25, 1., 2.] {
                for tempo in [90., 120., 175.] {
                    let a = crate::tests::track(1, tempo, "8A", L::Unknown, 64, 0.9, 0.2 * gain_a);
                    let mut b =
                        crate::tests::track(2, tempo, "8A", L::Unknown, 64, 0.9, 0.2 * gain_b);
                    for (i, bar) in b.bars.iter_mut().take(8).enumerate() {
                        bar.rms *= 0.08 + i as f32 * 0.09;
                    }
                    assert!(!handoff_supported(&a, &b, a.bars[32].start_sec, 0.));
                    assert!(handoff_supported(
                        &a,
                        &b,
                        a.bars[32].start_sec,
                        b.bars[8].start_sec
                    ));
                    let mut released = a.clone();
                    for bar in &mut released.bars[30..32] {
                        bar.rms *= 0.1;
                    }
                    assert!(handoff_supported(&released, &b, a.bars[32].start_sec, 0.));
                }
            }
        }
    }

    #[test]
    fn authored_handoff_body_accepts_atmospheric_breakdown_and_rejects_empty_pickup_invariantly() {
        for gain_a in [0.15, 1., 3.] {
            for gain_b in [0.15, 1., 3.] {
                for tempo in [87.5, 135., 175.] {
                    let a = crate::tests::track(1, tempo, "4A", L::Outro, 64, 0.9, 0.35 * gain_a);
                    let mut b =
                        crate::tests::track(2, tempo, "4A", L::Intro, 64, 0.9, 0.30 * gain_b);
                    // Bars 0..4: empty -22 dB fade-in pickup (0.08 * rb) -> must be rejected.
                    for bar in &mut b.bars[..4] {
                        bar.rms *= 0.08;
                    }
                    // Bars 4..16: authored atmospheric breakdown (0.33 * rb, -9.6 dB) -> below
                    // whole-track `handoff_supported`, yet strong enough for 4-stem composition.
                    for bar in &mut b.bars[4..16] {
                        bar.rms *= 0.33;
                    }
                    let out = a.bars[32].start_sec;
                    let pickup_in = b.bars[0].start_sec;
                    let breakdown_in = b.bars[4].start_sec;
                    assert!(
                        !handoff_supported(&a, &b, out, pickup_in),
                        "empty pickup must fail whole-track handoff ({tempo}, {gain_b})"
                    );
                    assert!(
                        !authored_handoff_body(&b, pickup_in),
                        "empty -22 dB pickup must fail authored_handoff_body ({tempo}, {gain_b})"
                    );
                    assert!(
                        !handoff_supported(&a, &b, out, breakdown_in),
                        "0.33 * rb breakdown sits below whole-track 6 dB gate ({tempo}, {gain_b})"
                    );
                    assert!(
                        authored_handoff_body(&b, breakdown_in),
                        "0.33 * rb authored breakdown must remain eligible for stem composition ({tempo}, {gain_b})"
                    );
                }
            }
        }
        // Counterexample: absolute silence at takeover is rejected even when track reference is tiny.
        let mut silent_b = crate::tests::track(3, 150., "8A", L::Intro, 32, 0.8, 0.002);
        for bar in &mut silent_b.bars[..4] {
            bar.rms = 0.0005;
        }
        assert!(!authored_handoff_body(&silent_b, 0.));
    }

    #[test]
    fn resolves_into_climax_detects_mislabeled_final_drop_and_ignores_releases_or_steady_bars() {
        use mixless_protocol::Section;
        for gain in [0.2, 1., 2.5] {
            for tempo in [90., 150., 175.] {
                let mut a = crate::tests::track(1, tempo, "8A", L::Drop, 36, 0.92, 0.30 * gain);
                let b20 = a.bars[20].start_sec;
                let b24 = a.bars[24].start_sec;
                let dur = a.duration_sec;
                a.sections = vec![
                    Section {
                        start_sec: 0.,
                        end_sec: b20,
                        label: L::Drop,
                    },
                    Section {
                        start_sec: b20,
                        end_sec: b24,
                        label: L::Breakdown,
                    },
                    Section {
                        start_sec: b24,
                        end_sec: dur,
                        label: L::Outro,
                    },
                ];
                for bar in &mut a.bars[20..24] {
                    bar.rms = 0.12 * gain;
                    bar.kick_salience = 0.25;
                }
                for bar in &mut a.bars[24..34] {
                    bar.rms = 0.31 * gain;
                    bar.kick_salience = 0.92;
                }
                for bar in &mut a.bars[34..36] {
                    bar.rms = 0.04 * gain;
                    bar.kick_salience = 0.15;
                }
                assert!(
                    resolves_into_climax(&a, b24),
                    "pre-climax break resolving into full-kick final drop must trigger ({tempo}, {gain})"
                );

                // Counterexample 1: genuine Outro energy retreat.
                let mut genuine_outro = a.clone();
                for bar in &mut genuine_outro.bars[20..24] {
                    bar.rms = 0.30 * gain;
                }
                for bar in &mut genuine_outro.bars[24..34] {
                    bar.rms = 0.14 * gain;
                }
                assert!(!resolves_into_climax(&genuine_outro, b24));

                // Counterexample 2: steady high-energy continuation without pre-drop retreat.
                let mut steady = a.clone();
                for bar in &mut steady.bars[20..24] {
                    bar.rms = 0.27 * gain;
                }
                assert!(!resolves_into_climax(&steady, b24));

                // Counterexample 3: drumless ambient swell or modest lift below peak reference.
                let mut ambient = a.clone();
                for bar in &mut ambient.bars[24..34] {
                    bar.kick_salience = 0.35;
                }
                assert!(!resolves_into_climax(&ambient, b24));

                let mut modest = a.clone();
                for bar in &mut modest.bars[24..34] {
                    bar.rms = 0.21 * gain;
                }
                assert!(!resolves_into_climax(&modest, b24));
            }
        }
    }
}

/// Exact-window intensity difference, independent of mastering gain. Give a
/// rise more room than an unearned loss of broadband/rhythmic body.
pub(crate) fn contrast_cost(a: &TrackAnalysis, b: &TrackAnalysis, out: f32, input: f32) -> f32 {
    let span_a = 2. * crate::grid::Grid(a).meter() * 60. / a.tempo.global_bpm.max(20.);
    let span_b = 2. * crate::grid::Grid(b).meter() * 60. / b.tempo.global_bpm.max(20.);
    match (
        musical_energy_cached(a, (out - span_a).max(0.), out),
        musical_energy_cached(b, input, (input + span_b).min(b.duration_sec)),
    ) {
        (Some(a), Some(b)) => {
            let loss = a.drive_db - b.drive_db;
            (loss.abs() / 12.).min(1.) * if loss > 0. { 0.18 } else { 0.08 }
        }
        _ => 0.,
    }
}

/// A destination labelled Drop does not supply a build in the outgoing song.
/// Allow the rise its own next phrase would have produced; price only the
/// excess. All windows use local source clocks, including tempo changes.
pub(crate) fn unearned_rise(a: &TrackAnalysis, b: &TrackAnalysis, out: f32, input: f32) -> f32 {
    let (ga, gb) = (crate::grid::Grid(a), crate::grid::Grid(b));
    let before = musical_energy_cached(a, ga.sec((ga.beat(out) - 2. * ga.meter()).max(0.)), out);
    let after = musical_energy_cached(
        b,
        input,
        gb.sec(gb.beat(input) + 2. * gb.meter()).min(b.duration_sec),
    );
    let natural = musical_energy_cached(
        a,
        out,
        ga.sec(ga.beat(out) + 2. * ga.meter()).min(a.duration_sec),
    );
    match (before, after) {
        (Some(before), Some(after)) => {
            let expected = natural.map_or(before.drive_db + 3., |e| {
                (e.drive_db + 1.5).max(before.drive_db + 3.)
            });
            ((after.drive_db - expected) / 6.).clamp(0., 1.)
        }
        _ => 0.,
    }
}

#[cfg(test)]
#[test]
fn a_drop_label_does_not_earn_a_rise_but_an_actual_outgoing_build_does() {
    use mixless_protocol::SectionLabel as L;
    for tempo in [90., 120., 175.] {
        for gain_a in [0.25f32, 1., 2.] {
            for gain_b in [0.25f32, 1., 2.] {
                let mut a = crate::tests::track(1, tempo, "8A", L::BuildUp, 64, 0.9, 0.3 * gain_a);
                let b = crate::tests::track(2, tempo, "8A", L::Drop, 64, 0.9, 0.3 * gain_b);
                for bar in &mut a.bars[14..16] {
                    bar.rms = 0.1 * gain_a;
                }
                for bar in &mut a.bars[16..18] {
                    bar.rms = 0.15 * gain_a;
                }
                let out = a.bars[16].start_sec;
                assert!(unearned_rise(&a, &b, out, 0.) > 0.5);
                for bar in &mut a.bars[16..18] {
                    bar.rms = 0.3 * gain_a;
                }
                assert_eq!(
                    unearned_rise(&a, &b, out, 0.),
                    0.,
                    "keep a real build resolution"
                );
                for bar in &mut a.bars[14..16] {
                    bar.rms = 0.3 * gain_a;
                }
                assert_eq!(unearned_rise(&a, &b, out, 0.), 0., "matched foregrounds");
                a.bars.clear();
                assert_eq!(
                    unearned_rise(&a, &b, out, 0.),
                    0.,
                    "missing evidence cannot assert a surge"
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn spectral_drive_distinguishes_rumble_and_survives_gain_and_grid_aliases() {
    use mixless_protocol::{
        bar_energy, energy_reference, musical_energy, track_energy, SectionLabel as L,
    };
    let mut full = crate::tests::track(1, 150., "8A", L::Drop, 32, 0.9, 0.3);
    for b in &mut full.bars {
        b.low_db = -12.;
        b.mid_db = -12.;
        b.high_db = -14.;
        b.onset_density = 40.;
    }
    let mut bass = full.clone();
    for b in &mut bass.bars {
        b.low_db += 6.;
        b.mid_db -= 6.;
        b.high_db -= 6.;
        b.onset_density *= 0.5;
    }
    assert!(track_energy(&full).unwrap() > track_energy(&bass).unwrap() + 3.);
    let reference = track_energy(&full).unwrap();
    for gain in [0.25f32, 1., 2.] {
        let mut changed = full.clone();
        changed.tempo.global_bpm *= 0.5;
        for b in &mut changed.bars {
            b.rms *= gain;
            b.low_db += 20. * gain.log10();
            b.mid_db += 20. * gain.log10();
            b.high_db += 20. * gain.log10();
            b.start_sec += 37.;
            b.end_sec += 37.;
        }
        assert!((track_energy(&changed).unwrap() - reference).abs() < 0.0001);
        assert!(
            (musical_energy(&changed, 37., changed.duration_sec + 37.)
                .unwrap()
                .drive_db
                - reference)
                .abs()
                < 0.0001
        );
    }
    let e = bar_energy(&full.bars[0], energy_reference(&full));
    assert!(e.drive_db.is_finite() && (0. ..=1.).contains(&e.activity));
    assert!(musical_energy(&full, -4., -1.).is_none());
}

/// A hard cut should resolve into music, not
/// restart the last build phrase. Layered blends may introduce that same build
/// early; explicit user cues remain authoritative at the caller.
pub(crate) fn cut_entry_supported(b: &TrackAnalysis, input: f32) -> bool {
    let gb = crate::grid::Grid(b);
    let bar = gb.meter() * 60. / gb.bpm(gb.beat(input));
    !b.sections.iter().any(|s| {
        s.label == mixless_protocol::SectionLabel::BuildUp
            && input < s.end_sec - 0.05
            && input >= s.start_sec - bar - 0.05
            && s.end_sec - input <= 16. * bar
            && crate::drops::next_peak_start(b, s.end_sec)
                .is_some_and(|at| (at - s.end_sec).abs() < 0.08)
    })
}

#[cfg(test)]
#[test]
fn cuts_wait_for_the_build_release_but_keep_intro_and_drop_entries() {
    use mixless_protocol::{Section, SectionLabel as L};
    let mut t = crate::tests::track(1, 120., "8A", L::Intro, 64, 0.9, 0.3);
    t.sections = [
        (0., 32., L::Intro),
        (32., 48., L::BuildUp),
        (48., 96., L::Drop),
        (96., 128., L::Outro),
    ]
    .into_iter()
    .map(|(start_sec, end_sec, label)| Section {
        start_sec,
        end_sec,
        label,
    })
    .collect();
    assert!(cut_entry_supported(&t, 0.));
    assert!(!cut_entry_supported(&t, 30.));
    assert!(!cut_entry_supported(&t, 32.));
    assert!(!cut_entry_supported(&t, 44.));
    assert!(cut_entry_supported(&t, 48.));
}
