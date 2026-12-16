use super::*;
use mixless_protocol::{MixRegion, MixRegionKind as K, TransitionMode as M};

fn region(kind: K, start: f32, end: f32, camelot: &str) -> MixRegion {
    MixRegion {
        kind,
        start_sec: start,
        end_sec: end,
        anchor_sec: if kind == K::In { start } else { end },
        confidence: 0.9,
        vocal_risk: 0.1,
        kick: 0.9,
        rms: 0.2,
        camelot: Some(camelot.into()),
        key_confidence: 0.95,
    }
}

#[test]
fn harmonic_correction_is_prepared_and_held_without_an_audible_pitch_ramp() {
    let a = track(1, 128., "8A", S::Outro, 64, 0.9, 0.2);
    let b = track(2, 126., "3A", S::Intro, 64, 0.9, 0.2);
    let opts = PlannerOptions {
        harmonic_key_shift: true,
        ..Default::default()
    };
    let p = Planner::with_options(opts).plan_pair(
        &a,
        &b,
        &[],
        &[],
        Default::default(),
        Default::default(),
    );
    assert_eq!(p.transition_mode, Some(M::BeatBlend));
    assert_eq!(p.lanes.pitch_b.nodes, vec![(0., -1.)]);
    assert_eq!(p.incoming_offset_end.pitch_semitones, -1.);
    assert!(p.lanes.pitch_a.nodes.iter().all(|(_, p)| *p == 0.));
    let legacy = Planner::new().plan_pair(&a, &b, &[], &[], Default::default(), Default::default());
    assert_ne!(legacy.transition_mode, Some(M::BeatBlend));
}

#[test]
fn all_camelot_pairs_prefer_the_same_key_before_compatible_shifts() {
    // Moving one semitone advances seven slots around the wheel.
    for i in 1..=12i32 {
        for j in 1..=12i32 {
            for ma in ["A", "B"] {
                for mb in ["A", "B"] {
                    let a = format!("{i}{ma}");
                    let b = format!("{j}{mb}");
                    let fits = |shift: i32| {
                        let distance = (j + 7 * shift - i).rem_euclid(12);
                        distance == 0 || (ma == mb && matches!(distance, 1 | 11))
                    };
                    let exact =
                        (-2i32..=2).find(|n| ma == mb && (j + 7 * n - i).rem_euclid(12) == 0);
                    let expected = exact
                        .map(i32::abs)
                        .or_else(|| (-2i32..=2).filter(|n| fits(*n)).map(i32::abs).min());
                    let (score, shift) = score::match_keys(&a, &b, 0., 0.).unwrap();
                    assert_eq!(
                        (score > 0.).then_some(shift.abs()),
                        expected.map(|n| n as f32),
                        "{a} → {b}"
                    );
                    if let Some(n) = exact {
                        assert_eq!((score, shift), (1., n as f32));
                    } else if score > 0. {
                        assert_eq!(score, 0.85);
                        assert!(fits(shift as i32));
                    }
                }
            }
        }
    }
}

