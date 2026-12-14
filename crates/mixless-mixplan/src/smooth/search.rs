//! Probe the cue neighbourhood first. Every anchor keeps its original index
//! for ties, and every incoming choice keeps an independent score bound.
use crate::{grid::Grid, PlanContext, PlannerOptions};
use mixless_protocol::{Cue, CueKind, MixPlan, TrackAnalysis, TransitionMode};

type Scored = Option<(f32, MixPlan)>;
// Original anchor index followed by mode/length enumeration order.
type Rank = (usize, usize);
type Winner = Option<(Rank, f32, MixPlan)>;

fn distances(track: &TrackAnalysis, cues: &[Cue], out: bool, points: &[f32]) -> Vec<f32> {
    let grid = Grid(track);
    let kind = if out { CueKind::Out } else { CueKind::In };
    let mut anchors: Vec<_> = cues
        .iter()
        .filter(|c| c.user_set && c.kind == kind)
        .map(|c| grid.beat(c.frame as f32 / track.sample_rate.max(1) as f32))
        .collect();
    if anchors.is_empty() {
        anchors = crate::cue_policy::auto_anchors(track, cues, out);
    }
    if anchors.is_empty() {
        // Best order has only immutable analyses. Stored automatic pads may
        // be stale and are deliberately not inputs to the persistent key.
        if let Some(mix) = mixless_protocol::automatic_mix_points(track) {
            anchors.push(grid.beat(if out { mix.exit } else { mix.entry }));
        }
    }
    points
        .iter()
        .map(|&beat| {
            anchors
                .iter()
                .map(|&a| (beat - a).abs() / grid.meter())
                .reduce(f32::min)
                .unwrap_or(0.)
        })
        .collect()
}

pub(super) fn entrances(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
) -> (Scored, Vec<Scored>) {
    let results = scan(
        ctx,
        options,
        outs,
        ins,
        true,
        crate::order::parallel::workers(),
    );
    let mut best: Option<&(Rank, f32, MixPlan)> = None;
    for p in results.iter().flatten() {
        if best.is_none_or(|old| p.1 > old.1 || p.1 == old.1 && p.0 < old.0) {
            best = Some(p);
        }
    }
    (
        best.map(|(_, s, p)| (*s, p.clone())),
        results
            .into_iter()
            .map(|p| p.map(|(_, s, p)| (s, p)))
            .collect(),
    )
}

pub(super) fn single(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
) -> Scored {
    single_with_workers(ctx, options, outs, ins, crate::order::parallel::workers())
}

fn single_with_workers(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
    workers: usize,
) -> Scored {
    scan(ctx, options, outs, ins, false, workers)
        .pop()?
        .map(|(_, s, p)| (s, p))
}

fn improves(best: &Winner, rank: Rank, score: f32) -> bool {
    best.as_ref()
        .is_none_or(|old| score > old.1 || score == old.1 && rank < old.0)
}

#[derive(Clone, Copy)]
struct Window {
    rank: Rank,
    lane: usize,
    out: f32,
    input: f32,
    mode: TransitionMode,
    length: u16,
    may_prepare: bool,
}

// Visit the nearest IN/OUT combination first, in local bars. Each
// entrance has its own score bound when shortlisting for the next deck.
fn windows(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
    collect: bool,
) -> Vec<Window> {
    let count = outs.len() * ins.len();
    let mut order: Vec<_> = (0..count).collect();
    if count > 1 {
        let a = distances(ctx.outgoing, ctx.cues_out, true, outs);
        let b = distances(ctx.incoming, ctx.cues_in, false, ins);
        let radius = |i: usize| a[i / ins.len()] + b[i % ins.len()];
        order.sort_by(|&i, &j| radius(i).total_cmp(&radius(j)));
    }
    let same_meter = Grid(ctx.outgoing).meter() == Grid(ctx.incoming).meter();
    let held = options.strategy == Some(mixless_protocol::StrategyId::EnergyHold);
    let mut windows = Vec::new();
    for index in order {
        let out = outs[index / ins.len()];
        let input = ins[index % ins.len()];
        let lane = if collect { index % ins.len() } else { 0 };
        let start = windows.len();
        let gap = (super::candidate::tempo(ctx, out, input).correction - 1.).abs();
        for mode in [
            TransitionMode::BeatBlend,
            TransitionMode::LoopRoll,
            TransitionMode::PhraseBridge,
        ] {
            // These modes cannot reach a legal fit at any length. A plain
            // blend outside the stretch limit can still use preparation.
            if held && mode != TransitionMode::BeatBlend
                || mode == TransitionMode::LoopRoll && (!same_meter || gap > 0.12)
            {
                continue;
            }
            for length in crate::duration::candidates(ctx, options, out, input, mode) {
                // A changing tempo can admit both direct and prepared fits.
                // Probe the direct fit without pruning in that case so a
                // speculative floor never exposes a hidden fallback.
                let may_prepare = same_meter
                    && gap <= 0.08
                    && super::preparation::could_apply(ctx, options, out, input, mode, length);
                windows.push(Window {
                    rank: (index, windows.len() - start),
                    lane,
                    out,
                    input,
                    mode,
                    length,
                    may_prepare,
                });
            }
        }
    }
    windows
}

