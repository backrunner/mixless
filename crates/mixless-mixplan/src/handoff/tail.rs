//! A vocal rest inside an instrumental sustain is not a phrase ending.
//! Extend only a supported, beatless release to the next measured boundary.
use crate::{grid::Grid, PlanContext, PlannerOptions};
use mixless_protocol::{MixPlan, Polyline, StemMix, StrategyId};

pub(super) fn align(plan: &mut MixPlan, ctx: &PlanContext<'_>, options: &PlannerOptions) {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    if !options.stem_playback
        || ctx.cues_out.iter().chain(ctx.cues_in).any(|c| c.user_set)
        || b.stems.is_none()
        || plan.incoming_start_bar != 1.
        || !plan
            .summary
            .as_ref()
            .is_some_and(|s| s.strategy == StrategyId::FallbackSwapFilter)
        || plan.outgoing_source.nodes.is_empty()
    {
        return;
    }
    let Some(stems) = &a.stems else { return };
    let out = plan.outgoing_source.sample(1.);
    if crate::phrasing::exit_boundary(a, out) {
        return;
    }
    let ga = Grid(a);
    let beat = 60. / ga.bpm(ga.beat(out));
    let Some(mark) = a
        .phrase_boundaries
        .iter()
        .find(|p| p.time_sec > out && p.confidence >= 0.5 && p.novelty >= 0.15)
        .map(|p| p.time_sec)
    else {
        return;
    };
    let delta = mark - out;
    let end = plan.t_out_a + delta;
    // Stay inside this rest. Do not pass through another section, a kit
    // restart, a lyric or an owed peak to reach a later cue.
    if delta < beat
        || delta > 4. * ga.meter() * beat
        || end > a.duration_sec
        || a.sections
            .iter()
            .any(|s| s.start_sec > out + 0.08 && s.start_sec < mark - 0.08)
        || !crate::drops::allows(a, mark, mark, options.outgoing_entry_sec, true)
        || crate::drops::peaks(a)
            .iter()
            .any(|&(l, r)| l < end && r > out + 0.05)
        || crate::energy::resolves_into_climax(a, mark)
        || !crate::vocals::safe_exit(a, mark)
        || !crate::continuity::cut_safe(a, mark, false)
        || !crate::musical::beatless(a, out, end)
        || !crate::score::tonal_tail_supported(
            a,
            b,
            (mark, end),
            (plan.t_in_b, plan.t_end_b),
            plan.outgoing_offset.pitch_semitones,
            plan.incoming_offset_end.pitch_semitones,
        )
    {
        return;
    }
    let lo = stems.frames.partition_point(|f| f.end_sec <= out);
    let hi = stems.frames.partition_point(|f| f.start_sec < mark - 0.08);
    let Some(rest) = stems.frames.get(lo..hi).filter(|r| !r.is_empty()) else {
        return;
    };
    if rest[0].start_sec > out + 0.05
        || rest.last().unwrap().end_sec < mark - 0.13
        || rest.iter().any(|f| f.vocal_activity >= 0.26)
        || rest
            .windows(2)
            .any(|w| w[1].start_sec > w[0].end_sec + 0.001)
    {
        return;
    }
    let seconds = plan.clock.sample(1.);
    if seconds * ctx.offset_a.rate <= beat || plan.clock.nodes.last().is_none_or(|p| p.1 <= seconds)
    {
        return;
    }
    plan.t_in_a += delta;
    plan.t_out_a = end;
    for (_, t) in &mut plan.outgoing_source.nodes {
        *t += delta;
    }
    // Close A's singer in the measured rest before the pickup. Give B's
    // singer less than a beat to enter and its backing half a local bar.
    let gb = Grid(b);
    let pulse = 60. / (gb.bpm(gb.beat(plan.t_in_b)) * ctx.offset_b.rate);
    let tail = plan.clock.nodes.last().unwrap().1 - seconds;
    let mut mix = StemMix {
        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
        incoming: std::array::from_fn(|_| Polyline {
            nodes: vec![(0., 0.), (1., 0.)],
        }),
    };
    let fade = beat / (seconds * ctx.offset_a.rate);
    mix.outgoing[0].nodes = vec![(0., 1.), (1. - fade, 1.), (1. - fade * 0.25, 0.), (1., 0.)];
    for k in 2..plan.lanes.xfader.nodes.len() {
        let (u, x) = plan.lanes.xfader.nodes[k];
        let level = ((1. - x) * 0.5).sqrt() * 10f32.powf(plan.lanes.gain_a.nodes[k].1 / 20.);
        let elapsed = plan.clock.sample(u) - seconds;
        let rise = |span: f32| {
            (std::f32::consts::FRAC_PI_2 * (elapsed / span.min(tail)).clamp(0., 1.)).sin()
        };
        let bed = rise(gb.meter() * pulse * 0.5);
        let routed = crate::part_routing::route([[level; 4], [rise(0.75 * pulse), bed, bed, bed]]);
        plan.lanes.xfader.nodes[k].1 = routed.crossfader;
        if k + 1 < plan.lanes.gain_a.nodes.len() {
            plan.lanes.gain_a.nodes[k].1 = routed.gain_db;
        }
        plan.lanes.gain_b.nodes[k].1 = routed.gain_db;
        for (lane, g) in mix.incoming.iter_mut().zip(routed.stems[1]) {
            lane.nodes.push((u, g));
        }
    }
    plan.requires_stems = true;
    plan.stem_mix = Some(mix);
}

