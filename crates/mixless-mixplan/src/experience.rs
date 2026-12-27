//! Playback residence follows audible envelopes, not a muted deck's playhead.
use mixless_protocol::{MixPlan, TrackAnalysis};
mod continuity;
mod entry;
pub(crate) use entry::ArrivalFloor;
pub(crate) mod signal;
pub(crate) use continuity::{continuity, minimum_bar_foreground_retention};
pub use entry::established_entry;
pub(crate) use entry::{arrival_debt, vocal_fragment};
pub(crate) use signal::Evidence;
#[cfg(all(test, feature = "trace"))]
pub(crate) use signal::Scope;
#[cfg(test)]
#[path = "experience/tests.rs"]
mod content_tests;

#[derive(Clone, Copy, Default)]
struct PlanEvalMemo {
    identity: [usize; 3],
    continuity: Option<Option<continuity::Continuity>>,
    terminal_handoff: Option<bool>,
    needs_repair: Option<bool>,
    tonal_measure_4: Option<Option<(f32, f32, f32)>>,
}

thread_local! {
    static CURRENT_EVAL: std::cell::Cell<Option<PlanEvalMemo>> = const { std::cell::Cell::new(None) };
}

#[inline]
fn eval_identity(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> [usize; 3] {
    [
        p as *const _ as usize,
        a as *const _ as usize,
        b as *const _ as usize,
    ]
}

/// Share immutable post-plan measurements (`continuity`, `terminal_handoff`,
/// `needs_repair`, quarter-bar tonal overlap, and `level::routed::Cache`) while
/// `p`, `a`, and `b` are immutably borrowed.
pub(crate) fn with_plan_eval<R>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    f: impl FnOnce() -> R,
) -> R {
    let id = eval_identity(p, a, b);
    if CURRENT_EVAL.with(|c| c.get().is_some_and(|m| m.identity == id)) {
        return f();
    }
    struct EvalGuard(
        Option<PlanEvalMemo>,
        std::marker::PhantomData<(&'static (), std::rc::Rc<()>)>,
    );
    impl Drop for EvalGuard {
        fn drop(&mut self) {
            CURRENT_EVAL.with(|c| c.set(self.0.take()));
        }
    }
    let prev = CURRENT_EVAL.with(|c| {
        c.replace(Some(PlanEvalMemo {
            identity: id,
            ..Default::default()
        }))
    });
    let _guard = EvalGuard(prev, std::marker::PhantomData);
    crate::level::routed::with_plan_sources(p, a, b, None, f)
}

#[inline]
fn cached_continuity(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
) -> Option<continuity::Continuity> {
    let id = eval_identity(p, a, b);
    if let Some(hit) = CURRENT_EVAL.with(|c| {
        c.get()
            .filter(|m| m.identity == id)
            .and_then(|m| m.continuity)
    }) {
        return hit;
    }
    let computed = continuity(p, a, b);
    CURRENT_EVAL.with(|c| {
        if let Some(mut m) = c.get().filter(|m| m.identity == id) {
            m.continuity = Some(computed);
            c.set(Some(m));
        }
    });
    computed
}

pub(crate) fn cached_tonal_measure_4(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    compute: impl FnOnce() -> Option<(f32, f32, f32)>,
) -> Option<(f32, f32, f32)> {
    let id = eval_identity(p, a, b);
    if let Some(hit) = CURRENT_EVAL.with(|c| {
        c.get()
            .filter(|m| m.identity == id)
            .and_then(|m| m.tonal_measure_4)
    }) {
        return hit;
    }
    let computed = compute();
    CURRENT_EVAL.with(|c| {
        if let Some(mut m) = c.get().filter(|m| m.identity == id) {
            m.tonal_measure_4 = Some(computed);
            c.set(Some(m));
        }
    });
    computed
}

pub(crate) fn terminal_handoff(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
) -> bool {
    let id = eval_identity(p, a, b);
    if let Some(hit) = CURRENT_EVAL.with(|c| {
        c.get()
            .filter(|m| m.identity == id)
            .and_then(|m| m.terminal_handoff)
    }) {
        return hit;
    }
    let (exit, overlap, sung_takeover) = cached_continuity(p, a, b).map_or_else(
        || (p.t_out_a, overlap_bars(p, a, b), false),
        |c| (c.last_out_sec, c.overlap_bars, c.sung_takeover),
    );
    let audible_end = crate::regime::audible_end_and_usual(a)
        .0
        .min(a.duration_sec);
    let result =
        !sung_takeover && exit >= (audible_end * 0.92).min(audible_end - 8.) && overlap < 4.;
    CURRENT_EVAL.with(|c| {
        if let Some(mut m) = c.get().filter(|m| m.identity == id) {
            m.terminal_handoff = Some(result);
            c.set(Some(m));
        }
    });
    result
}

/// The outgoing record has already faded away by the end of the plan: nothing
/// is left to hand over, so the room hears a stop and then another song. The
/// two bars before the exit are compared with the record's own usual level.
fn ran_dry(p: &MixPlan, a: &mixless_protocol::TrackAnalysis) -> bool {
    let Some(usual) = crate::regime::audible_end_and_usual(a).1 else {
        return false;
    };
    let grid = crate::grid::Grid(a);
    let from = grid.sec((grid.beat(p.t_out_a) - 2. * grid.meter()).max(0.));
    crate::musical::average_rms(a, from, p.t_out_a).is_some_and(|rms| rms < usual * 0.15)
}

/// Order repair must see a missing foreground even when occasional attacks
/// interrupt its sample-level gaps. Combine the existing whole-bar missing
/// time budget with the arranger's 6 dB foreground budget. Scattered short
/// dips with a retained bar, and isolated source impacts, do not qualify.
pub(crate) fn needs_repair(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
) -> bool {
    let id = eval_identity(p, a, b);
    if let Some(hit) = CURRENT_EVAL.with(|c| {
        c.get()
            .filter(|m| m.identity == id)
            .and_then(|m| m.needs_repair)
    }) {
        return hit;
    }
    let result = terminal_handoff(p, a, b)
        || p.summary.as_ref().is_some_and(|s| {
            (s.length_bars as f32 - p.incoming_start_bar) < 2.
                && s.strategy == mixless_protocol::StrategyId::DryCut
        })
        || cached_continuity(p, a, b).is_some_and(|c| {
            c.longest_foreground_gap_bars >= 1.
                || (c.foreground_gap_bars >= 1.
                    && minimum_bar_foreground_retention(p, a, b).is_some_and(|r| r < 0.25))
        });
    CURRENT_EVAL.with(|c| {
        if let Some(mut m) = c.get().filter(|m| m.identity == id) {
            m.needs_repair = Some(result);
            c.set(Some(m));
        }
    });
    result
}

fn channel_gain(p: &MixPlan, incoming: bool, u: f32) -> f32 {
    let x = (p.lanes.xfader.sample(u) + 1.) * 0.5;
    let (fader, level) = if incoming {
        (x, &p.lanes.gain_b)
    } else {
        (1. - x, &p.lanes.gain_a)
    };
    fader.clamp(0., 1.).sqrt() * 10f32.powf(level.sample(u) / 20.)
}

/// The same current-transition cost belongs in pruning, shortlists and order.
/// A high raw cut score must not evict an overlap before lookahead sees it.
pub(crate) fn merit(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
) -> f32 {
    let Some(s) = &p.summary else {
        return f32::NEG_INFINITY;
    };
    let active_bars = (s.length_bars as f32 - p.incoming_start_bar).max(0.);
    s.score
        - if terminal_handoff(p, a, b) {
            0.22 + if ran_dry(p, a) { 0.2 } else { 0. }
        } else {
            0.
        }
        - if p.lanes.loop_a.is_some() { 0.04 } else { 0. }
        - if active_bars < 2. && s.strategy == mixless_protocol::StrategyId::DryCut {
            0.20 + 0.35 * crate::naturalness::discontinuity_cost(p, a, b)
        } else if active_bars < 2.
            && p.transition_mode == Some(mixless_protocol::TransitionMode::PhraseBridge)
            && s.strategy != mixless_protocol::StrategyId::DropCut
        {
            0.10 + 0.25 * crate::naturalness::discontinuity_cost(p, a, b)
        } else {
            0.
        }
}

/// The start of the final, established incoming passage. Muted playback and
/// a lone incoming drum layer cannot satisfy the next track's owed peak.
/// Compare with the final trim so recording gain does not move this point.
fn control_entry(p: &MixPlan) -> f32 {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 1. {
        return p.t_in_b;
    }
    let reference = 10f32.powf(p.lanes.gain_b.sample(n) / 20.);
    let count = (n * 16.).ceil() as usize;
    let last_hidden = (0..count).rev().find(|i| {
        let u = *i as f32 / 16.;
        let gain = channel_gain(p, true, u);
        let hidden = |stem| gain * stem < reference * 0.9;
        // Without source evidence we cannot discard an apparently idle lane.
        p.stem_lines(true).map_or_else(
            || hidden(1.),
            |lines| lines.iter().any(|line| hidden(line.sample(u))),
        )
    });
    last_hidden
        .map_or(p.t_in_b, |i| {
            p.source_seconds_at(true, (i + 1) as f32 / 16.)
        })
        .clamp(p.t_in_b, p.t_end_b)
}

/// When the outgoing melodic foreground starts leaving, even if a residual
/// voice or drum stem keeps the nominal transition running much longer.
pub(crate) fn foreground_exit(p: &MixPlan, a: &TrackAnalysis) -> f32 {
    use crate::cursor::PolylineCursor;
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 1. {
        return p.t_out_a;
    }
    let mut xf_c = PolylineCursor::new(&p.lanes.xfader);
    let mut ga_c = PolylineCursor::new(&p.lanes.gain_a);
    let mut inst_c = p
        .stem_lines(false)
        .map(|lines| PolylineCursor::new(&lines[2]));
    let mut backing_c = crate::six::signal::BackingCursor::new(p, false);
    let mut gain = |u: f32| {
        let x = (xf_c.sample(u) + 1.) * 0.5;
        let ch = (1. - x).clamp(0., 1.).sqrt() * 10f32.powf(ga_c.sample(u) / 20.);
        let backing = match inst_c.as_mut() {
            Some(c) => {
                let s = c.sample(u);
                backing_c.sample(a, u, s)
            }
            None => 1.,
        };
        ch * backing
    };
    let reference = gain(0.);
    (0..=(n * 16.) as usize)
        .map(|i| i as f32 / 16.)
        .find(|u| gain(*u) < reference * 0.7)
        .map_or(p.t_out_a, |u| p.source_seconds_at(false, u))
}

/// Audible participation in outgoing master bars, including the final EQ,
/// filters and delayed source launch. A long reserved window is not overlap.
/// Loops and missing source clocks retain the nominal estimate, since this
/// predictor cannot certify the repeated source's participation.
pub(crate) fn overlap_bars(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
) -> f32 {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 4.
        || p.outgoing_source.nodes.is_empty()
        || p.incoming_source.nodes.is_empty()
        || p.lanes.loop_a.is_some()
        || p.lanes.loop_b.is_some()
    {
        return n;
    }
    let (Some(ra), Some(rb)) = (
        crate::level::reference_power(a),
        crate::level::reference_power(b),
    ) else {
        return n;
    };
    overlap_with_reference(p, a, b, [ra, rb])
}

/// Reuse the same immutable source references while fitting multiple routes.
pub(crate) fn overlap_with_reference(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
    reference: [f32; 2],
) -> f32 {
    participation(p, a, b, reference)[0]
}

/// The quieter record is present while it stays within 12 dB of the louder
/// one. Below that it is a ghost under the mix: legal, but not a shared bar.
const PRESENT: f32 = 0.063;

/// Bars in which both decks participate, and bars in which both are present.
/// The first is a feasibility gate; only the second earns blend duration.
pub(crate) fn participation(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
    reference: [f32; 2],
) -> [f32; 2] {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    let [ra, rb] = reference;
    let mut audible = 0.;
    let mut present = 0.;
    // A deck has exactly zero power on the flat, fully closed part of
    // the fader curve. Retain both interpolation brackets at its edges.
    let mut first = 0;
    let mut last = (n * 8.) as usize;
    if let Some((neg1_end, pos1_start)) =
        crate::level::routed::projection(p).and_then(|g| g.xf_flat_edges())
    {
        if let Some(edge) = neg1_end {
            first = (edge * 8.).floor() as usize;
        }
        if let Some(edge) = pos1_start {
            last = last.min((edge * 8.).ceil() as usize);
        }
    } else {
        let span = &p.lanes.xfader.nodes;
        if span.len() >= 2 {
            if span[0].1 == -1. {
                let edge = span.iter().take_while(|v| v.1 == -1.).last().unwrap().0;
                first = (edge * 8.).floor() as usize;
            }
            if span[span.len() - 1].1 == 1. {
                let edge = span
                    .iter()
                    .rev()
                    .take_while(|v| v.1 == 1.)
                    .last()
                    .unwrap()
                    .0;
                last = last.min((edge * 8.).ceil() as usize);
            }
        }
    }
    for i in first..last {
        let u = (i as f32 + 0.5) / 8.;
        let heard = crate::level::deck_power(p, a, b, u);
        let normalized = [heard[0] / ra, heard[1] / rb];
        let total = normalized[0] + normalized[1];
        // The fitter uses the same -20 dB participation floor. Normalizing
        // each source removes mastering gain; tiny fade tails earn no time.
        if normalized.iter().all(|v| *v > 0.01 && *v > total * 0.01) {
            audible += 0.125;
            let [x, y] = normalized;
            if x.min(y) >= x.max(y) * PRESENT {
                present += 0.125;
            }
        }
    }
    [audible, present]
}

/// The first master bar where B is heard louder than A, both relative to
/// their own reference power. With less than a bar of audible overlap, this
/// is where the listener actually hears the cut.
pub(crate) fn switch_bar(
    p: &MixPlan,
    a: &mixless_protocol::TrackAnalysis,
    b: &mixless_protocol::TrackAnalysis,
) -> Option<f32> {
    let n = p.summary.as_ref()?.length_bars as f32;
    let (ra, rb) = (
        crate::level::reference_power(a)?,
        crate::level::reference_power(b)?,
    );
    (0..=(n * 16.) as usize).map(|i| i as f32 / 16.).find(|u| {
        let heard = crate::level::deck_power(p, a, b, *u);
        heard[1] / rb > heard[0] / ra
    })
}

/// A nominally long plan whose decks share under a bar of audible time is a
/// cut. It needs the cut's own guards where that cut is actually heard: the
/// outgoing voice released, no outgoing peak severed, and an incoming phrase
/// entrance outside the middle of a peak.
pub(crate) fn genuine(p: &MixPlan, ctx: &crate::PlanContext<'_>) -> bool {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 4.
        || crate::constraints::user_range(ctx.cues_out, a.sample_rate).is_some()
        || crate::constraints::user_range(ctx.cues_in, b.sample_rate).is_some()
        || overlap_bars(p, a, b) >= 1.
    {
        return true;
    }
    let Some(u) = switch_bar(p, a, b) else {
        return true;
    };
    // The end of the plan is its nominal boundary, already checked as a cut.
    if u >= n - 0.25 {
        return true;
    }
    let (sa, sb) = (p.outgoing_source.sample(u), p.incoming_source.sample(u));
    let voice = p.stem_lines(false).map_or(1., |s| {
        s[mixless_protocol::StemKind::Vocals.index()].sample(u)
    });
    (voice < 0.1 || crate::continuity::voice_released(a, sa))
        && !crate::drops::inside_peak(a, sa)
        && !crate::drops::inside_peak(b, sb)
        && crate::vocals::safe_entry(b, sb)
        && crate::phrasing::boundary_quality(b, sb) >= 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, Polyline, StemMix};

    #[test]
    fn fallback_without_a_warp_curve_uses_its_rate_and_source_origin() {
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (mixless_protocol::TrackId(1), mixless_protocol::TrackId(2)),
                strategy: mixless_protocol::StrategyId::FallbackSwapFilter,
                score: 0.4,
                used_fallback: true,
                length_bars: 1,
            }),
            t_in_a: 120.,
            t_out_a: 124.,
            t_in_b: 10.,
            t_end_b: 14.,
            clock: Polyline {
                nodes: vec![(0., 0.), (1., 4.)],
            },
            ..Default::default()
        };
        p.lanes.xfader = Polyline {
            nodes: vec![(0., -1.), (1., 1.)],
        };
        p.lanes.rate_a = Polyline::constant(1.);
        p.lanes.rate_b = Polyline::constant(1.);
        let a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            64,
            0.8,
            0.2,
        );
        assert!(foreground_exit(&p, &a) > 121.);
        assert!(control_entry(&p) > 13.);
    }

    #[test]
    fn a_muted_intro_and_drum_pickup_do_not_count_as_a_complete_entrance() {
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (mixless_protocol::TrackId(1), mixless_protocol::TrackId(2)),
                strategy: mixless_protocol::StrategyId::StemSwap,
                score: 0.8,
                used_fallback: false,
                length_bars: 16,
            }),
            t_in_b: 20.,
            t_end_b: 52.,
            incoming_source: Polyline {
                nodes: vec![(0., 20.), (16., 52.)],
            },
            ..Default::default()
        };
        p.lanes.xfader = Polyline::constant(1.);
        p.lanes.gain_b = Polyline::constant(0.);
        let delayed = Polyline {
            nodes: vec![(0., 0.), (8., 0.), (12., 1.), (16., 1.)],
        };
        p.stem_mix = Some(StemMix {
            outgoing: std::array::from_fn(|_| Polyline::constant(0.)),
            incoming: std::array::from_fn(|s| {
                if s == 1 {
                    Polyline::constant(1.)
                } else {
                    delayed.clone()
                }
            }),
        });
        let entry = control_entry(&p);
        assert!(entry >= 43. && entry <= 44.);
        p.lanes.gain_b = Polyline::constant(-12.);
        assert_eq!(control_entry(&p), entry);
        p.stem_mix = None;
        assert_eq!(control_entry(&p), 20.);
    }

    #[test]
    fn a_reserved_window_and_a_delayed_launch_do_not_earn_overlap() {
        let a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.2,
        );
        let b = crate::tests::track(
            2,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Intro,
            32,
            0.8,
            0.2,
        );
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                length_bars: 16,
                pair: (a.track_id, b.track_id),
                strategy: mixless_protocol::StrategyId::PhraseBlend,
                score: 0.8,
                used_fallback: false,
            }),
            outgoing_source: Polyline {
                nodes: vec![(0., 32.), (16., 64.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 0.), (16., 32.)],
            },
            ..Default::default()
        };
        p.lanes.xfader.nodes = vec![(0., -1.), (15., -1.), (16., 1.)];
        for filter in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
            filter.hp_hz = Polyline::constant(20.);
            filter.lp_hz = Polyline::constant(20000.);
        }
        assert!(overlap_bars(&p, &a, &b) < 2.);
        p.lanes.xfader.nodes = vec![(0., -1.), (16., 1.)];
        assert!(overlap_bars(&p, &a, &b) > 12.);
        p.incoming_start_bar = 15.;
        assert!(overlap_bars(&p, &a, &b) < 2.);
        p.incoming_start_bar = 0.;
        p.lanes.eq_b.low = Polyline::constant(-40.);
        p.lanes.eq_b.mid = Polyline::constant(-40.);
        p.lanes.eq_b.high = Polyline::constant(-40.);
        assert_eq!(overlap_bars(&p, &a, &b), 0.);
    }
}
