//! For a decaying break, align the *audible* response with the beginning
//! of the next build. B needs pre-roll under A, not a late fade after it.
use crate::{continuity, drops, energy, grid::Grid, musical::average_rms, vocals, PlanContext};
use mixless_protocol::{MixPlan, SectionLabel as S, TrackAnalysis};

fn quiet(t: &TrackAnalysis, lo: f32, hi: f32) -> bool {
    let Some(stems) = &t.stems else { return false };
    let i = stems.frames.partition_point(|f| f.end_sec <= lo);
    let j = stems.frames.partition_point(|f| f.start_sec < hi);
    let Some(frames) = stems.frames.get(i..j).filter(|f| !f.is_empty()) else {
        return false;
    };
    frames[0].start_sec <= lo + 0.001
        && frames.last().unwrap().end_sec >= hi - 0.001
        && frames
            .windows(2)
            .all(|f| f[1].start_sec <= f[0].end_sec + 0.001)
        && frames.iter().all(|f| f.vocal_activity < 0.26)
}

pub(super) struct Response {
    pub plan: MixPlan,
    pub exchange: f32,
    pub drums: f32,
}

// Only translate native clocks. Prepared tempos, pitch recovery and
// authored cue ranges must keep the exact source windows they fitted.
pub(super) fn response(p: &MixPlan, ctx: &PlanContext<'_>) -> Option<Response> {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    if p.summary.as_ref()?.length_bars != 2
        || ctx.cues_out.iter().chain(ctx.cues_in).any(|c| c.user_set)
        || p.incoming_varispeed
        || p.outgoing_offset.rate != 1.
        || p.incoming_offset_end.rate != 1.
        || p.outgoing_offset.pitch_semitones != 0.
        || p.incoming_offset_end.pitch_semitones != 0.
        || p.lanes.rate_a.nodes.iter().any(|&(_, r)| r != 1.)
    {
        return None;
    }
    let stop = p.t_out_a;
    let release = a.sections.windows(2).find(|s| {
        s[0].label == S::Break
            && (s[0].end_sec - stop).abs() < 0.08
            && s[1].label == S::Breakdown
            && (s[1].start_sec - stop).abs() < 0.08
    })?;
    let duration = p.clock.sample(2.);
    let early = average_rms(a, release[0].start_sec, p.t_in_a)?;
    let late = average_rms(a, stop - duration * 0.5, stop)?;
    if late > energy::reference(a)? * 0.25
        || late > early * 0.5
        || !crate::phrasing::exit_boundary(a, stop)
        || !continuity::cut_safe(a, stop, false)
    {
        return None;
    }
    let gb = Grid(b);
    let build = b
        .sections
        .iter()
        .position(|s| s.label == S::BuildUp && (s.start_sec - p.t_in_b).abs() < 0.08)?;
    let mut first = build;
    while first > 0
        && b.sections[first - 1].label == S::BuildUp
        && (b.sections[first - 1].end_sec - b.sections[first].start_sec).abs() < 0.08
    {
        first -= 1;
    }
    if first == build {
        return None;
    }
    let answer = b.sections[first].start_sec;
    // One beat of the incoming bar remains after revealing the response.
    let beat = 60. / gb.bpm(gb.beat(answer));
    let bar = gb.meter() * beat;
    let drums = bar / duration;
    let exchange = 1. / 3.;
    let start = stop - duration * exchange;
    let input = answer - (bar - beat);
    let end = start + duration;
    if !(0.36..=0.55).contains(&drums)
        || (stop - start - (answer - input)).abs() > beat * 0.25
        || start < p.t_in_a
        || end > release[1].end_sec
        || input < 0.
        || (first > 0 && input < b.sections[first - 1].start_sec)
        || input + duration > b.sections[first].end_sec
        || average_rms(a, stop, end)? > energy::reference(a)? * 0.25
        || !energy::authored_handoff_body(b, answer)
        || !drops::entry_allowed(b, input)
        || !vocals::safe_entry(b, input)
        || !vocals::safe_exit(a, end)
        || !quiet(a, start, end)
        || !quiet(b, input, input + duration)
        || [(a, start, end), (b, input, input + duration)]
            .iter()
            .any(|&(t, lo, hi)| drops::peaks(t).iter().any(|&(l, r)| l < hi && r > lo))
    {
        return None;
    }
    let mut plan = p.clone();
    for (curve, delta) in [
        (&mut plan.outgoing_source, start - p.t_in_a),
        (&mut plan.incoming_source, input - p.t_in_b),
    ] {
        for (_, sec) in &mut curve.nodes {
            *sec += delta;
        }
    }
    plan.t_in_a = start;
    plan.t_out_a = end;
    plan.t_in_b = input;
    plan.t_end_b = input + duration;
    Some(Response {
        plan,
        exchange,
        drums,
    })
}

