//! Source-clock preparation before the incoming deck becomes audible.
use super::*;

/// Fast necessary condition for `candidate(...)` to return `Some`, used by
/// `smooth::search` to know whether pruning a `direct` plan could ever open
/// a fallback prepared plan.
pub(super) fn could_apply(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    out: f32,
    input: f32,
    mode: TransitionMode,
    length: u16,
) -> bool {
    if mode != TransitionMode::BeatBlend || options.strategy.is_some() || length < 4 {
        return false;
    }
    let ga = Grid(ctx.outgoing);
    let gb = Grid(ctx.incoming);
    let join = out - length as f32 * ga.meter();
    let a_bpm = ga.bpm(join) * ctx.offset_a.rate;
    let b_bpm = gb.bpm(input) * ctx.offset_b.rate;
    let ratio = a_bpm / b_bpm;
    let factor = crate::grid::tempo_factor(ratio);
    (ratio * factor - 1.).abs() > 0.08
}

pub(super) fn candidate(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    out: f32,
    input: f32,
    mode: TransitionMode,
    length: u16,
    minimum_score: f32,
) -> Option<MixPlan> {
    if mode != TransitionMode::BeatBlend || options.strategy.is_some() || length < 4 {
        return None;
    }
    let ga = Grid(ctx.outgoing);
    let gb = Grid(ctx.incoming);
    let join = out - length as f32 * ga.meter();
    let a_bpm = ga.bpm(join) * ctx.offset_a.rate;
    let b_bpm = gb.bpm(input) * ctx.offset_b.rate;
    let ratio = a_bpm / b_bpm;
    let factor = crate::grid::tempo_factor(ratio);
    if (ratio * factor - 1.).abs() <= 0.08 {
        return None;
    }
    // Intersect both decks' absolute stretch budgets with the movement left
    // from A's carried rate. The geometric mean alone can exceed A's budget
    // even when a shared clock is feasible (e.g. A already sped up by 5%).
    let native_a = ga.bpm(join);
    let native_b = gb.bpm(input) / factor;
    let interval = |budget: f32| {
        let lo = 1. - budget + 0.0001;
        let hi = 1. + budget - 0.0001;
        (
            (native_a * lo)
                .max(native_b * lo)
                .max(a_bpm * lo)
                .max(b_bpm / factor * lo),
            (native_a * hi)
                .min(native_b * hi)
                .min(a_bpm * hi)
                .min(b_bpm / factor * hi),
        )
    };
    let (mut low, mut high) = interval(0.08);
    if low > high
        && options.stem_playback
        && ctx.outgoing.stems.is_some()
        && ctx.incoming.stems.is_some()
    {
        // Separated parts can reveal the prepared clock without introducing
        // the complete dense arrangement at once. Use the engine's existing
        // 12% movement budget only when the ordinary 8% intersection is empty.
        (low, high) = interval(0.12);
    }
    if low > high {
        return miss!();
    }
    // Use the least audible movement needed to reach a shared clock; the
    // next pair and solo recovery can decide when to return towards native.
    let target = a_bpm.clamp(low, high);
    let rate = target / native_a;
    // Share the correction within the selected stretch budget.
    // Absolute limits also prevent accumulated offsets drifting indefinitely.
    if !(0.88..=1.12).contains(&rate)
        || !(0.88..=1.12).contains(&(target * factor / gb.bpm(input)))
        || !(0.88..=1.12).contains(&(rate / ctx.offset_a.rate))
    {
        return miss!();
    }
    let change = (rate / ctx.offset_a.rate).ln().abs();
    let Some(needed) =
        crate::tempo_masking::needed_prep_bars(ctx.outgoing, join, ctx.offset_a.rate, rate)
    else {
        return miss!();
    };
    // Start at an evidenced phrase where possible, rather than an arbitrary bar.
    let begin = if ctx.outgoing.phrase_boundaries.is_empty() {
        join - needed * ga.meter()
    } else {
        ctx.outgoing
            .phrase_boundaries
            .iter()
            .filter(|p| p.confidence >= 0.5)
            .map(|p| ga.beat(p.time_sec))
            .filter(|beat| *beat <= join - needed * ga.meter())
            .max_by(f32::total_cmp)?
    };
    let bars = (join - begin) / ga.meter();
    let start = ga.sec(begin);
    if begin < 0.
        || (bars - bars.round()).abs() > 0.01
        || bars + length as f32 > 128.
        || start
            < options
                .earliest_outgoing_sec
                .max(options.outgoing_entry_sec)
        || !grid_reliable(ctx.outgoing, start, ga.sec(join))
    {
        return miss!();
    }
    let prep_bars = bars.round();
    let prepared = PlanContext {
        outgoing: ctx.outgoing,
        incoming: ctx.incoming,
        cues_out: ctx.cues_out,
        cues_in: ctx.cues_in,
        offset_a: mixless_protocol::PerformanceOffset {
            rate,
            ..ctx.offset_a
        },
        offset_b: mixless_protocol::PerformanceOffset {
            rate: target * factor / gb.bpm(input),
            ..ctx.offset_b
        },
    };
    let held = PlannerOptions {
        strategy: Some(S::EnergyHold),
        ..options.clone()
    };
    let direct_floor = if minimum_score.is_finite() {
        (minimum_score + change * 0.1) - 1e-5
    } else {
        minimum_score
    };
    let mut plan = super::candidate::direct(
        &prepared,
        &held,
        out,
        input,
        mode,
        length,
        direct_floor,
        false,
    )?;
    if (rate - 1.).abs().max((prepared.offset_b.rate - 1.).abs()) > 0.08 && !plan.requires_stems {
        return miss!();
    }
    // Preparation earns no duration reward. The original overlap was scored.
    plan.summary.as_mut()?.score -= change * 0.1;
    if plan.summary.as_ref()?.score <= minimum_score {
        return miss!();
    }
    // Integrate the solo lead-in only for an overlap that survived fitting.
    // The overlap uses its destination rates, never the approach curves.
    let prep = build_prep(ctx, begin, prep_bars, rate)?;
    prepend_curves(ctx, &mut plan, prep, start, prep_bars)?;
    Some(plan)
}

