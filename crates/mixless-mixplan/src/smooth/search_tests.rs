use super::*;
use mixless_protocol::{Cue, CueKind, SectionLabel};

fn serial(ctx: &PlanContext<'_>, options: &PlannerOptions, outs: &[f32], ins: &[f32]) -> Scored {
    let mut best: Scored = None;
    for &out in outs {
        for &input in ins {
            for mode in [
                TransitionMode::BeatBlend,
                TransitionMode::LoopRoll,
                TransitionMode::PhraseBridge,
            ] {
                for length in crate::duration::candidates(ctx, options, out, input, mode) {
                    if let Some(p) = super::super::pair(
                        ctx,
                        options,
                        out,
                        input,
                        mode,
                        length,
                        best.as_ref().map_or(-1., |p| p.0),
                    ) {
                        let merit = crate::experience::merit(&p, ctx.outgoing, ctx.incoming);
                        if best.as_ref().is_none_or(|old| merit > old.0) {
                            best = Some((merit, p));
                        }
                    }
                }
            }
        }
    }
    best
}

#[test]
fn worker_counts_preserve_full_plans_with_stems_cues_offsets_and_missing_grid() {
    let mut successful = 0;
    let mut failed = 0;
    for (bpm, key, stems, manual, weak) in [
        (120., "8A", false, false, false),
        (128., "8A", true, false, false),
        (100., "8A", true, false, false),
        (120., "3A", true, false, false),
        (120., "8A", true, true, false),
        (120., "8A", false, false, true),
    ] {
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            SectionLabel::Outro,
            64,
            0.8,
            0.2,
        ));
        let mut b = crate::stem_regressions::with_stems(crate::tests::track(
            2,
            bpm,
            key,
            SectionLabel::Intro,
            64,
            0.8,
            0.2,
        ));
        if weak {
            a.tempo.beats.clear();
            b.tempo.beats.clear();
        }
        let out_cue = [Cue {
            index: 0,
            frame: 48 * a.sample_rate as u64,
            kind: CueKind::Out,
            user_set: true,
        }];
        let in_cue = [Cue {
            index: 0,
            frame: 4 * b.sample_rate as u64,
            kind: CueKind::In,
            user_set: true,
        }];
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: if manual { &out_cue } else { &[] },
            cues_in: if manual { &in_cue } else { &[] },
            offset_a: mixless_protocol::PerformanceOffset {
                rate: if manual { 1.04 } else { 1. },
                pitch_semitones: 0.,
            },
            offset_b: Default::default(),
        };
        let options = PlannerOptions {
            stem_playback: stems,
            harmonic_key_shift: true,
            ..Default::default()
        };
        let outs = crate::phrasing::points(&a, ctx.cues_out, true, 0.);
        let ins = crate::phrasing::points(&b, ctx.cues_in, false, 0.);
        let evidence = crate::evidence::Prepared::new(&ctx, stems);
        let expected = evidence.run(|| serial(&ctx, &options, &outs, &ins));
        if expected.is_some() {
            successful += 1;
        } else {
            failed += 1;
        }
        for workers in [1, 3, 36] {
            let result = evidence.run(|| single_with_workers(&ctx, &options, &outs, &ins, workers));
            assert_eq!(
                serde_json::to_value(&result).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "bpm={bpm} key={key} stems={stems} manual={manual} weak={weak} workers={workers}"
            );
        }
    }
    assert!(
        successful > 0 && failed > 0,
        "cover successful and rejected searches"
    );
}

