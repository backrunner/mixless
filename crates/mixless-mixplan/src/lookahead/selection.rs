//! Different routes can share every source endpoint while sounding different.
//! Keep the existing native/held alternatives through musical ranking. Only
//! their future forecasts may be deduplicated, by exact carried state.
use super::carried_offset;
use crate::{score::Alignment, PlanContext};
use mixless_protocol::MixPlan;

pub(super) fn choose(
    ctx: &PlanContext<'_>,
    harmonic: bool,
    mut candidates: Vec<MixPlan>,
    alternatives: [MixPlan; 2],
    mut prepare: impl FnMut(&mut MixPlan),
    forecast: impl Fn(&MixPlan) -> Option<f32> + Sync,
) -> MixPlan {
    candidates.extend(alternatives);
    for p in &mut candidates {
        prepare(p);
    }
    let _ev = crate::level::evidence::Evidence::new(ctx.outgoing, ctx.incoming).enter();
    let priority = harmonic.then(|| crate::score::entrance_priority(ctx, &candidates));
    let mut best = candidates.remove(0);
    let current = |p: &MixPlan| {
        crate::order::audible_cost(p, ctx.outgoing, ctx.incoming, 0., 0.) + carried_offset(p, ctx)
    };
    let key = |p: &MixPlan| {
        [
            crate::established_entry(p, ctx.incoming).to_bits(),
            p.t_end_b.to_bits(),
            p.incoming_offset_end.rate.to_bits(),
            p.incoming_offset_end.pitch_semitones.to_bits(),
        ]
    };
    let alignment = |p: &MixPlan| {
        priority
            .as_ref()
            .map_or(Alignment::Unconfirmed, |rank| rank(p))
    };
    let (best_current, best_key, mut best_fit) =
        crate::experience::with_plan_eval(&best, ctx.outgoing, ctx.incoming, || {
            (current(&best), key(&best), alignment(&best))
        });
    let metas: Vec<_> = candidates
        .iter()
        .map(|p| {
            crate::experience::with_plan_eval(p, ctx.outgoing, ctx.incoming, || {
                (current(p), key(p), alignment(p))
            })
        })
        .collect();
    // Equal carried state implies an identical departure forecast. If every
    // alternative already costs at least as much now, none can improve the
    // result after adding that same nonnegative future cost. This also avoids
    // forecasting a sole route merely because it has duplicate representations.
    if best.failure_reason.is_none()
        && best_current.is_finite()
        && candidates.iter().zip(&metas).all(|(p, &(c, k, fit))| {
            p.failure_reason.is_some() || (k == best_key && c >= best_current && fit <= best_fit)
        })
    {
        return best;
    }
    if !candidates.is_empty() {
        let mut forecasts = Vec::new();
        let mut best_cost = if best.failure_reason.is_some() {
            f32::INFINITY
        } else {
            let future = forecast(&best);
            forecasts.push((best_key, future));
            if harmonic && future.is_none() {
                best_fit = Alignment::Unavailable;
            }
            best_current + 0.5 * future.unwrap_or(1.5)
        };
        // The first complete cost bounds useful forecasts. Remaining
        // departures are independent; compute each distinct carried state
        // once, then retain the original pruning, reduction and tie order.
        // Speculation is bounded by the existing entrance shortlist.
        let mut pending = Vec::new();
        for (p, &(c, k, fit)) in candidates.iter().zip(&metas) {
            if p.failure_reason.is_some() || fit < best_fit || (fit == best_fit && c >= best_cost) {
                continue;
            }
            if !forecasts.iter().any(|(old, _)| *old == k)
                && !pending.iter().any(|(old, _)| *old == k)
            {
                pending.push((k, p));
            }
        }
        let compute = |i: usize| (pending[i].0, forecast(pending[i].1));
        forecasts.extend(if cfg!(feature = "trace") {
            (0..pending.len()).map(compute).collect::<Vec<_>>()
        } else {
            crate::order::parallel::map(pending.len(), compute)
        });
        for (candidate, (cost, k, fit)) in candidates.into_iter().zip(metas) {
            if candidate.failure_reason.is_some()
                || fit < best_fit
                || (fit == best_fit && cost >= best_cost)
            {
                continue;
            }
            let future = forecasts
                .iter()
                .find(|(old, _)| *old == k)
                .expect("eligible departure was forecast")
                .1;
            // A key match cannot strand the next deck. Compare musical
            // costs within each reachable tier, retaining stable ties.
            let fit = if harmonic && future.is_none() {
                Alignment::Unavailable
            } else {
                fit
            };
            let cost = cost + 0.5 * future.unwrap_or(1.5);
            if fit > best_fit || (fit == best_fit && cost < best_cost - 0.0001) {
                best = candidate;
                best_fit = fit;
                best_cost = cost;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests;
