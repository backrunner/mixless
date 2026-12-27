use super::cost::envelopes::Envelopes;
use super::{highpass, power_with_filters, Frame, Shape};
use mixless_protocol::{MixPlan, Polyline, StemMix};

/// Source-clock observations shared by every shape of one arrangement.
pub(super) struct Prepared {
    pub(super) voices: [Vec<(f32, f32)>; 2],
    voices_monotonic: [bool; 2],
    points: Vec<(f32, f32)>,
    f_idx: Vec<u8>,
    pub(super) clock_n: f32,
    /// Number of leading grid points whose pure-outgoing (`g=[[1;4],[0;4]]`)
    /// `power_with_filters` satisfies `band[0][1..=2] * 0.125 >= 1e-12`,
    /// guaranteeing `eq == 0` throughout the prefix `u < min_start`.
    prefix_eq_zero_len: usize,
    /// For each of the 129 coarse frames, whether pure-outgoing (`[0]`) or
    /// pure-incoming (`[1]`) guarantees `(target1, target2) == (0., 0.)`.
    pure_target_zero: [[bool; 2]; 129],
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
        let grid_len = n as usize * 64 + 1;
        let mut points = Vec::with_capacity(grid_len);
        let mut f_idx = Vec::with_capacity(grid_len);
        for i in 0..grid_len {
            let u = i as f32 / 64.;
            points.push((u, clock.sample(u)));
            f_idx.push(((u / n * 128.).round() as usize).min(128) as u8);
        }
        let clock_n = p.clock.sample(n);
        let mut pure_target_zero = [[false; 2]; 129];
        for (i, f) in frames.iter().take(129).enumerate() {
            let b0 = mid_high_power_with_filters(f, [[1.; 4], [0.; 4]], [20., 20.]);
            pure_target_zero[i][0] = b0[0][0] * 0.125 >= 1e-12 && b0[0][1] * 0.125 >= 1e-12;
            let b1 = mid_high_power_with_filters(f, [[0.; 4], [1.; 4]], [20., 20.]);
            pure_target_zero[i][1] = b1[1][0] * 0.125 >= 1e-12 && b1[1][1] * 0.125 >= 1e-12;
        }
        let mut prefix_eq_zero_len = 0usize;
        for (k, &(u, sec)) in points.iter().enumerate() {
            if u > n || sec > clock_n {
                break;
            }
            if pure_target_zero[f_idx[k] as usize][0] {
                prefix_eq_zero_len += 1;
            } else {
                break;
            }
        }
        let voices_monotonic = [
            voices[0].windows(2).all(|w| w[0].0 <= w[1].0),
            voices[1].windows(2).all(|w| w[0].0 <= w[1].0),
        ];
        Self {
            voices,
            voices_monotonic,
            points,
            f_idx,
            clock_n,
            prefix_eq_zero_len,
            pure_target_zero,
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
    // Only evaluation::choose consults these, within one window per worker.
    pub(super) failures: crate::foreground::Failures,
    pub(super) projection: std::sync::Arc<crate::level::routed::Projection>,
    voice_times: [Vec<f32>; 2],
    voice_times_key: [Option<(u32, u32)>; 2],
    points: Vec<(f32, f32)>,
}

fn fill_voice_times(shape: &Shape, prepared: &Prepared, buffers: &mut Scratch) {
    for d in 0..2 {
        let fade = shape[d][0];
        let key = (fade.start.to_bits(), fade.end.to_bits());
        if buffers.voice_times_key[d] == Some(key) {
            continue;
        }
        buffers.voice_times_key[d] = Some(key);
        let times = &mut buffers.voice_times[d];
        times.clear();
        let vs = &prepared.voices[d];
        if prepared.voices_monotonic[d] && fade.start.is_finite() && fade.end.is_finite() {
            if fade.end <= fade.start {
                let split = vs.partition_point(|&(u, _)| u < fade.end);
                let slice = if d == 0 { &vs[..split] } else { &vs[split..] };
                times.extend(slice.iter().map(|&(_, sec)| sec));
            } else if d == 0 {
                let p0 = vs.partition_point(|&(u, _)| u < fade.start);
                times.extend(vs[..p0].iter().map(|&(_, sec)| sec));
                for &(u, sec) in &vs[p0..] {
                    if u >= fade.end {
                        break;
                    }
                    if 1. - fade.at(u) > 0.01 {
                        times.push(sec);
                    }
                }
            } else {
                let p0 = vs.partition_point(|&(u, _)| u <= fade.start);
                let p1 = p0 + vs[p0..].partition_point(|&(u, _)| u < fade.end);
                for &(u, sec) in &vs[p0..p1] {
                    if fade.at(u) > 0.01 {
                        times.push(sec);
                    }
                }
                times.extend(vs[p1..].iter().map(|&(_, sec)| sec));
            }
        } else {
            for &(u, sec) in vs {
                let gain = fade.at(u);
                let gain = if d == 0 { 1. - gain } else { gain };
                if gain > 0.01 {
                    times.push(sec);
                }
            }
        }
    }
}

/// Splice sorted fade endpoints into a regular 1/64-bar grid. Copy each
/// intervening run in bulk. The grid spacing exceeds the dedup tolerance,
/// so only the two neighbours of each insertion can coincide with it.
/// Returns `true` if any exact `1/32`-bar grid point was displaced by a
/// near-coincident fade endpoint.
fn merge_points(
    points: &mut Vec<(f32, f32)>,
    mut grid: &[(f32, f32)],
    extra: &[f32],
    clock: &Polyline,
) -> bool {
    let mut displaced_32 = false;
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
        if let Some(&(gu, _)) = grid.first().filter(|p| (u - p.0).abs() < 1e-6) {
            if u != gu {
                let step = gu * 32.;
                if (step as usize) as f32 == step {
                    displaced_32 = true;
                }
            }
            grid = &grid[1..];
        }
    }
    points.extend_from_slice(grid);
    displaced_32
}
/// Power the background deck may reach in the foreground's mid and high bands.
/// A second melody or voice stays 9 dB under. A deck with only its kit open has
/// neither to confuse, so it sits 3 dB under and is heard as a groove.
pub(super) fn separation(g: [f32; 4]) -> f32 {
    0.125 * 4f32.powf(1. - g[0].max(g[2]))
}

