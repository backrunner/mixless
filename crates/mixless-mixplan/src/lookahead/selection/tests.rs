use super::*;
use mixless_protocol::{MixPlanSummary, Polyline, SectionLabel, StrategyId};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn same_endpoints_keep_better_routing_and_share_only_the_departure() {
    let a = crate::tests::track(1, 120., "8A", SectionLabel::Outro, 64, 0.8, 0.2);
    let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 72, 0.8, 0.2);
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let original = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::PhraseBlend,
            score: 0.6,
            used_fallback: false,
            length_bars: 8,
        }),
        t_out_a: 16.,
        t_end_b: 16.,
        outgoing_source: Polyline {
            nodes: vec![(0., 0.), (8., 16.)],
        },
        incoming_source: Polyline {
            nodes: vec![(0., 0.), (8., 16.)],
        },
        ..Default::default()
    };
    let mut better = original.clone();
    better.summary.as_mut().unwrap().score = 0.8;
    better.lanes.eq_a.low = Polyline::constant(-12.);
    // The old endpoint comparison would discard `better` before ranking.
    assert_eq!(original.t_in_a, better.t_in_a);
    assert_eq!(original.t_out_a, better.t_out_a);
    assert_eq!(original.t_in_b, better.t_in_b);
    assert_eq!(original.t_end_b, better.t_end_b);
    assert_eq!(original.incoming_offset_end, better.incoming_offset_end);
    let calls = AtomicUsize::new(0);
    let selected = choose(
        &ctx,
        true,
        vec![original.clone()],
        [better.clone(), original.clone()],
        |_| {},
        |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(0.2)
        },
    );
    assert_eq!(selected.summary.unwrap().score, 0.8);
    assert_eq!(selected.lanes.eq_a.low.sample(0.), -12.);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Equal musical cost retains the earlier route, and a failed route cannot
    // displace it even if its stale summary advertises a higher score.
    better.summary.as_mut().unwrap().score = 0.6;
    let mut failed = better.clone();
    failed.summary.as_mut().unwrap().score = 1.;
    failed.failure_reason = Some("unavailable source evidence".into());
    let selected = choose(
        &ctx,
        true,
        vec![original.clone()],
        [better, failed],
        |_| {},
        |_| panic!("dominated identical states need no departure forecast"),
    );
    assert_eq!(
        selected.lanes.eq_a.low.sample(0.),
        original.lanes.eq_a.low.sample(0.)
    );
}

#[test]
fn audible_exact_match_wins_unless_it_blocks_the_departure() {
    use crate::score::{alignment, Alignment};
    use mixless_protocol::{TonalFrame, TransitionMode};
    let mut a = crate::tests::track(1, 120., "8B", SectionLabel::Outro, 64, 0.8, 0.2);
    let mut b = crate::tests::track(2, 120., "9B", SectionLabel::Intro, 64, 0.8, 0.2);
    let chord = |start: f32, root: usize| {
        let mut chroma = [0.; 12];
        for (degree, weight) in [(0, 1.), (4, 0.7), (7, 0.8)] {
            chroma[(root + degree) % 12] = weight;
        }
        TonalFrame {
            start_sec: start,
            end_sec: start + 16.,
            chroma,
        }
    };
    a.tonal_frames = vec![chord(0., 0)];
    // G major fits C major. The later D major section can match it exactly.
    b.tonal_frames = vec![chord(0., 7), chord(16., 2)];
    let ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_out: &[],
        cues_in: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let line = |s| Polyline {
        nodes: vec![(0., s), (8., s + 16.)],
    };
    let mut neighbour = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::PhraseBlend,
            score: 0.9,
            used_fallback: false,
            length_bars: 8,
        }),
        transition_mode: Some(TransitionMode::BeatBlend),
        t_out_a: 16.,
        t_end_b: 16.,
        clock: line(0.),
        outgoing_source: line(0.),
        incoming_source: line(0.),
        ..Default::default()
    };
    neighbour.lanes.xfader = Polyline {
        nodes: vec![(0., -1.), (8., 1.)],
    };
    let mut exact = neighbour.clone();
    exact.summary.as_mut().unwrap().score = 0.7;
    exact.t_in_b = 16.;
    exact.t_end_b = 32.;
    exact.incoming_source = line(16.);
    exact.lanes.pitch_b = Polyline::constant(-2.);
    exact.incoming_offset_end.pitch_semitones = -2.;
    assert_eq!(alignment(&neighbour, &ctx), Alignment::Compatible);
    assert_eq!(alignment(&exact, &ctx), Alignment::Exact);
    let mut muted = exact.clone();
    muted.lanes.xfader = Polyline::constant(1.);
    assert_eq!(alignment(&muted, &ctx), Alignment::Unconfirmed);
    let mut wrong = exact.clone();
    wrong.lanes.pitch_b = Polyline::constant(0.);
    assert_eq!(alignment(&wrong, &ctx), Alignment::Unconfirmed);
    let pick = |available, enabled| {
        choose(
            &ctx,
            enabled,
            vec![neighbour.clone()],
            [exact.clone(), wrong.clone()],
            |_| {},
            |p| (available || p.t_in_b == 0.).then_some(0.2),
        )
        .t_in_b
    };
    assert_eq!(pick(true, true), 16.);
    assert_eq!(pick(false, true), 0.);
    assert_eq!(pick(true, false), 0.);

    // Keep a two-semitone change out of a terminal exchange, and
    // retain that exchange if it is the only reachable departure.
    let mut tail = exact.clone();
    tail.summary.as_mut().unwrap().length_bars = 1;
    tail.t_out_a = a.duration_sec;
    tail.t_in_a = a.duration_sec - 2.;
    tail.outgoing_source = line(tail.t_in_a);
    let priority = crate::score::entrance_priority(&ctx, std::slice::from_ref(&tail));
    assert_eq!(priority(&tail), Alignment::Compromised);
    let only_reachable = choose(
        &ctx,
        true,
        vec![tail.clone()],
        [neighbour.clone(), neighbour.clone()],
        |_| {},
        |p| (p.t_in_b == tail.t_in_b).then_some(0.2),
    );
    assert_eq!(only_reachable.t_in_b, tail.t_in_b);

    // A complete drop is available at the earlier entrance. A later
    // key match must not displace it on harmony alone.
    let mut with_drop = b.clone();
    with_drop.sections[0].label = SectionLabel::Drop;
    with_drop.sections[0].end_sec = 16.;
    with_drop.sections.push(mixless_protocol::Section {
        start_sec: 16.,
        end_sec: with_drop.duration_sec,
        label: SectionLabel::Breakdown,
    });
    assert_eq!(crate::drops::runs(&with_drop), vec![(0., 16.)]);
    let guarded = PlanContext {
        incoming: &with_drop,
        ..ctx
    };
    let priority = crate::score::entrance_priority(&guarded, &[neighbour.clone(), exact.clone()]);
    assert_eq!(priority(&exact), Alignment::Unconfirmed);
    let later_only = crate::score::entrance_priority(&guarded, std::slice::from_ref(&exact));
    assert_eq!(later_only(&exact), Alignment::Exact);
}
