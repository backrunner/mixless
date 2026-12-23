//! One bounded measurement grid shared by the local refinements. Source
//! clocks include deck tempo, delayed launch and loop wraps. No PCM reads.
use super::*;

pub(super) const STEP: f32 = 0.05;
pub(super) const WINDOW: usize = 8;
pub(super) type Lines = [Polyline; 6];

pub(super) struct Side {
    pub sec: f32,
    pub gain: f32,
    pub band_gain: [f32; 3],
    pub dry_band: [f32; 3],
    pub power: StemPower,
}

pub(super) struct Row {
    pub u: f32,
    pub time: f32,
    pub side: [Side; 2],
}

pub(super) fn bar(p: &MixPlan, t: f32) -> f32 {
    let mut hint = 0;
    bar_with_hint(p, t, &mut hint)
}

fn bar_with_hint(p: &MixPlan, t: f32, hint: &mut usize) -> f32 {
    let clock = &p.clock.nodes;
    let len = clock.len();
    let mut i = (*hint).min(len);
    if i > 0 && !(clock[i - 1].1 < t) {
        i = clock.partition_point(|&(_, sec)| sec < t);
    } else {
        while i < len && clock[i].1 < t {
            i += 1;
        }
    }
    *hint = i;
    if i == 0 {
        return 0.;
    }
    if i == len {
        return clock[i - 1].0;
    }
    let (a, x) = clock[i - 1];
    let (b, y) = clock[i];
    a + (b - a) * ((t - x) / (y - x).max(1e-6)).clamp(0., 1.)
}

pub(super) fn channel_gains(p: &MixPlan, u: f32) -> [f32; 2] {
    let x = ((1. + p.lanes.xfader.sample(u)) * 0.5).clamp(0., 1.);
    let ga = p.lanes.gain_a.sample(u);
    [
        (1. - x).sqrt() * if ga == 0. { 1. } else { 10f32.powf(ga / 20.) },
        if u < p.incoming_start_bar {
            0.
        } else {
            let gb = p.lanes.gain_b.sample(u);
            x.sqrt() * if gb == 0. { 1. } else { 10f32.powf(gb / 20.) }
        },
    ]
}

fn at_with_hint(s: &StemAnalysis, sec: f32, hint: &mut usize) -> Option<StemPower> {
    let frames = &s.frames;
    if sec < 0. || sec >= s.duration_sec || frames.is_empty() {
        return None;
    }
    let len = frames.len();
    let mid = |idx: usize| 0.5 * (frames[idx].start_sec + frames[idx].end_sec);
    let mut i = (*hint).min(len);
    if i > 0 && !(mid(i - 1) < sec) {
        i = frames.partition_point(|f| 0.5 * (f.start_sec + f.end_sec) < sec);
    } else {
        while i < len && mid(i) < sec {
            i += 1;
        }
    }
    *hint = i;
    let left = frames.get(i.saturating_sub(1))?;
    let a = left.power.as_deref()?;
    let Some(right) = frames.get(i).filter(|_| i > 0) else {
        return Some(a.clone());
    };
    let b = right.power.as_deref()?;
    let x = (left.start_sec + left.end_sec) * 0.5;
    let y = (right.start_sec + right.end_sec) * 0.5;
    let t = ((sec - x) / (y - x).max(1e-6)).clamp(0., 1.);
    let mix = |a: f32, b: f32| a + (b - a) * t;
    Some(StemPower {
        rms: std::array::from_fn(|j| mix(a.rms[j], b.rms[j])),
        bands: std::array::from_fn(|bnd| {
            std::array::from_fn(|j| mix(a.bands[bnd][j], b.bands[bnd][j]))
        }),
    })
}

pub(super) fn band_gains_from(db: [f32; 3], lp: f32, hp: f32, gain: f32) -> [f32; 3] {
    if gain == 0. {
        return [0.; 3];
    }
    let eq0 = if db[0] == 0. {
        1.
    } else {
        10f32.powf(db[0] / 20.)
    };
    let eq1 = if db[1] == db[0] {
        eq0
    } else if db[1] == 0. {
        1.
    } else {
        10f32.powf(db[1] / 20.)
    };
    let eq2 = if db[2] == db[1] {
        eq1
    } else if db[2] == db[0] {
        eq0
    } else if db[2] == 0. {
        1.
    } else {
        10f32.powf(db[2] / 20.)
    };
    let eq_lin = [eq0, eq1, eq2];
    std::array::from_fn(|b| gain * crate::level::filter_gain_band(lp, hp, b) * eq_lin[b])
}

