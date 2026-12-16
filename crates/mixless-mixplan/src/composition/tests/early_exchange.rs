use super::*;
use mixless_protocol::{Cue, CueKind, LoopOp, PhraseBoundary, TrackAnalysis};

/// A fades naturally. B keeps a pitched bed but its drums stop a bar before
/// the landing. The shared edge lives on two independent source clocks.
fn break_pair(
    bpm: [f32; 2],
    offset: [f32; 2],
    db: [f32; 2],
    bass: bool,
) -> (TrackAnalysis, TrackAnalysis, MixPlan) {
    let (_, _, mut plan) = fixture(1.);
    let mut make = |deck: usize| {
        let mut t = crate::stem_regressions::with_stems(crate::tests::track(
            1 + deck as i64,
            bpm[deck],
            ["8A", "11A"][deck],
            SectionLabel::Outro,
            48,
            0.9,
            0.2,
        ));
        let sec = |bar: f32| offset[deck] + bar * 240. / bpm[deck];
        let source = Polyline {
            nodes: vec![(0., sec(0.)), (16., sec(16.))],
        };
        if deck == 0 {
            plan.t_in_a = sec(0.);
            plan.t_out_a = sec(16.);
            plan.outgoing_source = source;
        } else {
            plan.t_in_b = sec(0.);
            plan.t_end_b = sec(16.);
            plan.incoming_source = source;
        }
        t.phrase_boundaries.push(PhraseBoundary {
            time_sec: sec(12.),
            confidence: 0.95,
            novelty: 0.7,
        });
        for f in &mut t.stems.as_mut().unwrap().frames {
            let tail = (sec(15.)..sec(16.)).contains(&f.start_sec);
            let drums = if tail { -39. } else { -24. };
            let inst = if tail && deck == 0 { -38. } else { -21. };
            f.vocal_activity = 0.;
            f.band_db = [[-120.; 3], [drums + db[deck]; 3], [inst + db[deck]; 3]];
            f.rms = f.band_db.map(|v| (3. * 10f32.powf(v[0] / 10.)).sqrt());
            if bass {
                f.bass_band_db = Some([inst + db[deck] - 6.; 3]);
                f.bass_rms = Some(f.rms[2] * 0.5);
            }
        }
        t
    };
    (make(0), make(1), plan)
}

fn edge(p: &MixPlan, ctx: &PlanContext<'_>, protected: f32) -> Option<f32> {
    let reference = [
        crate::level::reference_power(ctx.outgoing)?,
        crate::level::reference_power(ctx.incoming)?,
    ];
    let samples = participation::samples(p, ctx, 16.)?;
    participation::early_exchange(p, ctx, &samples, reference, protected, 16.)
}

#[test]
fn follows_source_clocks_and_relative_power() {
    for bass in [true, false] {
        for (bpm, offset, db) in [
            ([120., 120.], [0., 0.], [0., 0.]),
            ([90., 94.], [10., 21.], [-18., 4.]),
            ([174., 168.], [7., 2.], [6., -12.]),
        ] {
            let (a, b, p) = break_pair(bpm, offset, db, bass);
            assert_eq!(edge(&p, &ctx(&a, &b), 12.), Some(12.));
        }
    }
}

fn pair() -> (TrackAnalysis, TrackAnalysis, MixPlan) {
    break_pair([120.; 2], [0.; 2], [0.; 2], false)
}

