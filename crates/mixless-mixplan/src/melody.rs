//! Sustained instruments need a musical release, independently of the singer.
use mixless_protocol::{Polyline, TrackAnalysis};
use std::sync::Arc;

mod notes;
pub(crate) use notes::joint_change;
mod search;
pub(crate) use search::Search;

#[derive(Clone, Copy)]
struct CachedWindow {
    lo: f32,
    hi: f32,
    at: f32,
    sub_penalty: f32,
    narrow: bool,
}

/// Per-track structural/sub-anchor beats and precomputed candidate windows so
/// `melody::preserved` and `melody::windows` do not rebuild whole-track 2-bar
/// grids on every candidate shape.
pub(crate) struct MelodyCache {
    section_start_beats: Vec<f32>,
    edge_beats: Vec<f32>,
    incoming_beats: Vec<f32>,
    outgoing_windows: Vec<CachedWindow>,
    incoming_windows: Vec<CachedWindow>,
}

impl MelodyCache {
    fn new(t: &TrackAnalysis) -> Self {
        let grid = crate::grid::Grid(t);
        let meter = grid.meter();
        let base_edges = edges(t);
        let section_start_beats: Vec<f32> =
            t.sections.iter().map(|s| grid.beat(s.start_sec)).collect();

        let mut edge_beats: Vec<f32> = base_edges.iter().map(|&at| grid.beat(at)).collect();
        edge_beats.sort_by(f32::total_cmp);

        let mut incoming_points = base_edges.clone();
        incoming_points.extend(
            t.phrase_boundaries
                .iter()
                .filter(|p| p.confidence >= 0.5)
                .map(|p| p.time_sec),
        );
        let mut incoming_anchors = incoming_points.clone();
        let mut sub_anchors = Vec::new();
        for s in &t.sections {
            let mut beat = grid.ceil_bar(s.start_sec);
            while grid.sec(beat) <= s.end_sec + 0.05 {
                let sec = grid.sec(beat);
                incoming_points.push(sec);
                if !incoming_anchors.iter().any(|a| (*a - sec).abs() < 0.08) {
                    sub_anchors.push(sec);
                }
                beat += 2. * meter;
            }
        }
        let mut incoming_beats: Vec<f32> =
            incoming_points.iter().map(|&at| grid.beat(at)).collect();
        incoming_beats.sort_by(f32::total_cmp);

        let mut outgoing_windows = Vec::with_capacity(base_edges.len() * 3);
        for &at in &base_edges {
            let beat = grid.beat(at);
            for width in [4., 2., 1.25] {
                let lo = grid.sec(beat - width * meter);
                if at > lo {
                    outgoing_windows.push(CachedWindow {
                        lo,
                        hi: at,
                        at,
                        sub_penalty: 0.,
                        narrow: width < 4.,
                    });
                }
            }
        }

        let mut incoming_windows =
            Vec::with_capacity((incoming_anchors.len() + sub_anchors.len()) * 3);
        for (at, sub_penalty) in incoming_anchors
            .drain(..)
            .map(|a| (a, 0.))
            .chain(sub_anchors.into_iter().map(|a| (a, 0.25)))
        {
            let beat = grid.beat(at);
            for width in [4., 2., 1.25] {
                let hi = grid.sec(beat + width * meter);
                if hi > at {
                    incoming_windows.push(CachedWindow {
                        lo: at,
                        hi,
                        at,
                        sub_penalty,
                        narrow: width < 4.,
                    });
                }
            }
        }

        Self {
            section_start_beats,
            edge_beats,
            incoming_beats,
            outgoing_windows,
            incoming_windows,
        }
    }

    #[inline]
    fn has_beat_near(sorted_beats: &[f32], target: f32, tol: f32) -> bool {
        let idx = sorted_beats.partition_point(|&b| b < target);
        sorted_beats
            .get(idx)
            .is_some_and(|&b| (b - target).abs() <= tol)
            || idx
                .checked_sub(1)
                .is_some_and(|i| (sorted_beats[i] - target).abs() <= tol)
    }
}