fn shift(line: &mut Polyline, bars: f32, hold: bool) {
    let initial = line.sample(0.);
    for (u, _) in &mut line.nodes {
        *u += bars;
    }
    if hold && !line.nodes.is_empty() {
        line.nodes.insert(0, (0., initial));
    }
}

struct PrepCurves {
    clock: Vec<(f32, f32)>,
    source: Vec<(f32, f32)>,
    rates: Vec<(f32, f32)>,
    master: Vec<(f32, f32)>,
    wall: f32,
}

fn build_prep(ctx: &PlanContext<'_>, begin: f32, bars: f32, target: f32) -> Option<PrepCurves> {
    let ga = Grid(ctx.outgoing);
    let steps = bars as usize * 64;
    let mut clock = Vec::with_capacity(steps + 1);
    let mut source = Vec::with_capacity(steps + 1);
    let mut rates = Vec::with_capacity(steps + 1);
    let mut master = Vec::with_capacity(steps + 1);
    clock.push((0., 0.));
    source.push((0., ga.sec(begin)));
    rates.push((0., ctx.offset_a.rate));
    master.push((0., ga.bpm(begin) * ctx.offset_a.rate));
    let mut wall = 0.;
    let mut prev_sec = ga.sec(begin);
    let mut prev_rate = ctx.offset_a.rate;
    let mut prev_bpm = ga.bpm(begin) * prev_rate;
    let curve =
        crate::tempo_masking::prep_curve(ctx.outgoing, begin, bars, ctx.offset_a.rate, target)?;
    let log_delta = (target / ctx.offset_a.rate).ln();
    let mut lim_hint = 0usize;
    for j in 1..=steps {
        let u = j as f32 / 64.;
        let beat = begin + u * ga.meter();
        let sec = ga.sec(beat);
        let rate = ctx.offset_a.rate * (log_delta * curve.progress_at(j)).exp();
        let dt = 2. * (sec - prev_sec) / (rate + prev_rate);
        let bpm = ga.bpm(beat) * rate;
        let limit = curve.limit_at(&mut lim_hint, sec);
        if dt <= 0. || (bpm / prev_bpm).ln().abs() / dt > limit * 1.06 {
            return miss!();
        }
        wall += dt;
        clock.push((u, wall));
        source.push((u, sec));
        rates.push((u, rate));
        master.push((u, bpm));
        prev_sec = sec;
        prev_rate = rate;
        prev_bpm = bpm;
    }
    Some(PrepCurves {
        clock,
        source,
        rates,
        master,
        wall,
    })
}

