//! Short, unsynchronized handoff for late AUTO activation and very short songs.
mod tail;
use crate::PlanContext;
use mixless_protocol::*;

pub fn short_handoff(ctx: &PlanContext<'_>, earliest: f32) -> MixPlan {
    short_with_pitch(ctx, earliest, true)
}

pub(crate) fn short_with_pitch(ctx: &PlanContext<'_>, earliest: f32, allow_shift: bool) -> MixPlan {
    let mut plan = handoff(ctx, earliest, None, allow_shift);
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
        options.harmonic_key_shift,
    );
    if plan.failure_reason.is_some() {
        plan = handoff(ctx, earliest, None, options.harmonic_key_shift);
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
                && !crate::energy::resolves_into_climax(a, *out)
                && !a.sections.iter().any(|s| {
                    s.label == SectionLabel::BuildUp
                        && *out > s.start_sec + 0.08
                        && *out <= s.end_sec + 0.08
                })
                && crate::drops::allows(a, *out, *out, options.outgoing_entry_sec, true)
        })
        .filter_map(|out| {
            let mut plan = handoff(
                ctx,
                options.earliest_outgoing_sec,
                Some(out),
                options.harmonic_key_shift,
            );
            let anchor_out = if plan.outgoing_source.nodes.is_empty() {
                plan.t_out_a
            } else {
                plan.outgoing_source.sample(1.)
            };
            if plan.failure_reason.is_some() || (anchor_out - out).abs() > 0.05 {
                return None;
            }
            if crate::constraints::user_range(ctx.cues_in, ctx.incoming.sample_rate).is_none() {
                let first_body = ctx
                    .incoming
                    .sections
                    .iter()
                    .find(|s| s.label != SectionLabel::Silence)
                    .map_or(0., |s| s.start_sec);
                let span = if plan.t_in_b < first_body {
                    (first_body - plan.t_in_b + 0.15).max(0.15)
                } else {
                    0.15
                };
                if !crate::drops::entry_allowed(ctx.incoming, plan.t_in_b)
                    || crate::continuity::silent(ctx.incoming, plan.t_in_b, span)
                {
                    return None;
                }
            }
            tail::align(&mut plan, ctx, options);
            let out = if plan.outgoing_source.nodes.is_empty() {
                out
            } else {
                plan.outgoing_source.sample(1.)
            };
            plan.source_sample_rates = [a.sample_rate, ctx.incoming.sample_rate];
            let is_dry = plan
                .summary
                .as_ref()
                .is_some_and(|s| s.strategy == StrategyId::DryCut);
            let merit = (0.25 + crate::energy::entry_score(a, ctx.incoming, out, plan.t_in_b)
                - crate::foreground::uncertainty(&plan, ctx)
                - crate::drops::penalty(a, out, options.outgoing_entry_sec)
                - crate::drops::brief(a, out, options.outgoing_entry_sec)
                - crate::naturalness::discontinuity_cost(&plan, a, ctx.incoming)
                - if is_dry { 0.06 } else { 0. })
            .max(0.02);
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

fn handoff(
    ctx: &PlanContext<'_>,
    earliest: f32,
    internal_exit: Option<f32>,
    allow_shift: bool,
) -> MixPlan {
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
            let base = b
                .sections
                .iter()
                .find(|s| s.label != SectionLabel::Silence)
                .map_or(0., |s| s.start_sec);
            if crate::continuity::silent(b, base, 0.15) {
                b.stems
                    .as_ref()
                    .and_then(|s| {
                        s.frames
                            .iter()
                            .find(|f| f.start_sec >= base && f.rms.iter().sum::<f32>() >= 0.003)
                            .map(|f| f.start_sec)
                    })
                    .or_else(|| {
                        b.moments
                            .iter()
                            .find(|m| m.start_sec >= base && m.rms >= 0.003)
                            .map(|m| m.start_sec)
                    })
                    .or_else(|| b.tempo.downbeats.iter().copied().find(|&d| d > base))
                    .unwrap_or(base)
            } else {
                base
            }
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
        let first_body = b
            .sections
            .iter()
            .find(|s| s.label != SectionLabel::Silence)
            .map_or(0., |s| s.start_sec);
        let beat_b = (60. / g.bpm(g.beat(first_body)).max(30.)).max(0.2);
        let needs_anacrusis = first_body > 0.2
            && (!crate::vocals::safe_entry(b, first_body)
                || !crate::continuity::voice_cut_safe(b, first_body)
                || crate::vocals::continuation(b, first_body).cost() > 0.);
        let is_anacrusis = |sec: f32| {
            needs_anacrusis
                && sec >= first_body - 2.2 * beat_b
                && sec < first_body
                && !crate::continuity::silent(b, sec, (first_body - sec + 0.05).max(0.15))
        };
        let in_silence_section = |sec: f32| {
            !is_anacrusis(sec)
                && b.sections.iter().any(|s| {
                    s.label == SectionLabel::Silence && sec >= s.start_sec && sec < s.end_sec - 0.05
                })
        };
        let mut entries: Vec<_> =
            crate::phrasing::points(b, ctx.cues_in, false, (input - 0.08).max(0.))
                .into_iter()
                .map(|beat| g.sec(beat))
                .filter(|sec| !in_silence_section(*sec))
                .collect();
        if !in_silence_section(input) {
            entries.push(input);
        }
        if needs_anacrusis {
            let b0 = g.beat(first_body);
            for lead_beats in [1., 2.] {
                if b0 >= lead_beats {
                    let cand = g.sec(b0 - lead_beats);
                    if is_anacrusis(cand) {
                        entries.push(cand);
                    }
                }
            }
        }
        let usable: Vec<f32> = entries
            .into_iter()
            .filter(|sec| {
                let energy_at = if is_anacrusis(*sec) { first_body } else { *sec };
                crate::vocals::safe_entry(b, *sec)
                    && crate::energy::handoff_supported(a, b, out, energy_at)
            })
            .collect();
        // Even the emergency handoff starts B outside a peak with its main
        // peak ahead, and does not answer a sung ending with a sung entry.
        let sung = |t: &TrackAnalysis, from: f32, to: f32| {
            (0..=8).any(|i| {
                crate::continuity::voice_active(t, from + (to - from) * i as f32 / 8.) > 0.35
            })
        };
        let at_track_end = terminal
            || (internal_exit.is_none() && explicit_out.is_none() && out >= audible_end - 0.25);
        let sung_end = !at_track_end && sung(a, (out - 1.2).max(0.), (out - 0.05).max(0.));
        let at_or_in_peak = |sec: f32| {
            crate::drops::peaks(b)
                .iter()
                .any(|&(lo, hi)| sec >= lo - 0.05 && sec < hi - 0.05)
                || b.sections.iter().any(|s| {
                    matches!(s.label, SectionLabel::Drop | SectionLabel::Chorus)
                        && sec >= s.start_sec - 0.05
                        && sec < s.end_sec - 0.05
                })
        };
        let non_silent = |sec: f32| {
            !crate::continuity::silent(b, if is_anacrusis(sec) { first_body } else { sec }, 0.15)
        };
        let mut pool = usable;
        if pool
            .iter()
            .any(|s| crate::drops::entry_allowed(b, *s) && non_silent(*s))
        {
            pool.retain(|s| crate::drops::entry_allowed(b, *s) && non_silent(*s));
        }
        if at_track_end && pool.iter().any(|s| !at_or_in_peak(*s)) {
            pool.retain(|s| !at_or_in_peak(*s));
        }
        if sung_end && pool.iter().any(|s| !sung(b, *s + 0.02, *s + 1.)) {
            pool.retain(|s| !sung(b, *s + 0.02, *s + 1.));
        }
        let Some(safe) = pool.into_iter().max_by(|left, right| {
            // A full-track handoff has no opportunity to restore a missing
            // vocal prefix with a later stem reveal. Prefer a released entry
            // over an ambiguous rest whenever one is available, without letting
            // a faint pre-breath skip half the next song after a track ending.
            if at_track_end {
                let score = |sec: f32| {
                    crate::energy::terminal_entry_score(a, b, out, sec)
                        - crate::vocals::continuation(b, sec).cost()
                };
                score(*left)
                    .total_cmp(&score(*right))
                    .then_with(|| right.total_cmp(left))
            } else {
                crate::vocals::continuation(b, *right)
                    .cost()
                    .total_cmp(&crate::vocals::continuation(b, *left).cost())
                    .then_with(|| {
                        crate::energy::entry_score(a, b, out, *left)
                            .total_cmp(&crate::energy::entry_score(a, b, out, *right))
                    })
                    .then_with(|| right.total_cmp(left))
            }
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
    // With unrelated tempos B joins only for the last beat. The earlier
    // solo filter sweep carries no evidence about simultaneous harmony.
    let overlap_start = plan.source_seconds_at(false, lead);
    let (key, shift, reliable) = crate::score::overlap_key_match(
        a,
        b,
        (overlap_start, out),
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
    let harmonic = reliable && key > 0. && (allow_shift || shift == 0.);
    let tonal = !crate::musical::percussion_only(a, overlap_start, out)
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
        let natural_tail_sec = if !terminal && explicit_out.is_none() && audible_end > out + 1.0 {
            let max_tail_src = (audible_end - out).min(3.5 * ctx.offset_a.rate);
            [max_tail_src, 1.5 * ctx.offset_a.rate]
                .into_iter()
                .find_map(|tail_src| {
                    if tail_src > max_tail_src + 1e-4 {
                        return None;
                    }
                    let tail_wall = tail_src / ctx.offset_a.rate;
                    if tail_wall < 1.0
                        || out + tail_src > a.duration_sec
                        || input + tail_wall * ctx.offset_b.rate > b.duration_sec
                    {
                        return None;
                    }
                    let voice_clear = (1..=8).all(|i| {
                        crate::continuity::voice_active(a, out + tail_src * i as f32 / 8.) < 0.38
                    });
                    if !voice_clear || !crate::musical::beatless(a, out, out + tail_src) {
                        return None;
                    }
                    crate::score::tonal_tail_supported(
                        a,
                        b,
                        (out, out + tail_src),
                        (input, input + tail_wall * ctx.offset_b.rate),
                        ctx.offset_a.pitch_semitones,
                        ctx.offset_b.pitch_semitones,
                    )
                    .then_some(tail_wall)
                })
        } else {
            None
        };
        if let Some(tail) = natural_tail_sec {
            let tail_u = (tail / seconds.max(0.25)).clamp(0.25, 1.0);
            let end_u = 1. + tail_u;
            let mid_u = 1. + tail_u * 0.5;
            plan.incoming_start_bar = 1.;
            plan.handoff_bar = Some(1.);
            plan.clock = line(&[(0., 0.), (1., seconds), (end_u, seconds + tail)]);
            plan.outgoing_source = line(&[
                (0., start),
                (1., out),
                (end_u, out + tail * ctx.offset_a.rate),
            ]);
            plan.incoming_source = line(&[(1., input), (end_u, input + tail * ctx.offset_b.rate)]);
            plan.t_out_a = out + tail * ctx.offset_a.rate;
            plan.t_end_b = input + tail * ctx.offset_b.rate;
            // Sample the opening attack on its own time scale. A single step
            // of the tail grid can span several times the entire 40 ms attack.
            let mut xf_nodes = vec![(0., -1.), (1., -1.)];
            let mut ga_nodes = vec![(0., 0.), (1., 0.)];
            let mut gb_nodes = vec![(0., 0.), (1., 0.)];
            let attack = 0.04 / tail.max(0.25);
            let steps = 24usize;
            let mut knots: Vec<_> = (1..=steps).map(|k| k as f32 / steps as f32).collect();
            knots.extend((1..=8).map(|k| attack * (k as f32 / 8.)));
            knots.sort_unstable_by(f32::total_cmp);
            knots.dedup_by_key(|f| (1. + tail_u * *f).to_bits());
            for frac in knots {
                let u = 1. + tail_u * frac;
                let s = frac * frac * (3. - 2. * frac);
                let ga = (1. - s).powf(1.35);
                let gb = (frac / attack).min(1.);
                let routed = crate::part_routing::route([[ga; 4], [gb; 4]]);
                xf_nodes.push((u, routed.crossfader));
                ga_nodes.push((u, if frac == 1. { -96. } else { routed.gain_db }));
                gb_nodes.push((u, routed.gain_db));
            }
            plan.lanes.xfader = Polyline { nodes: xf_nodes };
            plan.lanes.gain_a = Polyline { nodes: ga_nodes };
            plan.lanes.gain_b = Polyline { nodes: gb_nodes };
            plan.lanes.filter_a.lp_hz =
                line(&[(0., 20000.), (1., 20000.), (mid_u, 3200.), (end_u, 1100.)]);
            plan.lanes.pitch_b = Polyline::constant(ctx.offset_b.pitch_semitones);
            plan.incoming_offset_end.pitch_semitones = ctx.offset_b.pitch_semitones;
            plan.summary.as_mut().unwrap().strategy = StrategyId::FallbackSwapFilter;
            plan.stages = vec![
                MixStage {
                    start_bar: 0.,
                    end_bar: 1.,
                    label: "Complete phrase".into(),
                },
                MixStage {
                    start_bar: 1.,
                    end_bar: end_u,
                    label: "Release natural tail".into(),
                },
            ];
        } else {
            // There is no recovery tail to blend. Hold the completed drop to its
            // last downbeat, then launch B; the emergency path cannot bypass it.
            let beat = (60. / b.tempo.global_bpm.max(30.))
                .min((b.duration_sec - input) / ctx.offset_b.rate);
            let fade_sec = if terminal { 0.04 } else { 0.14 };
            let fade = (fade_sec / seconds).min(0.25);
            plan.incoming_start_bar = 1.;
            plan.handoff_bar = Some(1.);
            plan.clock = line(&[(0., 0.), (1., seconds), (1.25, seconds + beat)]);
            plan.outgoing_source = line(&[(0., start), (1., out)]);
            plan.incoming_source = line(&[(1., input), (1.25, input + beat * ctx.offset_b.rate)]);
            plan.t_end_b = input + beat * ctx.offset_b.rate;
            (plan.lanes.xfader, plan.lanes.gain_a) = crate::part_routing::dry_release(1., fade);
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
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_cut_preserves_the_release_until_the_incoming_downbeat() {
        for fade in [0.04 / 4., 0.14 / 4.] {
            let (xf, gain) = crate::part_routing::dry_release(1., fade);
            let mut previous = 1.;
            for i in 0..=256 {
                let t = i as f32 / 256.;
                let u = 1. - fade * (1. - t);
                let heard = ((1. - xf.sample(u)) * 0.5).sqrt() * 10f32.powf(gain.sample(u) / 20.);
                let expected = (std::f32::consts::FRAC_PI_2 * t).cos().powi(2);
                assert!(heard <= previous && (heard - expected).abs() < 0.002);
                previous = heard;
            }
            assert_eq!(previous, 0.);
            assert_eq!(xf.sample(1.), 1.);
            assert_eq!(gain.sample(1.), -96.);
        }
    }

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

    #[test]
    fn natural_tail_needs_measured_consonance_at_the_playing_pitch() {
        use mixless_protocol::TonalFrame;
        let mut a = crate::tests::track(1, 120., "8B", SectionLabel::Outro, 32, 0.05, 0.15);
        let mut b = crate::tests::track(2, 120., "3A", SectionLabel::Intro, 32, 0.05, 0.15);
        a.sections[0].end_sec = 32.;
        a.sections.push(Section {
            start_sec: 32.,
            end_sec: 64.,
            label: SectionLabel::Outro,
        });
        for (track, pc) in [(&mut a, 0), (&mut b, 1)] {
            for bar in &mut track.bars {
                bar.hat_salience = 0.1;
                bar.vocal_presence = 0.;
                bar.vocal_confidence = Some(0.);
                bar.chroma[pc] = 1.;
            }
        }
        // An internal exit is required to exercise a real tail. At EOF there
        // is no source material left to release.
        for (measured, pitch, expected) in
            [(false, 0., false), (true, 0., false), (true, -1., true)]
        {
            if measured {
                for t in [&mut a, &mut b] {
                    t.tonal_frames = vec![TonalFrame {
                        start_sec: 0.,
                        end_sec: 64.,
                        chroma: t.bars[0].chroma,
                    }];
                }
            }
            let mut ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            ctx.offset_b.pitch_semitones = pitch;
            let p = handoff(&ctx, 0., Some(32.), true);
            assert!(p.failure_reason.is_none());
            assert_eq!(p.t_out_a > 32., expected);
            assert_eq!(p.overlap_end_bar() > p.incoming_start_bar, expected);
            if expected {
                let u = 1. + 0.04 / p.clock.sample(1.);
                let amp = ((1. + p.lanes.xfader.sample(u)) * 0.5).sqrt()
                    * 10f32.powf(p.lanes.gain_b.sample(u) / 20.);
                assert!((amp - 1.).abs() < 0.001);
            }
            let window = p.mix_windows().unwrap();
            assert_eq!(window.outgoing.1 > window.outgoing.0, expected);
        }
    }

    #[test]
    fn phrase_handoff_refuses_pre_climax_break_into_mislabeled_outro_while_keeping_real_outro_exit()
    {
        for gain in [0.25, 1., 2.] {
            let mut a = crate::stem_regressions::with_stems(crate::tests::track(
                1,
                150.,
                "8A",
                SectionLabel::Drop,
                36,
                0.92,
                0.30 * gain,
            ));
            let b = crate::tests::track(2, 75., "4A", SectionLabel::Intro, 36, 0.85, 0.25 * gain);
            let b20 = a.bars[20].start_sec;
            let b24 = a.bars[24].start_sec;
            let dur = a.duration_sec;
            a.sections = vec![
                Section {
                    start_sec: 0.,
                    end_sec: b20,
                    label: SectionLabel::Drop,
                },
                Section {
                    start_sec: b20,
                    end_sec: b24,
                    label: SectionLabel::Breakdown,
                },
                Section {
                    start_sec: b24,
                    end_sec: dur,
                    label: SectionLabel::Outro,
                },
            ];
            a.phrase_boundaries = vec![
                PhraseBoundary {
                    time_sec: b20,
                    confidence: 0.9,
                    novelty: 0.5,
                },
                PhraseBoundary {
                    time_sec: b24,
                    confidence: 0.9,
                    novelty: 0.5,
                },
            ];
            for bar in &mut a.bars[20..24] {
                bar.rms = 0.12 * gain;
                bar.kick_salience = 0.25;
            }
            for bar in &mut a.bars[24..34] {
                bar.rms = 0.31 * gain;
                bar.kick_salience = 0.92;
            }
            for bar in &mut a.bars[34..36] {
                bar.rms = 0.04 * gain;
                bar.kick_salience = 0.15;
            }
            for (i, bar) in a.bars.iter_mut().enumerate() {
                bar.vocal_presence = if i < 24 { 0.85 } else { 0.0 };
            }
            for f in &mut a.stems.as_mut().unwrap().frames {
                // Vocals sing across b20 and release right before b24, leaving b24
                // as the sole internal exit candidate before the final movement.
                let singing = f.start_sec < b24 - 0.5;
                f.rms = [
                    if singing { 0.06 * gain } else { 0.0004 },
                    0.08 * gain,
                    0.14 * gain,
                ];
                f.vocal_activity = if singing { 0.9 } else { 0. };
            }
            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            assert!(crate::energy::resolves_into_climax(&a, b24));
            assert!(
                phrase_handoff(&ctx, &crate::PlannerOptions::default()).is_none(),
                "must not guillotine track on pre-climax break before mislabeled final drop (gain={gain})"
            );

            // Counterexample: when the Outro genuinely retreats in energy, the exact
            // same internal section boundary remains an eligible phrase_handoff exit.
            let mut genuine_outro = a.clone();
            for bar in &mut genuine_outro.bars[24..34] {
                bar.rms = 0.10 * gain;
                bar.kick_salience = 0.25;
            }
            let ctx_outro = PlanContext {
                outgoing: &genuine_outro,
                ..ctx
            };
            assert!(!crate::energy::resolves_into_climax(&genuine_outro, b24));
            let plan = phrase_handoff(&ctx_outro, &crate::PlannerOptions::default())
                .expect("genuine outro release should allow phrase_handoff");
            assert!(
                (plan.t_out_a - b24).abs() < 0.1,
                "expected exit at {b24}, got {}",
                plan.t_out_a
            );
        }
    }

    #[test]
    fn terminal_handoff_preserves_anacrusis_pickup_into_sung_breakdown_instead_of_jumping_to_chorus(
    ) {
        for gain in [0.25, 1., 2.] {
            let mut a = crate::stem_regressions::with_stems(crate::tests::track(
                1,
                174.,
                "4A",
                SectionLabel::Outro,
                32,
                0.8,
                0.28 * gain,
            ));
            for bar in &mut a.bars[28..] {
                bar.rms = 0.04 * gain;
            }
            for bar in &mut a.bars {
                bar.vocal_presence = 0.85;
            }
            for f in &mut a.stems.as_mut().unwrap().frames {
                f.rms = [0.05 * gain, 0.05 * gain, 0.08 * gain];
                f.vocal_activity = 0.9;
            }

            let mut b = crate::stem_regressions::with_stems(crate::tests::track(
                2,
                175.,
                "3B",
                SectionLabel::Chorus,
                48,
                0.9,
                0.30 * gain,
            ));
            let b4 = b.bars[4].start_sec;
            let b12 = b.bars[12].start_sec;
            let b16 = b.bars[16].start_sec;
            let b32 = b.bars[32].start_sec;
            let dur_b = b.duration_sec;
            b.sections = vec![
                Section {
                    start_sec: 0.,
                    end_sec: b4,
                    label: SectionLabel::Silence,
                },
                Section {
                    start_sec: b4,
                    end_sec: b16,
                    label: SectionLabel::Breakdown,
                },
                Section {
                    start_sec: b16,
                    end_sec: dur_b,
                    label: SectionLabel::Chorus,
                },
            ];
            b.phrase_boundaries = vec![
                PhraseBoundary {
                    time_sec: b4,
                    confidence: 0.9,
                    novelty: 0.5,
                },
                PhraseBoundary {
                    time_sec: b16,
                    confidence: 0.95,
                    novelty: 0.6,
                },
                PhraseBoundary {
                    time_sec: b32,
                    confidence: 0.9,
                    novelty: 0.45,
                },
            ];
            for bar in &mut b.bars[..4] {
                bar.rms = 0.0025 * gain;
            }
            for bar in &mut b.bars[4..16] {
                bar.rms = 0.085 * gain;
            }
            for f in &mut b.stems.as_mut().unwrap().frames {
                if f.end_sec <= b4 - 0.22 {
                    f.rms = [0.0005, 0.0005, 0.0005];
                    f.vocal_activity = 0.;
                } else if f.start_sec < b16 {
                    // Opening vocal pickup begins 0.22s before `first_body` (b4)
                    // and sings continuously through the Breakdown.
                    f.rms = [0.05 * gain, 0.01 * gain, 0.06 * gain];
                    f.vocal_activity = 0.9;
                } else {
                    f.rms = [0.08 * gain, 0.12 * gain, 0.18 * gain];
                    f.vocal_activity = if (f.start_sec - b32).abs() < 0.8 {
                        0.
                    } else {
                        0.9
                    };
                }
            }
            assert!(
                !crate::vocals::safe_entry(&b, b4),
                "b4 itself crosses the 0.22s anacrusis pickup syllable"
            );

            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            let plan = short_handoff(&ctx, a.bars[26].start_sec);
            assert!(plan.failure_reason.is_none(), "{:?}", plan.failure_reason);
            let beat_b = 60. / 175.;
            assert!(
                (plan.t_in_b - (b4 - beat_b)).abs() < 0.05,
                "expected tightest 1-beat anacrusis lead-in {} before {b4} (gain={gain}), got {}",
                b4 - beat_b,
                plan.t_in_b
            );

            // Counterexample 1: when there is NO anacrusis pickup before `first_body` (b4),
            // terminal handoff must enter directly at `b4` without inserting leading silence.
            let mut clean_b = b.clone();
            for f in &mut clean_b.stems.as_mut().unwrap().frames {
                if f.start_sec < b4 {
                    f.rms = [0.0005, 0.0005, 0.0005];
                    f.vocal_activity = 0.;
                }
            }
            assert!(crate::vocals::safe_entry(&clean_b, b4));
            let plan_clean = short_handoff(
                &PlanContext {
                    incoming: &clean_b,
                    ..ctx
                },
                a.bars[26].start_sec,
            );
            assert!(
                plan_clean.failure_reason.is_none(),
                "{:?}",
                plan_clean.failure_reason
            );
            assert!(
                (plan_clean.t_in_b - b4).abs() < 0.05,
                "expected exact first_body entry {b4} when no pickup crosses it (gain={gain}), got {}",
                plan_clean.t_in_b
            );

            // Counterexample 2: an unestablished -23.5 dB fade-in on bars 4..12 must
            // still be skipped in favor of the established Breakdown phrase at bar 12
            // (without jumping into the Chorus).
            let mut fading_b = b.clone();
            for bar in &mut fading_b.bars[4..12] {
                bar.rms = 0.02 * gain;
            }
            for bar in &mut fading_b.bars[12..16] {
                bar.rms = 0.12 * gain;
            }
            fading_b.phrase_boundaries.push(PhraseBoundary {
                time_sec: b12,
                confidence: 0.9,
                novelty: 0.45,
            });
            for f in &mut fading_b.stems.as_mut().unwrap().frames {
                if f.end_sec > b4 - 0.22 && f.start_sec < b12 {
                    f.rms = [0.005 * gain, 0.003 * gain, 0.008 * gain];
                }
                if (f.start_sec - b12).abs() < 0.45 {
                    f.vocal_activity = 0.;
                }
            }
            let ctx_fade = PlanContext {
                incoming: &fading_b,
                ..ctx
            };
            let plan_fade = short_handoff(&ctx_fade, a.bars[26].start_sec);
            assert!(
                plan_fade.failure_reason.is_none(),
                "{:?}",
                plan_fade.failure_reason
            );
            assert!(
                (plan_fade.t_in_b - b12).abs() < 0.1,
                "expected skip of -23.5 dB fade-in to established Breakdown phrase {b12} (gain={gain}), got {}",
                plan_fade.t_in_b
            );
        }
    }
}