fn cached_melody(t: &TrackAnalysis) -> Arc<MelodyCache> {
    crate::memo::melody_cache(t, MelodyCache::new)
}

fn coordinate(source: &Polyline, sec: f32) -> f32 {
    let i = source.nodes.partition_point(|p| p.1 < sec);
    if i == 0 {
        return source.nodes.first().map_or(0., |p| p.0);
    }
    if i >= source.nodes.len() {
        return source.nodes.last().unwrap().0;
    }
    let (a, b) = (source.nodes[i - 1], source.nodes[i]);
    a.0 + (b.0 - a.0) * (sec - a.1) / (b.1 - a.1).max(1e-6)
}

fn edges(t: &TrackAnalysis) -> Vec<f32> {
    crate::memo::melody_edges(t, |t| {
        let mut points: Vec<_> = t
            .sections
            .iter()
            .flat_map(|s| [s.start_sec, s.end_sec])
            .chain(
                t.phrase_boundaries
                    .iter()
                    .filter(|p| p.confidence >= 0.5 && p.novelty >= 0.15)
                    .map(|p| p.time_sec),
            )
            .collect();
        points.sort_by(f32::total_cmp);
        points.dedup_by(|a, b| (*a - *b).abs() < 0.05);
        points
    })
}

fn quiet(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    let Some(stems) = &t.stems else {
        return false;
    };
    let first = stems.frames.partition_point(|f| f.end_sec <= start);
    let last = stems.frames.partition_point(|f| f.start_sec < end);
    let last = last.max(first);
    let fs = &stems.frames[first..last];
    let covered: f32 = fs
        .iter()
        .map(|f| (f.end_sec.min(end) - f.start_sec.max(start)).max(0.))
        .sum();
    if covered < (end - start).max(0.01) * 0.95 || fs.is_empty() {
        return false;
    }
    if let Some(ok) = crate::level::evidence::with_frame_powers(t, first, last, |powers| {
        powers.iter().all(|p| {
            let melody = p[2][1] + p[2][2];
            let total: f32 = p.iter().flatten().sum();
            melody <= total * 0.001
        })
    }) {
        return ok;
    }
    fs.iter().all(|f| {
        let melody = 10f32.powf(f.band_db[2][1] / 10.) + 10f32.powf(f.band_db[2][2] / 10.);
        let total: f32 = f
            .band_db
            .iter()
            .flatten()
            .map(|db| 10f32.powf(*db / 10.))
            .sum();
        melody <= total * 0.001
    })
}

