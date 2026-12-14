#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
use super::cost::envelopes::gains;
use super::{highpass, power_with_filters, Frame, Shape};
use mixless_protocol::{MixPlan, Polyline, StemMix};

/// Source-clock observations shared by every shape of one arrangement.
pub(super) struct Prepared {
    pub(super) voices: [Vec<(f32, f32)>; 2],
    points: Vec<(f32, f32)>,
    pub(super) clock_n: f32,
    /// Number of leading grid points whose pure-outgoing (`g=[[1;4],[0;4]]`)
    /// `power_with_filters` satisfies `band[0][1..=2] * 0.125 >= 1e-12`,
    /// guaranteeing `eq == 0` throughout the prefix `u < min_start`.
    prefix_eq_zero_len: usize,
}

impl Prepared {
    pub(super) fn new(p: &MixPlan, ctx: &crate::PlanContext<'_>, frames: &[Frame], n: f32) -> Self {
        let voices: [Vec<(f32, f32)>; 2] = std::array::from_fn(|d| {
            let (t, source) = if d == 0 {
                (ctx.outgoing, &p.outgoing_source)
            } else {
                (ctx.incoming, &p.incoming_source)
            };
            let start = source.sample(0.);
            let end = source.sample(n);
            let Some(stems) = &t.stems else {
                return Vec::new();
            };
            let note_end = stems.notes.partition_point(|note| note.start_sec < end);
            let notes: Vec<_> = stems.notes[..note_end]
                .iter()
                .filter(|note| {
                    note.stem == mixless_protocol::StemKind::Vocals
                        && note.confidence >= 0.45
                        && note.end_sec > start
                })
                .collect();
            let first_f = stems.frames.partition_point(|f| f.end_sec <= start);
            let last_f = stems.frames.partition_point(|f| f.start_sec <= end);
            let mut clock = crate::cursor::PolylineCursor::new(&p.clock);
            let mut src_hint = 0usize;
            let mut note_lo = 0usize;
            let mut out = Vec::new();
            for f in &stems.frames[first_f..last_f] {
                if f.rms[0].powi(2) <= (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001 {
                    continue;
                }
                let active = if f.vocal_activity >= 0.2 {
                    true
                } else {
                    while note_lo < notes.len() && notes[note_lo].end_sec <= f.start_sec {
                        note_lo += 1;
                    }
                    let mut hit = false;
                    for note in &notes[note_lo..] {
                        if note.start_sec >= f.end_sec {
                            break;
                        }
                        if note.end_sec > f.start_sec {
                            hit = true;
                            break;
                        }
                    }
                    hit
                };
                if active {
                    let u = super::bar_at_hint(source, &mut src_hint, f.start_sec);
                    out.push((u, clock.sample(u)));
                }
            }
            out
        });
        let mut clock = crate::cursor::PolylineCursor::new(&p.clock);
        let points: Vec<(f32, f32)> = (0..=n as usize * 64)
            .map(|i| {
                let u = i as f32 / 64.;
                (u, clock.sample(u))
            })
            .collect();
        let clock_n = p.clock.sample(n);
        let mut prefix_eq_zero_len = 0usize;
        for &(u, sec) in &points {
            if u > n || sec > clock_n {
                break;
            }
            let f_idx = ((u / n * 128.).round() as usize).min(128);
            let f = &frames[f_idx];
            let band = power_with_filters(f, [[1.; 4], [0.; 4]], [20., 20.]);
            if band[0][1] * 0.125 >= 1e-12 && band[0][2] * 0.125 >= 1e-12 {
                prefix_eq_zero_len += 1;
            } else {
                break;
            }
        }
        Self {
            voices,
            points,
            clock_n,
            prefix_eq_zero_len,
        }
    }
}

#[inline(always)]
fn push_compact(nodes: &mut Vec<(f32, f32)>, u: f32, v: f32) {
    let len = nodes.len();
    if len >= 2
        && nodes[len - 1].1.to_bits() == v.to_bits()
        && nodes[len - 2].1.to_bits() == v.to_bits()
    {
        nodes[len - 1].0 = u;
    } else {
        nodes.push((u, v));
    }
}

/// Reusable worker-local buffers to avoid allocating `points` and `voice_times`
/// on every candidate evaluated inside `evaluation::choose`.
#[derive(Default)]
pub(super) struct Scratch {
    voice_times: [Vec<f32>; 2],
    points: Vec<(f32, f32)>,
}

/// Splice sorted fade endpoints into a regular 1/64-bar grid. Copy each
/// intervening run in bulk. The grid spacing exceeds the dedup tolerance,
/// so only the two neighbours of each insertion can coincide with it.
fn merge_points(
    points: &mut Vec<(f32, f32)>,
    mut grid: &[(f32, f32)],
    extra: &[f32],
    clock: &Polyline,
) {
    points.reserve(grid.len() + extra.len());
    for &u in extra {
        if points.last().is_some_and(|p| (u - p.0).abs() < 1e-6) {
            continue;
        }
        let n = grid.partition_point(|p| p.0.total_cmp(&u).is_le());
        let (run, rest) = grid.split_at(n);
        points.extend_from_slice(run);
        grid = rest;
        if points.last().is_some_and(|p| (u - p.0).abs() < 1e-6) {
            continue;
        }
        points.push((u, clock.sample(u)));
        if grid.first().is_some_and(|p| (u - p.0).abs() < 1e-6) {
            grid = &grid[1..];
        }
    }
    points.extend_from_slice(grid);
}
pub(super) fn apply_prepared_compact(
    p: &mut MixPlan,
    frames: &[Frame],
    shape: &Shape,
    prepared: &Prepared,
    buffers: &mut Scratch,
) -> Option<()> {
    let n = p.summary.as_ref()?.length_bars as f32;
    for d in 0..2 {
        let fade = shape[d][0];
        let times = &mut buffers.voice_times[d];
        times.clear();
        for &(u, sec) in &prepared.voices[d] {
            let gain = fade.at(u);
            let gain = if d == 0 { 1. - gain } else { gain };
            if gain > 0.01 {
                times.push(sec);
            }
        }
    }
    let last = p.clock.nodes.last()?.0.max(n);
    let mut extra = [0f32; 16];
    let mut min_start = f32::INFINITY;
    let mut max_end = f32::NEG_INFINITY;
    for d in 0..2 {
        for s in 0..4 {
            let fade = shape[d][s];
            let idx = (d * 4 + s) * 2;
            extra[idx] = fade.start;
            extra[idx + 1] = fade.end;
            min_start = min_start.min(fade.start).min(fade.end);
            max_end = max_end.max(fade.start).max(fade.end);
        }
    }
    extra.sort_by(f32::total_cmp);
    let points = &mut buffers.points;
    points.clear();

    // Skip building/evaluating the guaranteed-neutral prefix grid points
    // before `min_start`, keeping exact `(0., _)` and last-prefix endpoint.
    let prefix_skip = if min_start > 0. && prepared.prefix_eq_zero_len > 1 {
        let before = prepared.points[..prepared.prefix_eq_zero_len]
            .partition_point(|&(gu, _)| gu < min_start - 1e-5);
        before.saturating_sub(1)
    } else {
        0
    };
    if prefix_skip > 0 {
        let first = prepared.points[0];
        points.push(first);
        let prev = prepared.points[prefix_skip - 1];
        if (prev.0 - first.0).abs() >= 1e-6 {
            points.push(prev);
        }
    }
    merge_points(points, &prepared.points[prefix_skip..], &extra, &p.clock);
    let voice_times = &buffers.voice_times;
    let mut mix = p.stem_mix.take().unwrap_or_else(|| StemMix {
        outgoing: std::array::from_fn(|_| Polyline::default()),
        incoming: std::array::from_fn(|_| Polyline::default()),
    });
    for line in mix.outgoing.iter_mut().chain(mix.incoming.iter_mut()) {
        line.nodes.clear();
    }
    let mut previous = [[0f32; 3]; 2];
    let mut prev_sec = 0.;
    let mut previous_x = -1.;
    let l = &mut p.lanes;
    for line in [
        &mut l.xfader,
        &mut l.gain_a,
        &mut l.gain_b,
        &mut l.filter_a.hp_hz,
        &mut l.filter_b.hp_hz,
        &mut l.eq_a.low,
        &mut l.eq_a.mid,
        &mut l.eq_a.high,
        &mut l.eq_b.low,
        &mut l.eq_b.mid,
        &mut l.eq_b.high,
    ] {
        line.nodes.clear();
    }
    for filter in [&mut l.filter_a, &mut l.filter_b] {
        filter.lp_hz.nodes.clear();
        filter.lp_hz.nodes.push((0.0, 20000.));
    }
    let clock_n = prepared.clock_n;
    let mut voice_pos = [0usize; 2];
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let (start0, end0, diff0, step0, start1, end1, diff1, step1) = unsafe {
        use std::arch::aarch64::*;
        let zero = vdupq_n_f32(0.);
        let s0 = vld1q_f32(shape[0].map(|f| f.start).as_ptr());
        let e0 = vld1q_f32(shape[0].map(|f| f.end).as_ptr());
        let d0 = vsubq_f32(e0, s0);
        let st0 = vcleq_f32(d0, zero);
        let s1 = vld1q_f32(shape[1].map(|f| f.start).as_ptr());
        let e1 = vld1q_f32(shape[1].map(|f| f.end).as_ptr());
        let d1 = vsubq_f32(e1, s1);
        let st1 = vcleq_f32(d1, zero);
        (s0, e0, d0, st0, s1, e1, d1, st1)
    };
    let mut prev_g_bits: Option<[[u32; 4]; 2]> = None;
    let mut prev_cutoff = [20f32; 2];
    let mut prev_routing = crate::part_routing::route([[1.; 4], [0.; 4]]);
    let mut prev_gain_a = 0f32;
    let mut prev_end_floor = 0f32;
    let mut g_run_end: Option<f32> = None;
    let mut prev_eq_bits: Option<[u32; 6]> = None;
    let mut prev_eq_vals = [0f32; 6];
    let mut eq_run_end: Option<f32> = None;
    let mut prev_f_idx = usize::MAX;
    let mut prev_owner = 0usize;
    let mut prev_target1 = 0f32;
    let mut prev_target2 = 0f32;
    let last_pt_u = points.last().map_or(n, |&(u, _)| u);
    let last_pt_sec = points.last().map_or(clock_n, |&(_, s)| s);
    macro_rules! emit_route {
        ($u:expr, $cutoff:expr, $routing:expr, $gain_a:expr, $end_floor:expr) => {{
            let u_v = $u;
            let cut = $cutoff;
            let r = $routing;
            push_compact(&mut l.filter_a.hp_hz.nodes, u_v, cut[0]);
            push_compact(&mut l.filter_b.hp_hz.nodes, u_v, cut[1]);
            push_compact(&mut l.xfader.nodes, u_v, r.crossfader);
            push_compact(&mut l.gain_a.nodes, u_v, $gain_a);
            push_compact(&mut l.gain_b.nodes, u_v, r.gain_db);
            for s in 0..4 {
                push_compact(&mut mix.outgoing[s].nodes, u_v, r.stems[0][s]);
            }
            let ef = $end_floor;
            for s in 0..4 {
                push_compact(&mut mix.incoming[s].nodes, u_v, r.stems[1][s].max(ef));
            }
        }};
    }
    macro_rules! emit_eq {
        ($u:expr, $vals:expr) => {{
            let u_v = $u;
            let v = $vals;
            push_compact(&mut l.eq_a.low.nodes, u_v, v[0]);
            push_compact(&mut l.eq_a.mid.nodes, u_v, v[1]);
            push_compact(&mut l.eq_a.high.nodes, u_v, v[2]);
            push_compact(&mut l.eq_b.low.nodes, u_v, v[3]);
            push_compact(&mut l.eq_b.mid.nodes, u_v, v[4]);
            push_compact(&mut l.eq_b.high.nodes, u_v, v[5]);
        }};
    }
    for (pt_idx, &(u, sec)) in points.iter().enumerate() {
        let f_idx = ((u / n * 128.).round() as usize).min(128);
        let f = &frames[f_idx];
        let dt = sec - prev_sec;
        let remaining = clock_n - sec;
        let g = if u < min_start {
            [[1.; 4], [0.; 4]]
        } else if u >= max_end {
            [[0.; 4], [1.; 4]]
        } else {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            unsafe {
                use std::arch::aarch64::*;
                let zero = vdupq_n_f32(0.);
                let one = vdupq_n_f32(1.);
                let pos = vdupq_n_f32(u);
                let eval = |start: float32x4_t,
                            end: float32x4_t,
                            diff: float32x4_t,
                            step_mask: uint32x4_t,
                            invert: bool|
                 -> [f32; 4] {
                    let x = vdivq_f32(vsubq_f32(pos, start), diff);
                    let x = vbslq_f32(vcltq_f32(x, zero), zero, x);
                    let x = vbslq_f32(vcgtq_f32(x, one), one, x);
                    let inner = vaddq_f32(vdupq_n_f32(-15.), vmulq_f32(vdupq_n_f32(6.), x));
                    let inner = vaddq_f32(vdupq_n_f32(10.), vmulq_f32(x, inner));
                    let smooth = vmulq_f32(vmulq_f32(vmulq_f32(x, x), x), inner);
                    let step = vbslq_f32(vcgeq_f32(pos, end), one, zero);
                    let value = vbslq_f32(step_mask, step, smooth);
                    let value = if invert { vsubq_f32(one, value) } else { value };
                    let mut out = [0f32; 4];
                    vst1q_f32(out.as_mut_ptr(), value);
                    out
                };
                [
                    eval(start0, end0, diff0, step0, true),
                    eval(start1, end1, diff1, step1, false),
                ]
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            gains(shape, u)
        };
        let g_bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
        let g_same = prev_g_bits == Some(g_bits);
        let (cutoff, routing) = if g_same {
            (prev_cutoff, prev_routing)
        } else {
            let cutoff = [highpass(g[0], g[1]), highpass(g[1], g[0])];
            let routing = crate::part_routing::route(g);
            prev_f_idx = usize::MAX;
            (cutoff, routing)
        };
        let x = routing.crossfader;
        let gain_a = if x == 1. && (previous_x == 1. || u >= n) {
            -96.
        } else {
            routing.gain_db
        };
        let end_floor = f32::from(u >= n);
        if g_same
            && gain_a.to_bits() == prev_gain_a.to_bits()
            && end_floor.to_bits() == prev_end_floor.to_bits()
        {
            g_run_end = Some(u);
        } else {
            if let Some(end_u) = g_run_end.take() {
                emit_route!(
                    end_u,
                    prev_cutoff,
                    prev_routing,
                    prev_gain_a,
                    prev_end_floor
                );
            }
            emit_route!(u, cutoff, routing, gain_a, end_floor);
            prev_g_bits = Some(g_bits);
            prev_cutoff = cutoff;
            prev_routing = routing;
            prev_gain_a = gain_a;
            prev_end_floor = end_floor;
        }
        let mut voice_cap = [-12f32; 2];
        for d in 0..2 {
            let vt = &voice_times[d];
            let mut idx = voice_pos[d];
            while idx < vt.len() && vt[idx] < sec - 0.05 {
                idx += 1;
            }
            voice_pos[d] = idx;
            if let Some(&at) = vt.get(idx) {
                voice_cap[d] = -(at - sec - 0.05).max(0.);
            }
        }
        let (owner, target1, target2) = if g_same && f_idx == prev_f_idx {
            (prev_owner, prev_target1, prev_target2)
        } else {
            let band = power_with_filters(f, g, cutoff);
            let owner = if f.voice[0] > 0.35 && g[0][0] > 0.5 {
                0
            } else if f.voice[1] > 0.35 && g[1][0] > 0.5 {
                1
            } else {
                usize::from(g[1][2] >= 0.5)
            };
            let background = 1 - owner;
            let calc = |b: usize| {
                let num = band[owner][b].max(1e-12) * 0.125;
                let den = band[background][b].max(1e-12);
                if num >= den {
                    0.
                } else {
                    (10. * (num / den).log10()).clamp(-12., 0.)
                }
            };
            let t1 = calc(1);
            let t2 = calc(2);
            prev_f_idx = f_idx;
            prev_owner = owner;
            prev_target1 = t1;
            prev_target2 = t2;
            (owner, t1, t2)
        };
        let background = 1 - owner;
        let neg_rem = -remaining;
        let vc0 = voice_cap[0];
        let vc1 = voice_cap[1];
        let c00 = 0f32
            .clamp(previous[0][0] - dt, previous[0][0] + dt)
            .max(neg_rem)
            .max(vc0);
        previous[0][0] = c00;
        let c10 = 0f32
            .clamp(previous[1][0] - dt, previous[1][0] + dt)
            .max(neg_rem)
            .max(vc1);
        previous[1][0] = c10;
        let req01 = if background == 0 { target1 } else { 0. };
        let c01 = req01
            .clamp(previous[0][1] - dt, previous[0][1] + dt)
            .max(neg_rem)
            .max(vc0);
        previous[0][1] = c01;
        let req11 = if background == 1 { target1 } else { 0. };
        let c11 = req11
            .clamp(previous[1][1] - dt, previous[1][1] + dt)
            .max(neg_rem)
            .max(vc1);
        previous[1][1] = c11;
        let req02 = if background == 0 { target2 } else { 0. };
        let c02 = req02
            .clamp(previous[0][2] - dt, previous[0][2] + dt)
            .max(neg_rem)
            .max(vc0);
        previous[0][2] = c02;
        let req12 = if background == 1 { target2 } else { 0. };
        let c12 = req12
            .clamp(previous[1][2] - dt, previous[1][2] + dt)
            .max(neg_rem)
            .max(vc1);
        previous[1][2] = c12;
        let eq_vals = [c00, c01, c02, c10, c11, c12];
        let eq_bits = eq_vals.map(f32::to_bits);
        if prev_eq_bits == Some(eq_bits) {
            eq_run_end = Some(u);
        } else {
            if let Some(end_u) = eq_run_end.take() {
                emit_eq!(end_u, prev_eq_vals);
            }
            emit_eq!(u, eq_vals);
            prev_eq_bits = Some(eq_bits);
            prev_eq_vals = eq_vals;
        }
        prev_sec = sec;
        previous_x = x;
        // Once past `max_end` with deck A muted (`x == 1`, `gain_a == -96`) and
        // deck B's EQ fully recovered to 0, every lane evaluated by screening
        // gates stays constant for the entire remainder up to `last_pt_u`.
        if u >= max_end
            && pt_idx + 1 < points.len()
            && last_pt_sec <= clock_n
            && x == 1.
            && gain_a == -96.
            && previous[1][0] == 0.
            && previous[1][1] == 0.
            && previous[1][2] == 0.
        {
            if let Some(end_u) = g_run_end.take() {
                emit_route!(
                    end_u,
                    prev_cutoff,
                    prev_routing,
                    prev_gain_a,
                    prev_end_floor
                );
            }
            if let Some(end_u) = eq_run_end.take() {
                emit_eq!(end_u, prev_eq_vals);
            }
            push_compact(&mut l.filter_a.hp_hz.nodes, last_pt_u, 20.);
            push_compact(&mut l.filter_b.hp_hz.nodes, last_pt_u, 20.);
            push_compact(&mut l.eq_a.low.nodes, last_pt_u, c00);
            push_compact(&mut l.eq_a.mid.nodes, last_pt_u, c01);
            push_compact(&mut l.eq_a.high.nodes, last_pt_u, c02);
            push_compact(&mut l.eq_b.low.nodes, last_pt_u, 0.);
            push_compact(&mut l.eq_b.mid.nodes, last_pt_u, 0.);
            push_compact(&mut l.eq_b.high.nodes, last_pt_u, 0.);
            push_compact(&mut l.xfader.nodes, last_pt_u, 1.);
            push_compact(&mut l.gain_a.nodes, last_pt_u, -96.);
            push_compact(&mut l.gain_b.nodes, last_pt_u, 0.);
            for s in 0..4 {
                push_compact(&mut mix.outgoing[s].nodes, last_pt_u, 0.);
                push_compact(&mut mix.incoming[s].nodes, last_pt_u, 1.);
            }
            break;
        }
    }
    if let Some(end_u) = g_run_end.take() {
        emit_route!(
            end_u,
            prev_cutoff,
            prev_routing,
            prev_gain_a,
            prev_end_floor
        );
    }
    if let Some(end_u) = eq_run_end.take() {
        emit_eq!(end_u, prev_eq_vals);
    }
    l.fx_send_a.nodes.clear();
    l.fx_send_a.nodes.push((0.0, 0.));
    l.fx_send_b.nodes.clear();
    l.fx_send_b.nodes.push((0.0, 0.));
    p.send_fx = None;
    p.requires_stems = true;
    if last > n {
        for line in &mut mix.outgoing {
            line.nodes.push((last, 0.));
        }
        for line in &mut mix.incoming {
            line.nodes.push((last, 1.));
        }
    }
    p.stem_mix = Some(mix);
    p.handoff_bar = Some(shape[1][3].start);
    Some(())
}

pub(super) fn apply_prepared(
    p: &mut MixPlan,
    frames: &[Frame],
    shape: &Shape,
    prepared: &Prepared,
    buffers: &mut Scratch,
) -> Option<()> {
    let n = p.summary.as_ref()?.length_bars as f32;
    // Channel EQ also attenuates the singer. Reserve its restoration before
    // each audible vocal entrance, even while that lane is still muted.
    // Exact source frames avoid losing a word between the fitter's coarse
    // energy samples. No extra analysis field or callback work is needed.
    for d in 0..2 {
        let fade = shape[d][0];
        let times = &mut buffers.voice_times[d];
        times.clear();
        for &(u, sec) in &prepared.voices[d] {
            let gain = fade.at(u);
            let gain = if d == 0 { 1. - gain } else { gain };
            if gain > 0.01 {
                times.push(sec);
            }
        }
    }
    let last = p.clock.nodes.last()?.0.max(n);
    let mut extra = [0f32; 16];
    for d in 0..2 {
        for s in 0..4 {
            let idx = (d * 4 + s) * 2;
            extra[idx] = shape[d][s].start;
            extra[idx + 1] = shape[d][s].end;
        }
    }
    extra.sort_by(f32::total_cmp);
    let points = &mut buffers.points;
    points.clear();
    merge_points(points, &prepared.points, &extra, &p.clock);
    let voice_times = &buffers.voice_times;
    let cap = points.len() + usize::from(last > n);
    let mut mix = p.stem_mix.take().unwrap_or_else(|| StemMix {
        outgoing: std::array::from_fn(|_| Polyline::default()),
        incoming: std::array::from_fn(|_| Polyline::default()),
    });
    for line in mix.outgoing.iter_mut().chain(mix.incoming.iter_mut()) {
        line.nodes.clear();
        line.nodes.reserve(cap);
    }
    let mut previous = [[0f32; 3]; 2];
    let mut prev_sec = 0.;
    let mut previous_x = -1.;
    let l = &mut p.lanes;
    for line in [
        &mut l.xfader,
        &mut l.gain_a,
        &mut l.gain_b,
        &mut l.filter_a.hp_hz,
        &mut l.filter_b.hp_hz,
        &mut l.eq_a.low,
        &mut l.eq_a.mid,
        &mut l.eq_a.high,
        &mut l.eq_b.low,
        &mut l.eq_b.mid,
        &mut l.eq_b.high,
    ] {
        line.nodes.clear();
        line.nodes.reserve(points.len());
    }
    // Filter only a genuinely isolated rhythm layer. Its bass and tonal
    // stems remain governed independently; the full incoming track ends dry.
    for filter in [&mut l.filter_a, &mut l.filter_b] {
        filter.lp_hz.nodes.clear();
        filter.lp_hz.nodes.push((0.0, 20000.));
    }
    let clock_n = prepared.clock_n;
    let mut voice_pos = [0usize; 2];
    let mut min_start = f32::INFINITY;
    let mut max_end = f32::NEG_INFINITY;
    for d in 0..2 {
        for s in 0..4 {
            let fade = shape[d][s];
            min_start = min_start.min(fade.start).min(fade.end);
            max_end = max_end.max(fade.start).max(fade.end);
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let (start0, end0, diff0, step0, start1, end1, diff1, step1) = unsafe {
        use std::arch::aarch64::*;
        let zero = vdupq_n_f32(0.);
        let s0 = vld1q_f32(shape[0].map(|f| f.start).as_ptr());
        let e0 = vld1q_f32(shape[0].map(|f| f.end).as_ptr());
        let d0 = vsubq_f32(e0, s0);
        let st0 = vcleq_f32(d0, zero);
        let s1 = vld1q_f32(shape[1].map(|f| f.start).as_ptr());
        let e1 = vld1q_f32(shape[1].map(|f| f.end).as_ptr());
        let d1 = vsubq_f32(e1, s1);
        let st1 = vcleq_f32(d1, zero);
        (s0, e0, d0, st0, s1, e1, d1, st1)
    };
    let mut prev_g_bits: Option<[[u32; 4]; 2]> = None;
    let mut prev_cutoff = [20f32; 2];
    let mut prev_routing = crate::part_routing::route([[1.; 4], [0.; 4]]);
    let mut prev_f_idx = usize::MAX;
    let mut prev_owner = 0usize;
    let mut prev_target1 = 0f32;
    let mut prev_target2 = 0f32;
    for &(u, sec) in points.iter() {
        let f_idx = ((u / n * 128.).round() as usize).min(128);
        let f = &frames[f_idx];
        let dt = sec - prev_sec;
        let remaining = clock_n - sec;
        let g = if u < min_start {
            [[1.; 4], [0.; 4]]
        } else if u >= max_end {
            [[0.; 4], [1.; 4]]
        } else {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            unsafe {
                use std::arch::aarch64::*;
                let zero = vdupq_n_f32(0.);
                let one = vdupq_n_f32(1.);
                let pos = vdupq_n_f32(u);
                let eval = |start: float32x4_t,
                            end: float32x4_t,
                            diff: float32x4_t,
                            step_mask: uint32x4_t,
                            invert: bool|
                 -> [f32; 4] {
                    let x = vdivq_f32(vsubq_f32(pos, start), diff);
                    let x = vbslq_f32(vcltq_f32(x, zero), zero, x);
                    let x = vbslq_f32(vcgtq_f32(x, one), one, x);
                    let inner = vaddq_f32(vdupq_n_f32(-15.), vmulq_f32(vdupq_n_f32(6.), x));
                    let inner = vaddq_f32(vdupq_n_f32(10.), vmulq_f32(x, inner));
                    let smooth = vmulq_f32(vmulq_f32(vmulq_f32(x, x), x), inner);
                    let step = vbslq_f32(vcgeq_f32(pos, end), one, zero);
                    let value = vbslq_f32(step_mask, step, smooth);
                    let value = if invert { vsubq_f32(one, value) } else { value };
                    let mut out = [0f32; 4];
                    vst1q_f32(out.as_mut_ptr(), value);
                    out
                };
                [
                    eval(start0, end0, diff0, step0, true),
                    eval(start1, end1, diff1, step1, false),
                ]
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            gains(shape, u)
        };
        let g_bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
        let g_same = prev_g_bits == Some(g_bits);
        let (cutoff, routing) = if g_same {
            (prev_cutoff, prev_routing)
        } else {
            let cutoff = [highpass(g[0], g[1]), highpass(g[1], g[0])];
            let routing = crate::part_routing::route(g);
            prev_g_bits = Some(g_bits);
            prev_cutoff = cutoff;
            prev_routing = routing;
            prev_f_idx = usize::MAX;
            (cutoff, routing)
        };
        l.filter_a.hp_hz.nodes.push((u, cutoff[0]));
        l.filter_b.hp_hz.nodes.push((u, cutoff[1]));
        // Compute voice EQ restoration cap once per deck per sample (shared across all 3 bands).
        let mut voice_cap = [-12f32; 2];
        for d in 0..2 {
            let vt = &voice_times[d];
            let mut idx = voice_pos[d];
            while idx < vt.len() && vt[idx] < sec - 0.05 {
                idx += 1;
            }
            voice_pos[d] = idx;
            if let Some(&at) = vt.get(idx) {
                voice_cap[d] = -(at - sec - 0.05).max(0.);
            }
        }
        let (owner, target1, target2) = if g_same && f_idx == prev_f_idx {
            (prev_owner, prev_target1, prev_target2)
        } else {
            let band = power_with_filters(f, g, cutoff);
            let owner = if f.voice[0] > 0.35 && g[0][0] > 0.5 {
                0
            } else if f.voice[1] > 0.35 && g[1][0] > 0.5 {
                1
            } else {
                usize::from(g[1][2] >= 0.5)
            };
            let background = 1 - owner;
            let calc = |b: usize| {
                let num = band[owner][b].max(1e-12) * 0.125;
                let den = band[background][b].max(1e-12);
                if num >= den {
                    0.
                } else {
                    (10. * (num / den).log10()).clamp(-12., 0.)
                }
            };
            let t1 = calc(1);
            let t2 = calc(2);
            prev_f_idx = f_idx;
            prev_owner = owner;
            prev_target1 = t1;
            prev_target2 = t2;
            (owner, t1, t2)
        };
        let background = 1 - owner;
        let neg_rem = -remaining;
        let vc0 = voice_cap[0];
        let vc1 = voice_cap[1];
        // b = 0: target is always 0.
        let c00 = 0f32
            .clamp(previous[0][0] - dt, previous[0][0] + dt)
            .max(neg_rem)
            .max(vc0);
        l.eq_a.low.nodes.push((u, c00));
        previous[0][0] = c00;
        let c10 = 0f32
            .clamp(previous[1][0] - dt, previous[1][0] + dt)
            .max(neg_rem)
            .max(vc1);
        l.eq_b.low.nodes.push((u, c10));
        previous[1][0] = c10;
        // b = 1
        let req01 = if background == 0 { target1 } else { 0. };
        let c01 = req01
            .clamp(previous[0][1] - dt, previous[0][1] + dt)
            .max(neg_rem)
            .max(vc0);
        l.eq_a.mid.nodes.push((u, c01));
        previous[0][1] = c01;
        let req11 = if background == 1 { target1 } else { 0. };
        let c11 = req11
            .clamp(previous[1][1] - dt, previous[1][1] + dt)
            .max(neg_rem)
            .max(vc1);
        l.eq_b.mid.nodes.push((u, c11));
        previous[1][1] = c11;
        // b = 2
        let req02 = if background == 0 { target2 } else { 0. };
        let c02 = req02
            .clamp(previous[0][2] - dt, previous[0][2] + dt)
            .max(neg_rem)
            .max(vc0);
        l.eq_a.high.nodes.push((u, c02));
        previous[0][2] = c02;
        let req12 = if background == 1 { target2 } else { 0. };
        let c12 = req12
            .clamp(previous[1][2] - dt, previous[1][2] + dt)
            .max(neg_rem)
            .max(vc1);
        l.eq_b.high.nodes.push((u, c12));
        previous[1][2] = c12;
        let x = routing.crossfader;
        l.xfader.nodes.push((u, x));
        let gain_a = if x == 1. && (previous_x == 1. || u >= n) {
            -96.
        } else {
            routing.gain_db
        };
        l.gain_a.nodes.push((u, gain_a));
        l.gain_b.nodes.push((u, routing.gain_db));
        for s in 0..4 {
            mix.outgoing[s].nodes.push((u, routing.stems[0][s]));
        }
        let end_floor = f32::from(u >= n);
        for s in 0..4 {
            mix.incoming[s]
                .nodes
                .push((u, routing.stems[1][s].max(end_floor)));
        }
        prev_sec = sec;
        previous_x = x;
    }
    l.fx_send_a.nodes.clear();
    l.fx_send_a.nodes.push((0.0, 0.));
    l.fx_send_b.nodes.clear();
    l.fx_send_b.nodes.push((0.0, 0.));
    p.send_fx = None;
    p.requires_stems = true;
    if last > n {
        for line in &mut mix.outgoing {
            line.nodes.push((last, 0.));
        }
        for line in &mut mix.incoming {
            line.nodes.push((last, 1.));
        }
    }
    p.stem_mix = Some(mix);
    p.handoff_bar = Some(shape[1][3].start);
    Some(())
}

pub(super) fn apply_description(p: &mut MixPlan, frames: &[Frame], shape: &Shape) -> Option<()> {
    let n = p.summary.as_ref()?.length_bars as f32;
    let (strategy, stages) = super::description::describe(frames, shape, n);
    let s = p.summary.as_mut()?;
    s.strategy = strategy;
    s.used_fallback = false;
    p.stages = stages;
    Some(())
}

#[cfg(test)]
pub(super) fn apply(
    p: &mut MixPlan,
    frames: &[Frame],
    shape: &Shape,
    ctx: &crate::PlanContext<'_>,
) -> Option<()> {
    let prepared = Prepared::new(p, ctx, frames, p.summary.as_ref()?.length_bars as f32);
    let mut buffers = Scratch::default();
    apply_prepared(p, frames, shape, &prepared, &mut buffers)?;
    apply_description(p, frames, shape)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_points_match_stable_grid_order_at_steps_and_near_duplicates() {
        let clock = Polyline {
            nodes: vec![(0., 0.), (1.5, 2.8), (4., 8.)],
        };
        let grid: Vec<_> = (0..=256)
            .map(|i| {
                let u = i as f32 / 64.;
                (u, clock.sample(u))
            })
            .collect();
        let mut points = Vec::new();
        for skip in [0, 1, 57] {
            for delta in [-1.1e-6, -0.9e-6, 0., 0.9e-6, 1.1e-6] {
                let mut extra = [
                    1. + delta,
                    1.,
                    1.,
                    1.04,
                    1.0400004,
                    1.0400012,
                    3.75 + delta,
                    4.,
                    4.25,
                ];
                extra.sort_by(f32::total_cmp);
                points.clear();
                if skip > 0 {
                    points.push(grid[0]);
                }
                let mut expected = points.clone();
                expected.extend_from_slice(&grid[skip..]);
                expected.extend(extra.map(|u| (u, clock.sample(u))));
                expected.sort_by(|a, b| a.0.total_cmp(&b.0));
                expected.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-6);
                merge_points(&mut points, &grid[skip..], &extra, &clock);
                assert_eq!(points, expected);
            }
        }
    }
}
