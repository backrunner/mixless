//! AutoMix routing for DeFormer. Musical candidates share the tempo, phrase,
//! voice and key search. Here each finalist gets its own source-clock
//! measurements and six absolute envelopes. Never drive the old mixer with
//! a six-stem decision, even if some lines happen to be identical.
mod bass;
mod intent;
mod keys;
mod percussion;
pub(super) mod signal;
mod timing;

use crate::PlanContext;
use mixless_protocol::{MixPlan, Polyline, SixStemMix, StemAnalysis, StemKind, StemPower};

/// Independent from the frozen version used by four-stem orders.
pub const ORDER_VERSION: u32 = 2;

const VOICE: usize = StemKind::Vocals.index();
const DRUMS: usize = StemKind::Drums.index();
const OTHER: usize = StemKind::Instruments.index();
const BASS: usize = StemKind::Bass.index();
const KEYS: usize = StemKind::Keys.index();
const SFX: usize = StemKind::Sfx.index();

fn sources<'a>(ctx: &PlanContext<'a>) -> Option<[&'a StemAnalysis; 2]> {
    let pair = [ctx.outgoing.stems.as_ref()?, ctx.incoming.stems.as_ref()?];
    pair.iter()
        .all(|s| s.six_lanes() && s.frames.first().is_some_and(|f| f.power.is_some()))
        .then_some(pair)
}

pub(super) fn ready(ctx: &PlanContext<'_>) -> bool {
    sources(ctx).is_some()
}

pub(super) fn unity() -> SixStemMix {
    SixStemMix {
        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
        incoming: std::array::from_fn(|_| Polyline::constant(1.)),
    }
}

/// Structural candidates such as drum pickups already carry a musical
/// intent. For an unarranged blend derive it from audible, active sources.
pub(super) fn arrange(ctx: &PlanContext<'_>, p: &mut MixPlan, ready: bool) {
    if !ready || sources(ctx).is_none() {
        if p.requires_stems {
            p.failure_reason = Some("Six-stem playback is not ready".into());
        }
        p.stem_mix = None;
        p.six_stem_mix = None;
        return;
    }
    if p.failure_reason.is_none() && p.stem_mix.is_none() && p.six_stem_mix.is_none() {
        intent::arrange(ctx, p);
    }
}

pub(super) fn finish(ctx: &PlanContext<'_>, p: &mut MixPlan, ready: bool) {
    let roles = p.stem_mix.take();
    let native = p.six_stem_mix.take();
    if !ready || p.failure_reason.is_some() {
        return;
    }
    let Some(pair) = sources(ctx) else { return };
    let n = p.overlap_end_bar();
    if n <= 0. || p.clock.nodes.len() < 2 {
        return;
    }
    // A structural transition such as a drums-only pickup already has
    // explicit entrance and exit times for each musical role. Use them as
    // constraints on all applicable lanes. An ordinary six-stem blend
    // already has its own independent controls from the candidate search.
    let has_intent = native.is_some() || roles.is_some();
    let mut mix = if let Some(native) = native {
        *native
    } else if let Some(roles) = roles {
        let route = |[v, d, o, b]: [Polyline; 4]| [v, d, o.clone(), b, o.clone(), o];
        SixStemMix {
            outgoing: route(roles.outgoing),
            incoming: route(roles.incoming),
        }
    } else {
        unity()
    };
    let grid = timing::grid(p, pair);
    // One pass per decision, without multiplying the phrase/key search.
    // Never change a vocal envelope, pitch, deck clock or chosen cue here.
    let shifted = bass::refine(p, pair, &grid, &mut mix);
    let linked = percussion::refine(p, &grid, &mut mix);
    let isolated = keys::refine(p, pair, &grid, &mut mix);
    if has_intent || shifted || linked || isolated {
        if let Some(summary) = &mut p.summary {
            summary.score -= signal::penalty(&grid, &mix);
        }
        p.requires_stems = true;
        p.six_stem_mix = Some(Box::new(mix));
    }
}

#[cfg(test)]
mod audit;
#[cfg(test)]
mod tests;
