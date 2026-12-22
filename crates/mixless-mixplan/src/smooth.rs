//! Conservative DJ policy: musical safety gates precede ranking. A scalar
//! score cannot compensate for clashing foregrounds or an unreliable beat grid.
use crate::{
    constraints::{covers_user_range, user_range},
    grid::Grid,
    musical::{average_rms, bass_handoff, feature, percussion_only},
    phrasing::{boundary_quality, points},
    policy::{self, Evidence as FxEvidence, Technique},
    score::{section, window_key_match},
    PlanContext, PlannerOptions,
};
use mixless_protocol::{
    AutomationLanes, BarMap, EqLane, FilterLane, MixPlan, MixPlanSummary, Polyline, ScratchOp,
    StrategyId as S, TrackAnalysis, TransitionMode,
};

mod candidate;
use candidate::pair;
#[cfg(test)]
mod coverage;
mod expansion;
mod lanes;
mod loop_extend;
mod preparation;
mod ranking;
mod search;
mod shortlist;
pub(crate) mod timing;
use lanes::{ease, neutral};

pub(crate) const MAX_LOG_TEMPO_PER_SEC: f32 = 0.0035;
/// When both audible sides are beatless and vocal-free, a moderate faster pitch
/// glide resolves tempo offsets without a kick pulse or sung line betraying it.
pub(crate) const MAX_LOG_TEMPO_BEATLESS: f32 = 0.006;
const KILL: f32 = -96.;

fn fits_region(
    t: &TrackAnalysis,
    kind: mixless_protocol::MixRegionKind,
    anchor: f32,
    start: f32,
    end: f32,
) -> bool {
    let mut matching = t
        .mix_regions
        .iter()
        .filter(|r| r.kind == kind && (r.anchor_sec - anchor).abs() < 0.15)
        .peekable();
    matching.peek().is_none()
        || matching.any(|r| start + 0.05 >= r.start_sec && end <= r.end_sec + 0.05)
}
pub(crate) struct GridCache {
    valid_track: bool,
    // `bad_prefix[i]` is the number of beats in `0..i` whose segment failed
    // reliability checks or had no covering segment.
    bad_prefix: Vec<u32>,
    // Prefix counts of beats in `0..i` with `!(err <= threshold)` for the
    // three fixed thresholds of `grid_reliable`, turning O(N log N) sorting
    // into O(1) exact integer comparisons.
    gt_035_prefix: Vec<u32>,
    gt_100_prefix: Vec<u32>,
    gt_200_prefix: Vec<u32>,
}

fn globally_steady_clock(t: &TrackAnalysis) -> bool {
    let segments = &t.tempo.segments;
    if segments.len() < 4
        || t.tempo.pulse_confidence.is_empty()
        || !segments
            .last()
            .is_some_and(|s| s.end_beat >= t.tempo.beats.len().saturating_sub(2) as f32)
    {
        return false;
    }
    let mut lo = f32::INFINITY;
    let mut hi = 0f32;
    for s in segments {
        if !s.bpm.is_finite() || s.bpm <= 0. {
            return false;
        }
        lo = lo.min(s.bpm);
        hi = hi.max(s.bpm);
    }
    if lo <= 0. || (hi / lo - 1.).abs() > 0.002 {
        return false;
    }
    let grid = Grid(t);
    let confidence = |index: usize| {
        t.tempo
            .pulse_confidence
            .get(index)
            .copied()
            .unwrap_or(segments[index].confidence)
    };
    (0..segments.len()).any(|j| confidence(j) >= 0.65)
        || (0..segments.len())
            .filter(|&j| {
                confidence(j) >= 0.50
                    && crate::rhythm::supports_grid(
                        t,
                        grid.sec(segments[j].start_beat),
                        grid.sec(segments[j].end_beat),
                    )
            })
            .count()
            * 3
            >= segments.len()
}

