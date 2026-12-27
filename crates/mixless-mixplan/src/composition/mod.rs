//! Fit independently timed parts to the two arrangements before ranking a mix.
//! The callback only plays the resulting control curves.
mod alternatives;
mod arrival;
mod cost;
mod description;
mod evaluation;
mod evidence;
mod harmony;
mod layers;
mod occupancy;
mod participation;
mod phrasing;
mod render;
mod screening;
mod search;
mod seeds;
#[cfg(test)]
mod tests;
mod voices;

use crate::{score::Tonality, PlanContext};
#[cfg(test)]
use evidence::frames;
pub(crate) use evidence::SourceWindow;
use evidence::{voice_windows, Frame};
use mixless_protocol::{MixPlan, Polyline};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Fade {
    pub(crate) start: f32,
    pub(crate) end: f32,
}
fn ease(x: f32) -> f32 {
    let x = x.clamp(0., 1.);
    x * x * x * (10. + x * (-15. + 6. * x))
}
impl Fade {
    pub(crate) fn at(self, u: f32) -> f32 {
        if self.end <= self.start {
            return f32::from(u >= self.end);
        }
        ease((u - self.start) / (self.end - self.start))
    }
}
type Shape = [[Fade; 4]; 2];

fn gains(shape: &Shape, u: f32) -> [[f32; 4]; 2] {
    std::array::from_fn(|d| {
        std::array::from_fn(|s| {
            let x = shape[d][s].at(u);
            if d == 0 {
                1. - x
            } else {
                x
            }
        })
    })
}

#[inline]
fn highpass(g: [f32; 4], other: [f32; 4]) -> f32 {
    // Two kicks need one owner. A kit layered over the other deck's kick and
    // bass leaves it the low end, whether or not its instruments have joined.
    // Once that kick has left, this one drives the other deck's bass in full.
    // A singer keeps the body of the voice.
    let exp = (1. - g[0]) * (1. - g[3]) * g[1] * (other[3] * other[1]);
    if exp == 0. {
        20.
    } else if exp == 1. {
        250.
    } else {
        20. * 12.5f32.powf(exp)
    }
}

#[inline]
fn power(f: &Frame, g: [[f32; 4]; 2]) -> [[f32; 3]; 2] {
    power_with_filters(f, g, [highpass(g[0], g[1]), highpass(g[1], g[0])])
}

const HP20_DENOM: [f32; 3] = {
    let d0 = 20f32 / 70.;
    let d1 = 20f32 / 600.;
    let d2 = 20f32 / 5000.;
    [
        1. + (d0 * d0) * (d0 * d0),
        1. + (d1 * d1) * (d1 * d1),
        1. + (d2 * d2) * (d2 * d2),
    ]
};

const HP250_DENOM: [f32; 3] = {
    let d0 = 250f32 / 70.;
    let d1 = 250f32 / 600.;
    let d2 = 250f32 / 5000.;
    [
        1. + (d0 * d0) * (d0 * d0),
        1. + (d1 * d1) * (d1 * d1),
        1. + (d2 * d2) * (d2 * d2),
    ]
};

#[inline(always)]
fn power_with_filters(f: &Frame, g: [[f32; 4]; 2], highpass: [f32; 2]) -> [[f32; 3]; 2] {
    #[inline(always)]
    fn deck(bands: &[[f32; 3]; 4], gd: [f32; 4], hp: f32) -> [f32; 3] {
        let g0 = gd[0] * gd[0];
        let g1 = gd[1] * gd[1];
        let g2 = gd[2] * gd[2];
        let g3 = gd[3] * gd[3];
        let s0 = bands[0][0] * g0 + bands[1][0] * g1 + bands[2][0] * g2 + bands[3][0] * g3;
        let s1 = bands[0][1] * g0 + bands[1][1] * g1 + bands[2][1] * g2 + bands[3][1] * g3;
        let s2 = bands[0][2] * g0 + bands[1][2] * g1 + bands[2][2] * g2 + bands[3][2] * g3;
        if hp == 20. {
            [s0 / HP20_DENOM[0], s1 / HP20_DENOM[1], s2 / HP20_DENOM[2]]
        } else if hp == 250. {
            [
                s0 / HP250_DENOM[0],
                s1 / HP250_DENOM[1],
                s2 / HP250_DENOM[2],
            ]
        } else {
            let r0 = hp / 70.;
            let r1 = hp / 600.;
            let r2 = hp / 5000.;
            [
                s0 / (1. + (r0 * r0) * (r0 * r0)),
                s1 / (1. + (r1 * r1) * (r1 * r1)),
                s2 / (1. + (r2 * r2) * (r2 * r2)),
            ]
        }
    }
    [
        deck(&f.bands[0], g[0], highpass[0]),
        deck(&f.bands[1], g[1], highpass[1]),
    ]
}