/// Exact bit-for-bit equivalent of `preserved` evaluated directly from a
/// composition `Shape` before materializing 19 polylines in `apply_prepared_compact`.
pub(crate) fn preserved_for_shape(
    shape: &[[crate::composition::Fade; 4]; 2],
    p: &mixless_protocol::MixPlan,
    ctx: &crate::PlanContext<'_>,
    n: f32,
) -> bool {
    if n < 4. {
        return true;
    }
    let mut deck_min = [f32::INFINITY; 2];
    let mut deck_max = [f32::NEG_INFINITY; 2];
    for d in 0..2 {
        for f in &shape[d] {
            deck_min[d] = deck_min[d].min(f.start.min(f.end));
            deck_max[d] = deck_max[d].max(f.start.max(f.end));
        }
    }
    let min_start = deck_min[0].min(deck_min[1]);
    let max_end = deck_max[0].max(deck_max[1]);
    let envelopes = crate::composition::Envelopes::new(shape);
    let raw_gains = |u: f32| -> [[f32; 4]; 2] {
        if u < min_start {
            [[1.; 4], [0.; 4]]
        } else if u >= max_end {
            [[0.; 4], [1.; 4]]
        } else {
            let g0 = if u < deck_min[0] {
                [1.; 4]
            } else if u >= deck_max[0] {
                [0.; 4]
            } else {
                envelopes.at_deck(0, u)
            };
            let g1 = if u < deck_min[1] {
                [0.; 4]
            } else if u >= deck_max[1] {
                [1.; 4]
            } else {
                envelopes.at_deck(1, u)
            };
            [g0, g1]
        }
    };
    static LV_TWO: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    let gain_db_two = crate::part_routing::gain_db_two();
    let lv_two = *LV_TWO.get_or_init(|| 10f32.powf(gain_db_two / 20.));
    let sqrt_half = 0.5f32.sqrt();
    for (d, t, source) in [
        (0, ctx.outgoing, &p.outgoing_source),
        (1, ctx.incoming, &p.incoming_source),
    ] {
        if d == 0
            && (p.lanes.loop_a.is_some()
                || crate::constraints::user_range(ctx.cues_out, t.sample_rate).is_some())
        {
            continue;
        }
        let ref_db = if d == 0 {
            crate::part_routing::route(raw_gains(0.)).gain_db
        } else {
            crate::part_routing::route(raw_gains(n)).gain_db
        };
        let reference = if ref_db == 0. {
            1.
        } else if ref_db == gain_db_two {
            lv_two
        } else {
            10f32.powf(ref_db / 20.)
        };
        let ref_denom = reference.max(1e-6);
        let gain_at = |u: f32| -> f32 {
            let g = raw_gains(u);
            if g[d][2] == 0. && (d == 0 || u < n) {
                return 0.;
            }
            let r = crate::part_routing::route(g);
            let s = if d == 0 {
                r.stems[0][2]
            } else {
                r.stems[1][2].max(f32::from(u >= n))
            };
            if s == 0. {
                return 0.;
            }
            if r.crossfader == 0. && r.gain_db == gain_db_two {
                return sqrt_half * s * lv_two / ref_denom;
            }
            let x = (r.crossfader + 1.) * 0.5;
            let fader = (if d == 0 { 1. - x } else { x }).clamp(0., 1.);
            if fader == 0. {
                return 0.;
            }
            let db = r.gain_db;
            let lv = if db == 0. {
                1.
            } else if db == gain_db_two {
                lv_two
            } else {
                10f32.powf(db / 20.)
            };
            fader.sqrt() * s * lv / ref_denom
        };
        let count = (n * 32.) as usize;
        // Until its own fade, the incoming melody is exactly muted and
        // the outgoing melody is unity even if another part is moving.
        // Leave ample headroom for routing roundoff near the 0.9 test.
        let fade = shape[d][2];
        let prefix = if d == 1 || ref_denom <= 1.10 {
            fade.start.min(fade.end)
        } else if 1. / ref_denom >= 0.9 {
            min_start
        } else {
            0.
        };
        let skip_prefix = ((prefix * 32.).floor() as usize).min(count);
        let mut low = n;
        let mut low_idx = count + 1;
        for i in skip_prefix..=count {
            let u = i as f32 / 32.;
            let g = gain_at(u);
            if if d == 0 { g < 0.9 } else { g > 0.01 } {
                low = u;
                low_idx = i;
                break;
            }
        }
        let mut high = n;
        for i in low_idx..=count {
            let u = i as f32 / 32.;
            let g = gain_at(u);
            if if d == 0 { g < 0.01 } else { g > 0.9 } {
                high = u;
                break;
            }
        }
        let (start, end) = (source.sample(low), source.sample(high));
        if quiet(t, start, end) {
            continue;
        }
        let grid = crate::grid::Grid(t);
        let cache = cached_melody(t);
        let start_beat = grid.beat(start);
        if d == 1
            && cache
                .section_start_beats
                .iter()
                .any(|&sb| (sb - start_beat).abs() <= grid.meter() * 0.0625)
            && !crate::vocals::continues(t, start)
        {
            continue;
        }
        let end_beat = grid.beat(end);
        let bars = (end_beat - start_beat) / grid.meter();
        if bars < 0.75 {
            return false;
        }
        if notes::supports(t, start, end) {
            continue;
        }
        if !(t.phrase_boundaries.is_empty() && t.sections.len() <= 1) {
            let anchor_beat = if d == 0 { end_beat } else { start_beat };
            let beats = if d == 0 {
                &cache.edge_beats
            } else {
                &cache.incoming_beats
            };
            if !MelodyCache::has_beat_near(beats, anchor_beat, grid.meter() * 0.5)
                && !notes::joint_release(p, ctx, Some(shape[1][3].start), low, high, d == 0)
            {
                return false;
            }
        }
    }
    true
}

