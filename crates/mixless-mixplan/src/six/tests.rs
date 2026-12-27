use super::*;
use mixless_protocol::{
    MixPlanSummary, SectionLabel, StemMix, StemNote, StrategyId, TrackAnalysis, TrackId,
};

fn track(id: i64, power: impl Fn(f32) -> StemPower) -> TrackAnalysis {
    let mut t = crate::stem_regressions::with_stems(crate::tests::track(
        id,
        120.,
        "8A",
        SectionLabel::Outro,
        16,
        0.8,
        0.2,
    ));
    let s = t.stems.as_mut().unwrap();
    s.version = StemAnalysis::SIX_VERSION;
    for f in &mut s.frames {
        let p = power(f.start_sec);
        f.bass_rms = Some(p.rms[BASS]);
        f.bass_band_db = Some([-22.; 3]);
        f.power = Some(Box::new(p));
    }
    t
}
fn context<'a>(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> PlanContext<'a> {
    PlanContext {
        outgoing: a,
        incoming: b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    }
}
fn plan() -> MixPlan {
    let linear = Polyline {
        nodes: vec![(0., 0.), (8., 16.)],
    };
    let lines = || std::array::from_fn(|_| Polyline::constant(1.));
    let mut p = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (TrackId(1), TrackId(2)),
            strategy: StrategyId::StemSwap,
            score: 0.8,
            used_fallback: false,
            length_bars: 8,
        }),
        clock: linear.clone(),
        incoming_source: linear.clone(),
        outgoing_source: linear,
        stem_mix: Some(StemMix {
            outgoing: lines(),
            incoming: lines(),
        }),
        ..Default::default()
    };
    p.lanes.xfader = Polyline::constant(0.);
    p
}
fn low(active: bool) -> StemPower {
    let mut p = StemPower::default();
    if active {
        p.bands[0][BASS] = 0.04;
        p.rms[BASS] = 0.2;
    }
    p.bands[0][DRUMS] = 0.0001;
    p
}
fn exchange_plan() -> MixPlan {
    let mut p = plan();
    p.transition_mode = Some(mixless_protocol::TransitionMode::BeatBlend);
    let s = p.stem_mix.as_mut().unwrap();
    s.outgoing[BASS] = Polyline {
        nodes: vec![(0., 1.), (1.9375, 1.), (2., 0.), (8., 0.)],
    };
    s.incoming[BASS] = Polyline {
        nodes: vec![(0., 0.), (1.9375, 0.), (2., 1.), (8., 1.)],
    };
    p
}
fn note(stem: StemKind, midi: u8) -> StemNote {
    StemNote {
        stem,
        midi,
        start_sec: 2.,
        end_sec: 12.,
        confidence: 0.9,
    }
}

fn fitted_plan() -> MixPlan {
    use mixless_protocol::{MixStage, TransitionMode};
    let mut p = plan();
    p.transition_mode = Some(TransitionMode::BeatBlend);
    p.handoff_bar = Some(5.);
    p.stages = [(0., 5.), (5., 5.25), (5.25, 8.)]
        .map(|(start_bar, end_bar)| MixStage {
            start_bar,
            end_bar,
            label: String::new(),
        })
        .to_vec();
    let s = p.stem_mix.as_mut().unwrap();
    s.outgoing[BASS] = Polyline {
        nodes: vec![(0., 1.), (4.75, 1.), (4.875, 0.55), (5., 0.), (8., 0.)],
    };
    s.incoming[BASS] = Polyline {
        nodes: vec![(0., 0.), (5., 0.), (5.0625, 0.7), (5.125, 1.), (8., 1.)],
    };
    p
}

#[test]
fn fitted_bass_swap_keeps_the_roots_apart_and_the_clock_fixed() {
    let a = track(1, |_| low(true));
    let b = track(2, |t| low(t > 12.));
    let mut p = fitted_plan();
    let original = p.stem_mix.clone().unwrap();
    let clock = p.clock.nodes.clone();
    finish(&context(&a, &b), &mut p, true);
    let six = p.six_stem_mix.as_ref().unwrap();
    let delay = p.stages[1].start_bar - 5.;
    assert!((1.0..=2.).contains(&delay));
    assert_eq!((delay * 4.).fract(), 0.);
    assert_eq!(p.stages[0].end_bar, 5. + delay);
    assert_eq!(p.stages[1].end_bar, 5.25 + delay);
    assert_eq!(p.stages[2].start_bar, 5.25 + delay);
    assert_eq!(p.stages[2].end_bar, 8.);
    assert_eq!(p.handoff_bar, Some(5.));
    assert_eq!(p.clock.nodes, clock);
    for i in 0..=1024 {
        let u = i as f32 / 128.;
        let x = six.outgoing[BASS].sample(u);
        let y = six.incoming[BASS].sample(u);
        assert_eq!(x, original.outgoing[BASS].sample(u - delay));
        assert_eq!(y, original.incoming[BASS].sample(u - delay));
        assert_eq!(x * y, 0.);
    }
}