#[inline(always)]
fn mid_high_hp_denom(hp: f32) -> [f32; 2] {
    if hp == 20. {
        [super::HP20_DENOM[1], super::HP20_DENOM[2]]
    } else if hp == 250. {
        [super::HP250_DENOM[1], super::HP250_DENOM[2]]
    } else {
        let r1 = hp / 600.;
        let r2 = hp / 5000.;
        [1. + (r1 * r1) * (r1 * r1), 1. + (r2 * r2) * (r2 * r2)]
    }
}

#[inline(always)]
fn mid_high_power_cached(
    f: &Frame,
    g_sq: [[f32; 4]; 2],
    g_zero: [bool; 2],
    hp_denom: [[f32; 2]; 2],
) -> [[f32; 2]; 2] {
    #[inline(always)]
    fn deck(bands: &[[f32; 3]; 4], gs: [f32; 4], zero: bool, denom: [f32; 2]) -> [f32; 2] {
        if zero {
            return [0., 0.];
        }
        let s1 =
            bands[0][1] * gs[0] + bands[1][1] * gs[1] + bands[2][1] * gs[2] + bands[3][1] * gs[3];
        let s2 =
            bands[0][2] * gs[0] + bands[1][2] * gs[1] + bands[2][2] * gs[2] + bands[3][2] * gs[3];
        [s1 / denom[0], s2 / denom[1]]
    }
    [
        deck(&f.bands[0], g_sq[0], g_zero[0], hp_denom[0]),
        deck(&f.bands[1], g_sq[1], g_zero[1], hp_denom[1]),
    ]
}

#[inline(always)]
fn mid_high_power_with_filters(f: &Frame, g: [[f32; 4]; 2], hp: [f32; 2]) -> [[f32; 2]; 2] {
    #[inline(always)]
    fn deck(bands: &[[f32; 3]; 4], gd: [f32; 4], hp: f32) -> [f32; 2] {
        let g0 = gd[0] * gd[0];
        let g1 = gd[1] * gd[1];
        let g2 = gd[2] * gd[2];
        let g3 = gd[3] * gd[3];
        if g0 == 0. && g1 == 0. && g2 == 0. && g3 == 0. {
            return [0., 0.];
        }
        let s1 = bands[0][1] * g0 + bands[1][1] * g1 + bands[2][1] * g2 + bands[3][1] * g3;
        let s2 = bands[0][2] * g0 + bands[1][2] * g1 + bands[2][2] * g2 + bands[3][2] * g3;
        if hp == 20. {
            [s1 / super::HP20_DENOM[1], s2 / super::HP20_DENOM[2]]
        } else if hp == 250. {
            [s1 / super::HP250_DENOM[1], s2 / super::HP250_DENOM[2]]
        } else {
            let r1 = hp / 600.;
            let r2 = hp / 5000.;
            [
                s1 / (1. + (r1 * r1) * (r1 * r1)),
                s2 / (1. + (r2 * r2) * (r2 * r2)),
            ]
        }
    }
    [
        deck(&f.bands[0], g[0], hp[0]),
        deck(&f.bands[1], g[1], hp[1]),
    ]
}

