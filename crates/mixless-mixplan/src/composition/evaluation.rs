//! Fit actual routed controls in bounded parallel batches. Each batch uses
//! the last resolved prefix's bound, then reduces strictly in input order.
//! Recheck that bound during reduction, preserving serial pruning exactly.
use super::{Frame, Shape};
use crate::PlanContext;
use mixless_protocol::MixPlan;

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
    let mut best: Option<(Shape, f32, Metrics)> = None;
    let mut best_merit = f32::INFINITY;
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
    let check_feasible =
        |scratch: &mut MixPlan, buffers: &mut super::render::Scratch, shape: &Shape| -> bool {
            if !crate::melody::preserved_for_shape(shape, plan, ctx, n) {
                return false;
            }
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
                    if !super::arrival::preserved(scratch, ctx, reference)
                        || !crate::foreground::preserved_without_melody(
                            scratch,
                            ctx,
                            &buffers.projection,
                        )
                    {
                        return false;
                    }
                    if (scratch.lanes.loop_a.is_some() || scratch.lanes.loop_b.is_some())
                        && !crate::experience::genuine(scratch, ctx)
                    {
                        return false;
                    }
                    true
                },
            )
        };
    let measure = |scratch: &mut MixPlan,
                   buffers: &mut super::render::Scratch,
                   candidate: &Candidate,
                   solo_mute_cost: f32,
                   cutoff: f32|
     -> Eval {
        if !crate::melody::preserved_for_shape(&candidate.shape, plan, ctx, n) {
            return Eval::Infeasible;
        }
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
                if !super::arrival::preserved(scratch, ctx, reference)
                    || !crate::foreground::preserved_without_melody(
                        scratch,
                        ctx,
                        &buffers.projection,
                    )
                {
                    return Eval::Infeasible;
                }
                if (scratch.lanes.loop_a.is_some() || scratch.lanes.loop_b.is_some())
                    && !crate::experience::genuine(scratch, ctx)
                {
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
    let evaluate_into = |scratch: &mut MixPlan,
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
    // When outer parallelism already keeps workers busy, serial evaluation
    // avoids speculative waste and Rayon contention while keeping identical order.
    let mut final_buffers = super::render::Scratch::default();
    let mut serial_scratch: Option<MixPlan> = None;
    if cfg!(feature = "trace") || crate::order::parallel::busy() || candidates.len() <= 8 {
        let scratch = serial_scratch.get_or_insert_with(|| plan.clone());
        for (idx, c) in candidates.iter().enumerate() {
            let eff_cutoff = (best_merit - 1e-4).min(merit_cap);
            if c.lower_cost >= cost_cap || c.lower_cost + arrival_loss >= eff_cutoff {
                if track_legacy_fallback
                    && best.is_none()
                    && !any_feasible
                    && solo_mute(&c.shape).is_some()
                {
                    budget_skipped.push(idx);
                }
                continue;
            }
            let Some(solo_mute_cost) = solo_mute(&c.shape) else {
                continue;
            };
            if c.lower_cost + solo_mute_cost >= cost_cap
                || c.lower_cost + solo_mute_cost + arrival_loss >= eff_cutoff
            {
                if track_legacy_fallback && best.is_none() && !any_feasible {
                    budget_skipped.push(idx);
                }
                continue;
            }
            match evaluate_into(scratch, &mut final_buffers, c, solo_mute_cost, eff_cutoff) {
                Eval::Better(merit, cost, metrics) => {
                    best_merit = merit;
                    best = Some((c.shape, cost, metrics));
                }
                Eval::FeasibleOverBudget => {
                    any_feasible = true;
                }
                Eval::BudgetSkippedPreCheck => {
                    if track_legacy_fallback && best.is_none() && !any_feasible {
                        budget_skipped.push(idx);
                    }
                }
                Eval::Infeasible => {}
            }
        }
    } else {
        let workers = crate::order::parallel::workers();
        let max_batch = 2 * workers;
        let mut start = 0;
        let mut batch = 1;
        while start < candidates.len() {
            let end = (start + batch).min(candidates.len());
            let eff_cutoff = (best_merit - 1e-4).min(merit_cap);
            let mut pending: Vec<(usize, &Candidate, f32)> = Vec::new();
            for (offset, c) in candidates[start..end].iter().enumerate() {
                let idx = start + offset;
                if c.lower_cost >= cost_cap || c.lower_cost + arrival_loss >= eff_cutoff {
                    if track_legacy_fallback
                        && best.is_none()
                        && !any_feasible
                        && solo_mute(&c.shape).is_some()
                    {
                        budget_skipped.push(idx);
                    }
                    continue;
                }
                let Some(solo_mute_cost) = solo_mute(&c.shape) else {
                    continue;
                };
                if c.lower_cost + solo_mute_cost >= cost_cap
                    || c.lower_cost + solo_mute_cost + arrival_loss >= eff_cutoff
                {
                    if track_legacy_fallback && best.is_none() && !any_feasible {
                        budget_skipped.push(idx);
                    }
                    continue;
                }
                pending.push((idx, c, solo_mute_cost));
            }
            if pending.len() <= 8 || crate::order::parallel::busy() {
                let scratch = serial_scratch.get_or_insert_with(|| plan.clone());
                for (idx, c, solo_mute_cost) in pending {
                    let eff_cutoff = (best_merit - 1e-4).min(merit_cap);
                    if c.lower_cost + solo_mute_cost >= cost_cap
                        || c.lower_cost + solo_mute_cost + arrival_loss >= eff_cutoff
                    {
                        if track_legacy_fallback && best.is_none() && !any_feasible {
                            budget_skipped.push(idx);
                        }
                        continue;
                    }
                    match evaluate_into(scratch, &mut final_buffers, c, solo_mute_cost, eff_cutoff)
                    {
                        Eval::Better(merit, cost, metrics) => {
                            best_merit = merit;
                            best = Some((c.shape, cost, metrics));
                        }
                        Eval::FeasibleOverBudget => {
                            any_feasible = true;
                        }
                        Eval::BudgetSkippedPreCheck => {
                            if track_legacy_fallback && best.is_none() && !any_feasible {
                                budget_skipped.push(idx);
                            }
                        }
                        Eval::Infeasible => {}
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
                        let mut feasible = false;
                        let mut skipped = Vec::new();
                        for &(idx, c, solo_mute_cost) in part {
                            match evaluate_into(
                                &mut scratch,
                                &mut buffers,
                                c,
                                solo_mute_cost,
                                eff_cutoff,
                            ) {
                                Eval::Better(merit, cost, metrics) => {
                                    out.push((
                                        c.lower_cost + solo_mute_cost + arrival_loss,
                                        merit,
                                        c.shape,
                                        cost,
                                        metrics,
                                    ));
                                }
                                Eval::FeasibleOverBudget => {
                                    feasible = true;
                                }
                                Eval::BudgetSkippedPreCheck => {
                                    if track_legacy_fallback {
                                        skipped.push(idx);
                                    }
                                }
                                Eval::Infeasible => {}
                            }
                        }
                        (out, feasible, skipped)
                    })
                });
                for (out, feasible, skipped) in results {
                    any_feasible |= feasible;
                    if track_legacy_fallback && best.is_none() && !any_feasible {
                        budget_skipped.extend(skipped);
                    }
                    for (lower_bound, merit, shape, cost, metrics) in out {
                        if lower_bound >= best_merit - 1e-4 {
                            continue;
                        }
                        if merit < best_merit - 1e-4 {
                            best = Some((shape, cost, metrics));
                            best_merit = merit;
                        }
                    }
                }
            }
            start = end;
            batch = (batch * 2).min(max_batch);
        }
    }
    let Some((shape, cost, metrics)) = best else {
        let Some(b) = budget else {
            return Outcome::Infeasible;
        };
        if b.legacy_impossible || any_feasible {
            return Outcome::ExceededBudget;
        }
        if !budget_skipped.is_empty() {
            let scratch = serial_scratch.get_or_insert_with(|| plan.clone());
            for idx in budget_skipped {
                let candidate = &candidates[idx];
                let feasible = match candidate.measured.get() {
                    Some(Measurement::Infeasible) => false,
                    Some(_) => true,
                    None => check_feasible(scratch, &mut final_buffers, &candidate.shape),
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