#[test]
fn preserve_bass_timing_for_bridges_steady_power_rests_and_stage_conflicts() {
    let a = track(1, |_| low(true));
    let b = track(2, |t| low(t > 12.));
    let rest = track(3, |t| low(t < 9.5));
    for (left, right, bridge, short) in [
        (&a, &b, true, false),
        (&a, &a, false, false),
        (&rest, &b, false, false),
        (&a, &b, false, true),
    ] {
        let mut p = fitted_plan();
        if bridge {
            p.transition_mode = Some(mixless_protocol::TransitionMode::PhraseBridge);
        }
        if short {
            let mut last = p.stages[2].clone();
            last.start_bar = 5.5;
            p.stages[2].end_bar = 5.5;
            p.stages.push(last);
        }
        let original = p.stem_mix.clone().unwrap();
        finish(&context(left, right), &mut p, true);
        let six = p.six_stem_mix.as_ref().unwrap();
        assert_eq!(six.outgoing[BASS].nodes, original.outgoing[BASS].nodes);
        assert_eq!(six.incoming[BASS].nodes, original.incoming[BASS].nodes);
        assert_eq!(p.stages[1].start_bar, 5.);
    }
}

#[test]
fn delay_complementary_bass_only_when_it_closes_a_hole() {
    for delay in [false, true] {
        let a = track(1, |_| low(true));
        let b = track(2, |t| low(!delay || t > 8.8));
        let mut p = exchange_plan();
        finish(&context(&a, &b), &mut p, true);
        assert!(p.stem_mix.is_none());
        let six = p.six_stem_mix.as_ref().unwrap();
        assert_eq!(six.incoming[BASS].sample(3.), if delay { 0. } else { 1. });
        assert_eq!(six.incoming[BASS].sample(5.), 1.);
        for i in 0..1024 {
            let u = i as f32 / 128.;
            assert!(
                (six.incoming[BASS].sample(u) + six.outgoing[BASS].sample(u) - 1.).abs() < 1e-6
            );
        }
        assert!(six
            .incoming
            .iter()
            .chain(&six.outgoing)
            .all(|l| l.nodes.windows(2).all(|w| w[0].0 < w[1].0)));
    }
}

#[test]
fn bass_delay_cannot_extend_a_dissonant_root_under_an_exposed_voice() {
    let mut a = track(1, |_| low(true));
    let mut b = track(2, |t| {
        let mut p = low(t > 8.8);
        p.rms[VOICE] = 0.15;
        p
    });
    a.stems.as_mut().unwrap().notes = vec![note(StemKind::Bass, 36)];
    b.stems.as_mut().unwrap().notes = vec![note(StemKind::Vocals, 61)];
    let mut p = exchange_plan();
    finish(&context(&a, &b), &mut p, true);
    assert_eq!(
        p.six_stem_mix.as_ref().unwrap().incoming[BASS].sample(3.),
        1.
    );
}

#[test]
fn percussion_link_needs_sustained_support_and_preserves_the_other_lanes() {
    let a = track(1, |_| low(true));
    for (length, drum, should_follow) in [
        (0.1, 0.0004, false),
        (2., 0., false),
        (2., 0.000001, false),
        (2., 0.0004, true),
    ] {
        let b = track(2, |t| {
            let mut x = low(true);
            x.bands[2][DRUMS] = drum;
            if (4.0..4. + length).contains(&t) {
                x.bands[2][SFX] = 0.0009;
            }
            x
        });
        let mut p = plan();
        p.stem_mix.as_mut().unwrap().incoming[OTHER] = Polyline::constant(0.);
        finish(&context(&a, &b), &mut p, true);
        let six = p.six_stem_mix.unwrap();
        let attack = six.incoming[SFX].sample(2.025);
        if should_follow {
            assert!(attack > 0. && attack < 0.75);
            assert_eq!(six.incoming[SFX].sample(2.5), 0.75);
        } else {
            assert_eq!(attack, 0.);
            assert_eq!(six.incoming[SFX].sample(2.5), 0.);
        }
        assert_eq!(six.incoming[SFX].sample(4.), 0.);
        assert_eq!(six.incoming[KEYS].sample(2.5), 0.);
        assert_eq!(six.incoming[OTHER].sample(2.5), 0.);
        assert_eq!(six.incoming[DRUMS].sample(2.5), 1.);
    }
}

