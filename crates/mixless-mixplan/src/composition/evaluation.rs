//! Fit actual routed controls in bounded batches. A score bound can
//! change measurement order, but the choice retains its original tie order.
use super::{Frame, Shape};
mod ranking;
use crate::PlanContext;
use mixless_protocol::MixPlan;
use ranking::{Job, Ranking};

pub(crate) struct Candidate {
    pub(super) shape: Shape,
    pub(super) base: f32,
    pub(super) lower_cost: f32,
    pub(super) measured: std::sync::OnceLock<Measurement>,
}

#[derive(Clone, Copy)]
pub(crate) struct Metrics {
    pub uncertainty: f32,
    pub arrival_debt: f32,
    pub loss_cost: Option<f32>,
    pub overlap: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub limit: f32,
    pub merit_deducted: bool,
    pub legacy_impossible: bool,
}

pub(crate) enum Outcome<T> {
    Best(T),
    ExceededBudget,
    Infeasible,
}

pub(super) enum Measurement {
    Complete(f32, f32, Metrics),
    Infeasible,
    // A feasible candidate exceeded this bound. A looser search must
    // finish measuring it before it can compete.
    AtLeast(f32),
}

impl Measurement {
    fn reuse(&self, cost_cap: f32, cutoff: f32) -> Option<Eval> {
        match *self {
            Self::Complete(merit, cost, metrics) if cost < cost_cap && merit < cutoff => {
                Some(Eval::Better(merit, cost, metrics))
            }
            Self::Complete(..) => Some(Eval::FeasibleOverBudget),
            Self::Infeasible => Some(Eval::Infeasible),
            Self::AtLeast(limit) if cutoff <= limit => Some(Eval::FeasibleOverBudget),
            Self::AtLeast(_) => None,
        }
    }
}