/// Verify the audible envelope after crossfader routing and gain compensation,
/// including legacy stem arrangements that did not use this fitter.
pub(crate) fn preserved(p: &mixless_protocol::MixPlan, ctx: &crate::PlanContext<'_>) -> bool {
    let (Some(out), Some(input)) = (p.stem_lines(false), p.stem_lines(true)) else {
        return true;
    };
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 4. {
        return true;
    }
    for (d, t, source, stem, level) in [
        (
            0,
            ctx.outgoing,
            &p.outgoing_source,
            &out[2],
            &p.lanes.gain_a,
        ),
        (
            1,
            ctx.incoming,
            &p.incoming_source,
            &input[2],
            &p.lanes.gain_b,
        ),
    ] {
        if d == 0
            && (p.lanes.loop_a.is_some()
                || crate::constraints::user_range(ctx.cues_out, t.sample_rate).is_some())
        {
            continue;
        }
        let reference = 10f32.powf(level.sample(if d == 0 { 0. } else { n }) / 20.);
        let ref_denom = reference.max(1e-6);
        let mut hints = [0usize; 3];
        let mut backing = crate::six::signal::BackingCursor::new(p, d == 1);
        let mut gain = |u: f32| {
            use crate::cursor::{sample_shared as ss, sample_with_bracket as sb};
            let (xf, br) = sb(&p.lanes.xfader, &mut hints[0], u);
            let x = (xf + 1.) * 0.5;
            let fader = (if d == 0 { 1. - x } else { x }).clamp(0., 1.);
            let s = ss(stem, &mut hints[1], u, br);
            let s = backing.sample(t, u, s);
            if s == 0. || fader == 0. {
                return 0.;
            }
            let db = ss(level, &mut hints[2], u, br);
            let lv = if db == 0. { 1. } else { 10f32.powf(db / 20.) };
            fader.sqrt() * s * lv / ref_denom
        };
        let count = (n * 32.) as usize;
        let mut low = n;
        let mut low_idx = count + 1;
        for i in 0..=count {
            let u = i as f32 / 32.;
            let g = gain(u);
            if if d == 0 { g < 0.9 } else { g > 0.01 } {
                low = u;
                low_idx = i;
                break;
            }
        }
        let mut high = n;
        for i in low_idx..=count {
            let u = i as f32 / 32.;
            let g = gain(u);
            if if d == 0 { g < 0.01 } else { g > 0.9 } {
                high = u;
                break;
            }
        }
        let (start, end) = (source.sample(low), source.sample(high));
        if quiet(t, start, end) {
            continue;
        }
        let grid = crate::grid::Grid(t);
        let cache = cached_melody(t);
        let start_beat = grid.beat(start);
        // A new section's arrangement starts its own notes on that downbeat;
        // revealing it there, at once, cannot expose a note already sounding.
        if d == 1
            && cache
                .section_start_beats
                .iter()
                .any(|&sb| (sb - start_beat).abs() <= grid.meter() * 0.0625)
            && !crate::vocals::continues(t, start)
        {
            continue;
        }
        let end_beat = grid.beat(end);
        let bars = (end_beat - start_beat) / grid.meter();
        if bars < 0.75 {
            return false;
        }
        // A relative note rest is not silence. Keep the existing minimum
        // audible fade length before considering its more precise timing.
        if notes::supports(t, start, end) {
            continue;
        }
        if !(t.phrase_boundaries.is_empty() && t.sections.len() <= 1) {
            let anchor_beat = if d == 0 { end_beat } else { start_beat };
            let beats = if d == 0 {
                &cache.edge_beats
            } else {
                &cache.incoming_beats
            };
            if !MelodyCache::has_beat_near(beats, anchor_beat, grid.meter() * 0.5)
                && !notes::joint_release(p, ctx, p.handoff_bar, low, high, d == 0)
            {
                return false;
            }
        }
    }
    true
}