#[test]
fn sustained_keyboard_clash_is_local_and_uses_sounding_pitch() {
    for (present, pitch, expected) in [(false, 0., 1.), (true, 0., 0.5), (true, -1., 1.)] {
        let mut a = track(1, |_| {
            let mut p = low(true);
            if present {
                p.rms[KEYS] = 0.09;
                p.bands[1][KEYS] = 0.0081;
            }
            p
        });
        let mut b = track(2, |_| {
            let mut p = low(true);
            p.rms[VOICE] = 0.1;
            p.bands[1][VOICE] = 0.01;
            p
        });
        a.stems.as_mut().unwrap().notes = vec![note(StemKind::Keys, 60)];
        b.stems.as_mut().unwrap().notes = vec![note(StemKind::Vocals, 61)];
        let mut p = plan();
        p.lanes.pitch_b = Polyline::constant(pitch);
        finish(&context(&a, &b), &mut p, true);
        let six = p.six_stem_mix.unwrap();
        assert_eq!(six.outgoing[KEYS].sample(3.), expected);
        assert_eq!(six.outgoing[KEYS].sample(7.), 1.);
        assert_eq!(six.outgoing[OTHER].sample(3.), 1.);
        assert_eq!(six.incoming[VOICE].sample(3.), 1.);
    }
}

#[test]
fn smooth_candidates_and_finalists_both_consult_six_lane_activity() {
    let a = track(1, |_| StemPower::default());
    let b = track(2, |_| StemPower::default());
    // The coarse fixture has a drum part, while both measured sources
    // are silent here. It must not trigger a drum or bass swap.
    let ctx = context(&a, &b);
    let opts = crate::PlannerOptions {
        six_stems: true,
        stem_playback: true,
        ..Default::default()
    };
    let mut p = plan();
    p.stem_mix = None;
    opts.arrange_stems(&ctx, &mut p);
    assert!(p.stem_mix.is_none());
    opts.arrange_stems(&ctx, &mut p);
    finish(&ctx, &mut p, true);
    assert!(p.stem_mix.is_none() && p.six_stem_mix.is_none());
}

#[test]
fn piano_answered_by_guitar_only_ducks_the_sounding_parts() {
    let part = |lane: usize| {
        let mut p = StemPower::default();
        p.rms[lane] = 0.2;
        p.bands[1][lane] = 0.04;
        p.rms[SFX] = 0.3;
        p.bands[2][SFX] = 0.09;
        p
    };
    for (outgoing, incoming) in [(KEYS, OTHER), (OTHER, KEYS)] {
        let a = track(1, |_| part(outgoing));
        let mut b = track(2, |_| part(incoming));
        for frame in &mut b.stems.as_mut().unwrap().frames {
            frame.note_chroma.rotate_right(1);
        }
        let ctx = context(&a, &b);
        let mut p = plan();
        p.stem_mix = None;
        arrange(&ctx, &mut p, true);
        assert!(p.stem_mix.is_none() && p.six_stem_mix.is_some());
        for side in [false, true] {
            let u = if side { 1. } else { 7. };
            let t = if side { &b } else { &a };
            let gains = &p.stem_lines(side).unwrap();
            let gain = signal::backing_gain(&p, t, side, u, gains[OTHER].sample(u));
            assert!((gain - 0.25).abs() < 1e-6);
        }
        finish(&ctx, &mut p, true);
        let mix = p.six_stem_mix.as_ref().unwrap();
        for (i, lines) in [(outgoing, &mix.outgoing), (incoming, &mix.incoming)] {
            assert!(lines[i].nodes.iter().any(|&(_, v)| v < 0.5));
            for (lane, line) in lines.iter().enumerate() {
                if i != lane {
                    assert!(
                        line.nodes.iter().all(|&(_, v)| v == 1.),
                        "unexpected cut on lane {lane}"
                    );
                }
            }
        }
    }
}

#[test]
fn dry_or_mixed_evidence_never_emits_the_other_mixers_controls() {
    let a = track(1, |_| low(true));
    for ready in [false, true] {
        let mut b = track(2, |_| low(true));
        if ready {
            b.stems.as_mut().unwrap().version = 2;
        }
        let mut p = plan();
        arrange(&context(&a, &b), &mut p, ready);
        finish(&context(&a, &b), &mut p, ready);
        assert!(p.stem_mix.is_none() && p.six_stem_mix.is_none());
        assert!(serde_json::to_value(&p)
            .unwrap()
            .get("six_stem_mix")
            .is_none());
    }
}