#[test]
fn sustained_source_support_is_required() {
    let (a, b, p) = pair();
    assert_eq!(edge(&p, &ctx(&a, &b), 0.), Some(12.));
    for (reason, deck, part, power, span) in [
        ("outgoing still strong", 0, 2, [-21.; 3], 30.0..32.0),
        ("kit still strong", 1, 1, [-21.; 3], 30.0..32.0),
        ("bass only", 1, 2, [-21., -90., -90.], 30.0..32.0),
        ("one hit", 1, 2, [-90.; 3], 30.1..32.0),
        ("last beat only", 1, 1, [-21.; 3], 30.0..31.5),
        ("rest", 1, 2, [-90.; 3], 30.0..32.0),
    ] {
        let (mut a, mut b) = (a.clone(), b.clone());
        let track = if deck == 0 { &mut a } else { &mut b };
        for f in &mut track.stems.as_mut().unwrap().frames {
            if span.contains(&f.start_sec) {
                f.band_db[part] = power;
            }
        }
        assert_eq!(edge(&p, &ctx(&a, &b), 0.), None, "{reason}");
    }
}

#[test]
fn respects_cues_loops_peaks_and_measured_boundaries() {
    let (a, mut b, mut p) = pair();
    let cue = [Cue {
        index: 0,
        frame: 0,
        kind: CueKind::In,
        user_set: true,
    }];
    let mut context = ctx(&a, &b);
    context.cues_in = &cue;
    assert_eq!(edge(&p, &context, 0.), None);
    let c = ctx(&a, &b);
    assert_eq!(edge(&p, &c, 13.), None);
    p.incoming_start_bar = 12.;
    assert_eq!(edge(&p, &c, 0.), None);
    p.incoming_start_bar = 0.;
    p.lanes.loop_a = Some(LoopOp {
        start_src_frame: 0,
        length_bars: 1,
        on_bar: 0.,
        off_bar: 8.,
        length_src_frames: 96000,
    });
    assert_eq!(edge(&p, &c, 0.), None);
    p.lanes.loop_a = None;
    b.phrase_boundaries[0].novelty = 0.;
    assert_eq!(edge(&p, &ctx(&a, &b), 0.), None);
    b.phrase_boundaries[0].novelty = 0.7;
    b.stems = None;
    assert_eq!(edge(&p, &ctx(&a, &b), 0.), None);
}