impl GridCache {
    fn new(t: &TrackAnalysis) -> Self {
        if t.tempo.beats.len() < 8 || t.tempo.downbeats.len() < 2 {
            return Self {
                valid_track: false,
                bad_prefix: Vec::new(),
                gt_035_prefix: Vec::new(),
                gt_100_prefix: Vec::new(),
                gt_200_prefix: Vec::new(),
            };
        }
        let grid = Grid(t);
        let segments = &t.tempo.segments;
        let confidence = |index: usize| {
            t.tempo
                .pulse_confidence
                .get(index)
                .copied()
                .unwrap_or(segments[index].confidence)
        };
        let globally_steady = globally_steady_clock(t);
        let mut seg_ok = vec![true; segments.len()];
        for index in 0..segments.len() {
            if confidence(index) < 0.65
                && !(confidence(index) >= 0.35
                    && crate::rhythm::supports_grid(
                        t,
                        grid.sec(segments[index].start_beat),
                        grid.sec(segments[index].end_beat),
                    ))
            {
                let left = (0..index).rev().find(|j| confidence(*j) >= 0.65);
                let right = (index + 1..segments.len()).find(|j| confidence(*j) >= 0.65);
                let ok = match (left, right) {
                    (Some(left), Some(right)) => {
                        let lo = grid.sec(segments[left].end_beat);
                        let hi = grid.sec(segments[right].start_beat);
                        let drift = (segments[left].bpm / segments[right].bpm - 1.).abs();
                        !(drift > 0.005
                            || drift * (hi - lo) > 0.02
                            || t.bars
                                .iter()
                                .filter(|b| b.start_sec < hi && b.end_sec > lo)
                                .any(|b| b.kick_salience >= 0.45))
                    }
                    _ if globally_steady && confidence(index) >= 0.40 => {
                        let lo = grid.sec(segments[index].start_beat);
                        let hi = grid.sec(segments[index].end_beat);
                        !t.bars
                            .iter()
                            .filter(|b| b.start_sec < hi && b.end_sec > lo)
                            .any(|b| b.kick_salience >= 0.45)
                    }
                    _ => false,
                };
                seg_ok[index] = ok;
            }
        }
        let n = t.tempo.beats.len() - 1;
        let mut bad_prefix = Vec::with_capacity(n + 1);
        let mut gt_035_prefix = Vec::with_capacity(n + 1);
        let mut gt_100_prefix = Vec::with_capacity(n + 1);
        let mut gt_200_prefix = Vec::with_capacity(n + 1);
        let (mut bad, mut gt_035, mut gt_100, mut gt_200) = (0u32, 0u32, 0u32, 0u32);
        bad_prefix.push(0);
        gt_035_prefix.push(0);
        gt_100_prefix.push(0);
        gt_200_prefix.push(0);
        for i in 0..n {
            let seg = segments
                .iter()
                .position(|s| i as f32 >= s.start_beat && (i as f32) < s.end_beat);
            if seg.is_some_and(|idx| seg_ok[idx]) {
                let seg_exp = 60. / grid.bpm(i as f32);
                let dt = t.tempo.beats[i + 1] - t.tempo.beats[i];
                let mut err = (dt / seg_exp - 1.).abs();
                if i > 0 && i + 1 < n {
                    let neighbor = 0.5
                        * ((t.tempo.beats[i] - t.tempo.beats[i - 1])
                            + (t.tempo.beats[i + 2] - t.tempo.beats[i + 1]));
                    if neighbor > 0.05 && (neighbor / seg_exp - 1.).abs() <= 0.06 {
                        err = err.min((dt / neighbor - 1.).abs());
                    }
                }
                if !(err <= 0.035) {
                    gt_035 += 1;
                    if !(err <= 0.10) {
                        gt_100 += 1;
                        if !(err <= 0.20) {
                            gt_200 += 1;
                        }
                    }
                }
            } else {
                bad += 1;
            }
            bad_prefix.push(bad);
            gt_035_prefix.push(gt_035);
            gt_100_prefix.push(gt_100);
            gt_200_prefix.push(gt_200);
        }
        Self {
            valid_track: true,
            bad_prefix,
            gt_035_prefix,
            gt_100_prefix,
            gt_200_prefix,
        }
    }
}