#[test]
fn equal_scores_keep_the_first_anchor_and_empty_search_stays_empty() {
    let a = crate::tests::track(1, 120., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let opts = PlannerOptions::default();
    let outs = [256., 224., 256., 224.];
    let ins = [0., 32., 0., 32.];
    let expected = serial(&ctx, &opts, &outs, &ins);
    assert!(expected.is_some());
    for _ in 0..3 {
        let actual = single_with_workers(&ctx, &opts, &outs, &ins, 8);
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
    assert!(single_with_workers(&ctx, &opts, &[], &ins, 8).is_none());
    assert!(single_with_workers(&ctx, &opts, &outs, &[], 8).is_none());
}

#[test]
fn cue_first_expands_in_both_directions_without_discarding_distant_anchors() {
    let a = crate::tests::track(1, 120., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
    let out = [Cue {
        index: 0,
        frame: 64 * a.sample_rate as u64,
        kind: CueKind::Out,
        user_set: true,
    }];
    let input = [Cue {
        index: 1,
        frame: 16 * b.sample_rate as u64,
        kind: CueKind::In,
        user_set: true,
    }];
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &out,
        cues_in: &input,
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let outs = [144., 124., 128., 132.];
    let ins = [40., 32., 28.];
    let candidates = windows(&ctx, &PlannerOptions::default(), &outs, &ins, true);
    assert!(candidates.iter().all(|w| !w.may_prepare));
    let mut order: Vec<_> = candidates.iter().map(|w| w.rank.0).collect();
    order.dedup();
    assert_eq!(&order[..4], &[7, 4, 8, 10]);
    order.sort_unstable();
    assert_eq!(order, (0..outs.len() * ins.len()).collect::<Vec<_>>());
    assert_eq!(distances(&a, &[], true, &[256., 240.]), [0., 4.]);
    assert_eq!(distances(&b, &[], false, &[0., 12.]), [0., 3.]);
}

#[test]
fn tempo_change_that_can_expose_a_prepared_fallback_retains_serial_order() {
    let mut a = crate::tests::track(1, 120., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
    let mut first = a.tempo.segments[0].clone();
    first.bpm = 140.;
    first.end_beat = 120.;
    a.tempo.segments[0].start_beat = 120.;
    a.tempo.segments.insert(0, first);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let opts = PlannerOptions::default();
    let outs = [128., 256.];
    let ins = [32., 0.];
    let candidates = windows(&ctx, &opts, &outs, &ins, false);
    assert!(candidates.iter().any(|w| w.may_prepare));
    assert_eq!(
        serde_json::to_value(single(&ctx, &opts, &outs, &ins)).unwrap(),
        serde_json::to_value(serial(&ctx, &opts, &outs, &ins)).unwrap()
    );
}

#[test]
fn lookahead_keeps_the_serial_winner_for_each_entrance() {
    let a = crate::tests::track(1, 120., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let opts = PlannerOptions::default();
    let outs = [192., 224., 256.];
    let ins = [32., 0., 16.];
    let expected: Vec<_> = ins
        .iter()
        .map(|i| serial(&ctx, &opts, &outs, std::slice::from_ref(i)))
        .collect();
    assert!(expected.iter().filter(|p| p.is_some()).count() >= 2);
    let expected_best = serial(&ctx, &opts, &outs, &ins);
    for _ in 0..3 {
        let (best, all) = entrances(&ctx, &opts, &outs, &ins);
        assert_eq!(
            serde_json::to_value(&all).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&best).unwrap(),
            serde_json::to_value(&expected_best).unwrap()
        );
    }
}

#[test]
fn nonpositive_terminal_choices_preserve_serial_pruning() {
    let a = crate::tests::track(1, 128., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 105., "3B", SectionLabel::Intro, 64, 0.8, 0.2);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let opts = PlannerOptions::default();
    let outs = [256.];
    let ins = [160., 128., 144.];
    let expected = serial(&ctx, &opts, &outs, &ins);
    assert!(
        expected.as_ref().is_some_and(|p| p.0 < 0.),
        "{:?}",
        expected.as_ref().map(|(m, p)| (*m, &p.summary))
    );
    for width in [1, 3, 18] {
        let got = single_with_workers(&ctx, &opts, &outs, &ins, width);
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
}