fn prepend_curves(
    ctx: &PlanContext<'_>,
    p: &mut MixPlan,
    prep: PrepCurves,
    start: f32,
    bars: f32,
) -> Option<()> {
    let PrepCurves {
        clock,
        source,
        rates,
        master,
        wall,
    } = prep;
    let l = &mut p.lanes;
    for line in [
        &mut l.xfader,
        &mut l.gain_a,
        &mut l.gain_b,
        &mut l.eq_a.low,
        &mut l.eq_a.mid,
        &mut l.eq_a.high,
        &mut l.eq_b.low,
        &mut l.eq_b.mid,
        &mut l.eq_b.high,
        &mut l.filter_a.hp_hz,
        &mut l.filter_a.lp_hz,
        &mut l.filter_b.hp_hz,
        &mut l.filter_b.lp_hz,
        &mut l.fx_send_a,
        &mut l.fx_send_b,
        &mut l.rate_b,
        &mut l.pitch_a,
        &mut l.pitch_b,
    ] {
        shift(line, bars, true);
    }
    for op in [&mut l.loop_a, &mut l.loop_b].into_iter().flatten() {
        op.on_bar += bars;
        op.off_bar += bars;
    }
    for op in [&mut l.scratch_a, &mut l.scratch_b].into_iter().flatten() {
        op.on_bar += bars;
        op.peak_bar += bars;
        op.off_bar += bars;
    }
    for (line, mut prefix, delta) in [
        (&mut p.clock, clock, wall),
        (&mut p.outgoing_source, source, 0.),
        (&mut l.rate_a, rates, 0.),
        (&mut p.master_bpm, master, 0.),
    ] {
        prefix.pop();
        prefix.extend(line.nodes.iter().map(|(u, v)| (u + bars, v + delta)));
        line.nodes = prefix;
    }
    shift(&mut p.incoming_source, bars, false);
    if let Some(stems) = &mut p.stem_mix {
        for line in stems.outgoing.iter_mut().chain(&mut stems.incoming) {
            shift(line, bars, true);
        }
    }
    if let Some(stems) = &mut p.six_stem_mix {
        for line in stems.outgoing.iter_mut().chain(&mut stems.incoming) {
            shift(line, bars, true);
        }
    }
    for stage in &mut p.stages {
        stage.start_bar += bars;
        stage.end_bar += bars;
    }
    p.stages.insert(
        0,
        mixless_protocol::MixStage {
            start_bar: 0.,
            end_bar: bars,
            label: "Prepare shared tempo".into(),
        },
    );
    p.incoming_start_bar += bars;
    p.handoff_bar = p.handoff_bar.map(|u| u + bars);
    p.summary.as_mut()?.length_bars += bars as u16;
    p.t_in_a = start;
    p.outgoing_offset = ctx.offset_a;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel as L;

    #[test]
    fn six_lead_in_holds_the_first_levels_until_the_prepared_downbeat() {
        let a = crate::tests::track(1, 120., "8A", L::Outro, 64, 0.9, 0.2);
        let b = crate::tests::track(2, 132., "8A", L::Intro, 64, 0.9, 0.2);
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_in: &[],
            cues_out: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let mut mix = crate::six::unity();
        for (j, line) in mix.outgoing.iter_mut().chain(&mut mix.incoming).enumerate() {
            let level = j as f32 / 12.;
            line.nodes = vec![(0., level), (1., 1. - level)];
        }
        let mut plan = MixPlan {
            six_stem_mix: Some(Box::new(mix.clone())),
            requires_stems: true,
            summary: Some(mixless_protocol::MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: S::EnergyHold,
                score: 0.7,
                used_fallback: false,
                length_bars: 8,
            }),
            ..Default::default()
        };
        let prep = build_prep(&ctx, 16., 4., 1.002).unwrap();
        prepend_curves(&ctx, &mut plan, prep, 8., 4.).unwrap();
        assert!(plan.stem_mix.is_none());
        assert_eq!(plan.incoming_start_bar, 4.);
        let after = plan.six_stem_mix.unwrap();
        for (old, shifted) in mix
            .outgoing
            .iter()
            .chain(&mix.incoming)
            .zip(after.outgoing.iter().chain(&after.incoming))
        {
            assert_eq!(shifted.sample(3.5), old.sample(0.));
            assert_eq!(shifted.sample(4.25), old.sample(0.25));
            assert_eq!(shifted.sample(5.), old.sample(1.));
        }
    }

    #[test]
    fn carried_tempo_uses_the_feasible_intersection_instead_of_an_invalid_midpoint() {
        let mut a = crate::tests::track(1, 152., "8A", L::Outro, 96, 0.9, 0.2);
        let b = crate::tests::track(2, 174., "8A", L::Intro, 96, 0.9, 0.2);
        let edge = 64. * 240. / 152.;
        a.sections[0].end_sec = edge;
        a.sections.push(mixless_protocol::Section {
            start_sec: edge,
            end_sec: a.duration_sec,
            label: L::Outro,
        });
        for rate in [1., 1.04, 1.0526] {
            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: mixless_protocol::PerformanceOffset {
                    rate,
                    pitch_semitones: -1.,
                },
                offset_b: Default::default(),
            };
            let p = candidate(
                &ctx,
                &PlannerOptions {
                    harmonic_key_shift: true,
                    ..Default::default()
                },
                256.,
                0.,
                TransitionMode::BeatBlend,
                24,
                -1.,
            )
            .unwrap();
            let launch = p.incoming_start_bar;
            assert!(launch > 0. && p.summary.as_ref().unwrap().length_bars as f32 - launch >= 24.);
            let (ra, rb) = (p.lanes.rate_a.sample(launch), p.lanes.rate_b.sample(launch));
            assert!((0.92..=1.08).contains(&ra) && (0.92..=1.08).contains(&rb));
            assert!((ra * 152. - rb * 174.).abs() < 0.01);
            assert_eq!(p.lanes.rate_a.sample(0.), rate);
            assert_eq!(p.lanes.pitch_a.sample(0.), -1.);
        }
    }

    #[test]
    fn shared_preparation_finds_half_time_outside_the_single_deck_budget() {
        let mut a = crate::tests::track(1, 100., "8A", L::Outro, 96, 0.9, 0.2);
        let b = crate::tests::track(2, 182., "8A", L::Intro, 96, 0.9, 0.2);
        a.sections[0].end_sec = 153.6;
        a.sections.push(mixless_protocol::Section {
            start_sec: 153.6,
            end_sec: a.duration_sec,
            label: L::Outro,
        });
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let p = candidate(
            &ctx,
            &PlannerOptions::default(),
            256.,
            0.,
            TransitionMode::BeatBlend,
            16,
            -1.,
        )
        .unwrap();
        let u = p.incoming_start_bar;
        assert!(u > 0.);
        assert!(
            (p.lanes.rate_a.sample(u) * 100. * 2. - p.lanes.rate_b.sample(u) * 182.).abs() < 0.01
        );
        assert!(matches!(
            p.bar_map,
            BarMap::TwoToOne {
                outgoing_is_double: false
            }
        ));
    }

    #[test]
    fn preparation_preserves_entry_and_shares_stretch_without_consuming_incoming() {
        for scale in [0.8, 1., 1.2] {
            let mut a = crate::tests::track(1, 135. * scale, "8A", L::Outro, 96, 0.9, 0.2);
            // The tested internal exit has a measured arrangement edge;
            // tempo preparation alone cannot invent a phrase ending.
            let edge = 64. * 240. / (135. * scale);
            a.sections[0].end_sec = edge;
            a.sections.push(mixless_protocol::Section {
                start_sec: edge,
                end_sec: a.duration_sec,
                label: L::Outro,
            });
            let b = crate::tests::track(2, 150. * scale, "8A", L::Intro, 96, 0.9, 0.2);
            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            let p = candidate(
                &ctx,
                &PlannerOptions::default(),
                256.,
                0.,
                TransitionMode::BeatBlend,
                16,
                -1.,
            )
            .unwrap();
            let launch = p.incoming_start_bar;
            assert!(launch > 0.);
            assert_eq!(p.lanes.rate_a.sample(0.), 1.);
            assert!((p.lanes.rate_a.sample(launch) - 150. * 0.9201 / 135.).abs() < 0.001);
            assert!((p.incoming_offset_end.rate - 0.9201).abs() < 0.001);
            assert_eq!(p.incoming_source.nodes[0].0, launch);
            assert!((p.incoming_source.sample(launch) - p.t_in_b).abs() < 0.001);
            assert!(p.clock.nodes.windows(2).all(|w| w[1].1 > w[0].1));
            let late = PlannerOptions {
                earliest_outgoing_sec: p.t_in_a + 0.1,
                ..Default::default()
            };
            assert!(candidate(&ctx, &late, 256., 0., TransitionMode::BeatBlend, 16, -1.).is_none());
        }
    }

    #[test]
    fn preparation_respects_the_incoming_carried_rate_budget() {
        let a = crate::tests::track(1, 100., "8A", L::Outro, 96, 0.9, 0.2);
        let b = crate::tests::track(2, 182., "8A", L::Intro, 96, 0.9, 0.2);
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: mixless_protocol::PerformanceOffset {
                rate: 1.5,
                pitch_semitones: 0.,
            },
        };
        assert!(candidate(
            &ctx,
            &PlannerOptions::default(),
            256.,
            0.,
            TransitionMode::BeatBlend,
            16,
            -1.
        )
        .is_none());
    }

    #[test]
    fn weak_grid_and_extreme_tempo_cannot_borrow_preparation_permission() {
        let mut a = crate::tests::track(1, 135., "8A", L::Outro, 96, 0.9, 0.2);
        let b = crate::tests::track(2, 175., "8A", L::Intro, 96, 0.9, 0.2);
        let run = |a: &TrackAnalysis, b: &TrackAnalysis| {
            let ctx = PlanContext {
                outgoing: a,
                incoming: b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            candidate(
                &ctx,
                &PlannerOptions::default(),
                256.,
                0.,
                TransitionMode::BeatBlend,
                16,
                -1.,
            )
        };
        assert!(run(&a, &b).is_none());
        let b = crate::tests::track(2, 150., "8A", L::Intro, 96, 0.9, 0.2);
        a.tempo.beats.clear();
        assert!(run(&a, &b).is_none());
    }
}
