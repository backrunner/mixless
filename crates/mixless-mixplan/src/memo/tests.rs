use super::*;
use mixless_protocol::{
    Cue, CueKind, LiveMoves, PerformanceOffset, SectionLabel, StrategyId, WhoStretches,
};

fn track(id: i64) -> TrackAnalysis {
    crate::tests::track(id, 120., "8A", SectionLabel::Intro, 32, 0.8, 0.2)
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
fn result(value: f32) -> Vec<MixPlan> {
    vec![MixPlan {
        t_in_a: value,
        ..Default::default()
    }]
}

#[test]
fn keys_cover_all_options_cues_offsets_and_shortlist_mode() {
    let a = track(1);
    let b = track(2);
    let mut ctx = context(&a, &b);
    let options = PlannerOptions::default();
    let original = Key::new(&ctx, &options, false);
    assert_ne!(original, Key::new(&ctx, &options, true));
    let mut variants = Vec::new();
    for i in 0..10 {
        let mut o = options.clone();
        match i {
            0 => o.harmonic_key_shift = true,
            1 => o.smooth = false,
            2 => o.who_stretches = WhoStretches::A,
            3 => o.literal_half_double = true,
            4 => o.strategy = Some(StrategyId::EnergyHold),
            5 => o.earliest_outgoing_sec = f32::from_bits(1),
            6 => o.outgoing_entry_sec = -0.,
            7 => o.stem_playback = true,
            8 => o.six_stems = true,
            _ => o.live_moves = LiveMoves::Active,
        }
        variants.push(o);
    }
    for o in variants {
        assert_ne!(original, Key::new(&ctx, &o, false));
    }
    for i in 0..4 {
        ctx.offset_a = PerformanceOffset::identity();
        ctx.offset_b = PerformanceOffset::identity();
        match i {
            0 => ctx.offset_a.rate = f32::from_bits(1f32.to_bits() + 1),
            1 => ctx.offset_a.pitch_semitones = -0.,
            2 => ctx.offset_b.rate = 1.01,
            _ => ctx.offset_b.pitch_semitones = 1.,
        }
        assert_ne!(original, Key::new(&ctx, &options, false));
    }
    ctx = context(&a, &b);
    let cue = Cue {
        index: 0,
        frame: 10,
        kind: CueKind::In,
        user_set: true,
    };
    let baseline_cues = [cue.clone()];
    ctx.cues_in = &baseline_cues;
    let original_cue = Key::new(&ctx, &options, false);
    for i in 0..4 {
        let mut changed = cue.clone();
        match i {
            0 => changed.index += 1,
            1 => changed.frame += 1,
            2 => changed.kind = CueKind::Out,
            _ => changed.user_set = false,
        }
        let cues = [changed];
        let c = PlanContext {
            cues_in: &cues,
            ..context(&a, &b)
        };
        assert_ne!(original_cue, Key::new(&c, &options, false));
    }
    let c = PlanContext {
        cues_out: &baseline_cues,
        ..context(&a, &b)
    };
    assert_ne!(original_cue, Key::new(&c, &options, false));
}

#[test]
#[cfg(not(feature = "trace"))]
fn completed_plans_and_failures_are_reused_but_callers_own_their_copies() {
    let a = track(1);
    let b = track(2);
    let options = PlannerOptions::default();
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    let ctx = context(&a, &b);
    let mut first = plans(&ctx, &options, false, || result(3.));
    first[0].t_in_a = 9.;
    assert_eq!(
        plans(&ctx, &options, false, || panic!("cache miss"))[0].t_in_a,
        3.
    );
    let failed = || {
        vec![MixPlan {
            failure_reason: Some("No safe window".into()),
            ..Default::default()
        }]
    };
    plans(&ctx, &options, true, failed);
    assert_eq!(
        plans(&ctx, &options, true, || panic!("failed plans are reusable"))[0]
            .failure_reason
            .as_deref(),
        Some("No safe window")
    );
}

#[test]
#[cfg(not(feature = "trace"))]
fn workers_share_completed_values_and_restore_the_parent() {
    let a = track(1);
    let b = track(2);
    let foreign = track(1);
    let options = PlannerOptions::default();
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    plans(&context(&a, &b), &options, false, || result(1.));
    crate::order::parallel::map(32, |_| {
        let nested = Session::new(&[&foreign, &b]);
        {
            let _nested = nested.enter();
            assert_eq!(
                plans(&context(&foreign, &b), &options, false, || result(2.))[0].t_in_a,
                2.
            );
            // Foreign same-ID analyses cannot read or populate the parent's entry.
            assert_eq!(
                plans(&context(&a, &b), &options, false, || result(4.))[0].t_in_a,
                4.
            );
        }
        crate::order::parallel::map(2, |_| {
            assert_eq!(
                plans(&context(&a, &b), &options, false, || panic!(
                    "parent cache lost"
                ))[0]
                    .t_in_a,
                1.
            );
        });
    });
    assert_eq!(session.shared.values.lock().unwrap().hits, 64);
}

#[test]
#[cfg(not(feature = "trace"))]
fn independent_requests_cannot_inherit_edited_evidence() {
    let mut a = track(1);
    let b = track(2);
    let options = PlannerOptions::default();
    {
        let session = Session::new(&[&a, &b]);
        let _scope = session.enter();
        plans(&context(&a, &b), &options, false, || result(1.));
    }
    assert!(CURRENT.with(|c| c.borrow().is_none()));
    a.duration_sec += 1.;
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    assert_eq!(
        plans(&context(&a, &b), &options, false, || result(2.))[0].t_in_a,
        2.
    );
}

#[test]
#[cfg(not(feature = "trace"))]
fn eviction_recomputes_without_truncating_search_and_oversized_plans_bypass() {
    let a = track(1);
    let b = track(2);
    let ctx = context(&a, &b);
    let mut session = Session::new(&[&a, &b]);
    let limits = Limits {
        entries: 8,
        bytes: 128 * 1024,
    };
    Arc::get_mut(&mut session.shared).unwrap().limits = limits;
    let _scope = session.enter();
    let mut options = PlannerOptions::default();
    for i in 0..limits.entries + 1 {
        options.earliest_outgoing_sec = i as f32;
        plans(&ctx, &options, false, || result(i as f32));
    }
    options.earliest_outgoing_sec = 0.;
    assert_eq!(
        plans(&ctx, &options, false, || result(999.))[0].t_in_a,
        999.
    );
    let values = session.shared.values.lock().unwrap();
    assert_eq!(values.entries.len(), limits.entries);
    assert_eq!(values.evictions, 2);
    assert!(values.bytes <= limits.bytes);
    drop(values);
    let mut huge = MixPlan::default();
    huge.clock.nodes = vec![(0., 1.); limits.bytes / 8 + 1];
    plans(&ctx, &options, true, || vec![huge]);
    assert_eq!(plans(&ctx, &options, true, || result(7.))[0].t_in_a, 7.);
}

#[test]
#[cfg(feature = "trace")]
fn trace_never_skips_the_search_collectors() {
    let a = track(1);
    let b = track(2);
    let options = PlannerOptions::default();
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    for value in [1., 2.] {
        assert_eq!(
            plans(&context(&a, &b), &options, false, || result(value))[0].t_in_a,
            value
        );
    }
}

#[test]
fn request_budgets_scale_without_unbounded_allocation() {
    let small = Limits::for_tracks(2);
    let large = Limits::for_tracks(29);
    assert_eq!(small.entries, 256);
    assert_eq!(small.bytes, 16 * 1024 * 1024);
    assert!(large.entries >= 29 * 28);
    assert!(large.bytes > small.bytes);
    let huge = Limits::for_tracks(usize::MAX);
    assert_eq!(huge.entries, 8192);
    assert_eq!(huge.bytes, 64 * 1024 * 1024);
}

#[test]
#[cfg(not(feature = "trace"))]
fn per_track_caches_are_isolated_from_foreign_and_edited_analyses() {
    let mut a = track(1);
    let foreign = track(1); // Same ID, distinct address.
    {
        let session = Session::new(&[&a]);
        let _scope = session.enter();
        assert_eq!(bar_floor(&a, |_| 0.123), 0.123);
        assert_eq!(bar_floor(&a, |_| 9.999), 0.123);
        // Foreign track must not inherit `a`'s cached value.
        assert_eq!(bar_floor(&foreign, |_| 0.456), 0.456);
        assert!(tonal_cache(&a).is_some());
        assert!(tonal_cache(&foreign).is_none());
    }
    a.duration_sec += 10.;
    let session = Session::new(&[&a]);
    let _scope = session.enter();
    assert_eq!(bar_floor(&a, |_| 0.789), 0.789);
}

#[cfg(not(feature = "trace"))]
#[test]
fn schedules_belong_only_to_the_same_generated_blend() {
    use crate::score::Tonality;
    let (a, b) = (track(1), track(2));
    let mut ctx = context(&a, &b);
    let mut plan = MixPlan {
        handoff_bar: Some(4.),
        ..Default::default()
    };
    let grid = [16., 48., 0., 8., 1.];
    let make = |ctx: &PlanContext<'_>, plan: &MixPlan| {
        Blend::new(ctx, plan, grid, false, Tonality::Compatible, 1.).unwrap()
    };
    {
        let session = Session::new(&[&a, &b]);
        let _scope = session.enter();
        make(&ctx, &plan).remember(Default::default());
        assert!(make(&ctx, &plan).lookup().is_some());
        assert!(
            Blend::new(&ctx, &plan, grid, false, Tonality::Compatible, 0.5)
                .unwrap()
                .lookup()
                .is_none()
        );
        plan.incoming_varispeed = true;
        assert!(Blend::new(&ctx, &plan, grid, false, Tonality::Compatible, 1.).is_none());
        plan.incoming_varispeed = false;
        assert!(
            Blend::new(&ctx, &plan, grid, true, Tonality::Compatible, 1.)
                .unwrap()
                .lookup()
                .is_none()
        );
        assert!(Blend::new(&ctx, &plan, grid, false, Tonality::Conflict, 1.)
            .unwrap()
            .lookup()
            .is_none());
        for i in 0..grid.len() {
            let mut other = grid;
            other[i] += 0.25;
            assert!(
                Blend::new(&ctx, &plan, other, false, Tonality::Compatible, 1.)
                    .unwrap()
                    .lookup()
                    .is_none()
            );
        }
        ctx.offset_a.rate = 1.01;
        assert!(make(&ctx, &plan).lookup().is_none());
        ctx.offset_a = Default::default();
        plan.incoming_offset_end.pitch_semitones = 1.;
        assert!(make(&ctx, &plan).lookup().is_none());
        plan.incoming_offset_end = Default::default();
        plan.handoff_bar = Some(5.);
        assert!(make(&ctx, &plan).lookup().is_none());
        plan.handoff_bar = Some(4.);
    }
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    assert!(make(&ctx, &plan).lookup().is_none());
    ctx.cues_in = &[Cue {
        index: 0,
        kind: CueKind::In,
        user_set: true,
        frame: 123,
    }];
    assert!(Blend::new(&ctx, &plan, grid, false, Tonality::Compatible, 1.).is_none());
}