#[cfg(test)]
pub(super) fn band_gains(p: &MixPlan, d: usize, u: f32, gain: f32) -> [f32; 3] {
    if gain == 0. {
        return [0.; 3];
    }
    let (eq, filter) = if d == 0 {
        (&p.lanes.eq_a, &p.lanes.filter_a)
    } else {
        (&p.lanes.eq_b, &p.lanes.filter_b)
    };
    let lp = if filter.lp_hz.nodes.is_empty() {
        20000.
    } else {
        filter.lp_hz.sample_log(u)
    };
    let hp = if filter.hp_hz.nodes.is_empty() {
        20.
    } else {
        filter.hp_hz.sample_log(u)
    };
    let db = [eq.low.sample(u), eq.mid.sample(u), eq.high.sample(u)];
    band_gains_from(db, lp, hp, gain)
}

pub(super) fn grid(p: &MixPlan, stems: [&StemAnalysis; 2]) -> Vec<Row> {
    use crate::cursor::{source_seconds_with_cursor, PolylineCursor};
    let duration = p.clock.sample(p.overlap_end_bar());
    if !(0.3..=120.).contains(&duration) {
        return Vec::new();
    }
    let count = (duration / STEP).floor() as usize;
    let l = &p.lanes;
    let mut clock_hint = 0usize;
    let mut xf_c = PolylineCursor::new(&l.xfader);
    let mut gain_c = [
        PolylineCursor::new(&l.gain_a),
        PolylineCursor::new(&l.gain_b),
    ];
    let mut src_c = [
        PolylineCursor::new(&p.outgoing_source),
        PolylineCursor::new(&p.incoming_source),
    ];
    let mut eq_c = [
        [
            PolylineCursor::new(&l.eq_a.low),
            PolylineCursor::new(&l.eq_a.mid),
            PolylineCursor::new(&l.eq_a.high),
        ],
        [
            PolylineCursor::new(&l.eq_b.low),
            PolylineCursor::new(&l.eq_b.mid),
            PolylineCursor::new(&l.eq_b.high),
        ],
    ];
    let has_lp = [
        !l.filter_a.lp_hz.nodes.is_empty(),
        !l.filter_b.lp_hz.nodes.is_empty(),
    ];
    let has_hp = [
        !l.filter_a.hp_hz.nodes.is_empty(),
        !l.filter_b.hp_hz.nodes.is_empty(),
    ];
    let mut lp_c = [
        PolylineCursor::new(&l.filter_a.lp_hz),
        PolylineCursor::new(&l.filter_b.lp_hz),
    ];
    let mut hp_c = [
        PolylineCursor::new(&l.filter_a.hp_hz),
        PolylineCursor::new(&l.filter_b.hp_hz),
    ];
    let mut frame_hints = [0usize; 2];

    let mut rows = Vec::with_capacity(count);
    for i in 0..count {
        let time = (i as f32 + 0.5) * STEP;
        let u = bar_with_hint(p, time, &mut clock_hint);
        let x = ((1. + xf_c.sample(u)) * 0.5).clamp(0., 1.);
        let ga = gain_c[0].sample(u);
        let gains = [
            (1. - x).sqrt() * if ga == 0. { 1. } else { 10f32.powf(ga / 20.) },
            if u < p.incoming_start_bar {
                0.
            } else {
                let gb = gain_c[1].sample(u);
                x.sqrt() * if gb == 0. { 1. } else { 10f32.powf(gb / 20.) }
            },
        ];
        let side = std::array::from_fn(|d| {
            let sec = source_seconds_with_cursor(p, d == 1, u, &mut src_c[d]);
            let gain = gains[d];
            let band_gain = if gain == 0. {
                [0.; 3]
            } else {
                let lp = if has_lp[d] {
                    lp_c[d].sample_log(u)
                } else {
                    20000.
                };
                let hp = if has_hp[d] {
                    hp_c[d].sample_log(u)
                } else {
                    20.
                };
                let db = [
                    eq_c[d][0].sample(u),
                    eq_c[d][1].sample(u),
                    eq_c[d][2].sample(u),
                ];
                band_gains_from(db, lp, hp, gain)
            };
            let power = if d == 1 && u < p.incoming_start_bar {
                StemPower::default()
            } else {
                at_with_hint(stems[d], sec, &mut frame_hints[d]).unwrap_or_default()
            };
            let dry_band = [
                power.projected(0, [1.; 6]),
                power.projected(1, [1.; 6]),
                power.projected(2, [1.; 6]),
            ];
            Side {
                sec,
                gain,
                band_gain,
                dry_band,
                power,
            }
        });
        rows.push(Row { u, time, side });
    }
    rows
}