impl Response {
    // Even when the original pair was harmonic, the earlier build may
    // clash. Keep pitched leads complementary and never double the kits.
    pub(super) fn route(&self, t: f32, parts: &mut [[f32; 4]; 2]) {
        let ramp = |x: f32| {
            let x = x.clamp(0., 1.);
            x * x * (3. - 2. * x)
        };
        let off = 1. - ramp((t - self.drums + 0.16) / 0.14);
        parts[0][1] = off;
        parts[0][3] = off;
        parts[1][1] = ramp((t - self.drums) / 0.28);
        parts[0][2] = 1. - ramp((t - self.exchange + 0.02) / 0.115);
        parts[1][2] = ramp((t - self.exchange + 0.17) / 0.54);
        parts[1][3] = ramp((t - self.drums + 0.15) / 0.5);
    }
}

#[test]
fn release_meets_the_first_build_on_native_clocks_without_two_kits() {
    use mixless_protocol::{Cue, CueKind, MixPlanSummary, Polyline, Section, StrategyId};
    let mut a = crate::stem_regressions::with_stems(crate::tests::track(
        1,
        120.,
        "8B",
        S::Break,
        32,
        0.7,
        0.3,
    ));
    let mut b = crate::stem_regressions::with_stems(crate::tests::track(
        2,
        135.,
        "10A",
        S::BuildUp,
        32,
        0.7,
        0.3,
    ));
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.;
            f.rms[0] = 0.;
        }
    }
    let section = |start_sec, end_sec, label| Section {
        start_sec,
        end_sec,
        label,
    };
    a.sections = vec![section(0., 32., S::Break), section(32., 64., S::Breakdown)];
    b.sections = vec![
        section(0., 16., S::Intro),
        section(16., 32., S::BuildUp),
        section(32., 48., S::BuildUp),
    ];
    for bar in &mut a.bars[15..18] {
        bar.rms = 0.045;
    }
    let line = |start| Polyline {
        nodes: vec![(0., start), (2., start + 4.)],
    };
    let p = MixPlan {
        t_in_a: 28.,
        t_out_a: 32.,
        t_in_b: 32.,
        t_end_b: 36.,
        clock: line(0.),
        outgoing_source: line(28.),
        incoming_source: line(32.),
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::FilterSweep,
            score: 0.5,
            used_fallback: false,
            length_bars: 2,
        }),
        ..Default::default()
    };
    let run = |a: &TrackAnalysis, b: &TrackAnalysis, cues: &[Cue]| {
        response(
            &p,
            &PlanContext {
                outgoing: a,
                incoming: b,
                cues_out: &[],
                cues_in: cues,
                offset_a: Default::default(),
                offset_b: Default::default(),
            },
        )
    };
    let r = run(&a, &b, &[]).expect("decaying break with a quiet pickup");
    let u = 2. * r.exchange;
    assert!((r.plan.outgoing_source.sample(u) - 32.).abs() < 0.001);
    assert!((r.plan.incoming_source.sample(u) - 16.).abs() < 0.001);
    assert_eq!(r.plan.clock, p.clock);
    for i in 0..=64 {
        let mut parts = [[1.; 4]; 2];
        r.route(i as f32 / 64., &mut parts);
        assert_eq!(parts[0][1] * parts[1][1], 0.);
    }
    assert!(run(
        &a,
        &b,
        &[Cue {
            index: 1,
            kind: CueKind::In,
            user_set: true,
            frame: 123
        }]
    )
    .is_none());
    b.stems.as_mut().unwrap().frames[300].vocal_activity = 0.8;
    assert!(run(&a, &b, &[]).is_none());
    b.stems.as_mut().unwrap().frames[300].vocal_activity = 0.;
    a.bars[15].rms = 0.3;
    assert!(run(&a, &b, &[]).is_none());
}