#[test]
#[cfg(not(feature = "trace"))]
fn groove_evidence_is_bound_to_the_exact_interval_and_session() {
    use crate::memo::{groove, Session};
    let t = crate::tests::track(
        1,
        120.,
        "8A",
        mixless_protocol::SectionLabel::Intro,
        16,
        0.7,
        0.4,
    );
    let other = t.clone();
    let range = (1., 8.);
    let value = Some(([0.; 12], 0.5));
    {
        let session = Session::new(&[&t, &other]);
        let _scope = session.enter();
        assert_eq!(groove(&t, range, |_, _, _| value), value);
        assert_eq!(groove(&t, range, |_, _, _| panic!("miss")), value);
        assert_eq!(groove(&t, (1., 8f32.next_up()), |_, _, _| None), None);
        assert_eq!(groove(&t, (1f32.next_down(), 8.), |_, _, _| None), None);
        assert_eq!(groove(&other, range, |_, _, _| None), None);
        assert_eq!(
            groove(&other, range, |_, _, _| panic!("missing evidence lost")),
            None
        );
    }
    let session = Session::new(&[&t]);
    let _scope = session.enter();
    assert_eq!(groove(&t, range, |_, _, _| None), None);
}

#[test]
#[cfg(not(feature = "trace"))]
fn plan_session_reuses_set_evidence_and_preserves_exact_sequence_plans() {
    use crate::{established_entry, PlanContext, PlanSession, Planner, PlannerOptions};
    use mixless_protocol::{PerformanceOffset, SectionLabel};
    let tracks: Vec<_> = [
        (1, 124., "8A"),
        (2, 126., "9A"),
        (3, 128., "9A"),
        (4, 125., "8A"),
    ]
    .into_iter()
    .map(|(id, bpm, key)| {
        crate::stem_regressions::with_stems(crate::tests::track(
            id,
            bpm,
            key,
            SectionLabel::Drop,
            32,
            0.85,
            0.22,
        ))
    })
    .collect();

    let run_sequence = |use_session: bool| -> Vec<String> {
        let refs: Vec<_> = tracks.iter().collect();
        let session = use_session.then(|| PlanSession::new(&refs));
        let _scope = session.as_ref().map(PlanSession::enter);
        let mut offset = PerformanceOffset::identity();
        let mut entry = 0.0f32;
        let mut earliest = 0.0f32;
        let mut out = Vec::new();
        for i in 0..tracks.len() - 1 {
            let ctx = PlanContext {
                outgoing: &tracks[i],
                incoming: &tracks[i + 1],
                cues_out: &[],
                cues_in: &[],
                offset_a: offset,
                offset_b: PerformanceOffset::identity(),
            };
            let planner = Planner::with_options(PlannerOptions {
                harmonic_key_shift: true,
                stem_playback: true,
                outgoing_entry_sec: entry,
                earliest_outgoing_sec: earliest,
                ..Default::default()
            });
            let plan = planner.plan_with_following(&ctx, tracks.get(i + 2));
            offset = plan.incoming_offset_end;
            entry = established_entry(&plan, &tracks[i + 1]);
            earliest = plan.t_end_b + offset.rate;
            out.push(serde_json::to_string(&plan).unwrap());
        }
        if let Some(s) = &session {
            // Every track's power and instrument caches must be populated in the shared session.
            for t in &tracks {
                let tc =
                    s.0.shared
                        .tracks
                        .get(&(t as *const _ as usize))
                        .expect("track registered");
                assert!(tc.power.get().is_some());
            }
        }
        out
    };

    assert_eq!(run_sequence(false), run_sequence(true));
}
