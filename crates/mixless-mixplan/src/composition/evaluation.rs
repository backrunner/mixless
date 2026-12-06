//! Fit actual routed controls in bounded parallel batches. Each batch uses
//! the last resolved prefix's bound, then reduces strictly in input order.
//! Recheck that bound during reduction, preserving serial pruning exactly.
use super::{Frame, Shape};
use crate::PlanContext;
use mixless_protocol::MixPlan;

pub(super) struct Candidate {
    pub shape: Shape,
    pub base: f32,
    pub lower_cost: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct Metrics {
    pub uncertainty: f32,
    pub arrival_debt: f32,
    pub loss_cost: Option<f32>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn choose(
    plan: &MixPlan,
    ctx: &PlanContext<'_>,
    frames: &[Frame],
    reference: [f32; 2],
    n: f32,
    manual: bool,
    candidates: &[Candidate],
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
) -> Option<(MixPlan, f32, Metrics)> {
    let evidence = crate::evidence::Prepared::new(ctx, true);
    let prepared = super::render::Prepared::new(plan, ctx, frames, n);
    let sources = crate::level::routed::SourceGrid::new(plan, ctx.outgoing, ctx.incoming);
    let mut best: Option<(Shape, f32, Metrics)> = None;
    let mut best_merit = f32::INFINITY;
    let evaluate_into = |scratch: &mut MixPlan,
                         buffers: &mut super::render::Scratch,
                         candidate: &Candidate,
                         cutoff: f32|
     -> Option<(f32, f32, Metrics)> {
        super::render::apply_prepared_compact(
            scratch,
            frames,
            &candidate.shape,
            &prepared,
            buffers,
        )?;
        crate::level::routed::with_plan_sources(
            scratch,
            ctx.outgoing,
            ctx.incoming,
            Some(std::sync::Arc::clone(&sources)),
            || {
                if !super::arrival::preserved(scratch, ctx, reference)
                    || !crate::foreground::preserved(scratch, ctx)
                    || !crate::experience::genuine(scratch, ctx)
                {
                    return None;
                }
                let overlap = crate::experience::overlap_with_reference(
                    scratch,
                    ctx.outgoing,
                    ctx.incoming,
                    reference,
                );
                if !manual && overlap < 1. {
                    return None;
                }
                let deduction = duration_reward(n) - duration_reward(overlap);
                let cost = candidate.base + deduction.max(0.);
                // `uncertainty`, `arrival_debt`, and `loss_cost` are all
                // nonnegative finite terms; prune once the running sum already
                // cannot beat the resolved prefix bound.
                if cost >= cutoff {
                    return None;
                }
                let uncertainty = crate::foreground::uncertainty(scratch, ctx);
                if cost + uncertainty >= cutoff {
                    return None;
                }
                let arrival_debt = crate::experience::arrival_debt(scratch, ctx.incoming);
                if cost + uncertainty + arrival_debt >= cutoff {
                    return None;
                }
                let loss = if manual {
                    None
                } else {
                    Some(crate::energy::loss_cost(
                        scratch,
                        ctx.outgoing,
                        ctx.incoming,
                    ))
                };
                let merit = cost + uncertainty + arrival_debt + loss.unwrap_or(0.);
                if merit >= cutoff {
                    return None;
                }
                Some((
                    merit,
                    cost,
                    Metrics {
                        uncertainty,
                        arrival_debt,
                        loss_cost: loss,
                    },
                ))
            },
        )
    };
    // When outer parallelism already keeps workers busy, serial evaluation
    // avoids speculative waste and Rayon contention while keeping identical order.
    let mut final_buffers = super::render::Scratch::default();
    if cfg!(feature = "trace") || crate::order::parallel::busy() || candidates.len() <= 8 {
        let mut scratch = plan.clone();
        for c in candidates {
            let cutoff = best_merit - 1e-4;
            if c.lower_cost >= cutoff {
                continue;
            }
            if let Some((merit, cost, metrics)) =
                evaluate_into(&mut scratch, &mut final_buffers, c, cutoff)
            {
                best_merit = merit;
                best = Some((c.shape, cost, metrics));
            }
        }
    } else {
        let workers = crate::order::parallel::workers();
        let max_batch = 2 * workers;
        let mut start = 0;
        let mut batch = 1;
        let mut serial_scratch: Option<MixPlan> = None;
        while start < candidates.len() {
            let end = (start + batch).min(candidates.len());
            let cutoff = best_merit - 1e-4;
            let pending: Vec<_> = candidates[start..end]
                .iter()
                .filter(|c| c.lower_cost < cutoff)
                .collect();
            if pending.len() <= 8 || crate::order::parallel::busy() {
                let scratch = serial_scratch.get_or_insert_with(|| plan.clone());
                for c in pending {
                    let cutoff = best_merit - 1e-4;
                    if c.lower_cost >= cutoff {
                        continue;
                    }
                    if let Some((merit, cost, metrics)) =
                        evaluate_into(scratch, &mut final_buffers, c, cutoff)
                    {
                        best_merit = merit;
                        best = Some((c.shape, cost, metrics));
                    }
                }
            } else {
                let chunk = pending.len().div_ceil(workers).max(6);
                let chunks = pending.len().div_ceil(chunk);
                let results = crate::order::parallel::map(chunks, |i| {
                    let part = &pending[i * chunk..((i + 1) * chunk).min(pending.len())];
                    evidence.run(|| {
                        let mut scratch = plan.clone();
                        let mut buffers = super::render::Scratch::default();
                        let mut out = Vec::new();
                        for &c in part {
                            if let Some((merit, cost, metrics)) =
                                evaluate_into(&mut scratch, &mut buffers, c, cutoff)
                            {
                                out.push((c.lower_cost, merit, c.shape, cost, metrics));
                            }
                        }
                        out
                    })
                });
                for (lower_cost, merit, shape, cost, metrics) in results.into_iter().flatten() {
                    if lower_cost >= best_merit - 1e-4 {
                        continue;
                    }
                    if merit < best_merit - 1e-4 {
                        best = Some((shape, cost, metrics));
                        best_merit = merit;
                    }
                }
            }
            start = end;
            batch = (batch * 2).min(max_batch);
        }
    }
    let (shape, cost, metrics) = best?;
    let mut rendered = plan.clone();
    super::render::apply_prepared(&mut rendered, frames, &shape, &prepared, &mut final_buffers)?;
    super::render::apply_description(&mut rendered, frames, &shape)?;
    Some((rendered, cost, metrics))
}