#[cfg(test)]
fn cost(frames: &[Frame], shape: &Shape, tonality: Tonality) -> Option<f32> {
    cost::Prepared::new(frames, tonality).score(shape).ok()
}

fn bar_at(source: &Polyline, sec: f32) -> f32 {
    let i = source
        .nodes
        .partition_point(|p| p.1 < sec)
        .min(source.nodes.len() - 1);
    if i == 0 {
        return source.nodes[0].0;
    }
    let (a, b) = (source.nodes[i - 1], source.nodes[i]);
    a.0 + (b.0 - a.0) * ((sec - a.1) / (b.1 - a.1).max(1e-6)).clamp(0., 1.)
}

#[inline]
fn bar_at_hint(source: &Polyline, hint: &mut usize, sec: f32) -> f32 {
    let nodes = &source.nodes;
    let last = nodes.len() - 1;
    let mut i = *hint;
    if i > nodes.len() || (i > 0 && !(nodes[i - 1].1 < sec)) {
        i = nodes.partition_point(|p| p.1 < sec);
    } else {
        while i < nodes.len() && nodes[i].1 < sec {
            i += 1;
        }
    }
    *hint = i;
    let i = i.min(last);
    if i == 0 {
        return nodes[0].0;
    }
    let (a, b) = (nodes[i - 1], nodes[i]);
    a.0 + (b.0 - a.0) * ((sec - a.1) / (b.1 - a.1).max(1e-6)).clamp(0., 1.)
}

/// A legacy vocal carry uses the same fine rest/held-note evidence as the
/// fitted part solver, over its complete quarter-bar dry-voice release.
pub(crate) fn voice_release_after(
    t: &mixless_protocol::TrackAnalysis,
    source: &Polyline,
    n: f32,
    after: f32,
) -> Option<f32> {
    voice_windows(source, t, n, 0.25)
        .into_iter()
        .find(|f| f.start >= after - 0.001)
        .map(|f| f.start)
}

pub(crate) use cost::envelopes::Envelopes;
pub(crate) use evaluation::{Budget, Metrics, Outcome};
pub(crate) use search::{FxHashMap, FxHashSet, FxHasher};
pub(crate) type Schedules = std::sync::Arc<[evaluation::Candidate]>;

/// Deficit cost when a multi-bar blend (`n >= 4`) collapses below 4 audible
/// overlap bars after part routing. Monotone non-increasing in `bars` so
/// `short_blend_deficit(upper) <= short_blend_deficit(overlap)` holds for
/// branch-and-bound pruning.
#[inline]
pub(super) fn short_blend_deficit(bars: f32, n: f32, manual: bool) -> f32 {
    if manual || n < 4. {
        0.
    } else {
        0.14 * ((4. - bars).max(0.) / 3.).clamp(0., 1.)
    }
}

/// Return a measured arrangement when a feasible part schedule exists. Other
/// candidate arrangements still pass the same final foreground/voice checks.
#[cfg(test)]
pub(crate) fn arrange(
    p: &mut MixPlan,
    ctx: &PlanContext<'_>,
    tonality: Tonality,
    duration_reward: impl Fn(f32) -> f32 + Sync,
) -> Option<Metrics> {
    match arrange_bounded(p, ctx, tonality, None, None, duration_reward) {
        Outcome::Best(m) => Some(m),
        Outcome::ExceededBudget | Outcome::Infeasible => None,
    }
}