#[test]
fn extend_only_an_unbroken_rest_and_close_before_the_pickup() {
    use mixless_protocol::{Cue, CueKind, PhraseBoundary, SectionLabel as S};
    let mut a = crate::stem_regressions::with_stems(crate::tests::track(
        1,
        120.,
        "8B",
        S::Outro,
        32,
        0.1,
        0.15,
    ));
    let mut b = crate::stem_regressions::with_stems(crate::tests::track(
        2,
        145.,
        "8B",
        S::Intro,
        32,
        0.9,
        0.20,
    ));
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.;
            f.rms[0] = 0.;
        }
    }
    a.bars[15].vocal_presence = 0.8;
    for bar in &mut b.bars {
        bar.chroma = [1. / 12.; 12];
    }
    a.phrase_boundaries = vec![PhraseBoundary {
        time_sec: 36.,
        confidence: 0.9,
        novelty: 0.5,
    }];
    for f in &mut a.stems.as_mut().unwrap().frames {
        if (29.5..30.6).contains(&f.start_sec) {
            f.vocal_activity = 0.8;
            f.rms[0] = 0.12;
        }
        if (31.9..40.).contains(&f.start_sec) {
            f.rms[1] = 0.;
        }
    }
    let run = |a: &mixless_protocol::TrackAnalysis, cues: &[Cue], enabled| {
        let ctx = PlanContext {
            outgoing: a,
            incoming: &b,
            cues_out: cues,
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let mut p = super::handoff(&ctx, 0., Some(32.), true);
        align(
            &mut p,
            &ctx,
            &PlannerOptions {
                stem_playback: enabled,
                ..Default::default()
            },
        );
        p
    };
    let p = run(&a, &[], true);
    assert_eq!(p.outgoing_source.sample(1.), 36.);
    assert!(p.requires_stems);
    let mix = p.stem_mix.unwrap();
    assert_eq!(mix.outgoing[0].sample(0.99), 0.);
    assert_eq!(mix.outgoing[2].sample(1.), 1.);
    assert!(mix.incoming[0].sample(1.05) > mix.incoming[2].sample(1.05));
    assert!(run(&a, &[], false).stem_mix.is_none());
    assert!(run(
        &a,
        &[Cue {
            index: 0,
            kind: CueKind::Hot,
            frame: 100,
            user_set: true
        }],
        true
    )
    .stem_mix
    .is_none());
    a.stems.as_mut().unwrap().frames[679].vocal_activity = 0.8;
    assert!(run(&a, &[], true).stem_mix.is_none());
    a.stems.as_mut().unwrap().frames.remove(679);
    assert!(run(&a, &[], true).stem_mix.is_none());
}
