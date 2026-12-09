//! Short, unsynchronized handoff for late AUTO activation and very short songs.
use crate::PlanContext;
use mixless_protocol::*;

pub fn short_handoff(ctx: &PlanContext<'_>, earliest: f32) -> MixPlan {
    let mut plan = handoff(ctx, earliest, None);
    plan.source_sample_rates = [ctx.outgoing.sample_rate, ctx.incoming.sample_rate];
    plan
}

/// Musical Quick Mix Out: when the user wants to leave the current track early,
/// snap to the nearest upcoming bar after `now_sec + 0.5` and build a clean
/// 4-bar (or 2-bar) beat-matched blend when tempi align, falling back cleanly
/// to a short phrase handoff instead of an abrupt mid-bar cut.
pub fn quick_mix_out(
    ctx: &PlanContext<'_>,
    now_sec: f32,
    options: &crate::PlannerOptions,
) -> MixPlan {
    let earliest = (now_sec + 0.5).max(0.0);
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let (ga, gb) = (crate::grid::Grid(a), crate::grid::Grid(b));
    let start_beat = ga.ceil_bar(earliest);
    let start_sec = ga.sec(start_beat);
    if start_sec < a.duration_sec - 1.0 && ga.meter() == gb.meter() {
        for bars in [4u16, 2u16] {
            let out_beat = start_beat + bars as f32 * ga.meter();
            let out_sec = ga.sec(out_beat);
            if out_sec > a.duration_sec - 0.1 {
                continue;
            }
            let bpm_a = ga.bpm(start_beat) * ctx.offset_a.rate;
            let in_beat = crate::phrasing::points(b, ctx.cues_in, false, 0.0)
                .into_iter()
                .find(|&beat| {
                    let sec = gb.sec(beat);
                    crate::drops::entry_allowed(b, sec) && crate::vocals::safe_entry(b, sec)
                })
                .unwrap_or(0.0);
            let bpm_b = gb.bpm(in_beat) * ctx.offset_b.rate;
            let ratio = bpm_a / bpm_b.max(20.0);
            let factor = crate::grid::tempo_factor(ratio);
            if (ratio * factor - 1.0).abs() > 0.08 {
                continue;
            }
            let b_end_beat = in_beat + bars as f32 * ga.meter() * factor;
            let b_end = gb.sec(b_end_beat);
            if b_end > b.duration_sec - 0.5 {
                continue;
            }
            // Anchor an explicit OUT cue right after `now_sec` so the smooth
            // planner builds a beat-locked 4- or 2-bar blend starting on `start_sec`.
            let quick_cues_out = [Cue {
                index: 0,
                frame: (out_sec * a.sample_rate as f32).round().max(0.0) as u64,
                kind: CueKind::Out,
                user_set: true,
            }];
            let quick_ctx = PlanContext {
                cues_out: &quick_cues_out,
                ..*ctx
            };
            let quick_opts = crate::PlannerOptions {
                earliest_outgoing_sec: start_sec.max(0.0),
                outgoing_entry_sec: 0.0,
                strategy: None,
                ..options.clone()
            };
            let plan = crate::Planner::with_options(quick_opts).plan_next(&quick_ctx);
            if plan.failure_reason.is_none()
                && plan.t_in_a >= earliest - 0.1
                && plan.t_out_a <= out_sec + 0.5
            {
                return plan;
            }
        }
    }
    // Tempo-incompatible or gridless fallback: execute an immediate short phrase
    // handoff finishing within ~4 seconds rather than waiting to the track's EOF.
    let target_out = (earliest + 4.0 * ctx.offset_a.rate).min(a.duration_sec - 0.1);
    let quick_cues_out = [Cue {
        index: 0,
        frame: (target_out * a.sample_rate as f32).round().max(0.0) as u64,
        kind: CueKind::Out,
        user_set: true,
    }];
    let mut plan = handoff(
        &PlanContext {
            cues_out: &quick_cues_out,
            ..*ctx
        },
        earliest,
        Some(target_out),
    );
    if plan.failure_reason.is_some() {
        plan = handoff(ctx, earliest, None);
    }
    plan.source_sample_rates = [ctx.outgoing.sample_rate, ctx.incoming.sample_rate];
    plan
}