#[test]
fn public_planners_reject_crossed_evidence_before_scoring_or_ordering() {
    let six = track(1, |_| low(true));
    let mut four = track(2, |_| low(true));
    let s = four.stems.as_mut().unwrap();
    s.version = 2;
    for frame in &mut s.frames {
        frame.power = None;
    }
    let mut dry = track(3, |_| low(false));
    dry.stems = None;
    for six_stems in [false, true] {
        let opts = crate::PlannerOptions {
            six_stems,
            stem_playback: true,
            ..Default::default()
        };
        assert!(opts.accepts(&dry));
        assert_eq!(opts.accepts(&four), !six_stems);
        assert_eq!(opts.accepts(&six), six_stems);
        let planner = crate::Planner::with_options(opts);
        for (a, b) in [(&four, &six), (&six, &four)] {
            let p = planner.plan_next(&context(a, b));
            assert_eq!(
                p.failure_reason.as_deref(),
                Some("Stem analysis belongs to another mixer")
            );
            assert!(p.stem_mix.is_none() && p.six_stem_mix.is_none());
            assert_eq!(
                crate::order::best_cycle(&[a, b, &dry], &planner.options),
                [0, 1, 2]
            );
        }
    }
}

#[test]
fn short_misses_extend_but_never_trigger_a_percussion_move() {
    let mut f = [(false, true); 36];
    for i in [1, 2, 3, 7, 15, 16, 29, 33, 34, 35] {
        f[i] = (false, false);
    }
    // At least eight strict windows must belong to the same active run.
    f[11..15].fill((true, true));
    f[20..24].fill((true, true));
    assert!(timing::regions(&f).is_empty());
    f[17..25].fill((true, true));
    assert_eq!(timing::regions(&f), [(4, 32)]);
    // A 150 ms interruption cleanly separates adjacent passages.
    f[14] = (false, false);
    assert_eq!(timing::regions(&f), [(17, 32)]);
    f[4..14].fill((true, true));
    assert_eq!(timing::regions(&f), [(4, 13), (17, 32)]);
}

fn single_lane(lane: usize, band: usize) -> StemPower {
    let mut p = StemPower::default();
    p.rms[lane] = 0.2;
    p.bands[band][lane] = 0.04;
    p
}

fn routed() -> MixPlan {
    let mut p = plan();
    p.stem_mix = None;
    p.requires_stems = true;
    p.t_out_a = 16.;
    p.t_end_b = 16.;
    p.six_stem_mix = Some(Box::new(unity()));
    p
}

#[test]
fn keys_sung_takeover_requires_a_real_backing_reduction() {
    let b = track(2, |_| single_lane(VOICE, 1));
    for band in 0..3 {
        for (part, idle) in [(KEYS, OTHER), (OTHER, KEYS)] {
            let a = track(1, |_| single_lane(part, band));
            let mut p = routed();
            let fade = Polyline {
                nodes: vec![(0., 1.), (3.95, 1.), (4., 0.1)],
            };
            p.six_stem_mix.as_mut().unwrap().outgoing[part] = fade;
            let takeover = |p: &MixPlan| {
                crate::experience::continuity(p, &a, &b)
                    .unwrap()
                    .sung_takeover
            };
            assert!(takeover(&p), "part {part}, band {band}");
            // Same audible level from a deck fade and an idle lane cut.
            // A channel crossfade is not a deliberate backing reduction.
            p.six_stem_mix.as_mut().unwrap().outgoing.swap(part, idle);
            p.lanes.gain_a.nodes = vec![(0., 0.), (3.95, 0.), (4., -20.)];
            assert!(!takeover(&p), "part {part}, band {band}");
        }
    }
}

#[test]
fn keys_residence_tracks_the_playing_part_instead_of_the_idle_lane() {
    let mut p = routed();
    p.six_stem_mix.as_mut().unwrap().outgoing[KEYS].nodes = vec![(0., 1.), (3., 1.), (3.0625, 0.)];
    for (part, exit) in [(KEYS, 6.125), (OTHER, 16.)] {
        let a = track(1, |_| single_lane(part, 1));
        assert_eq!(
            crate::experience::foreground_exit(&p, &a),
            exit,
            "part {part}"
        );
    }
}

#[test]
fn keys_entry_uses_conservative_controls_only_without_content_evidence() {
    let mut p = routed();
    p.lanes.xfader = Polyline::constant(1.);
    p.six_stem_mix.as_mut().unwrap().incoming[KEYS].nodes = vec![(0., 0.), (2.9375, 0.), (3., 1.)];
    let mut b = track(2, |_| single_lane(OTHER, 1));
    assert_eq!(crate::experience::established_entry(&p, &b), 0.);
    b.stems = None;
    assert_eq!(crate::experience::established_entry(&p, &b), 6.);
}