#[test]
fn resolves_drum_only_landing() {
    let (mut a, mut b, mut p) = pair();
    for t in [&mut a, &mut b] {
        t.phrase_boundaries.push(PhraseBoundary {
            time_sec: 32.,
            confidence: 0.95,
            novelty: 0.7,
        });
    }
    p.handoff_bar = Some(9.);
    let c = ctx(&a, &b);
    let frames = frames(&p, &c).unwrap();
    let samples = participation::samples(&p, &c, 16.).unwrap();
    let reference = [
        crate::level::reference_power(&a).unwrap(),
        crate::level::reference_power(&b).unwrap(),
    ];
    let voices = [
        vec![Fade {
            start: 15.75,
            end: 16.,
        }],
        vec![Fade {
            start: 16.,
            end: 16.,
        }],
    ];
    let run = |evidence: &[Frame], parts: Option<&[participation::Sample]>, parallel| {
        seeds::generate(
            &p,
            &c,
            Tonality::Conflict,
            evidence,
            reference,
            16.,
            false,
            &[&voices[0], &voices[1]],
            12.,
            9.,
            || parts,
            &duration_reward,
            parallel,
            None,
        )
    };
    let serial = run(&frames, Some(&samples), false);
    let keys = |candidates: &[evaluation::Candidate]| {
        candidates
            .iter()
            .map(|c| {
                (
                    search::key(&c.shape),
                    c.base.to_bits(),
                    c.lower_cost.to_bits(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&serial), keys(&run(&frames, Some(&samples), true)));
    let original = run(&frames, None, false);
    assert!(!original.is_empty() && serial.len() > original.len());
    for (old, kept) in original.iter().zip(&serial) {
        assert_eq!(search::key(&old.shape), search::key(&kept.shape));
        assert!(old.shape[1][2].start >= 15.75);
    }
    // Every added shape keeps the kit and voice timing of a viable seed.
    for extra in &serial[original.len()..] {
        assert!(original.iter().any(|old| {
            let mut expected = old.shape;
            phrasing::exchange(&mut expected, 12.75);
            search::key(&expected) == search::key(&extra.shape)
        }));
    }
    let Outcome::Best((winner, _, _)) = evaluation::choose(
        &p,
        &c,
        &frames,
        reference,
        16.,
        false,
        0.,
        None,
        &serial,
        &duration_reward,
    ) else {
        panic!("missing feasible arrangement")
    };
    // A carried departure may revisit the same source window with a
    // tighter or looser score floor. Reapply the floor even on a cache hit.
    let repeated = run(&frames, Some(&samples), false);
    let resolve = |candidates: &[evaluation::Candidate], budget| match evaluation::choose(
        &p,
        &c,
        &frames,
        reference,
        16.,
        false,
        0.,
        budget,
        candidates,
        &duration_reward,
    ) {
        Outcome::Best((plan, cost, m)) => Ok((
            serde_json::to_vec(&plan).unwrap(),
            cost.to_bits(),
            m.uncertainty.to_bits(),
            m.arrival_debt.to_bits(),
            m.loss_cost.map(f32::to_bits),
            m.overlap.to_bits(),
        )),
        Outcome::Infeasible => Err(false),
        Outcome::ExceededBudget => Err(true),
    };
    for limit in [0.05, 0.3, 1.0, 1e-6] {
        for legacy_impossible in [true, false] {
            let budget = Some(evaluation::Budget {
                limit,
                merit_deducted: true,
                legacy_impossible,
            });
            let fresh = run(&frames, Some(&samples), false);
            let expected = resolve(&fresh, budget);
            assert_eq!(resolve(&serial, budget), expected);
            assert_eq!(resolve(&repeated, budget), expected);
        }
    }
    assert_eq!(resolve(&repeated, None), resolve(&serial, None));
    assert_eq!(winner.handoff_bar, Some(12.));
    for u in [15.125, 15.375, 15.625] {
        assert!(heard(&winner, 1, 2, u) > 0.9);
        // Compare the final routed output against *all* of A plus B's
        // unfiltered drums, even if the old fades would leave less.
        let full_a = crate::level::unmixed_parts(&a, p.outgoing_source.sample(u)).unwrap();
        let drums_b = crate::level::unmixed_parts(&b, p.incoming_source.sample(u)).unwrap()[1];
        let routed = crate::level::deck_power(&winner, &a, &b, u);
        assert!(routed.iter().sum::<f32>() > 4. * (full_a.iter().sum::<f32>() + drums_b));
    }

    // An uncertain key can also admit an earlier melody at the cost
    // stage. That alternative may fail final routing, so its presence
    // must not suppress the repair of a distinct drum-only schedule.
    let mut mixed = voices.clone();
    mixed[0].insert(
        0,
        Fade {
            start: 8.,
            end: 8.25,
        },
    );
    mixed[1].insert(
        0,
        Fade {
            start: 12.,
            end: 12.25,
        },
    );
    let uncertain = |parts: Option<&[participation::Sample]>| {
        seeds::generate(
            &p,
            &c,
            Tonality::Unknown,
            &frames,
            reference,
            16.,
            false,
            &[&mixed[0], &mixed[1]],
            12.,
            9.,
            || parts,
            &duration_reward,
            false,
            None,
        )
    };
    let initial = uncertain(None);
    let extended = uncertain(Some(&samples));
    assert!(initial.iter().any(|c| c.shape[1][2].start < 15.75));
    assert!(extended.len() > initial.len());
    assert!(extended[initial.len()..]
        .iter()
        .all(|c| c.shape[1][0].start >= 15.75));

    let mut singing = frames;
    for f in &mut singing {
        if (12.0..13.0).contains(&f.u) {
            f.voice[0] = 0.9;
        }
    }
    assert_eq!(
        keys(&run(&singing, Some(&samples), false)),
        keys(&serial[..original.len()])
    );
}