enum Eval {
    Better(f32, f32, Metrics),
    FeasibleOverBudget,
    BudgetSkippedPreCheck,
    Infeasible,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn choose(
    plan: &MixPlan,
    ctx: &PlanContext<'_>,
    frames: &[Frame],
    reference: [f32; 2],
    n: f32,
    manual: bool,
    arrival_loss: f32,
    budget: Option<Budget>,
    candidates: &[Candidate],
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
) -> Outcome<(MixPlan, f32, Metrics)> {
    let evidence = crate::evidence::Prepared::new(ctx, true);
    let prepared = super::render::Prepared::new(plan, ctx, frames, n);
    // A cached measurement or an early rejection needs no routed samples.
    // Only build this grid if a shape actually reaches the overlap checks.
    let grid = std::sync::OnceLock::new();
    let sources = || {
        std::sync::Arc::clone(grid.get_or_init(|| {
            crate::level::routed::SourceGrid::new(plan, ctx.outgoing, ctx.incoming)
        }))
    };

    let bar_sec = (prepared.clock_n / n.max(1.)).max(0.25);
    let cost_cap = budget.map_or(f32::INFINITY, |b| b.limit);
    let merit_cap = budget
        .filter(|b| b.merit_deducted)
        .map_or(f32::INFINITY, |b| b.limit);
    let track_legacy_fallback = budget.is_some_and(|b| !b.legacy_impossible);
    let mut any_feasible = false;
    let mut budget_skipped: Vec<usize> = Vec::new();
    let solo_mute = |shape: &Shape| -> Option<f32> {
        if manual {
            return Some(0.);
        }
        let out_done = shape[0].iter().map(|f| f.end).fold(0.0f32, f32::max);
        let voice_open = shape[1][0].start.min(n);
        let solo_muted_voice_bars = if voice_open > out_done + 0.25 {
            let lo_bound = out_done + 0.25;
            let lo = prepared.voices[1].partition_point(|&(u, _)| u <= lo_bound);
            let muted_frames = prepared.voices[1][lo..].partition_point(|&(u, _)| u < voice_open);
            (muted_frames as f32 * 0.05) / bar_sec
        } else {
            0.
        };
        if solo_muted_voice_bars > 2.0 {
            return None;
        }
        Some(0.06 * (solo_muted_voice_bars - 0.5).max(0.))
    };
    let prepared_peaks = super::arrival::PreparedPeaks::new(plan, ctx, reference, n);
    let has_loops = plan.lanes.loop_a.is_some() || plan.lanes.loop_b.is_some();
    let can_defer_lanes = !has_loops && n >= 2. && prepared_peaks.all_on_grid32;
    let eligible = |buffers: &super::render::Scratch, shape: &Shape| {
        crate::melody::preserved_for_shape(shape, plan, ctx, n)
            && (cfg!(feature = "trace")
                || !grid.get().is_some_and(|g| {
                    super::screening::rejects(&buffers.failures, shape, plan, ctx, n, g, reference)
                }))
    };
    let check_feasible = |scratch: &mut Option<MixPlan>,
                          buffers: &mut super::render::Scratch,
                          shape: &Shape|
     -> bool {
        if !eligible(buffers, shape) {
            return false;
        }
        if can_defer_lanes {
            let Some(complete) =
                super::render::render_projection(plan, frames, shape, &prepared, buffers)
            else {
                return false;
            };
            if complete {
                return crate::level::routed::with_projection(
                    plan,
                    ctx.outgoing,
                    ctx.incoming,
                    Some(sources()),
                    Some(buffers.projection.clone()),
                    || {
                        let overlap = crate::experience::overlap_with_reference(
                            plan,
                            ctx.outgoing,
                            ctx.incoming,
                            reference,
                        );
                        if !manual && overlap < 1. {
                            return false;
                        }
                        prepared_peaks.preserved(plan, ctx, reference)
                            && crate::foreground::preserved_without_melody(
                                plan,
                                ctx,
                                &buffers.projection,
                                &mut buffers.failures,
                            )
                    },
                );
            }
        }
        let scratch = scratch.get_or_insert_with(|| plan.clone());
        if super::render::apply_prepared_compact(scratch, frames, shape, &prepared, buffers)
            .is_none()
        {
            return false;
        }
        crate::level::routed::with_projection(
            scratch,
            ctx.outgoing,
            ctx.incoming,
            Some(sources()),
            Some(buffers.projection.clone()),
            || {
                let overlap = crate::experience::overlap_with_reference(
                    scratch,
                    ctx.outgoing,
                    ctx.incoming,
                    reference,
                );
                if !manual && overlap < 1. {
                    return false;
                }
                if !prepared_peaks.preserved(scratch, ctx, reference)
                    || !crate::foreground::preserved_without_melody(
                        scratch,
                        ctx,
                        &buffers.projection,
                        &mut buffers.failures,
                    )
                {
                    return false;
                }
                if has_loops && !crate::experience::genuine(scratch, ctx) {
                    return false;
                }
                true
            },
        )
    };
    let measure = |scratch: &mut Option<MixPlan>,
                   buffers: &mut super::render::Scratch,
                   candidate: &Candidate,
                   solo_mute_cost: f32,
                   cutoff: f32|
     -> Eval {
        if !eligible(buffers, &candidate.shape) {
            return Eval::Infeasible;
        }
        if can_defer_lanes {
            let Some(complete) = super::render::render_projection(
                plan,
                frames,
                &candidate.shape,
                &prepared,
                buffers,
            ) else {
                return Eval::Infeasible;
            };
            if complete {
                enum StageA {
                    Done(Eval),
                    NeedContinuity {
                        overlap: f32,
                        cost: f32,
                        uncertainty: f32,
                        arrival_debt: f32,
                        body: f32,
                    },
                }
                let stage_a = crate::level::routed::with_projection(
                    plan,
                    ctx.outgoing,
                    ctx.incoming,
                    Some(sources()),
                    Some(buffers.projection.clone()),
                    || {
                        let overlap = crate::experience::overlap_with_reference(
                            plan,
                            ctx.outgoing,
                            ctx.incoming,
                            reference,
                        );
                        if !manual && overlap < 1. {
                            return StageA::Done(Eval::Infeasible);
                        }
                        let deduction = duration_reward(n) - duration_reward(overlap);
                        let short_cost = super::short_blend_deficit(overlap, n, manual);
                        let cost = candidate.base + deduction.max(0.) + short_cost + solo_mute_cost;
                        if cost >= cost_cap || cost + arrival_loss >= cutoff {
                            return StageA::Done(Eval::BudgetSkippedPreCheck);
                        }
                        if !prepared_peaks.preserved(plan, ctx, reference)
                            || !crate::foreground::preserved_without_melody(
                                plan,
                                ctx,
                                &buffers.projection,
                                &mut buffers.failures,
                            )
                        {
                            return StageA::Done(Eval::Infeasible);
                        }
                        let uncertainty = crate::foreground::uncertainty(plan, ctx);
                        if cost + uncertainty + arrival_loss >= cutoff {
                            return StageA::Done(Eval::FeasibleOverBudget);
                        }
                        let arrival_debt = crate::experience::arrival_debt(plan, ctx.incoming);
                        if cost + uncertainty + arrival_debt + arrival_loss >= cutoff {
                            return StageA::Done(Eval::FeasibleOverBudget);
                        }
                        if manual {
                            let merit = cost + uncertainty + arrival_debt;
                            return StageA::Done(if merit >= cutoff {
                                Eval::FeasibleOverBudget
                            } else {
                                Eval::Better(
                                    merit,
                                    cost,
                                    Metrics {
                                        uncertainty,
                                        arrival_debt,
                                        loss_cost: None,
                                        overlap,
                                    },
                                )
                            });
                        }
                        let body = crate::energy::loss_cost_body(
                            plan,
                            ctx.outgoing,
                            ctx.incoming,
                            reference,
                            n,
                        );
                        if cost + uncertainty + arrival_debt + (body + arrival_loss) >= cutoff {
                            return StageA::Done(Eval::FeasibleOverBudget);
                        }
                        if body >= 0.18 {
                            let loss = body + arrival_loss;
                            let merit = cost + uncertainty + arrival_debt + loss;
                            return StageA::Done(if merit >= cutoff {
                                Eval::FeasibleOverBudget
                            } else {
                                Eval::Better(
                                    merit,
                                    cost,
                                    Metrics {
                                        uncertainty,
                                        arrival_debt,
                                        loss_cost: Some(loss),
                                        overlap,
                                    },
                                )
                            });
                        }
                        StageA::NeedContinuity {
                            overlap,
                            cost,
                            uncertainty,
                            arrival_debt,
                            body,
                        }
                    },
                );
                match stage_a {
                    StageA::Done(eval) => return eval,
                    StageA::NeedContinuity {
                        overlap,
                        cost,
                        uncertainty,
                        arrival_debt,
                        body,
                    } => {
                        let scratch = scratch.get_or_insert_with(|| plan.clone());
                        if super::render::apply_prepared_compact(
                            scratch,
                            frames,
                            &candidate.shape,
                            &prepared,
                            buffers,
                        )
                        .is_none()
                        {
                            return Eval::Infeasible;
                        }
                        let gap = crate::level::routed::with_projection(
                            scratch,
                            ctx.outgoing,
                            ctx.incoming,
                            Some(sources()),
                            Some(buffers.projection.clone()),
                            || {
                                crate::experience::continuity(scratch, ctx.outgoing, ctx.incoming)
                                    .map_or(0., |c| c.gap_cost())
                            },
                        );
                        let loss = body.max(gap) + arrival_loss;
                        let merit = cost + uncertainty + arrival_debt + loss;
                        if merit >= cutoff {
                            return Eval::FeasibleOverBudget;
                        }
                        return Eval::Better(
                            merit,
                            cost,
                            Metrics {
                                uncertainty,
                                arrival_debt,
                                loss_cost: Some(loss),
                                overlap,
                            },
                        );
                    }
                }
            }
        }
        let scratch = scratch.get_or_insert_with(|| plan.clone());
        if super::render::apply_prepared_compact(
            scratch,
            frames,
            &candidate.shape,
            &prepared,
            buffers,
        )
        .is_none()
        {
            return Eval::Infeasible;
        }
        crate::level::routed::with_projection(
            scratch,
            ctx.outgoing,
            ctx.incoming,
            Some(sources()),
            Some(buffers.projection.clone()),
            || {
                let overlap = crate::experience::overlap_with_reference(
                    scratch,
                    ctx.outgoing,
                    ctx.incoming,
                    reference,
                );
                if !manual && overlap < 1. {
                    return Eval::Infeasible;
                }
                let deduction = duration_reward(n) - duration_reward(overlap);
                let short_cost = super::short_blend_deficit(overlap, n, manual);
                let cost = candidate.base + deduction.max(0.) + short_cost + solo_mute_cost;
                // `uncertainty`, `arrival_debt`, and `loss_cost - arrival_loss`
                // are all nonnegative finite terms; prune before the expensive
                // `arrival`/`foreground` scans once the running sum cannot win.
                if cost >= cost_cap || cost + arrival_loss >= cutoff {
                    return Eval::BudgetSkippedPreCheck;
                }
                if !prepared_peaks.preserved(scratch, ctx, reference)
                    || !crate::foreground::preserved_without_melody(
                        scratch,
                        ctx,
                        &buffers.projection,
                        &mut buffers.failures,
                    )
                {
                    return Eval::Infeasible;
                }
                if has_loops && !crate::experience::genuine(scratch, ctx) {
                    return Eval::Infeasible;
                }
                let uncertainty = crate::foreground::uncertainty(scratch, ctx);
                if cost + uncertainty + arrival_loss >= cutoff {
                    return Eval::FeasibleOverBudget;
                }
                let arrival_debt = crate::experience::arrival_debt(scratch, ctx.incoming);
                if cost + uncertainty + arrival_debt + arrival_loss >= cutoff {
                    return Eval::FeasibleOverBudget;
                }
                let loss = if manual {
                    None
                } else {
                    match crate::energy::loss_cost_bounded(
                        scratch,
                        ctx.outgoing,
                        ctx.incoming,
                        reference,
                        arrival_loss,
                        cost + uncertainty + arrival_debt,
                        cutoff,
                    ) {
                        Some(v) => Some(v),
                        None => return Eval::FeasibleOverBudget,
                    }
                };
                let merit = cost + uncertainty + arrival_debt + loss.unwrap_or(0.);
                if merit >= cutoff {
                    return Eval::FeasibleOverBudget;
                }
                Eval::Better(
                    merit,
                    cost,
                    Metrics {
                        uncertainty,
                        arrival_debt,
                        loss_cost: loss,
                        overlap,
                    },
                )
            },
        )
    };
    let evaluate_into = |scratch: &mut Option<MixPlan>,
                         buffers: &mut super::render::Scratch,
                         candidate: &Candidate,
                         solo_mute_cost: f32,
                         cutoff: f32| {
        if let Some(hit) = candidate
            .measured
            .get()
            .and_then(|m| m.reuse(cost_cap, cutoff))
        {
            return hit;
        }
        let result = measure(scratch, buffers, candidate, solo_mute_cost, cutoff);
        match result {
            Eval::Better(merit, cost, metrics) => {
                let _ = candidate
                    .measured
                    .set(Measurement::Complete(merit, cost, metrics));
            }
            Eval::Infeasible => {
                let _ = candidate.measured.set(Measurement::Infeasible);
            }
            Eval::FeasibleOverBudget => {
                let _ = candidate.measured.set(Measurement::AtLeast(cutoff));
            }
            Eval::BudgetSkippedPreCheck => {}
        }
        result
    };
    let mut final_buffers = super::render::Scratch::default();
    let mut serial_scratch: Option<MixPlan> = None;
    const MIN_SORT: usize = 32;
    let floor = if !cfg!(feature = "trace") && candidates.len() >= MIN_SORT {
        crate::experience::ArrivalFloor::new(plan, ctx.incoming)
    } else {
        None
    };
    let mut jobs = Vec::with_capacity(candidates.len());
    for (index, c) in candidates.iter().enumerate() {
        if matches!(c.measured.get(), Some(Measurement::Infeasible)) {
            continue;
        }
        let Some(solo) = solo_mute(&c.shape) else {
            continue;
        };
        let base = c.lower_cost + solo;
        // Same addition order as merit, omitting nonnegative uncertainty.
        let debt = floor.as_ref().map_or(0., |f| f.minimum(&c.shape[1]));
        let lower = base + debt + arrival_loss;
        if base >= cost_cap || lower >= merit_cap {
            if track_legacy_fallback {
                budget_skipped.push(index);
            }
        } else {
            jobs.push(Job { index, solo, lower });
        }
    }
    // A short list rarely repays a sort. Trace keeps the reference order.
    let mut by_cost = !cfg!(feature = "trace") && jobs.len() >= MIN_SORT;
    if by_cost {
        jobs.sort_unstable_by(|a, b| a.lower.total_cmp(&b.lower).then(a.index.cmp(&b.index)));
    }
    let workers = crate::order::parallel::workers();
    let best = loop {
        let mut ranked = Ranking::new(merit_cap, by_cost);
        let mut first = 0;
        let mut batch = 1;
        while first < jobs.len() {
            if by_cost && jobs[first].lower >= ranked.bound {
                break;
            }
            let end = (first + batch).min(jobs.len());
            let chunk = &jobs[first..end];
            let run = |scratch: &mut Option<MixPlan>,
                       buffers: &mut super::render::Scratch,
                       j: Job,
                       bound: f32| {
                evaluate_into(scratch, buffers, &candidates[j.index], j.solo, bound)
            };
            let mut accept = |ranked: &mut Ranking, j: Job, result: Eval| match result {
                Eval::Better(merit, cost, metrics) => ranked.record(j, merit, cost, metrics),
                Eval::Infeasible => {}
                Eval::FeasibleOverBudget => any_feasible = true,
                Eval::BudgetSkippedPreCheck => {
                    if track_legacy_fallback && !any_feasible {
                        budget_skipped.push(j.index);
                    }
                }
            };
            if cfg!(feature = "trace") || chunk.len() <= 8 || crate::order::parallel::busy() {
                for &j in chunk {
                    if j.lower >= ranked.bound {
                        continue;
                    }
                    let result = run(&mut serial_scratch, &mut final_buffers, j, ranked.bound);
                    accept(&mut ranked, j, result);
                }
            } else {
                let bound = ranked.bound;
                let size = chunk.len().div_ceil(workers).max(6);
                let groups = crate::order::parallel::map(chunk.len().div_ceil(size), |i| {
                    evidence.run(|| {
                        let mut scratch: Option<MixPlan> = None;
                        let mut buffers = super::render::Scratch::default();
                        chunk[i * size..((i + 1) * size).min(chunk.len())]
                            .iter()
                            .copied()
                            .filter(|j| j.lower < bound)
                            .map(|j| (j, run(&mut scratch, &mut buffers, j, bound)))
                            .collect::<Vec<_>>()
                    })
                });
                for (j, result) in groups.into_iter().flatten() {
                    accept(&mut ranked, j, result);
                }
            }
            first = end;
            batch = (batch * 2).min(2 * workers);
        }
        match ranked.finish(merit_cap) {
            Ok(result) => {
                break result.map(|(i, cost, metrics)| (candidates[i].shape, cost, metrics))
            }
            Err(()) => {
                by_cost = false;
                jobs.sort_unstable_by_key(|j| j.index);
            }
        }
    };
    let Some((shape, cost, metrics)) = best else {
        let Some(b) = budget else {
            return Outcome::Infeasible;
        };
        if b.legacy_impossible || any_feasible {
            return Outcome::ExceededBudget;
        }
        if !budget_skipped.is_empty() {
            for idx in budget_skipped {
                let candidate = &candidates[idx];
                let feasible = match candidate.measured.get() {
                    Some(Measurement::Infeasible) => false,
                    Some(_) => true,
                    None => {
                        check_feasible(&mut serial_scratch, &mut final_buffers, &candidate.shape)
                    }
                };
                if feasible {
                    return Outcome::ExceededBudget;
                }
            }
        }
        return Outcome::Infeasible;
    };
    let mut rendered = plan.clone();
    if super::render::apply_prepared(&mut rendered, frames, &shape, &prepared, &mut final_buffers)
        .is_none()
        || super::render::apply_description(&mut rendered, frames, &shape).is_none()
    {
        return Outcome::Infeasible;
    }
    Outcome::Best((rendered, cost, metrics))
}