#[test]
fn key_pairs_match_within_the_limit_or_stay_a_reliable_conflict() {
    let (mut matched_pairs, mut conflicts, mut second) = (0, 0, 0);
    for ma in ["A", "B"] {
        for mb in ["A", "B"] {
            for ka in 1..=12 {
                for kb in 1..=12 {
                    let a = track(1, 120., &format!("{ka}{ma}"), S::Outro, 64, 0.9, 0.2);
                    let b = track(2, 120., &format!("{kb}{mb}"), S::Intro, 64, 0.9, 0.2);
                    for pa in [-1., 0., 1., 0.35, -0.4, 0.4] {
                        for pb in [-1., 0., 1., -0.2] {
                            let (score, shift, reliable) =
                                score::window_key_match(&a, &b, 128., 0., pa, pb);
                            // Confident labels never become "unknown" just
                            // because no small shift reconciles them.
                            assert!(reliable);
                            if score == 0. {
                                assert_eq!(shift, 0., "{ka}{ma} -> {kb}{mb} {pa}/{pb}");
                                conflicts += 1;
                                continue;
                            }
                            matched_pairs += 1;
                            // Pitch never accumulates beyond the limit.
                            let target = pb + shift;
                            assert!(target.abs() <= score::MAX_KEY_SHIFT);
                            let fits = |pitch: f32| {
                                let (matched, extra, _) =
                                    score::window_key_match(&a, &b, 128., 0., pa, pitch);
                                matched >= 0.85 && extra == 0.
                            };
                            assert!(fits(target), "{ka}{ma} -> {kb}{mb} {pa}/{pb}");
                            // From its recorded key the deck takes a second
                            // semitone only where no nearer pitch reconciles.
                            if pb == 0. && target.abs() > 1.5 {
                                second += 1;
                                let detune = pa - pa.round();
                                assert!([-1., 0., 1.].iter().all(|n| !fits(n + detune)));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(conflicts > 0 && second > 0 && matched_pairs > conflicts);
}

#[test]
fn keys_out_of_reach_plan_without_transposing() {
    // 10A to 7B needs three semitones. The incoming deck keeps its own key.
    let a = track(1, 120., "10A", S::Outro, 64, 0.9, 0.2);
    let b = track(2, 120., "7B", S::Intro, 64, 0.9, 0.2);
    assert_eq!(
        score::window_key_match(&a, &b, 128., 0., 0., 0.),
        (0., 0., true)
    );
    let p = Planner::with_options(PlannerOptions {
        harmonic_key_shift: true,
        ..Default::default()
    })
    .plan_pair(&a, &b, &[], &[], Default::default(), Default::default());
    assert!(p.failure_reason.is_none(), "{:?}", p.failure_reason);
    assert_eq!(p.incoming_offset_end.pitch_semitones, 0.);
    assert!(p.lanes.pitch_b.nodes.iter().all(|(_, pitch)| *pitch == 0.));
    // Without separated parts, two full tracks in clashing keys never blend.
    assert_ne!(p.transition_mode, Some(M::BeatBlend));
}

#[test]
fn harmonic_matching_covers_blends_loops_and_tempo_gap_tails() {
    for (tempo, strategy) in [
        (120., None),
        (120., Some(StrategyId::LoopConstruct)),
        (93., None),
    ] {
        let a = track(1, 120., "8A", S::Outro, 64, 0.9, 0.2);
        let b = track(2, tempo, "3A", S::Intro, 64, 0.9, 0.2);
        let p = Planner::with_options(PlannerOptions {
            harmonic_key_shift: true,
            strategy,
            ..Default::default()
        })
        .plan_pair(&a, &b, &[], &[], Default::default(), Default::default());
        assert!(
            p.failure_reason.is_none(),
            "{tempo} {strategy:?}: {:?}",
            p.failure_reason
        );
        assert!(p.send_fx.is_some() || p.incoming_start_bar == 0.);
        assert_eq!(p.lanes.pitch_b.nodes, vec![(0., -1.)]);
        assert_eq!(p.incoming_offset_end.pitch_semitones, -1.);
        assert_eq!(p.lanes.pitch_a.nodes, vec![(0., 0.)]);
    }
}

#[test]
fn a_dry_boundary_keeps_the_requested_tuning_after_the_tail_is_rejected() {
    let a = track(1, 120., "8A", S::Outro, 64, 0.9, 0.2);
    let b = track(2, 120., "3A", S::Intro, 64, 0.9, 0.2);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: PerformanceOffset {
            rate: 1.,
            pitch_semitones: 0.25,
        },
    };
    let planner = Planner::with_options(PlannerOptions {
        harmonic_key_shift: true,
        ..Default::default()
    });
    let mut p = planner.plan_next(&ctx);
    assert_eq!(p.incoming_offset_end.pitch_semitones, -1.);
    p.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
    p.summary.as_mut().unwrap().length_bars = 0;
    p.incoming_start_bar = 0.;
    p.lanes.fx_send_a = mixless_protocol::Polyline::constant(0.3);
    p.send_fx = Some(crate::send_fx::reverb(2.5));
    // While a real effect tail is present the pitch match must survive.
    let wet = planner.finish_plan(&ctx, p.clone());
    assert!(wet.send_fx.is_some());
    assert_eq!(wet.incoming_offset_end.pitch_semitones, -1.);
    let mut incompatible = b.clone();
    incompatible.camelot = Some("7B".into());
    let dry = planner.finish_plan(
        &PlanContext {
            incoming: &incompatible,
            ..ctx
        },
        p,
    );
    assert!(dry.send_fx.is_none());
    assert_eq!(dry.incoming_offset_end.pitch_semitones, 0.25);
    assert_eq!(dry.lanes.pitch_b.nodes, vec![(0., 0.25)]);
}

#[test]
fn a_short_unsynced_handoff_only_matches_the_last_playing_beat() {
    let mut a = track(1, 120., "8B", S::Outro, 64, 0.9, 0.2);
    let mut b = track(2, 94., "3B", S::Intro, 64, 0.9, 0.2);
    let major = [
        6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
    ];
    let frame = |start_sec, end_sec, root: usize| mixless_protocol::TonalFrame {
        start_sec,
        end_sec,
        chroma: std::array::from_fn(|i| major[(i + 12 - root) % 12]),
    };
    a.tonal_frames = vec![frame(0., 127.5, 1), frame(127.5, 128., 0)];
    b.tonal_frames = vec![frame(0., b.duration_sec, 1)];
    let out = [Cue {
        index: 0,
        frame: 128 * 48000,
        kind: CueKind::Out,
        user_set: true,
    }];
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &out,
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let p = short_handoff(&ctx, 124.);
    assert!(p.failure_reason.is_none(), "{:?}", p.failure_reason);
    assert_eq!(p.incoming_start_bar, 0.875);
    assert_eq!(p.incoming_offset_end.pitch_semitones, -1.);
    let disabled = crate::handoff::short_with_pitch(&ctx, 124., false);
    assert!(disabled.failure_reason.is_none());
    assert_eq!(disabled.incoming_start_bar, 1.);
    assert_eq!(disabled.incoming_offset_end.pitch_semitones, 0.);
}

#[test]
fn uncertain_emergency_handoff_never_crossfades_conflicting_keys() {
    let a = track(1, 120., "10A", S::Outro, 64, 0.9, 0.2);
    let mut b = track(2, 120., "7B", S::Intro, 64, 0.9, 0.2);
    b.key_confidence = 0.1;
    let p = short_handoff(
        &PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        },
        125.,
    );
    assert!(p.failure_reason.is_none());
    assert_eq!(p.incoming_start_bar, 1.);
    assert!(p.lanes.gain_a.sample(1.) <= -90.);
    assert_eq!(p.incoming_offset_end.pitch_semitones, 0.);
    assert!(p.send_fx.is_none());
}

#[test]
fn local_window_key_overrides_the_global_key_and_low_confidence_cannot_authorize_a_shift() {
    let mut a = track(1, 120., "1A", S::Outro, 64, 0.9, 0.2);
    let mut b = track(2, 120., "1A", S::Intro, 64, 0.9, 0.2);
    a.mix_regions = vec![region(K::Out, 96., 128., "8A")];
    b.mix_regions = vec![region(K::In, 0., 32., "3A"), region(K::In, 32., 64., "8A")];
    assert_eq!(
        score::window_key_match(&a, &b, 128., 0., 0., 0.),
        (1., -1., true)
    );
    assert_eq!(
        score::window_key_match(&a, &b, 128., 32., 0., 0.),
        (1., 0., true)
    );
    b.mix_regions[0].key_confidence = 0.1;
    assert!(!score::window_key_match(&a, &b, 128., 0., 0., 0.).2);
}

#[test]
fn planning_compares_several_windows_and_keeps_the_overlap_inside_them() {
    let mut a = track(1, 120., "8A", S::Outro, 64, 0.9, 0.2);
    let mut b = track(2, 120., "8A", S::Intro, 64, 0.9, 0.2);
    a.mix_regions = vec![
        region(K::Out, 80., 96., "8A"),
        region(K::Out, 112., 128., "8A"),
    ];
    b.mix_regions = vec![region(K::In, 0., 16., "8A"), region(K::In, 32., 48., "8A")];
    // The first entry is a vocal foreground; the later entry is a clear intro.
    // Leave two bars after the sung line for the outgoing level to close.
    for bar in &mut a.bars[..62] {
        bar.vocal_presence = 0.8;
    }
    for bar in &mut b.bars {
        if bar.start_sec < 32. {
            bar.vocal_presence = 0.8;
        }
    }
    let p = Planner::new().plan_pair(&a, &b, &[], &[], Default::default(), Default::default());
    assert_eq!(p.transition_mode, Some(M::BeatBlend));
    assert_eq!(p.t_in_b, 32.);
    assert!(p.t_end_b <= 48.01);
    // Region 112..128 only admits eight bars, not a longer blend through 96..112.
    if (p.t_out_a - 128.).abs() < 0.01 {
        assert!(p.t_in_a >= 111.99);
    }
}

#[test]
fn an_auto_pad_adds_a_manual_entry_between_analyzed_phrase_candidates() {
    let a = track(1, 120., "8A", S::Outro, 64, 0.9, 0.2);
    let mut b = track(2, 120., "8A", S::Intro, 64, 0.9, 0.2);
    b.phrase_boundaries = [0., 36.]
        .into_iter()
        .map(|time_sec| mixless_protocol::PhraseBoundary {
            time_sec,
            confidence: 0.9,
            novelty: 0.5,
        })
        .collect();
    for bar in &mut b.bars {
        if bar.start_sec < 20. {
            bar.rms = 0.;
        }
    }
    let cue = Cue {
        index: 3,
        frame: 20 * 48000,
        kind: CueKind::Hot,
        user_set: true,
    };
    assert_eq!(
        crate::cue_policy::inferred_cue_kind(&b, cue.frame),
        CueKind::In
    );
    let points = crate::phrasing::points(&b, &[cue.clone()], false, 0.);
    assert!(points.contains(&40.));
    let plan =
        Planner::new().plan_pair(&a, &b, &[], &[cue], Default::default(), Default::default());
    assert!(plan.failure_reason.is_none(), "{:?}", plan.failure_reason);
    assert_eq!(plan.t_in_b, 20.);
}

#[test]
fn late_native_bridge_respects_manual_cues_and_rejects_out_of_audio_markers() {
    let a = track(1, 120., "8A", S::Outro, 4, 0.9, 0.2);
    let b = track(2, 120., "8A", S::Intro, 4, 0.9, 0.2);
    let mut cues = vec![Cue {
        index: 0,
        frame: 5 * 48000,
        kind: CueKind::In,
        user_set: true,
    }];
    let plan = |cues: &[Cue]| {
        short_handoff(
            &PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: cues,
                offset_a: Default::default(),
                offset_b: Default::default(),
            },
            6.5,
        )
    };
    let p = plan(&cues);
    assert!(p.failure_reason.is_none());
    assert_eq!(p.t_in_b, 5.);
    assert!(p.t_in_a >= 6.5 && p.t_out_a <= 8. && p.t_end_b <= 8.);
    cues[0].frame = 9 * 48000;
    assert!(plan(&cues).failure_reason.is_some());
}