/// Search complete internal phrase releases before falling back to the file's
/// ending. These are real handoffs, not permission to shorten an owed peak.
pub(crate) fn phrase_handoff(
    ctx: &PlanContext<'_>,
    options: &crate::PlannerOptions,
) -> Option<MixPlan> {
    if options.strategy.is_some()
        || crate::constraints::user_range(ctx.cues_out, ctx.outgoing.sample_rate).is_some()
    {
        return None;
    }
    let a = ctx.outgoing;
    let grid = crate::grid::Grid(a);
    let audible_end = a
        .sections
        .iter()
        .rev()
        .find(|s| s.label != SectionLabel::Silence)
        .map_or(a.duration_sec, |s| s.end_sec);
    crate::phrasing::points(a, ctx.cues_out, true, options.earliest_outgoing_sec)
        .into_iter()
        .map(|beat| grid.sec(beat))
        .filter(|out| {
            *out < audible_end - 0.05
                && (crate::phrasing::exit_boundary(a, *out)
                    || crate::phrasing::vocal_release(a, *out))
                // This new opportunity comes from the rhythm layer. A vocal
                // rest alone cannot also certify the continuing melody.
                && (!crate::recovery::relative(a, *out) || crate::phrasing::exit_boundary(a, *out))
                && crate::vocals::safe_exit(a, *out)
                && crate::continuity::voice_released(a, *out)
                && crate::continuity::cut_safe(a, *out, false)
                && mixless_protocol::drop_suspension(a, *out).is_none()
                && !crate::drops::next_peak_start(a, *out)
                    .is_some_and(|start| (start - *out).abs() < 0.08)
                && !a.sections.iter().any(|s| {
                    s.label == SectionLabel::BuildUp
                        && *out > s.start_sec + 0.08
                        && *out <= s.end_sec + 0.08
                })
                && crate::drops::allows(a, *out, *out, options.outgoing_entry_sec, true)
        })
        .filter_map(|out| {
            let mut plan = handoff(ctx, options.earliest_outgoing_sec, Some(out));
            if plan.failure_reason.is_some() || (plan.t_out_a - out).abs() > 0.05 {
                return None;
            }
            if crate::constraints::user_range(ctx.cues_in, ctx.incoming.sample_rate).is_none()
                && (!crate::drops::entry_allowed(ctx.incoming, plan.t_in_b)
                    || crate::continuity::silent(ctx.incoming, plan.t_in_b, 0.5))
            {
                return None;
            }
            if !options.harmonic_key_shift
                && plan.incoming_offset_end.pitch_semitones != ctx.offset_b.pitch_semitones
            {
                return None;
            }
            plan.source_sample_rates = [a.sample_rate, ctx.incoming.sample_rate];
            let merit = 0.25 + crate::energy::entry_score(a, ctx.incoming, out, plan.t_in_b)
                - crate::foreground::uncertainty(&plan, ctx)
                - crate::drops::penalty(a, out, options.outgoing_entry_sec)
                - crate::drops::brief(a, out, options.outgoing_entry_sec);
            let summary = plan.summary.as_mut()?;
            summary.score = merit;
            summary.used_fallback = false;
            Some(plan)
        })
        .max_by(|a, b| {
            a.summary
                .as_ref()
                .unwrap()
                .score
                .total_cmp(&b.summary.as_ref().unwrap().score)
        })
}

pub(crate) fn terminal_cut(plan: &MixPlan, track: &TrackAnalysis) -> bool {
    let end = track
        .sections
        .iter()
        .rev()
        .find(|s| s.label != SectionLabel::Silence)
        .map_or(track.duration_sec, |s| s.end_sec);
    plan.summary.as_ref().is_some_and(|s| s.length_bars <= 1) && plan.t_out_a >= end - 0.05
}