pub(super) fn grid_reliable(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    if t.tempo.beats.len() < 8 || t.tempo.downbeats.len() < 2 {
        return false;
    }
    let grid = Grid(t);
    let first = grid.beat(start).floor() as usize;
    let last = grid.beat(end).ceil() as usize;
    if last >= t.tempo.beats.len() || first >= last {
        return false;
    }
    if let Some(cache) = crate::memo::grid_cache(t, GridCache::new) {
        if !cache.valid_track || cache.bad_prefix[last] != cache.bad_prefix[first] {
            return false;
        }
        let len = last - first;
        let gt_200 = (cache.gt_200_prefix[last] - cache.gt_200_prefix[first]) as usize;
        if gt_200 != 0 {
            return false;
        }
        let gt_100 = (cache.gt_100_prefix[last] - cache.gt_100_prefix[first]) as usize;
        if gt_100 > (len - 1) - (len - 1) * 95 / 100 {
            return false;
        }
        let gt_035 = (cache.gt_035_prefix[last] - cache.gt_035_prefix[first]) as usize;
        return gt_035 <= len - 1 - len / 2;
    }
    let segments = &t.tempo.segments;
    let confidence = |index: usize| {
        t.tempo
            .pulse_confidence
            .get(index)
            .copied()
            .unwrap_or(segments[index].confidence)
    };
    let mut errors = Vec::with_capacity(last - first);
    let mut checked_segment = None;
    for i in first..last {
        let Some(index) = segments
            .iter()
            .position(|s| i as f32 >= s.start_beat && (i as f32) < s.end_beat)
        else {
            return false;
        };
        if checked_segment != Some(index)
            && confidence(index) < 0.65
            && !(confidence(index) >= 0.35
                && crate::rhythm::supports_grid(
                    t,
                    grid.sec(segments[index].start_beat),
                    grid.sec(segments[index].end_beat),
                ))
        {
            // Continue a measured clock across a sparse break only when strong
            // anchors on BOTH sides agree. A dense off-grid passage cannot borrow
            // confidence, and a quiet tail with no right anchor remains uncertain.
            let left = (0..index).rev().find(|j| confidence(*j) >= 0.65);
            let right = (index + 1..segments.len()).find(|j| confidence(*j) >= 0.65);
            match (left, right) {
                (Some(left), Some(right)) => {
                    let lo = grid.sec(segments[left].end_beat);
                    let hi = grid.sec(segments[right].start_beat);
                    let drift = (segments[left].bpm / segments[right].bpm - 1.).abs();
                    if drift > 0.005
                        || drift * (hi - lo) > 0.02
                        || t.bars
                            .iter()
                            .filter(|b| b.start_sec < hi && b.end_sec > lo)
                            .any(|b| b.kick_salience >= 0.45)
                    {
                        return false;
                    }
                }
                _ if confidence(index) >= 0.40 && globally_steady_clock(t) => {
                    let lo = grid.sec(segments[index].start_beat);
                    let hi = grid.sec(segments[index].end_beat);
                    if t.bars
                        .iter()
                        .filter(|b| b.start_sec < hi && b.end_sec > lo)
                        .any(|b| b.kick_salience >= 0.45)
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        checked_segment = Some(index);
        let seg_exp = 60. / grid.bpm(i as f32);
        let dt = t.tempo.beats[i + 1] - t.tempo.beats[i];
        let mut err = (dt / seg_exp - 1.).abs();
        if i > 0 && i + 2 < t.tempo.beats.len() {
            let neighbor = 0.5
                * ((t.tempo.beats[i] - t.tempo.beats[i - 1])
                    + (t.tempo.beats[i + 2] - t.tempo.beats[i + 1]));
            if neighbor > 0.05 && (neighbor / seg_exp - 1.).abs() <= 0.06 {
                err = err.min((dt / neighbor - 1.).abs());
            }
        }
        errors.push(err);
    }
    errors.sort_by(f32::total_cmp);
    // Real onset grids contain local jitter. A single 3% interval must not
    // reject an otherwise stable 32-bar blend and force a 40 ms cut.
    errors[errors.len() / 2] <= 0.035
        && errors[(errors.len() - 1) * 95 / 100] <= 0.10
        && *errors.last().unwrap() <= 0.20
}
pub(crate) fn plan(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    choices: Option<&mut Vec<MixPlan>>,
) -> MixPlan {
    let a = ctx.outgoing;
    let b = ctx.incoming;
    let mut outs = points(a, ctx.cues_out, true, options.earliest_outgoing_sec);
    // An ordinary exit cannot cut a protected peak short at any length.
    // Keep manual ranges and possible vocal carries for the full evaluation.
    if !cfg!(feature = "trace") && user_range(ctx.cues_out, a.sample_rate).is_none() {
        let ride = options.strategy.is_none()
            && options.stem_playback
            && a.stems.is_some()
            && b.stems.is_some();
        outs.retain(|&out| {
            let end = Grid(a).sec(out);
            crate::drops::allows(a, end, end, options.outgoing_entry_sec, true)
                || ride && crate::phrasing::vocal_release(a, end)
        });
    }
    let ins = points(b, ctx.cues_in, false, 0.);
    let mut best: Option<(f32, MixPlan)> = None;
    let mut entrances: Vec<Option<(f32, MixPlan)>> = vec![None; ins.len()];
    if choices.is_some() && !cfg!(feature = "trace") && ins.len() > 1 {
        (best, entrances) = search::entrances(ctx, options, &outs, &ins);
    } else if choices.is_none() && !cfg!(feature = "trace") {
        best = search::single(ctx, options, &outs, &ins);
    } else {
        for &out in &outs {
            for (input_index, &input) in ins.iter().enumerate() {
                for mode in [
                    TransitionMode::BeatBlend,
                    TransitionMode::LoopRoll,
                    TransitionMode::PhraseBridge,
                ] {
                    for length in crate::duration::candidates(ctx, options, out, input, mode) {
                        if let Some(p) = pair(
                            ctx,
                            options,
                            out,
                            input,
                            mode,
                            length,
                            if choices.is_some() {
                                entrances[input_index].as_ref()
                            } else {
                                best.as_ref()
                            }
                            // Raw score bounds audible merit: all later costs
                            // are nonnegative, including cut and tail costs.
                            .map_or(-1., |p| p.0),
                        ) {
                            let merit = crate::experience::merit(&p, a, b);
                            if choices.is_some()
                                && entrances[input_index]
                                    .as_ref()
                                    .is_none_or(|old| merit > old.0)
                            {
                                entrances[input_index] = Some((merit, p.clone()));
                            }
                            if best.as_ref().is_none_or(|old| merit > old.0) {
                                best = Some((merit, p));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(choices) = choices {
        choices.extend(shortlist::select(
            entrances.into_iter().flatten().collect(),
            b,
        ));
    }
    if best
        .as_ref()
        .is_none_or(|(_, p)| crate::handoff::terminal_cut(p, a))
    {
        if let Some(looped) = loop_extend::rescue(ctx, options) {
            if best
                .as_ref()
                .is_none_or(|old| crate::experience::merit(&looped, a, b) > old.0)
            {
                return looped;
            }
        }
        if let Some(internal) = crate::handoff::phrase_handoff(ctx, options) {
            if best
                .as_ref()
                .is_none_or(|old| crate::experience::merit(&internal, a, b) > old.0)
            {
                return internal;
            }
        }
    }
    best.map(|(_, p)| p).unwrap_or_else(||MixPlan{failure_reason:Some("No smooth transition fits the remaining audio and user cue ranges; choose another mix point or track".into()),..Default::default()})
}

/// Last-resort whole-bar search. The caller validates all input evidence first
/// and exhausts the ordinary, native and held alternatives before using it.
pub(crate) fn expanded(ctx: &PlanContext<'_>, options: &PlannerOptions) -> Option<MixPlan> {
    let outs = points(
        ctx.outgoing,
        ctx.cues_out,
        true,
        options.earliest_outgoing_sec,
    );
    let ins = points(ctx.incoming, ctx.cues_in, false, 0.);
    expansion::search(ctx, options, &outs, &ins)
        .0
        .map(|(_, p)| p)
}

#[cfg(all(test, feature = "trace"))]
mod audit_tests;
#[cfg(test)]
mod part_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod varispeed_tests;