pub(super) fn lines(mix: &SixStemMix, d: usize) -> &Lines {
    if d == 0 {
        &mix.outgoing
    } else {
        &mix.incoming
    }
}
pub(super) fn amplitudes(lines: &Lines, u: f32) -> [f32; 6] {
    std::array::from_fn(|i| lines[i].sample(u))
}

/// Require 400 ms of support with at most two missing 50 ms bins.
/// The looser mask extends the edges, never seeds an independent region.
pub(super) fn regions(flags: &[(bool, bool)]) -> Vec<(usize, usize)> {
    // A 50 ms frame near a threshold can briefly change which source owns
    // the band. Permit the same two missing frames on either side of a
    // confirmed event as inside it. Only strong frames can trigger the move.
    const MAX_STEP: usize = 3;
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        if !flags[i].1 {
            i += 1;
            continue;
        }
        let start = i;
        let mut last = i;
        let mut strong = i;
        let mut count = 0;
        let mut confirmed = false;
        while i < flags.len() && i - last <= MAX_STEP {
            if flags[i].1 {
                last = i;
                if flags[i].0 {
                    if i - strong > MAX_STEP {
                        count = 0;
                    }
                    strong = i;
                    count += 1;
                    confirmed |= count >= WINDOW;
                }
            }
            i += 1;
        }
        if confirmed {
            ranges.push((start, last));
        }
    }
    ranges
}

/// Keep every original corner and add a 200 ms raised-cosine transition.
/// Smoothing is measured in the sounding source's own time.
pub(super) fn blend(
    p: &MixPlan,
    grid: &[Row],
    ranges: &[(usize, usize)],
    side: usize,
    original: &Polyline,
    target: impl Fn(f32) -> f32,
    amount: f32,
) -> Polyline {
    let end = p.overlap_end_bar();
    let mut points: Vec<f32> = original
        .nodes
        .iter()
        .map(|x| x.0)
        .chain([0., end])
        .collect();
    for &(a, b) in ranges {
        let i = a.saturating_sub(10);
        let j = (b + 11).min(grid.len());
        points.extend(grid[i..j].iter().map(|f| f.u));
    }
    points.sort_by(f32::total_cmp);
    points.dedup();
    let nodes = points
        .into_iter()
        .map(|u| {
            let x = original.sample(u);
            if u <= 0. || u >= end {
                return (u, x);
            }
            let t = p.clock.sample(u);
            let sec = p.source_seconds_at(side == 1, u);
            let mut distance = f32::INFINITY;
            for &(a, b) in ranges {
                let edge = if t < grid[a].time {
                    a
                } else if t > grid[b].time {
                    b
                } else {
                    distance = 0.;
                    break;
                };
                let delta = (t - grid[edge].time).abs();
                if delta <= 0.45 {
                    distance = distance.min(
                        (sec - grid[edge].side[side].sec)
                            .abs()
                            .clamp(0.5 * delta, 2. * delta),
                    );
                }
            }
            let w = 0.5 + 0.5 * (std::f32::consts::PI * (distance / 0.2).min(1.)).cos();
            (u, (x + amount * w * (target(u) - x)).clamp(0., 1.))
        })
        .collect();
    Polyline { nodes }
}