pub(super) fn apply_prepared_compact(
    p: &mut MixPlan,
    frames: &[Frame],
    shape: &Shape,
    prepared: &Prepared,
    buffers: &mut Scratch,
) -> Option<()> {
    // Held singers are placeholders for phrasing, never automation knots.
    if !shape[1][0].end.is_finite() {
        return None;
    }
    let n = p.summary.as_ref()?.length_bars as f32;
    fill_voice_times(shape, prepared, buffers);
    let last = p.clock.nodes.last()?.0.max(n);
    let mut extra = [0f32; 16];
    let mut min_start = f32::INFINITY;
    let mut max_end = f32::NEG_INFINITY;
    let mut deck_min = [f32::INFINITY; 2];
    let mut deck_max = [f32::NEG_INFINITY; 2];
    for d in 0..2 {
        for s in 0..4 {
            let fade = shape[d][s];
            let idx = (d * 4 + s) * 2;
            extra[idx] = fade.start;
            extra[idx + 1] = fade.end;
            let lo = fade.start.min(fade.end);
            let hi = fade.start.max(fade.end);
            deck_min[d] = deck_min[d].min(lo);
            deck_max[d] = deck_max[d].max(hi);
            min_start = min_start.min(lo);
            max_end = max_end.max(hi);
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
    let displaced_32 = merge_points(points, &prepared.points[prefix_skip..], &extra, &p.clock);
    let voice_times = &buffers.voice_times;
    let mut mix = p.stem_mix.take().unwrap_or_else(|| StemMix {
        outgoing: std::array::from_fn(|_| Polyline::default()),
        incoming: std::array::from_fn(|_| Polyline::default()),
    });
    let init_cap = (points.len() / 4).clamp(64, 512);
    for line in mix.outgoing.iter_mut().chain(mix.incoming.iter_mut()) {
        line.nodes.clear();
        if line.nodes.capacity() < init_cap {
            line.nodes.reserve(init_cap);
        }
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
        if line.nodes.capacity() < init_cap {
            line.nodes.reserve(init_cap);
        }
    }
    for filter in [&mut l.filter_a, &mut l.filter_b] {
        filter.lp_hz.nodes.clear();
        filter.lp_hz.nodes.push((0.0, 20000.));
    }
    let clock_n = prepared.clock_n;
    let mut voice_pos = [0usize; 2];
    let envelopes = Envelopes::new(shape);
    let mut flat_until = [deck_min[0], deck_min[1]];
    let mut cached_g = [[1f32; 4], [0f32; 4]];
    let mut cached_g_bits = [cached_g[0].map(f32::to_bits), cached_g[1].map(f32::to_bits)];
    let mut prev_g_bits: Option<[[u32; 4]; 2]> = None;
    let mut prev_cutoff = [20f32; 2];
    let mut prev_routing = crate::part_routing::route([[1.; 4], [0.; 4]]);
    let mut prev_gain_a = 0f32;
    let mut prev_end_floor = 0f32;
    let mut g_run_end: Option<f32> = None;
    let mut prev_eq_bits: Option<[u32; 6]> = None;
    let mut prev_eq_vals = [0f32; 6];
    let mut prev_eq_all_zero = true;
    let mut eq_run_end: Option<f32> = None;
    let mut prev_f_idx = usize::MAX;
    let mut prev_owner = 0usize;
    let mut prev_target1 = 0f32;
    let mut prev_target2 = 0f32;
    let last_pt_u = points.last().map_or(n, |&(u, _)| u);
    let last_pt_sec = points.last().map_or(clock_n, |&(_, s)| s);
    let projection = std::sync::Arc::get_mut(&mut buffers.projection)
        .expect("previous screening scope finished");
    projection.reset(points.len() / 2 + 1, n, prefix_skip > 0, last_pt_u > n);
    if displaced_32 {
        projection.set_incomplete();
    }
    let mut xf_neg1_active = false;
    let mut xf_neg1_end: Option<f32> = None;
    let mut xf_pos1_start: Option<f32> = None;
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
    macro_rules! record_knot {
        ($u:expr, $routing:expr, $gain_a:expr, $cutoff:expr, $eq:expr, $end_floor:expr) => {{
            let u_v = $u;
            let step = u_v * 32.;
            if (step as usize) as f32 == step {
                if u_v == 0. {
                    let mut r0 = $routing;
                    if $end_floor > 0. {
                        for s in 0..4 {
                            r0.stems[1][s] = r0.stems[1][s].max($end_floor);
                        }
                    }
                    projection.set_zero(crate::level::routed::Knot {
                        route: r0,
                        gain_a: $gain_a,
                        hp: $cutoff,
                        eq: $eq,
                    });
                } else if u_v == n {
                    let mut rn = $routing;
                    for s in 0..4 {
                        rn.stems[1][s] = rn.stems[1][s].max(1.);
                    }
                    projection.set_end(crate::level::routed::Knot {
                        route: rn,
                        gain_a: $gain_a,
                        hp: $cutoff,
                        eq: $eq,
                    });
                } else if u_v > 0. && u_v < n {
                    projection.record(
                        u_v,
                        n,
                        crate::level::routed::Knot {
                            route: $routing,
                            gain_a: $gain_a,
                            hp: $cutoff,
                            eq: $eq,
                        },
                    );
                }
            }
        }};
    }
    let mut pt_idx = 0usize;
    while pt_idx < points.len() {
        let (u, sec) = points[pt_idx];
        let f_idx = ((u / n * 128.).round() as usize).min(128);
        let f = &frames[f_idx];
        let dt = sec - prev_sec;
        let remaining = clock_n - sec;
        let (g, g_same, g_bits) = if u < min_start {
            let g = [[1.; 4], [0.; 4]];
            let bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
            (g, prev_g_bits == Some(bits), bits)
        } else if u >= max_end {
            let g = [[0.; 4], [1.; 4]];
            let bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
            (g, prev_g_bits == Some(bits), bits)
        } else {
            let mut changed = false;
            for d in 0..2 {
                if u >= flat_until[d] {
                    let gd = if u >= deck_max[d] {
                        flat_until[d] = f32::INFINITY;
                        if d == 0 {
                            [0.; 4]
                        } else {
                            [1.; 4]
                        }
                    } else {
                        flat_until[d] = super::cost::next_deck_change(&shape[d], [0, 1, 2, 3], u);
                        envelopes.at_deck(d, u)
                    };
                    let b = gd.map(f32::to_bits);
                    if b != cached_g_bits[d] {
                        cached_g[d] = gd;
                        cached_g_bits[d] = b;
                        changed = true;
                    }
                }
            }
            let same = !changed && prev_g_bits == Some(cached_g_bits);
            (cached_g, same, cached_g_bits)
        };
        let (cutoff, routing) = if g_same {
            (prev_cutoff, prev_routing)
        } else {
            let cutoff = [highpass(g[0], g[1]), highpass(g[1], g[0])];
            let routing = crate::part_routing::route(g);
            prev_f_idx = usize::MAX;
            (cutoff, routing)
        };
        let x = routing.crossfader;
        if pt_idx == 0 {
            if x == -1. {
                xf_neg1_active = true;
                xf_neg1_end = Some(u);
            }
            if x == 1. {
                xf_pos1_start = Some(u);
            }
        } else {
            if xf_neg1_active {
                if x == -1. {
                    xf_neg1_end = Some(u);
                } else {
                    xf_neg1_active = false;
                }
            }
            if x == 1. {
                if xf_pos1_start.is_none() {
                    xf_pos1_start = Some(u);
                }
            } else {
                xf_pos1_start = None;
            }
        }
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
        let (owner, target1, target2) = if g_same && f_idx == prev_f_idx {
            (prev_owner, prev_target1, prev_target2)
        } else if u < min_start && prepared.pure_target_zero[f_idx][0] {
            prev_f_idx = f_idx;
            prev_owner = 0;
            prev_target1 = 0.;
            prev_target2 = 0.;
            (0, 0., 0.)
        } else if u >= max_end && prepared.pure_target_zero[f_idx][1] {
            prev_f_idx = f_idx;
            prev_owner = 1;
            prev_target1 = 0.;
            prev_target2 = 0.;
            (1, 0., 0.)
        } else {
            let band = mid_high_power_with_filters(f, g, cutoff);
            let owner = if f.voice[0] > 0.35 && g[0][0] > 0.5 {
                0
            } else if f.voice[1] > 0.35 && g[1][0] > 0.5 {
                1
            } else {
                usize::from(g[1][2] >= 0.5)
            };
            let background = 1 - owner;
            let separation = separation(g[background]);
            let calc = |b: usize| {
                let num = band[owner][b].max(1e-12) * separation;
                let den = band[background][b].max(1e-12);
                if num >= den {
                    0.
                } else if num <= den * 0.06309572 {
                    // 10^(-1.2) = 0.0630957344...; strictly below ensures -12 dB clamp.
                    -12.
                } else {
                    (10. * (num / den).log10()).clamp(-12., 0.)
                }
            };
            let t1 = calc(0);
            let t2 = calc(1);
            prev_f_idx = f_idx;
            prev_owner = owner;
            prev_target1 = t1;
            prev_target2 = t2;
            (owner, t1, t2)
        };
        if prev_eq_all_zero && target1 == 0. && target2 == 0. && remaining >= 0. && dt >= 0. {
            record_knot!(u, routing, gain_a, cutoff, previous, end_floor);
            let zero_bits = [0f32.to_bits(); 6];
            if prev_eq_bits == Some(zero_bits) {
                eq_run_end = Some(u);
            } else {
                if let Some(end_u) = eq_run_end.take() {
                    emit_eq!(end_u, prev_eq_vals);
                }
                emit_eq!(u, [0f32; 6]);
                prev_eq_bits = Some(zero_bits);
                prev_eq_vals = [0f32; 6];
            }
            prev_sec = sec;
            previous_x = x;
            if u >= max_end
                && pt_idx + 1 < points.len()
                && last_pt_sec <= clock_n
                && x == 1.
                && gain_a == -96.
            {
                let suffix_knot = crate::level::routed::Knot {
                    route: crate::part_routing::Routing {
                        crossfader: 1.,
                        gain_db: 0.,
                        stems: [[0.; 4], [1.; 4]],
                    },
                    gain_a: -96.,
                    hp: [20., 20.],
                    eq: [[0.; 3]; 2],
                };
                if u < n {
                    projection.set_suffix((u * 32.).floor() as usize + 1, suffix_knot);
                    projection.set_end(suffix_knot);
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
                push_compact(&mut l.filter_a.hp_hz.nodes, last_pt_u, 20.);
                push_compact(&mut l.filter_b.hp_hz.nodes, last_pt_u, 20.);
                push_compact(&mut l.eq_a.low.nodes, last_pt_u, 0.);
                push_compact(&mut l.eq_a.mid.nodes, last_pt_u, 0.);
                push_compact(&mut l.eq_a.high.nodes, last_pt_u, 0.);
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
            // Fast-forward consecutive zero-EQ points on a flat-gain plateau
            // sharing the same frame index (or guaranteed-zero prefix frames).
            if u < n && (x != 1. || gain_a == -96.) {
                let flat_limit = if u < min_start {
                    min_start.min(n)
                } else if u >= max_end {
                    n
                } else {
                    flat_until[0].min(flat_until[1]).min(n)
                };
                if u < flat_limit {
                    while pt_idx + 1 < points.len() {
                        let (nu, nsec) = points[pt_idx + 1];
                        if nu >= flat_limit || nsec < prev_sec || nsec > clock_n {
                            break;
                        }
                        let nf_idx = ((nu / n * 128.).round() as usize).min(128);
                        if nf_idx != prev_f_idx
                            && !(nu < min_start && prepared.pure_target_zero[nf_idx][0])
                        {
                            break;
                        }
                        prev_f_idx = nf_idx;
                        if xf_neg1_active {
                            xf_neg1_end = Some(nu);
                        }
                        record_knot!(nu, routing, gain_a, cutoff, previous, end_floor);
                        g_run_end = Some(nu);
                        eq_run_end = Some(nu);
                        prev_sec = nsec;
                        pt_idx += 1;
                    }
                }
            }
            pt_idx += 1;
            continue;
        }
        let background = 1 - owner;
        let neg_rem = -remaining;
        let (c00, c01, c02, c10, c11, c12) = if dt >= 0.
            && remaining >= 0.
            && previous[owner][0] == 0.
            && previous[owner][1] == 0.
            && previous[owner][2] == 0.
            && previous[background][0] == 0.
        {
            // Only the single ducked background deck can move away from 0 dB;
            // skip scanning the foreground deck's `voice_times` and its 3 zero bands.
            let vt = &voice_times[background];
            let mut idx = voice_pos[background];
            while idx < vt.len() && vt[idx] < sec - 0.05 {
                idx += 1;
            }
            voice_pos[background] = idx;
            let vc = vt.get(idx).map_or(-12f32, |&at| -(at - sec - 0.05).max(0.));
            let b1 = target1
                .clamp(previous[background][1] - dt, previous[background][1] + dt)
                .max(neg_rem)
                .max(vc);
            let b2 = target2
                .clamp(previous[background][2] - dt, previous[background][2] + dt)
                .max(neg_rem)
                .max(vc);
            previous[background][1] = b1;
            previous[background][2] = b2;
            if background == 0 {
                (0., b1, b2, 0., 0., 0.)
            } else {
                (0., 0., 0., 0., b1, b2)
            }
        } else {
            let mut vc0 = -12f32;
            {
                let vt = &voice_times[0];
                let mut idx = voice_pos[0];
                while idx < vt.len() && vt[idx] < sec - 0.05 {
                    idx += 1;
                }
                voice_pos[0] = idx;
                if let Some(&at) = vt.get(idx) {
                    vc0 = -(at - sec - 0.05).max(0.);
                }
            }
            let mut vc1 = -12f32;
            {
                let vt = &voice_times[1];
                let mut idx = voice_pos[1];
                while idx < vt.len() && vt[idx] < sec - 0.05 {
                    idx += 1;
                }
                voice_pos[1] = idx;
                if let Some(&at) = vt.get(idx) {
                    vc1 = -(at - sec - 0.05).max(0.);
                }
            }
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
            (c00, c01, c02, c10, c11, c12)
        };
        prev_eq_all_zero = c00.to_bits() == 0
            && c01.to_bits() == 0
            && c02.to_bits() == 0
            && c10.to_bits() == 0
            && c11.to_bits() == 0
            && c12.to_bits() == 0;
        record_knot!(u, routing, gain_a, cutoff, previous, end_floor);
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
            let suffix_knot = crate::level::routed::Knot {
                route: crate::part_routing::Routing {
                    crossfader: 1.,
                    gain_db: 0.,
                    stems: [[0.; 4], [1.; 4]],
                },
                gain_a: -96.,
                hp: [20., 20.],
                eq: [previous[0], [0.; 3]],
            };
            if u < n {
                projection.set_suffix((u * 32.).floor() as usize + 1, suffix_knot);
                projection.set_end(suffix_knot);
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
        pt_idx += 1;
    }
    projection.finish(xf_neg1_end, xf_pos1_start);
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

/// Populate `buffers.projection` with exact `1/32`-bar routed controls without
/// materializing the 19 automation `Polyline`s or computing `part_routing::route`
/// on odd `1/64`-bar points. Returns `Some(true)` when every `1/32`-bar knot
/// (plus `incoming_start_bar`) is covered without displaced-knot holes.
pub(super) fn render_projection(
    p: &MixPlan,
    frames: &[Frame],
    shape: &Shape,
    prepared: &Prepared,
    buffers: &mut Scratch,
) -> Option<bool> {
    if !shape[1][0].end.is_finite() {
        return None;
    }
    let n = p.summary.as_ref()?.length_bars as f32;
    let _ = p.clock.nodes.last()?;
    fill_voice_times(shape, prepared, buffers);
    let mut extra = [0f32; 16];
    let mut min_start = f32::INFINITY;
    let mut max_end = f32::NEG_INFINITY;
    let mut deck_min = [f32::INFINITY; 2];
    let mut deck_max = [f32::NEG_INFINITY; 2];
    for d in 0..2 {
        for s in 0..4 {
            let fade = shape[d][s];
            let idx = (d * 4 + s) * 2;
            extra[idx] = fade.start;
            extra[idx + 1] = fade.end;
            let lo = fade.start.min(fade.end);
            let hi = fade.start.max(fade.end);
            deck_min[d] = deck_min[d].min(lo);
            deck_max[d] = deck_max[d].max(hi);
            min_start = min_start.min(lo);
            max_end = max_end.max(hi);
        }
    }
    extra.sort_by(f32::total_cmp);
    let prefix_skip = if min_start > 0. && prepared.prefix_eq_zero_len > 1 {
        let before = prepared.points[..prepared.prefix_eq_zero_len]
            .partition_point(|&(gu, _)| gu < min_start - 1e-5);
        before.saturating_sub(1)
    } else {
        0
    };
    let min_grid_u = prepared.points.get(prefix_skip).map_or(0., |&(u, _)| u);
    let max_grid_u = prepared.points.last().map_or(0., |&(u, _)| u);
    let direct_grid = !prepared.points.is_empty()
        && extra.iter().all(|&u| {
            u.is_finite() && u >= min_grid_u && u <= max_grid_u && {
                let s = u * 64.;
                (s as usize) as f32 == s
            }
        })
        && (prefix_skip == 0
            || (prepared.points[0].1 >= 0.
                && prepared.points[prefix_skip - 1].1 >= prepared.points[0].1
                && prepared.points[prefix_skip - 1].1 <= prepared.clock_n));
    let (points, f_idxs, grid_base, displaced_32): (
        &[(f32, f32)],
        Option<&[u8]>,
        Option<usize>,
        bool,
    ) = if direct_grid {
        (
            &prepared.points[prefix_skip..],
            Some(&prepared.f_idx[prefix_skip..]),
            Some(prefix_skip),
            false,
        )
    } else {
        let buf = &mut buffers.points;
        buf.clear();
        if prefix_skip > 0 {
            let first = prepared.points[0];
            buf.push(first);
            let prev = prepared.points[prefix_skip - 1];
            if (prev.0 - first.0).abs() >= 1e-6 {
                buf.push(prev);
            }
        }
        let d32 = merge_points(buf, &prepared.points[prefix_skip..], &extra, &p.clock);
        (buf.as_slice(), None, None, d32)
    };
    let voice_times = &buffers.voice_times;
    let mut previous = [[0f32; 3]; 2];
    let mut prev_sec = 0.;
    let mut previous_x_is_one = false;
    let clock_n = prepared.clock_n;
    let mut voice_pos = [0usize; 2];
    let envelopes = Envelopes::new(shape);
    let mut flat_until = [deck_min[0], deck_min[1]];
    let mut cached_g = [[1f32; 4], [0f32; 4]];
    let mut cached_g_bits = [cached_g[0].map(f32::to_bits), cached_g[1].map(f32::to_bits)];
    let mut prev_g_bits: Option<[[u32; 4]; 2]> = None;
    let mut prev_cutoff = [20f32; 2];
    let mut prev_g_sq = [[1f32; 4], [0f32; 4]];
    let mut prev_g_zero = [false, true];
    let mut prev_hp_denom = [
        [super::HP20_DENOM[1], super::HP20_DENOM[2]],
        [super::HP20_DENOM[1], super::HP20_DENOM[2]],
    ];
    let mut prev_routing = crate::part_routing::route([[1.; 4], [0.; 4]]);
    let mut routing_valid = false;
    let mut prev_x_neg1 = true;
    let mut prev_x_pos1 = false;
    let mut prev_eq_all_zero = true;
    let mut prev_f_idx = usize::MAX;
    let mut prev_owner = 0usize;
    let mut prev_target1 = 0f32;
    let mut prev_target2 = 0f32;
    let last_pt_u = points.last().map_or(n, |&(u, _)| u);
    let last_pt_sec = points.last().map_or(clock_n, |&(_, s)| s);
    let projection = std::sync::Arc::get_mut(&mut buffers.projection)
        .expect("previous screening scope finished");
    projection.reset(points.len() / 2 + 2, n, prefix_skip > 0, last_pt_u > n);
    if displaced_32 {
        projection.set_incomplete();
    }
    let mut xf_neg1_active = false;
    let mut xf_neg1_end: Option<f32> = None;
    let mut xf_pos1_start: Option<f32> = None;
    let mut first_point_emitted = false;
    if direct_grid && prefix_skip > 0 {
        // Emit the 1-2 skipped pure-outgoing prefix anchors directly without
        // copying `prepared.points[prefix_skip..]` into `buffers.points`.
        let first = prepared.points[0];
        let prev = prepared.points[prefix_skip - 1];
        projection.set_zero(crate::level::routed::NEUTRAL_PREFIX_KNOT);
        xf_neg1_active = true;
        xf_neg1_end = Some(first.0);
        if prefix_skip >= 2 && (prev.0 - first.0).abs() >= 1e-6 {
            xf_neg1_end = Some(prev.0);
            if ((prefix_skip - 1) & 1) == 0 && prev.0 > 0. && prev.0 < n {
                projection.record(prev.0, n, crate::level::routed::NEUTRAL_PREFIX_KNOT);
            }
        }
        prev_sec = prev.1;
        prev_g_bits = Some([[1f32.to_bits(); 4], [0f32.to_bits(); 4]]);
        prev_cutoff = [20., 20.];
        prev_g_sq = [[1.; 4], [0.; 4]];
        prev_g_zero = [false, true];
        prev_hp_denom = [
            [super::HP20_DENOM[1], super::HP20_DENOM[2]],
            [super::HP20_DENOM[1], super::HP20_DENOM[2]],
        ];
        prev_f_idx = prepared.f_idx[prefix_skip - 1] as usize;
        prev_owner = 0;
        prev_target1 = 0.;
        prev_target2 = 0.;
        first_point_emitted = true;
    }
    let pow2_n = (n as u32).is_power_of_two() && (n as u32) as f32 == n;
    let scale_n = if pow2_n { 128. / n } else { 0. };
    macro_rules! record_grid_knot {
        ($u:expr, $routing:expr, $gain_a:expr, $cutoff:expr, $eq:expr, $end_floor:expr) => {{
            let u_v = $u;
            if u_v == 0. {
                let mut r0 = $routing;
                if $end_floor > 0. {
                    for s in 0..4 {
                        r0.stems[1][s] = r0.stems[1][s].max($end_floor);
                    }
                }
                projection.set_zero(crate::level::routed::Knot {
                    route: r0,
                    gain_a: $gain_a,
                    hp: $cutoff,
                    eq: $eq,
                });
            } else if u_v == n {
                let mut rn = $routing;
                for s in 0..4 {
                    rn.stems[1][s] = rn.stems[1][s].max(1.);
                }
                projection.set_end(crate::level::routed::Knot {
                    route: rn,
                    gain_a: $gain_a,
                    hp: $cutoff,
                    eq: $eq,
                });
            } else if u_v > 0. && u_v < n {
                projection.record(
                    u_v,
                    n,
                    crate::level::routed::Knot {
                        route: $routing,
                        gain_a: $gain_a,
                        hp: $cutoff,
                        eq: $eq,
                    },
                );
            }
        }};
    }
    let mut pt_idx = 0usize;
    while pt_idx < points.len() {
        let (u, sec) = points[pt_idx];
        let f_idx = match f_idxs {
            Some(fi) => fi[pt_idx] as usize,
            None if pow2_n => ((u * scale_n).round() as usize).min(128),
            None => ((u / n * 128.).round() as usize).min(128),
        };
        let f = &frames[f_idx];
        let dt = sec - prev_sec;
        let remaining = clock_n - sec;
        let (g, g_same, g_bits) = if u < min_start {
            let g = [[1.; 4], [0.; 4]];
            let bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
            (g, prev_g_bits == Some(bits), bits)
        } else if u >= max_end {
            let g = [[0.; 4], [1.; 4]];
            let bits = [g[0].map(f32::to_bits), g[1].map(f32::to_bits)];
            (g, prev_g_bits == Some(bits), bits)
        } else {
            let mut changed = false;
            for d in 0..2 {
                if u >= flat_until[d] {
                    let gd = if u >= deck_max[d] {
                        flat_until[d] = f32::INFINITY;
                        if d == 0 {
                            [0.; 4]
                        } else {
                            [1.; 4]
                        }
                    } else {
                        flat_until[d] = super::cost::next_deck_change(&shape[d], [0, 1, 2, 3], u);
                        envelopes.at_deck(d, u)
                    };
                    let b = gd.map(f32::to_bits);
                    if b != cached_g_bits[d] {
                        cached_g[d] = gd;
                        cached_g_bits[d] = b;
                        changed = true;
                    }
                }
            }
            let same = !changed && prev_g_bits == Some(cached_g_bits);
            (cached_g, same, cached_g_bits)
        };
        let cutoff = if g_same {
            prev_cutoff
        } else {
            let cutoff = [highpass(g[0], g[1]), highpass(g[1], g[0])];
            let l0 = g[0][0].max(g[0][1]).max(g[0][2]).max(g[0][3]);
            let l1 = g[1][0].max(g[1][1]).max(g[1][2]).max(g[1][3]);
            prev_x_neg1 = l0 > 0.01 && l1 <= 0.01;
            prev_x_pos1 = l0 <= 0.01;
            prev_g_bits = Some(g_bits);
            prev_cutoff = cutoff;
            let gs0 = [
                g[0][0] * g[0][0],
                g[0][1] * g[0][1],
                g[0][2] * g[0][2],
                g[0][3] * g[0][3],
            ];
            let gs1 = [
                g[1][0] * g[1][0],
                g[1][1] * g[1][1],
                g[1][2] * g[1][2],
                g[1][3] * g[1][3],
            ];
            prev_g_sq = [gs0, gs1];
            prev_g_zero = [
                gs0[0] == 0. && gs0[1] == 0. && gs0[2] == 0. && gs0[3] == 0.,
                gs1[0] == 0. && gs1[1] == 0. && gs1[2] == 0. && gs1[3] == 0.,
            ];
            prev_hp_denom = [mid_high_hp_denom(cutoff[0]), mid_high_hp_denom(cutoff[1])];
            routing_valid = false;
            prev_f_idx = usize::MAX;
            cutoff
        };
        if !first_point_emitted && pt_idx == 0 {
            if prev_x_neg1 {
                xf_neg1_active = true;
                xf_neg1_end = Some(u);
            }
            if prev_x_pos1 {
                xf_pos1_start = Some(u);
            }
        } else {
            if xf_neg1_active {
                if prev_x_neg1 {
                    xf_neg1_end = Some(u);
                } else {
                    xf_neg1_active = false;
                }
            }
            if prev_x_pos1 {
                if xf_pos1_start.is_none() {
                    xf_pos1_start = Some(u);
                }
            } else {
                xf_pos1_start = None;
            }
        }
        let end_floor = f32::from(u >= n);
        let gain_a_muted = prev_x_pos1 && (previous_x_is_one || u >= n);
        let is_grid32 = match grid_base {
            Some(base) => ((base + pt_idx) & 1) == 0,
            None => {
                let step32 = u * 32.;
                (step32 as usize) as f32 == step32
            }
        };
        let (owner, target1, target2) = if g_same && f_idx == prev_f_idx {
            (prev_owner, prev_target1, prev_target2)
        } else if u < min_start && prepared.pure_target_zero[f_idx][0] {
            prev_f_idx = f_idx;
            prev_owner = 0;
            prev_target1 = 0.;
            prev_target2 = 0.;
            (0, 0., 0.)
        } else if u >= max_end && prepared.pure_target_zero[f_idx][1] {
            prev_f_idx = f_idx;
            prev_owner = 1;
            prev_target1 = 0.;
            prev_target2 = 0.;
            (1, 0., 0.)
        } else {
            let band = mid_high_power_cached(f, prev_g_sq, prev_g_zero, prev_hp_denom);
            let owner = if f.voice[0] > 0.35 && g[0][0] > 0.5 {
                0
            } else if f.voice[1] > 0.35 && g[1][0] > 0.5 {
                1
            } else {
                usize::from(g[1][2] >= 0.5)
            };
            let background = 1 - owner;
            let separation = separation(g[background]);
            let calc = |b: usize| {
                let num = band[owner][b].max(1e-12) * separation;
                let den = band[background][b].max(1e-12);
                if num >= den {
                    0.
                } else if num <= den * 0.06309572 {
                    -12.
                } else {
                    (10. * (num / den).log10()).clamp(-12., 0.)
                }
            };
            let t1 = calc(0);
            let t2 = calc(1);
            prev_f_idx = f_idx;
            prev_owner = owner;
            prev_target1 = t1;
            prev_target2 = t2;
            (owner, t1, t2)
        };
        if prev_eq_all_zero && target1 == 0. && target2 == 0. && remaining >= 0. && dt >= 0. {
            if is_grid32 {
                if !routing_valid {
                    prev_routing = crate::part_routing::route(g);
                    routing_valid = true;
                }
                let gain_a = if gain_a_muted {
                    -96.
                } else {
                    prev_routing.gain_db
                };
                record_grid_knot!(u, prev_routing, gain_a, cutoff, previous, end_floor);
            }
            prev_sec = sec;
            previous_x_is_one = prev_x_pos1;
            if u >= max_end && pt_idx + 1 < points.len() && last_pt_sec <= clock_n && gain_a_muted {
                let suffix_knot = crate::level::routed::Knot {
                    route: crate::part_routing::Routing {
                        crossfader: 1.,
                        gain_db: 0.,
                        stems: [[0.; 4], [1.; 4]],
                    },
                    gain_a: -96.,
                    hp: [20., 20.],
                    eq: [[0.; 3]; 2],
                };
                if u < n {
                    projection.set_suffix((u * 32.).floor() as usize + 1, suffix_knot);
                    projection.set_end(suffix_knot);
                }
                break;
            }
            if u < n && (!prev_x_pos1 || gain_a_muted) {
                let flat_limit = if u < min_start {
                    min_start.min(n)
                } else if u >= max_end {
                    n
                } else {
                    flat_until[0].min(flat_until[1]).min(n)
                };
                if u < flat_limit {
                    while pt_idx + 1 < points.len() {
                        let (nu, nsec) = points[pt_idx + 1];
                        if nu >= flat_limit || nsec < prev_sec || nsec > clock_n {
                            break;
                        }
                        let nf_idx = match f_idxs {
                            Some(fi) => fi[pt_idx + 1] as usize,
                            None if pow2_n => ((nu * scale_n).round() as usize).min(128),
                            None => ((nu / n * 128.).round() as usize).min(128),
                        };
                        if nf_idx != prev_f_idx
                            && !(nu < min_start && prepared.pure_target_zero[nf_idx][0])
                        {
                            break;
                        }
                        prev_f_idx = nf_idx;
                        if xf_neg1_active {
                            xf_neg1_end = Some(nu);
                        }
                        let next_is_grid32 = match grid_base {
                            Some(base) => ((base + pt_idx + 1) & 1) == 0,
                            None => {
                                let nstep = nu * 32.;
                                (nstep as usize) as f32 == nstep
                            }
                        };
                        if next_is_grid32 {
                            if !routing_valid {
                                prev_routing = crate::part_routing::route(g);
                                routing_valid = true;
                            }
                            let ngain_a = if prev_x_pos1 && previous_x_is_one {
                                -96.
                            } else {
                                prev_routing.gain_db
                            };
                            record_grid_knot!(nu, prev_routing, ngain_a, cutoff, previous, 0.);
                        }
                        prev_sec = nsec;
                        pt_idx += 1;
                    }
                }
            }
            pt_idx += 1;
            continue;
        }
        let background = 1 - owner;
        let neg_rem = -remaining;
        let (c00, c01, c02, c10, c11, c12) = if dt >= 0.
            && remaining >= 0.
            && previous[owner][0] == 0.
            && previous[owner][1] == 0.
            && previous[owner][2] == 0.
            && previous[background][0] == 0.
        {
            let vt = &voice_times[background];
            let mut idx = voice_pos[background];
            while idx < vt.len() && vt[idx] < sec - 0.05 {
                idx += 1;
            }
            voice_pos[background] = idx;
            let vc = vt.get(idx).map_or(-12f32, |&at| -(at - sec - 0.05).max(0.));
            let b1 = target1
                .clamp(previous[background][1] - dt, previous[background][1] + dt)
                .max(neg_rem)
                .max(vc);
            let b2 = target2
                .clamp(previous[background][2] - dt, previous[background][2] + dt)
                .max(neg_rem)
                .max(vc);
            previous[background][1] = b1;
            previous[background][2] = b2;
            if background == 0 {
                (0., b1, b2, 0., 0., 0.)
            } else {
                (0., 0., 0., 0., b1, b2)
            }
        } else {
            let mut vc0 = -12f32;
            {
                let vt = &voice_times[0];
                let mut idx = voice_pos[0];
                while idx < vt.len() && vt[idx] < sec - 0.05 {
                    idx += 1;
                }
                voice_pos[0] = idx;
                if let Some(&at) = vt.get(idx) {
                    vc0 = -(at - sec - 0.05).max(0.);
                }
            }
            let mut vc1 = -12f32;
            {
                let vt = &voice_times[1];
                let mut idx = voice_pos[1];
                while idx < vt.len() && vt[idx] < sec - 0.05 {
                    idx += 1;
                }
                voice_pos[1] = idx;
                if let Some(&at) = vt.get(idx) {
                    vc1 = -(at - sec - 0.05).max(0.);
                }
            }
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
            (c00, c01, c02, c10, c11, c12)
        };
        prev_eq_all_zero = c00.to_bits() == 0
            && c01.to_bits() == 0
            && c02.to_bits() == 0
            && c10.to_bits() == 0
            && c11.to_bits() == 0
            && c12.to_bits() == 0;
        if is_grid32 {
            if !routing_valid {
                prev_routing = crate::part_routing::route(g);
                routing_valid = true;
            }
            let gain_a = if gain_a_muted {
                -96.
            } else {
                prev_routing.gain_db
            };
            record_grid_knot!(u, prev_routing, gain_a, cutoff, previous, end_floor);
        }
        prev_sec = sec;
        previous_x_is_one = prev_x_pos1;
        if u >= max_end
            && pt_idx + 1 < points.len()
            && last_pt_sec <= clock_n
            && gain_a_muted
            && previous[1][0] == 0.
            && previous[1][1] == 0.
            && previous[1][2] == 0.
        {
            let suffix_knot = crate::level::routed::Knot {
                route: crate::part_routing::Routing {
                    crossfader: 1.,
                    gain_db: 0.,
                    stems: [[0.; 4], [1.; 4]],
                },
                gain_a: -96.,
                hp: [20., 20.],
                eq: [previous[0], [0.; 3]],
            };
            if u < n {
                projection.set_suffix((u * 32.).floor() as usize + 1, suffix_knot);
                projection.set_end(suffix_knot);
            }
            break;
        }
        pt_idx += 1;
    }
    projection.finish(xf_neg1_end, xf_pos1_start);
    Some(projection.is_complete(p.incoming_start_bar.clamp(0., n)))
}

pub(super) fn apply_prepared(
    p: &mut MixPlan,
    frames: &[Frame],
    shape: &Shape,
    prepared: &Prepared,
    buffers: &mut Scratch,
) -> Option<()> {
    // Held singers are placeholders for phrasing, never automation knots.
    if !shape[1][0].end.is_finite() {
        return None;
    }
    let n = p.summary.as_ref()?.length_bars as f32;
    // Channel EQ also attenuates the singer. Reserve its restoration before
    // each audible vocal entrance, even while that lane is still muted.
    // Exact source frames avoid losing a word between the fitter's coarse
    // energy samples. No extra analysis field or callback work is needed.
    buffers.voice_times_key = [None; 2];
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
    // Filter only a kit layered over the other deck's bass. Its stems remain
    // governed independently; the full incoming track ends dry.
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
    let envelopes = Envelopes::new(shape);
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
            envelopes.at(u)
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
            let separation = separation(g[background]);
            let calc = |b: usize| {
                let num = band[owner][b].max(1e-12) * separation;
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