pub(crate) fn arrange_bounded(
    p: &mut MixPlan,
    ctx: &PlanContext<'_>,
    tonality: Tonality,
    budget: Option<Budget>,
    window: Option<crate::memo::Blend>,
    duration_reward: impl Fn(f32) -> f32 + Sync,
) -> Outcome<Metrics> {
    let Some(summary) = p.summary.as_ref() else {
        return Outcome::Infeasible;
    };
    let n = summary.length_bars as f32;
    if n < 4. {
        return Outcome::Infeasible;
    }
    let Some((ra, rb)) = crate::level::reference_power(ctx.outgoing)
        .zip(crate::level::reference_power(ctx.incoming))
    else {
        return Outcome::Infeasible;
    };
    let reference = [ra, rb];
    let manual = crate::constraints::user_range(ctx.cues_out, ctx.outgoing.sample_rate).is_some();
    let arrival_loss = if manual {
        0.
    } else {
        crate::energy::arrival_loss_cost(p, ctx.outgoing, ctx.incoming, reference)
    };
    if let Some(b) = budget {
        if b.merit_deducted && b.legacy_impossible && arrival_loss >= b.limit {
            return Outcome::ExceededBudget;
        }
    }
    let empty = || {
        if budget.is_some_and(|b| b.legacy_impossible) {
            Outcome::ExceededBudget
        } else {
            Outcome::Infeasible
        }
    };
    let cached = window.as_ref().and_then(crate::memo::Blend::lookup);
    if cached.as_ref().is_some_and(|c| c.is_empty()) {
        return empty();
    }
    let local = [SourceWindow::default(), SourceWindow::default()];
    let saved = window.as_ref().and_then(|w| w.sources(ctx, p));
    let source = saved
        .as_ref()
        .map_or([&local[0], &local[1]], |[a, b]| [a.as_ref(), b.as_ref()]);
    let Some(frames) = evidence::measured_frames(p, ctx, source) else {
        return Outcome::Infeasible;
    };
    let candidates = if let Some(cached) = cached {
        cached
    } else {
        // Both the ordinary pairings and the joint phrase exchanges
        // require an outgoing rest. Avoid measuring B if none exists.
        let outgoing = source[0].voices(&p.outgoing_source, ctx.outgoing, n);
        if outgoing.is_empty() {
            if let Some(window) = window {
                window.reject_geometry();
            }
            return empty();
        }
        let incoming = source[1].voices(&p.incoming_source, ctx.incoming, n);
        // A source entrance already at a complete breath can open the voice at
        // launch. Requiring a second rest later would hide its first whole line.
        // Natural voice overlap is still checked against the outgoing source.
        let launch = p.incoming_start_bar;
        let mut opened;
        let incoming = if crate::vocals::safe_entry(ctx.incoming, p.incoming_source.sample(launch))
        {
            opened = Vec::with_capacity(incoming.len() + 1);
            opened.extend_from_slice(incoming);
            opened.push(Fade {
                start: launch,
                end: launch,
            });
            // A chop and a breath may share a start but end differently.
            opened.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.end.total_cmp(&b.end)));
            &opened[..]
        } else {
            incoming
        };
        let voices = [outgoing, incoming];
        let protected = if manual {
            0.
        } else {
            crate::drops::peaks(ctx.outgoing)
                .into_iter()
                .filter(|p0| p0.0 < p.t_out_a - 0.05 && p0.1 > p.t_in_a + 0.05)
                .map(|p0| bar_at(&p.outgoing_source, p0.1))
                .fold(0f32, f32::max)
        };
        let Some(handoff) = p.handoff_bar.map(|h| h.clamp(0.5, n - 0.25)) else {
            return Outcome::Infeasible;
        };
        let candidates = seeds::candidates(
            p,
            ctx,
            tonality,
            &frames,
            reference,
            n,
            manual,
            &voices,
            protected,
            handoff,
            &duration_reward,
            window,
        );
        let candidates: Schedules = candidates.into();
        if let Some(window) = window {
            window.remember(candidates.clone());
        }
        if candidates.is_empty() {
            return empty();
        }
        candidates
    };
    match evaluation::choose(
        p,
        ctx,
        &frames,
        reference,
        n,
        manual,
        arrival_loss,
        budget,
        &candidates,
        &duration_reward,
    ) {
        Outcome::Best((best, best_cost, metrics)) => {
            *p = best;
            // This is a deduction, so the caller's cheap score upper-bound remains
            // valid. An attractive nominal overlap cannot outrank its audible fit.
            if let Some(s) = p.summary.as_mut() {
                s.score -= best_cost;
            }
            Outcome::Best(metrics)
        }
        Outcome::ExceededBudget => Outcome::ExceededBudget,
        Outcome::Infeasible => Outcome::Infeasible,
    }
}