fn scan(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    outs: &[f32],
    ins: &[f32],
    collect: bool,
    workers: usize,
) -> Vec<Winner> {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
    let windows = windows(ctx, options, outs, ins, collect);
    let lanes = if collect { ins.len() } else { 1 };
    let empty = || vec![None; lanes];
    let mut best = empty();
    // Share only positive lower bounds. Their IEEE bits have the same
    // ordering as the scores. A stale read just does more work. A strict
    // comparison to the preceding float still admits ties for the original
    // rank to resolve. Plans never cross workers through the atomics.
    let bounds: Vec<_> = (0..lanes).map(|_| AtomicU32::new(0)).collect();
    let blocked: Vec<_> = (0..lanes).map(|_| AtomicBool::new(false)).collect();
    let negative: Vec<_> = (0..lanes).map(|_| AtomicBool::new(false)).collect();
    // Only a beat blend can change its routing when the bound changes
    // (stem fitting, preparation or a vocal ride). A failed bridge or roll
    // cannot start passing its strict score checks at a higher threshold.
    let revisit: Vec<_> = windows
        .iter()
        .map(|w| AtomicBool::new(w.mode == TransitionMode::BeatBlend))
        .collect();
    let job = |index: usize, best: &mut Winner, ordered: bool| {
        let w = &windows[index];
        let bound = &bounds[w.lane];
        let current = f32::from_bits(bound.load(Relaxed));
        let floor = if ordered {
            best.as_ref().map_or(-1., |p| p.1)
        } else if !w.may_prepare && current > 0. {
            current.next_down()
        } else {
            -1.
        };
        let (plan, hidden) =
            super::candidate::pair_tracked(ctx, options, w.out, w.input, w.mode, w.length, floor);
        if hidden {
            blocked[w.lane].store(true, Relaxed);
        }
        if let Some(plan) = plan {
            revisit[index].store(true, Relaxed);
            let score = crate::experience::merit(&plan, ctx.outgoing, ctx.incoming);
            if score < 0. {
                negative[w.lane].store(true, Relaxed);
            }
            if score > current {
                bound.fetch_max(score.to_bits(), Relaxed);
            }
            if improves(best, w.rank, score) {
                *best = Some((w.rank, score, plan));
            }
        }
    };
    let width = workers.min(crate::order::parallel::workers());
    let mut start = 0;
    while start < windows.len() {
        if width > 1 && !crate::order::parallel::saturated() && windows.len() - start >= 8 {
            break;
        }
        let w = &windows[start];
        job(start, &mut best[w.lane], false);
        start += 1;
    }
    if start < windows.len() {
        let evidence = crate::evidence::Prepared::new(ctx, options.stem_playback);
        // A long stem fit can outlive dozens of rejected neighbours. Let idle
        // workers take another small group without waiting for a whole batch.
        const GROUP: usize = 3;
        let next = AtomicUsize::new(start);
        let candidates = crate::order::parallel::map(width, |_| {
            evidence.run(|| {
                let mut local = empty();
                loop {
                    let begin = next.fetch_add(GROUP, Relaxed);
                    if begin >= windows.len() {
                        break;
                    }
                    for index in begin..(begin + GROUP).min(windows.len()) {
                        job(index, &mut local[windows[index].lane], false);
                    }
                }
                local
            })
        });
        for worker in candidates {
            for (target, result) in best.iter_mut().zip(worker) {
                if let Some(p) = result {
                    if improves(target, p.0, p.1) {
                        *target = Some(p);
                    }
                }
            }
        }
    }
    // At zero the final score is clamped. A negative audible merit can
    // still change which raw fit survives before that clamp. Resolve only
    // those lanes with their exact original sequence of signed thresholds.
    // If a direct fit actually masked preparation, its exact prefix
    // determines which route is legal. Recheck that entire entrance.
    let retry = |lane: usize| {
        blocked[lane].load(Relaxed)
            || negative[lane].load(Relaxed) && bounds[lane].load(Relaxed) == 0
    };
    if (0..lanes).any(retry) {
        let mut pending: Vec<_> = (0..windows.len())
            .filter(|&i| {
                retry(windows[i].lane)
                    && (blocked[windows[i].lane].load(Relaxed) || revisit[i].load(Relaxed))
            })
            .collect();
        pending.sort_unstable_by_key(|&i| windows[i].rank);
        for (lane, p) in best.iter_mut().enumerate() {
            if retry(lane) {
                *p = None;
            }
        }
        for i in pending {
            job(i, &mut best[windows[i].lane], true);
        }
    }
    best
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