/// Fit a release using measured note cycles/rests as well as structural edges.
/// Note evidence adds layer windows, never a whole-track phrase-cut permission.
#[cfg(test)]
pub(crate) fn windows(
    t: &TrackAnalysis,
    source: &Polyline,
    n: f32,
    desired: (f32, f32),
    outgoing: bool,
) -> Vec<(f32, f32)> {
    structural(t, source, n, desired, outgoing, &Default::default())
}

type Span = (f32, f32);

/// Project absolute phrase and note boundaries onto one immutable source
/// clock once. Only their distance to the current gate changes between
/// proposals. Keep source order for stable ties, including duplicate anchors.
#[derive(Default)]
struct Proposals {
    structure: std::cell::OnceCell<Vec<(Span, CachedWindow)>>,
    notes: std::cell::OnceCell<Vec<(Span, f32)>>,
}

fn structural(
    t: &TrackAnalysis,
    source: &Polyline,
    n: f32,
    desired: (f32, f32),
    outgoing: bool,
    proposals: &Proposals,
) -> Vec<(f32, f32)> {
    let (start, end) = (source.sample(desired.0), source.sample(desired.1));
    let lower = source.sample(0.);
    let upper = source.sample(n);
    let anchor = if outgoing { end } else { start };
    let has_quiet = quiet(t, start, end);
    if t.phrase_boundaries.is_empty() && t.sections.len() <= 1 {
        let mut choices = Vec::new();
        if has_quiet {
            choices.push((desired, 0.));
        }
        let grid = crate::grid::Grid(t);
        let mut anchors = edges(t);
        anchors.push(anchor);
        let mut beat = grid.ceil_bar(lower);
        while grid.sec(beat) <= upper + 0.01 {
            anchors.push(grid.sec(beat));
            beat += grid.meter();
        }
        for at in anchors {
            for width in [4., 2., 1.25] {
                let beat = grid.beat(at);
                let (lo, hi) = if outgoing {
                    (grid.sec(beat - width * grid.meter()), at)
                } else {
                    (at, grid.sec(beat + width * grid.meter()))
                };
                if lo >= lower - 0.05 && hi <= upper + 0.05 && hi > lo {
                    choices.push((
                        (coordinate(source, lo), coordinate(source, hi)),
                        (at - anchor).abs() + if width < 4. { 0.01 } else { 0. },
                    ));
                }
            }
        }
        choices.sort_by(|a, b| a.1.total_cmp(&b.1));
        return choices.into_iter().map(|p| p.0).collect();
    }
    let list = proposals.structure.get_or_init(|| {
        let cache = cached_melody(t);
        let list = if outgoing {
            &cache.outgoing_windows
        } else {
            &cache.incoming_windows
        };
        list.iter()
            .filter(|w| w.lo >= lower - 0.05 && w.hi <= upper + 0.05)
            .map(|w| ((coordinate(source, w.lo), coordinate(source, w.hi)), *w))
            .collect()
    });
    let offset = usize::from(has_quiet);
    let total = list.len() + offset;
    if total <= u16::MAX as usize {
        let mut stack = [0u64; 512];
        let mut heap = Vec::new();
        let keys: &mut [u64] = if total <= stack.len() {
            &mut stack[..total]
        } else {
            heap.resize(total, 0);
            &mut heap
        };
        if has_quiet {
            keys[0] = 0;
        }
        let mut ok = true;
        for (idx, &(_, w)) in list.iter().enumerate() {
            let d = (w.at - anchor).abs() + w.sub_penalty + if w.narrow { 0.01 } else { 0. };
            if !d.is_finite() || d < 0. {
                ok = false;
                break;
            }
            let bits = if d == 0. { 0u32 } else { d.to_bits() };
            keys[idx + offset] = ((bits as u64) << 16) | ((idx + offset) as u64);
        }
        if ok {
            keys.sort_unstable();
            let mut out = Vec::with_capacity(total);
            for &code in keys.iter() {
                let slot = (code & 0xffff) as usize;
                out.push(if has_quiet && slot == 0 {
                    desired
                } else {
                    list[slot - offset].0
                });
            }
            return out;
        }
    }
    let mut choices = Vec::with_capacity(total);
    if has_quiet {
        choices.push((desired, 0.));
    }
    choices.extend(list.iter().map(|&(pos, w)| {
        (
            pos,
            (w.at - anchor).abs() + w.sub_penalty + if w.narrow { 0.01 } else { 0. },
        )
    }));
    choices.sort_by(|a, b| a.1.total_cmp(&b.1));
    choices.into_iter().map(|p| p.0).collect()
}