fn handoff(ctx: &PlanContext<'_>, earliest: f32, internal_exit: Option<f32>) -> MixPlan {
    let fail = || MixPlan {
        failure_reason: Some("No transition fits the remaining audio and mix cues".into()),
        ..Default::default()
    };
    if !earliest.is_finite() {
        return fail();
    }
    let (a, b) = (ctx.outgoing, ctx.incoming);
    if [
        a.duration_sec,
        b.duration_sec,
        ctx.offset_a.rate,
        ctx.offset_b.rate,
    ]
    .iter()
    .any(|v| !v.is_finite() || *v <= 0.)
    {
        return fail();
    }
    let mut input = crate::constraints::user_range(ctx.cues_in, b.sample_rate)
        .map(|(start, _)| start)
        .unwrap_or_else(|| {
            b.sections
                .iter()
                .find(|s| s.label != SectionLabel::Silence)
                .map_or(0., |s| s.start_sec)
        })
        .max(0.);
    let explicit_out = crate::constraints::user_range(ctx.cues_out, a.sample_rate);
    let audible_end = a
        .sections
        .iter()
        .rev()
        .find(|s| s.label != SectionLabel::Silence)
        .map_or(a.duration_sec, |s| s.end_sec);
    let mut out = explicit_out.map_or(internal_exit.unwrap_or(audible_end), |(_, end)| end);
    let released = crate::vocals::safe_exit(a, out)
        && (explicit_out.is_some() || crate::continuity::voice_released(a, out));
    // Some recordings sing right through the final phrase. When no internal
    // exit fits, finish the source itself; do not skip the next track or invent
    // an earlier vocal cut. An explicit OUT still has its original authority.
    let terminal = explicit_out.is_none()
        && (!released
            || !(crate::phrasing::exit_boundary(a, out)
                || internal_exit.is_some() && crate::phrasing::vocal_release(a, out)));
    if terminal {
        // Avoid sitting through a silent/dead-air tail if the outgoing voice
        // already released cleanly before `audible_end`.
        let clean_audible = audible_end < a.duration_sec - 4.0
            && audible_end > earliest + 0.5
            && crate::vocals::safe_exit(a, audible_end)
            && crate::continuity::voice_released(a, audible_end);
        out = if clean_audible {
            audible_end
        } else {
            a.duration_sec
        };
    } else if !released {
        return fail();
    }
    if crate::constraints::user_range(ctx.cues_in, b.sample_rate).is_none() {
        let g = crate::grid::Grid(b);
        let mut entries: Vec<_> = crate::phrasing::points(b, ctx.cues_in, false, 0.)
            .into_iter()
            .map(|beat| g.sec(beat))
            .collect();
        entries.push(input);
        let usable: Vec<f32> = entries
            .into_iter()
            .filter(|sec| {
                crate::vocals::safe_entry(b, *sec)
                    && crate::energy::handoff_supported(a, b, out, *sec)
            })
            .collect();
        // Even the emergency handoff starts B outside a peak with its main
        // peak ahead, and does not answer a sung ending with a sung entry.
        let sung = |t: &TrackAnalysis, from: f32, to: f32| {
            (0..=8).any(|i| {
                crate::continuity::voice_active(t, from + (to - from) * i as f32 / 8.) > 0.35
            })
        };
        let sung_end = sung(a, out - 2., out - 0.1);
        let preferred = |sec: &f32| {
            crate::drops::entry_allowed(b, *sec)
                && !(sung_end && sung(b, *sec + 0.02, *sec + 1.))
                && !crate::continuity::silent(b, *sec, 0.5)
        };
        let pool: Vec<f32> = if usable.iter().any(preferred) {
            usable.into_iter().filter(preferred).collect()
        } else {
            usable
        };
        let Some(safe) = pool.into_iter().max_by(|left, right| {
            // A full-track handoff has no opportunity to restore a missing
            // vocal prefix with a later stem reveal. Prefer a released entry
            // over an ambiguous rest whenever one is available. Ambiguity is
            // not a veto when all usable entries have it.
            crate::vocals::continuation(b, *right)
                .cost()
                .total_cmp(&crate::vocals::continuation(b, *left).cost())
                .then_with(|| {
                    crate::energy::entry_score(a, b, out, *left)
                        .total_cmp(&crate::energy::entry_score(a, b, out, *right))
                })
                .then_with(|| right.total_cmp(left))
        }) else {
            return fail();
        };
        input = safe;
    }
    if !crate::vocals::safe_entry(b, input) {
        return fail();
    }
    let seconds = ((out - earliest.max(0.)) / ctx.offset_a.rate)
        .min((b.duration_sec - input) / ctx.offset_b.rate * 0.5)
        .min(4.);
    // Two unsynchronized kits must not run together: unless the sounding
    // tempi already agree, B launches for only the last outgoing beat while
    // A's filter closes over the whole handoff.
    let ga = crate::grid::Grid(a);
    let gb = crate::grid::Grid(b);
    let bpm_a = ga.bpm(ga.beat(out)) * ctx.offset_a.rate;
    let ratio = bpm_a / (gb.bpm(gb.beat(input)) * ctx.offset_b.rate);
    let locked = [1., 2., 0.5].iter().any(|f| (ratio / f - 1.).abs() <= 0.02);
    let lead = if locked {
        0.
    } else {
        (1. - 60. / bpm_a / seconds.max(0.01)).max(0.)
    };
    let start = out - seconds * ctx.offset_a.rate;
    if seconds < 0.01
        || out > a.duration_sec
        || input >= b.duration_sec
        || !crate::constraints::covers_user_range(start, out, ctx.cues_out, a.sample_rate)
        || !crate::constraints::covers_user_range(
            input,
            input + seconds * ctx.offset_b.rate,
            ctx.cues_in,
            b.sample_rate,
        )
    {
        return fail();
    }
    let line = |nodes: &[(f32, f32)]| Polyline {
        nodes: nodes.to_vec(),
    };
    let zero = Polyline::constant(0.);
    let eq = EqLane {
        low: zero.clone(),
        mid: zero.clone(),
        high: zero.clone(),
    };
    let filter = FilterLane {
        lp_hz: Polyline::constant(20000.),
        hp_hz: Polyline::constant(20.),
    };
    let mut plan = MixPlan {
        stages: vec![MixStage {
            start_bar: 0.,
            end_bar: 1.,
            label: "Filter handoff".into(),
        }],
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::FallbackSwapFilter,
            score: 0.25,
            used_fallback: true,
            length_bars: 1,
        }),
        outgoing_offset: ctx.offset_a,
        incoming_offset_end: ctx.offset_b,
        t_in_a: start,
        t_out_a: start + seconds * ctx.offset_a.rate,
        t_in_b: input,
        t_end_b: input + (1. - lead) * seconds * ctx.offset_b.rate,
        incoming_start_bar: lead,
        incoming_source: line(&[
            (lead, input),
            (1., input + (1. - lead) * seconds * ctx.offset_b.rate),
        ]),
        clock: line(&[(0., 0.), (1., seconds)]),
        master_bpm: Polyline::constant((a.tempo.global_bpm * ctx.offset_a.rate).clamp(20., 400.)),
        transition_mode: Some(TransitionMode::PhraseBridge),
        lanes: AutomationLanes {
            xfader: if lead > 0. {
                line(&[(0., -1.), (lead, -1.), ((1. + lead) * 0.5, 0.), (1., 1.)])
            } else {
                line(&[
                    (0., -1.),
                    (0.25, -0.6875),
                    (0.5, 0.),
                    (0.75, 0.6875),
                    (1., 1.),
                ])
            },
            gain_a: zero.clone(),
            gain_b: zero.clone(),
            eq_a: eq.clone(),
            eq_b: eq,
            filter_a: FilterLane {
                lp_hz: line(&[(0., 20000.), (0.65, 14000.), (1., 2000.)]),
                ..filter.clone()
            },
            filter_b: filter,
            fx_send_a: zero.clone(),
            fx_send_b: zero,
            rate_a: Polyline::constant(ctx.offset_a.rate),
            rate_b: Polyline::constant(ctx.offset_b.rate),
            pitch_a: Polyline::constant(ctx.offset_a.pitch_semitones),
            pitch_b: Polyline::constant(ctx.offset_b.pitch_semitones),
            ..Default::default()
        },
        ..Default::default()
    };
    let (key, shift, reliable) = crate::score::overlap_key_match(
        a,
        b,
        (start, out),
        (input, plan.t_end_b),
        ctx.offset_a.pitch_semitones,
        ctx.offset_b.pitch_semitones,
    )
    .unwrap_or_else(|| {
        crate::score::window_key_match(
            a,
            b,
            out,
            input,
            ctx.offset_a.pitch_semitones,
            ctx.offset_b.pitch_semitones,
        )
    });
    let harmonic = reliable && key > 0.;
    let tonal = !crate::musical::percussion_only(a, start, out)
        && !crate::musical::percussion_only(b, input, plan.t_end_b);
    if harmonic && tonal {
        plan.lanes.pitch_b = Polyline::constant(ctx.offset_b.pitch_semitones + shift);
        plan.incoming_offset_end.pitch_semitones += shift;
    }
    if terminal
        || (tonal && !harmonic)
        || crate::vocals::last_end(a, start, out).is_some()
        || (explicit_out.is_none()
            && crate::drops::peaks(a)
                .iter()
                .any(|&(lo, hi)| start < hi - 0.05 && out > lo + 0.05))
    {
        if !terminal && !crate::drops::allows(a, out, out, 0., true) {
            return fail();
        }
        // There is no recovery tail to blend. Hold the completed drop to its
        // last downbeat, then launch B; the emergency path cannot bypass it.
        let beat =
            (60. / b.tempo.global_bpm.max(30.)).min((b.duration_sec - input) / ctx.offset_b.rate);
        let incoming_drop = crate::drops::peaks(b)
            .iter()
            .any(|p| (p.0 - input).abs() < 0.08);
        // Non-drop phrase cuts use a smooth 140 ms equal-power release to
        // soften the spectral seam; raw drop hits and terminal ends stay tight.
        let fade_sec = if !terminal && !incoming_drop {
            0.14
        } else {
            0.04
        };
        let fade = (fade_sec / seconds).min(0.25);
        plan.incoming_start_bar = 1.;
        plan.handoff_bar = Some(1.);
        plan.clock = line(&[(0., 0.), (1., seconds), (1.25, seconds + beat)]);
        plan.outgoing_source = line(&[(0., start), (1., out)]);
        plan.incoming_source = line(&[(1., input), (1.25, input + beat * ctx.offset_b.rate)]);
        plan.t_end_b = input + beat * ctx.offset_b.rate;
        plan.lanes.xfader = line(&[(0., -1.), (1. - fade, -1.), (1., 1.)]);
        plan.lanes.gain_a = line(&[(0., 0.), (1. - fade, 0.), (1., -96.)]);
        plan.lanes.filter_a.lp_hz = Polyline::constant(20000.);
        plan.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
        // No overlap needs a pitch change. Preserve the incoming user's key.
        plan.lanes.pitch_b = Polyline::constant(ctx.offset_b.pitch_semitones);
        plan.incoming_offset_end.pitch_semitones = ctx.offset_b.pitch_semitones;
        plan.stages[0].label = if terminal {
            "Complete track"
        } else {
            "Complete phrase"
        }
        .into();
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_complete_sung_release_can_handoff_inside_a_section_but_a_word_gap_cannot() {
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            SectionLabel::Verse,
            64,
            0.8,
            0.2,
        ));
        let b = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
        for f in &mut a.stems.as_mut().unwrap().frames {
            f.vocal_activity = if f.start_sec < 63.6 { 1. } else { 0. };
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
        assert!(!crate::phrasing::exit_boundary(&a, 64.));
        let p = phrase_handoff(&context(&a, &b), &Default::default())
            .expect("complete internal phrase");
        assert!(p.t_out_a < a.duration_sec - 8.);
        assert!(!p.summary.unwrap().used_fallback);
        for f in &mut a.stems.as_mut().unwrap().frames {
            if f.start_sec >= 64.4 {
                f.vocal_activity = 1.;
            }
        }
        assert!(phrase_handoff(&context(&a, &b), &Default::default()).is_none());
    }

    #[test]
    fn unreleased_final_vocal_waits_for_source_end_without_ignoring_manual_out() {
        let mut a = crate::tests::track(1, 150., "8A", SectionLabel::Verse, 32, 0.8, 0.9);
        for bar in &mut a.bars {
            bar.vocal_presence = 0.9;
            bar.vocal_confidence = Some(0.9);
        }
        let b = crate::tests::track(2, 97., "3B", SectionLabel::Intro, 32, 0.8, 0.1);
        let mut ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let p = short_handoff(&ctx, 20.);
        assert!(p.failure_reason.is_none(), "{:?}", p.failure_reason);
        assert_eq!(p.t_out_a, a.duration_sec);
        assert_eq!(p.incoming_start_bar, 1.);
        assert_eq!(p.lanes.fx_send_a.sample(0.9), 0.);
        assert_eq!(p.lanes.filter_a.lp_hz.sample(0.9), 20000.);
        let cues = vec![Cue {
            index: 7,
            frame: (25. * a.sample_rate as f32) as u64,
            kind: CueKind::Out,
            user_set: true,
        }];
        ctx.cues_out = &cues;
        assert!(short_handoff(&ctx, 20.).failure_reason.is_some());
    }

    #[test]
    fn quick_mix_out_exits_promptly_on_the_next_bars_instead_of_waiting_for_outro() {
        let a = crate::tests::track(1, 124., "8A", SectionLabel::Verse, 64, 0.8, 0.2);
        let b = crate::tests::track(2, 126., "8A", SectionLabel::Intro, 64, 0.8, 0.2);
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let plan = quick_mix_out(&ctx, 20.0, &crate::PlannerOptions::default());
        assert!(plan.failure_reason.is_none(), "{:?}", plan.failure_reason);
        assert!(
            plan.t_in_a >= 20.0 && plan.t_out_a <= 36.0,
            "quick mix out should complete near now_sec=20s, got {}..{}",
            plan.t_in_a,
            plan.t_out_a
        );
    }
}
