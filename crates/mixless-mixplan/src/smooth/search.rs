//! Entrance shortlisting has an independent score bound for each incoming
//! point. Distribute those lanes, retaining each lane's original exit order.
//! This preserves pruning exactly, unlike splitting a global-bound search.
use crate::{PlanContext, PlannerOptions};
use mixless_protocol::{MixPlan, TransitionMode};

type Scored = Option<(f32, MixPlan)>;

pub(super) fn entrances(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
) -> (Scored, Vec<Scored>) {
    let evidence = crate::evidence::Prepared::new(ctx, options.stem_playback);
    let workers = crate::order::parallel::workers();
    let max_batch = (2 * workers).max(1);
    let results = crate::order::parallel::map(ins.len(), |input_index| {
        evidence.run(|| {
            let input = ins[input_index];
            let job = |out_index: usize, floor: Option<f32>| {
                let out = outs[out_index];
                let mut selected: Option<((usize, usize, usize, usize), f32, MixPlan)> = None;
                let mut prep_blocked = false;
                for (mode_index, mode) in [
                    TransitionMode::BeatBlend,
                    TransitionMode::LoopRoll,
                    TransitionMode::PhraseBridge,
                ]
                .into_iter()
                .enumerate()
                {
                    for (length_index, length) in
                        crate::duration::candidates(ctx, options, out, input, mode)
                            .into_iter()
                            .enumerate()
                    {
                        let bound = selected.as_ref().map(|p| p.1).or(floor);
                        let (plan, blocked) = super::candidate::pair_tracked(
                            ctx,
                            options,
                            out,
                            input,
                            mode,
                            length,
                            bound.unwrap_or(-1.),
                        );
                        prep_blocked |= blocked;
                        if let Some(plan) = plan {
                            let merit = crate::experience::merit(&plan, ctx.outgoing, ctx.incoming);
                            if bound.is_none_or(|old| merit > old) {
                                selected = Some((
                                    (out_index, input_index, mode_index, length_index),
                                    merit,
                                    plan,
                                ));
                            }
                        }
                    }
                }
                (selected, prep_blocked)
            };
            let mut best: Option<((usize, usize, usize, usize), f32, MixPlan)> = None;
            let mut start = 0;
            let mut batch = 1;
            while start < outs.len() {
                let effective = if crate::order::parallel::saturated() {
                    1
                } else {
                    batch
                };
                let end = (start + effective).min(outs.len());
                let floor = best.as_ref().map(|p| p.1);
                let batch_results = if end - start == 1 {
                    vec![job(start, floor)]
                } else {
                    crate::order::parallel::map(end - start, |i| {
                        evidence.run(|| job(start + i, floor))
                    })
                };
                for (i, (result, prep_blocked)) in batch_results.into_iter().enumerate() {
                    let current = best.as_ref().map(|p| p.1);
                    let result =
                        if !prep_blocked || current.map(f32::to_bits) == floor.map(f32::to_bits) {
                            result
                        } else {
                            job(start + i, current).0
                        };
                    if let Some((order_key, merit, plan)) = result {
                        if best.as_ref().is_none_or(|old| merit > old.1) {
                            best = Some((order_key, merit, plan));
                        }
                    }
                }
                start = end;
                if best.is_some() || start >= 2 {
                    batch = (batch * 2).min(max_batch);
                }
            }
            best
        })
    });
    // Equal scores belong to the earliest candidate in the original
    // exit/input/mode/length traversal, not whichever worker finishes first.
    let mut best: Option<&((usize, usize, usize, usize), f32, MixPlan)> = None;
    for p in results.iter().flatten() {
        if best.is_none_or(|old| p.1 > old.1 || p.1 == old.1 && p.0 < old.0) {
            best = Some(p);
        }
    }
    let best = best.map(|p| (p.1, p.2.clone()));
    (
        best,
        results
            .into_iter()
            .map(|p| p.map(|(_, score, plan)| (score, plan)))
            .collect(),
    )
}

/// Batches contain independent exit/entry anchors. Each anchor keeps its
/// original mode/length traversal and improves its own snapshot bound. A
/// resolved prefix can change which fallback is attempted: a pruned direct
/// plan may open a prepared plan. Replay stale anchors with the resolved bound,
/// including failures, instead of assuming pruning only removes candidates.
/// Reduce in traversal order so ties never depend on worker completion.
/// Start serially until an incumbent
/// exists (the initial -1 sentinel need not bound every penalized merit).
pub(super) fn single(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
) -> Scored {
    single_with_batch(
        ctx,
        options,
        outs,
        ins,
        2 * crate::order::parallel::workers(),
    )
}

fn single_with_batch(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
    max_batch: usize,
) -> Scored {
    let evidence = crate::evidence::Prepared::new(ctx, options.stem_playback);
    let mut best: Scored = None;
    let count = outs.len() * ins.len();
    let mut start = 0;
    let mut batch = 1;
    while start < count {
        let effective = if crate::order::parallel::saturated() {
            1
        } else {
            batch
        };
        let end = (start + effective).min(count);
        let floor = best.as_ref().map(|p| p.0);
        let job = |index: usize, floor: Option<f32>| {
            let out = outs[index / ins.len()];
            let input = ins[index % ins.len()];
            let mut selected: Scored = None;
            let mut prep_blocked = false;
            for mode in [
                TransitionMode::BeatBlend,
                TransitionMode::LoopRoll,
                TransitionMode::PhraseBridge,
            ] {
                for length in crate::duration::candidates(ctx, options, out, input, mode) {
                    let bound = selected.as_ref().map(|p| p.0).or(floor);
                    let (plan, blocked) = super::candidate::pair_tracked(
                        ctx,
                        options,
                        out,
                        input,
                        mode,
                        length,
                        bound.unwrap_or(-1.),
                    );
                    prep_blocked |= blocked;
                    if let Some(plan) = plan {
                        let merit = crate::experience::merit(&plan, ctx.outgoing, ctx.incoming);
                        if bound.is_none_or(|old| merit > old) {
                            selected = Some((merit, plan));
                        }
                    }
                }
            }
            (selected, prep_blocked)
        };
        let results = if end - start == 1 {
            vec![job(start, floor)]
        } else {
            crate::order::parallel::map(end - start, |i| evidence.run(|| job(start + i, floor)))
        };
        for (i, (result, prep_blocked)) in results.into_iter().enumerate() {
            let current = best.as_ref().map(|p| p.0);
            let result = if !prep_blocked || current.map(f32::to_bits) == floor.map(f32::to_bits) {
                result
            } else {
                job(start + i, current).0
            };
            if let Some((merit, plan)) = result {
                if best.as_ref().is_none_or(|old| merit > old.0) {
                    best = Some((merit, plan));
                }
            }
        }
        start = end;
        if best.is_some() || start >= 2 {
            batch = (batch * 2).min(max_batch.max(1));
        }
    }
    best
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
