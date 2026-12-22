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
    pub power: StemPower,
}

pub(super) struct Row {
    pub u: f32,
    pub time: f32,
    pub side: [Side; 2],
}

pub(super) fn bar(p: &MixPlan, t: f32) -> f32 {
    let clock = &p.clock.nodes;
    let i = clock.partition_point(|&(_, sec)| sec < t);
    if i == 0 {
        return 0.;
    }
    if i == clock.len() {
        return clock[i - 1].0;
    }
    let (a, x) = clock[i - 1];
    let (b, y) = clock[i];
    a + (b - a) * ((t - x) / (y - x).max(1e-6)).clamp(0., 1.)
}

pub(super) fn channel_gains(p: &MixPlan, u: f32) -> [f32; 2] {
    let x = ((1. + p.lanes.xfader.sample(u)) * 0.5).clamp(0., 1.);
    [
        (1. - x).sqrt() * 10f32.powf(p.lanes.gain_a.sample(u) / 20.),
        if u < p.incoming_start_bar {
            0.
        } else {
            x.sqrt() * 10f32.powf(p.lanes.gain_b.sample(u) / 20.)
        },
    ]
}

fn at(s: &StemAnalysis, sec: f32) -> Option<StemPower> {
    let frames = &s.frames;
    if sec < 0. || sec >= s.duration_sec {
        return None;
    }
    let i = frames.partition_point(|f| 0.5 * (f.start_sec + f.end_sec) < sec);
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
    std::array::from_fn(|b| {
        let eq_lin = if db[b] == 0. {
            1.
        } else {
            10f32.powf(db[b] / 20.)
        };
        gain * crate::level::filter_gain_band(lp, hp, b) * eq_lin
    })
}

pub(super) fn grid(p: &MixPlan, stems: [&StemAnalysis; 2]) -> Vec<Row> {
    let duration = p.clock.sample(p.overlap_end_bar());
    if !(0.3..=120.).contains(&duration) {
        return Vec::new();
    }
    (0..(duration / STEP).floor() as usize)
        .map(|i| {
            let time = (i as f32 + 0.5) * STEP;
            let u = bar(p, time);
            let gains = channel_gains(p, u);
            let side = std::array::from_fn(|d| {
                let sec = p.source_seconds_at(d == 1, u);
                let gain = gains[d];
                let band_gain = band_gains(p, d, u, gain);
                let power = if d == 1 && u < p.incoming_start_bar {
                    StemPower::default()
                } else {
                    at(stems[d], sec).unwrap_or_default()
                };
                Side {
                    sec,
                    gain,
                    band_gain,
                    power,
                }
            });
            Row { u, time, side }
        })
        .collect()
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