/// Keep note proposals separate until after feasibility filtering. Adding a
/// nearby note rest must not evict a previously viable structural candidate
/// from the bounded search before either arrangement has been evaluated.
fn note_windows(
    t: &TrackAnalysis,
    source: &Polyline,
    n: f32,
    desired: (f32, f32),
    outgoing: bool,
    proposals: &Proposals,
) -> Vec<(f32, f32)> {
    let points = proposals.notes.get_or_init(|| {
        let (lower, upper) = (source.sample(0.), source.sample(n));
        notes::windows(t)
            .into_iter()
            .filter(|(lo, hi)| *lo >= lower - 0.001 && *hi <= upper + 0.001 && hi > lo)
            .map(|(lo, hi)| {
                (
                    (coordinate(source, lo), coordinate(source, hi)),
                    if outgoing { hi } else { lo },
                )
            })
            .collect()
    });
    let anchor = source.sample(if outgoing { desired.1 } else { desired.0 });
    let total = points.len();
    if total <= u16::MAX as usize {
        let mut stack = [0u64; 512];
        let mut heap = Vec::new();
        let keys: &mut [u64] = if total <= stack.len() {
            &mut stack[..total]
        } else {
            heap.resize(total, 0);
            &mut heap
        };
        let mut ok = true;
        for (idx, &(_, at)) in points.iter().enumerate() {
            let d = (at - anchor).abs();
            if !d.is_finite() || d < 0. {
                ok = false;
                break;
            }
            let bits = if d == 0. { 0u32 } else { d.to_bits() };
            keys[idx] = ((bits as u64) << 16) | (idx as u64);
        }
        if ok {
            keys.sort_unstable();
            let mut out = Vec::with_capacity(total);
            for &code in keys.iter() {
                out.push(points[(code & 0xffff) as usize].0);
            }
            return out;
        }
    }
    let mut choices = points.clone();
    choices.sort_by(|a, b| (a.1 - anchor).abs().total_cmp(&(b.1 - anchor).abs()));
    choices.into_iter().map(|p| p.0).collect()
}

#[cfg(test)]
fn fit(
    t: &TrackAnalysis,
    source: &Polyline,
    n: f32,
    desired: (f32, f32),
    outgoing: bool,
) -> Option<(f32, f32)> {
    windows(t, source, n, desired, outgoing).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{PhraseBoundary, SectionLabel};
    #[test]
    fn synth_release_uses_observed_phrase_and_four_local_bars() {
        for bpm in [90., 120., 175.] {
            let mut t = crate::tests::track(1, bpm, "8A", SectionLabel::Outro, 64, 0.9, 0.2);
            let bar = 240. / bpm;
            t.phrase_boundaries = vec![
                PhraseBoundary {
                    time_sec: 16. * bar,
                    confidence: 0.9,
                    novelty: 0.5,
                },
                PhraseBoundary {
                    time_sec: 20. * bar,
                    confidence: 0.9,
                    novelty: 0.,
                },
            ];
            let source = Polyline {
                nodes: vec![(0., 0.), (32., 32. * bar)],
            };
            let release = fit(&t, &source, 32., (19.5, 20.), true).unwrap();
            assert!((release.0 - 12.).abs() < 0.01 && (release.1 - 16.).abs() < 0.01);
            let entry = fit(&t, &source, 32., (19.5, 20.), false).unwrap();
            assert!((entry.0 - 20.).abs() < 0.01 && (entry.1 - 24.).abs() < 0.01);
        }
    }
}
