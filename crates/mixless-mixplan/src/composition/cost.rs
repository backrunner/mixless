//! Source-only reductions are shared by every shape; accumulation order is unchanged.
use super::{power, Frame, Shape};
use crate::score::Tonality;
pub(super) mod envelopes;
#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
use envelopes::gains;

#[derive(Debug)]
pub(super) enum Rejection {
    /// All the samples in this run failed the foreground test.
    Foreground { first: f32, last: f32 },
    /// The interval contains enough simultaneous tonal material to fail,
    /// possibly on nonconsecutive samples. A vocal clash needs just one.
    Tonal { first: f32, last: f32 },
    /// Routed power includes drums, so this rejection is shape-specific.
    Level(f32),
}

impl Rejection {
    pub(super) fn independent_of_drums(&self) -> bool {
        matches!(self, Self::Foreground { .. } | Self::Tonal { .. })
    }
}

struct PreparedFrame {
    frame: Frame,
    full: [f32; 2],
    full_sum_05: f32,
    sounding: [[bool; 4]; 2],
    melody: [f32; 2],
    available: f32,
    vocal: [f32; 2],
    foreground: [f32; 2],
    voice_both: bool,
    weight: [f32; 2],
    dt: f32,
    // Precomputed exact outcomes for prefix (`g = [[1;4],[0;4]]`) and suffix
    // (`g = [[0;4],[1;4]]`) frames, skipping `gains`, `power`, and `log10f`.
    absent_pure: [bool; 2],
    level_reject_pure: [bool; 2],
    cost_pure: [f32; 2],
}
pub(super) struct Prepared {
    data: Vec<PreparedFrame>,
    tonality: Tonality,
}
impl Prepared {
    pub(super) fn new(frames: &[Frame], tonality: Tonality) -> Self {
        let data = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let full = std::array::from_fn(|d| f.bands[d].iter().flatten().sum::<f32>());
                let melody: [f32; 2] = std::array::from_fn(|d| f.bands[d][2][1..].iter().sum());
                let vocal: [f32; 2] = std::array::from_fn(|d| f.bands[d][0].iter().sum());
                // Preserve the original flat sum: full[0] + full[1] would round differently.
                let total = f.bands.iter().flatten().flatten().sum::<f32>().max(1e-12);
                let full_sum_05 = (full[0] + full[1]) * 0.05;
                let available = melody[0].max(melody[1]);
                let foreground: [f32; 2] = [melody[0] + vocal[0], melody[1] + vocal[1]];
                let mut absent_pure = [false; 2];
                let mut level_reject_pure = [false; 2];
                let mut cost_pure = [0f32; 2];
                for pure in 0..2 {
                    let g = if pure == 0 {
                        [[1.; 4], [0.; 4]]
                    } else {
                        [[0.; 4], [1.; 4]]
                    };
                    let progress = g[1][2];
                    let bed = melody[0] * (g[0][2] * g[0][2]) + melody[1] * (g[1][2] * g[1][2]);
                    let voice = vocal[0] * (g[0][0] * g[0][0]) + vocal[1] * (g[1][0] * g[1][0]);
                    let expected = foreground[0] * (1. - progress) + foreground[1] * progress;
                    absent_pure[pure] = (available > full_sum_05
                        && bed < available * 0.0001
                        && voice < available * 0.125)
                        || (expected > full_sum_05 && bed + voice < expected * 0.25);
                    let p = power(f, g);
                    let target = (full[0] * (1. - progress) + full[1] * progress).max(1e-12);
                    let heard = (((((p[0][0] + p[0][1]) + p[0][2]) + p[1][0]) + p[1][1]) + p[1][2])
                        .max(1e-12);
                    let ratio = heard / target;
                    if ratio < 0.25 {
                        level_reject_pure[pure] = true;
                    } else {
                        let delta = 10. * ratio.log10();
                        if delta < -6. {
                            level_reject_pure[pure] = true;
                        } else {
                            cost_pure[pure] = delta.min(0.).powi(2) + 0.2 * delta.max(0.).powi(2);
                        }
                    }
                }
                PreparedFrame {
                    frame: Frame {
                        u: f.u,
                        sec: f.sec,
                        bands: f.bands,
                        voice: f.voice,
                    },
                    full,
                    full_sum_05,
                    melody,
                    available,
                    vocal,
                    sounding: std::array::from_fn(|d| {
                        std::array::from_fn(|s| f.bands[d][s].iter().sum::<f32>() > full[d] * 0.01)
                    }),
                    foreground,
                    voice_both: f.voice[0].min(f.voice[1]) > 0.35,
                    weight: std::array::from_fn(|d| f.bands[d][2].iter().sum::<f32>() / total),
                    dt: if i == 0 {
                        0.001
                    } else {
                        (f.sec - frames[i - 1].sec).max(0.001)
                    },
                    absent_pure,
                    level_reject_pure,
                    cost_pure,
                }
            })
            .collect();
        Self { data, tonality }
    }
}

struct SharedFrame {
    hp_prefix: [f32; 2],
    g_bass: [f32; 2],
    progress: f32,
    p0: [[f32; 3]; 2],
    p2: [[f32; 3]; 2],
    p3: [[f32; 3]; 2],
}

pub(super) struct PreparedShared {
    min_start: f32,
    max_end: f32,
    frames: Vec<SharedFrame>,
    slope_terms: Vec<f32>,
}

#[inline(always)]
fn eval_fade_exact(fade: super::Fade, u: f32, invert: bool) -> f32 {
    let v = if fade.end <= fade.start {
        f32::from(u >= fade.end)
    } else {
        let x = ((u - fade.start) / (fade.end - fade.start)).clamp(0., 1.);
        let inner = -15. + 6. * x;
        let inner = 10. + x * inner;
        ((x * x) * x) * inner
    };
    if invert {
        1. - v
    } else {
        v
    }
}

#[inline(always)]
fn highpass_from_prefix(hp_prefix: f32, g_drum: f32, other_bass: f32) -> f32 {
    let exp = (hp_prefix * g_drum) * other_bass;
    if exp == 0. {
        20.
    } else {
        20. * 12.5f32.powf(exp)
    }
}

#[inline(always)]
fn hp_denom(hp: f32) -> [f32; 3] {
    if hp == 20. {
        super::HP20_DENOM
    } else {
        let r0 = hp / 70.;
        let r1 = hp / 600.;
        let r2 = hp / 5000.;
        [
            1. + (r0 * r0) * (r0 * r0),
            1. + (r1 * r1) * (r1 * r1),
            1. + (r2 * r2) * (r2 * r2),
        ]
    }
}

impl Prepared {
    /// Validate all drum-independent gates once across a
    /// batch of drum variants and precompute their shared non-drum power terms.
    pub(super) fn prepare_shared(&self, shape: &Shape) -> Option<PreparedShared> {
        let tonality = self.tonality;
        let len = self.data.len();
        let mut absent = 0.;
        let mut previous = 0.;
        let mut shared = 0.;
        let floor = if tonality == Tonality::Unknown {
            0.25
        } else {
            0.01
        };
        let mut min_start = f32::INFINITY;
        let mut max_end = f32::NEG_INFINITY;
        for d in 0..2 {
            for s in [0, 2, 3] {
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
        let mut frames = Vec::with_capacity(len);
        let mut prev_melody = [0f32; 2];
        let mut slope_terms = Vec::new();
        for (i, data) in self.data.iter().enumerate() {
            let f = &data.frame;
            let (g0, g1) = if f.u < min_start {
                if data.absent_pure[0] {
                    absent += f.u - previous;
                    if absent >= 1. {
                        return None;
                    }
                } else {
                    absent = 0.;
                }
                previous = f.u;
                ([1f32, 1., 1.], [0f32, 0., 0.])
            } else if f.u >= max_end {
                if data.absent_pure[1] {
                    absent += f.u - previous;
                    if absent >= 1. {
                        return None;
                    }
                } else {
                    absent = 0.;
                }
                previous = f.u;
                ([0f32, 0., 0.], [1f32, 1., 1.])
            } else {
                #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
                let g = unsafe {
                    use std::arch::aarch64::*;
                    let zero = vdupq_n_f32(0.);
                    let one = vdupq_n_f32(1.);
                    let pos = vdupq_n_f32(f.u);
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
                };
                #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
                let g = gains(shape, f.u);
                if tonality != Tonality::Compatible {
                    let sounding = |d: usize, s: usize| data.sounding[d][s];
                    if sounding(0, 0) && sounding(1, 0) && g[0][0] * g[1][0] > 0.0001 {
                        return None;
                    }
                    let tonal = |d: usize| {
                        let mut m = 0f32;
                        if sounding(d, 0) {
                            m = m.max(g[d][0]);
                        }
                        if sounding(d, 2) {
                            m = m.max(g[d][2]);
                        }
                        if sounding(d, 3) {
                            m = m.max(g[d][3]);
                        }
                        m
                    };
                    if tonal(0) > floor && tonal(1) > floor {
                        shared += f.u - previous;
                        if shared > 1. + 1e-4 {
                            return None;
                        }
                    }
                }
                if data.voice_both && g[0][0] * g[1][0] > 0.01 {
                    return None;
                }
                let progress = g[1][2];
                let bed =
                    data.melody[0] * (g[0][2] * g[0][2]) + data.melody[1] * (g[1][2] * g[1][2]);
                let voice =
                    data.vocal[0] * (g[0][0] * g[0][0]) + data.vocal[1] * (g[1][0] * g[1][0]);
                let expected = data.foreground[0] * (1. - progress) + data.foreground[1] * progress;
                if (data.available > data.full_sum_05
                    && bed < data.available * 0.0001
                    && voice < data.available * 0.125)
                    || (expected > data.full_sum_05 && bed + voice < expected * 0.25)
                {
                    absent += f.u - previous;
                    if absent >= 1. {
                        return None;
                    }
                } else {
                    absent = 0.;
                }
                previous = f.u;
                ([g[0][0], g[0][2], g[0][3]], [g[1][0], g[1][2], g[1][3]])
            };
            let cur_melody = [g0[1], g1[1]];
            if i > 0 {
                let dt = data.dt;
                for d in 0..2 {
                    let before = prev_melody[d];
                    let after = cur_melody[d];
                    if after != before {
                        let slope = (after - before).abs() / dt;
                        slope_terms.push(16. * data.weight[d] * slope.powi(2));
                    }
                }
            }
            prev_melody = cur_melody;
            let gs = [g0, g1];
            let p0 = std::array::from_fn(|d| {
                let g2 = gs[d][0] * gs[d][0];
                [
                    f.bands[d][0][0] * g2,
                    f.bands[d][0][1] * g2,
                    f.bands[d][0][2] * g2,
                ]
            });
            let p2 = std::array::from_fn(|d| {
                let g2 = gs[d][1] * gs[d][1];
                [
                    f.bands[d][2][0] * g2,
                    f.bands[d][2][1] * g2,
                    f.bands[d][2][2] * g2,
                ]
            });
            let p3 = std::array::from_fn(|d| {
                let g2 = gs[d][2] * gs[d][2];
                [
                    f.bands[d][3][0] * g2,
                    f.bands[d][3][1] * g2,
                    f.bands[d][3][2] * g2,
                ]
            });
            frames.push(SharedFrame {
                hp_prefix: [
                    ((1. - g0[0]) * (1. - g0[1])) * (1. - g0[2]),
                    ((1. - g1[0]) * (1. - g1[1])) * (1. - g1[2]),
                ],
                g_bass: [g0[2], g1[2]],
                progress: g1[1],
                p0,
                p2,
                p3,
            });
        }
        Some(PreparedShared {
            min_start,
            max_end,
            frames,
            slope_terms,
        })
    }

    pub(super) fn score_with_shared(&self, shape: &Shape, shared: &PreparedShared) -> Option<f32> {
        let len = self.data.len();
        let drum0 = shape[0][1];
        let drum1 = shape[1][1];
        let min_start = shared
            .min_start
            .min(drum0.start)
            .min(drum0.end)
            .min(drum1.start)
            .min(drum1.end);
        let max_end = shared
            .max_end
            .max(drum0.start)
            .max(drum0.end)
            .max(drum1.start)
            .max(drum1.end);
        let mut cost = 0.;
        for (data, sf) in self.data.iter().zip(&shared.frames) {
            let f = &data.frame;
            if f.u < min_start {
                if data.level_reject_pure[0] {
                    return None;
                }
                cost += data.cost_pure[0];
                continue;
            }
            if f.u >= max_end {
                if data.level_reject_pure[1] {
                    return None;
                }
                cost += data.cost_pure[1];
                continue;
            }
            let g01 = eval_fade_exact(drum0, f.u, true);
            let g11 = eval_fade_exact(drum1, f.u, false);
            let hp0 = highpass_from_prefix(sf.hp_prefix[0], g01, sf.g_bass[1]);
            let hp1 = highpass_from_prefix(sf.hp_prefix[1], g11, sf.g_bass[0]);
            let d0 = hp_denom(hp0);
            let d1 = hp_denom(hp1);
            let g01_sq = g01 * g01;
            let g11_sq = g11 * g11;
            let p0 = [
                (((sf.p0[0][0] + f.bands[0][1][0] * g01_sq) + sf.p2[0][0]) + sf.p3[0][0]) / d0[0],
                (((sf.p0[0][1] + f.bands[0][1][1] * g01_sq) + sf.p2[0][1]) + sf.p3[0][1]) / d0[1],
                (((sf.p0[0][2] + f.bands[0][1][2] * g01_sq) + sf.p2[0][2]) + sf.p3[0][2]) / d0[2],
            ];
            let p1 = [
                (((sf.p0[1][0] + f.bands[1][1][0] * g11_sq) + sf.p2[1][0]) + sf.p3[1][0]) / d1[0],
                (((sf.p0[1][1] + f.bands[1][1][1] * g11_sq) + sf.p2[1][1]) + sf.p3[1][1]) / d1[1],
                (((sf.p0[1][2] + f.bands[1][1][2] * g11_sq) + sf.p2[1][2]) + sf.p3[1][2]) / d1[2],
            ];
            let progress = sf.progress;
            let target = (data.full[0] * (1. - progress) + data.full[1] * progress).max(1e-12);
            let heard = (((((p0[0] + p0[1]) + p0[2]) + p1[0]) + p1[1]) + p1[2]).max(1e-12);
            let ratio = heard / target;
            if ratio < 0.25 {
                return None;
            }
            let delta = 10. * ratio.log10();
            if delta < -6. {
                return None;
            }
            cost += delta.min(0.).powi(2) + 0.2 * delta.max(0.).powi(2);
            cost += 4. * p0[1].min(p1[1]) / (p0[1] + p1[1]).max(1e-12);
            cost += 4. * p0[2].min(p1[2]) / (p0[2] + p1[2]).max(1e-12);
        }
        for &term in &shared.slope_terms {
            cost += term;
        }
        Some(cost / len as f32)
    }

    /// Relative power and masking, independent of mastering gain. The reference
    /// follows the actual foreground exchange, not a line from the first sample
    /// to a quiet incoming intro: that line would fade an ongoing outgoing peak.
    pub(super) fn score(&self, shape: &Shape) -> Result<f32, Rejection> {
        let tonality = self.tonality;
        let len = self.data.len();
        let mut absent = 0.;
        // The frame grid belongs to the window. Matching gains from the first
        // contributing sample through the failure reproduces every increment,
        // including the first sample's distance from the preceding grid point.
        let mut absent_start = 0.;
        let mut shared_start = 0.;
        let mut previous = 0.;
        // Tonal time both decks hold above -12 dB (unknown keys) or at all
        // (conflicting keys): one bar is a crossfade, not a sustained layer.
        let mut shared = 0.;
        let floor = if tonality == Tonality::Unknown {
            0.25
        } else {
            0.01
        };
        let mut min_start_shared = f32::INFINITY;
        let mut max_end_shared = f32::NEG_INFINITY;
        for d in 0..2 {
            for s in [0, 2, 3] {
                let fade = shape[d][s];
                min_start_shared = min_start_shared.min(fade.start).min(fade.end);
                max_end_shared = max_end_shared.max(fade.start).max(fade.end);
            }
        }
        let min_start = min_start_shared
            .min(shape[0][1].start)
            .min(shape[0][1].end)
            .min(shape[1][1].start)
            .min(shape[1][1].end);
        let max_end = max_end_shared
            .max(shape[0][1].start)
            .max(shape[0][1].end)
            .max(shape[1][1].start)
            .max(shape[1][1].end);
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
        // Evaluate the drum-independent gates first. A failure rejects all
        // drum variants before the routed power pass.
        // Avoid zeroing 4 KB of stack on every call when Pass 1 may reject early.
        let mut stack_gains = [std::mem::MaybeUninit::<[[f32; 4]; 2]>::uninit(); 130];
        let mut heap_gains = if len > stack_gains.len() {
            vec![std::mem::MaybeUninit::<[[f32; 4]; 2]>::uninit(); len]
        } else {
            Vec::new()
        };
        let all_gains: &mut [std::mem::MaybeUninit<[[f32; 4]; 2]>] = if len <= stack_gains.len() {
            &mut stack_gains[..len]
        } else {
            &mut heap_gains
        };
        for (i, data) in self.data.iter().enumerate() {
            let f = &data.frame;
            if f.u < min_start_shared {
                if data.absent_pure[0] {
                    if absent == 0. {
                        absent_start = f.u;
                    }
                    absent += f.u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: f.u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = f.u;
                if f.u >= min_start {
                    all_gains[i].write([
                        [1., eval_fade_exact(shape[0][1], f.u, true), 1., 1.],
                        [0., eval_fade_exact(shape[1][1], f.u, false), 0., 0.],
                    ]);
                } else {
                    all_gains[i].write([[1.; 4], [0.; 4]]);
                }
                continue;
            }
            if f.u >= max_end_shared {
                if data.absent_pure[1] {
                    if absent == 0. {
                        absent_start = f.u;
                    }
                    absent += f.u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: f.u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = f.u;
                if f.u < max_end {
                    all_gains[i].write([
                        [0., eval_fade_exact(shape[0][1], f.u, true), 0., 0.],
                        [1., eval_fade_exact(shape[1][1], f.u, false), 1., 1.],
                    ]);
                } else {
                    all_gains[i].write([[0.; 4], [1.; 4]]);
                }
                continue;
            }
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            let g = unsafe {
                use std::arch::aarch64::*;
                let zero = vdupq_n_f32(0.);
                let one = vdupq_n_f32(1.);
                let pos = vdupq_n_f32(f.u);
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
            };
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            let g = gains(shape, f.u);
            if tonality != Tonality::Compatible {
                let sounding = |d: usize, s: usize| data.sounding[d][s];
                if sounding(0, 0) && sounding(1, 0) && g[0][0] * g[1][0] > 0.0001 {
                    return Err(Rejection::Tonal {
                        first: f.u,
                        last: f.u,
                    });
                }
                let tonal = |d: usize| {
                    let mut m = 0f32;
                    if sounding(d, 0) {
                        m = m.max(g[d][0]);
                    }
                    if sounding(d, 2) {
                        m = m.max(g[d][2]);
                    }
                    if sounding(d, 3) {
                        m = m.max(g[d][3]);
                    }
                    m
                };
                if tonal(0) > floor && tonal(1) > floor {
                    if shared == 0. {
                        shared_start = f.u;
                    }
                    shared += f.u - previous;
                    if shared > 1. + 1e-4 {
                        return Err(Rejection::Tonal {
                            first: shared_start,
                            last: f.u,
                        });
                    }
                }
            }
            if data.voice_both && g[0][0] * g[1][0] > 0.01 {
                return Err(Rejection::Tonal {
                    first: f.u,
                    last: f.u,
                });
            }
            let progress = g[1][2];
            let bed = data.melody[0] * (g[0][2] * g[0][2]) + data.melody[1] * (g[1][2] * g[1][2]);
            let voice = data.vocal[0] * (g[0][0] * g[0][0]) + data.vocal[1] * (g[1][0] * g[1][0]);
            let expected = data.foreground[0] * (1. - progress) + data.foreground[1] * progress;
            if (data.available > data.full_sum_05
                && bed < data.available * 0.0001
                && voice < data.available * 0.125)
                || (expected > data.full_sum_05 && bed + voice < expected * 0.25)
            {
                if absent == 0. {
                    absent_start = f.u;
                }
                absent += f.u - previous;
                if absent >= 1. {
                    return Err(Rejection::Foreground {
                        first: absent_start,
                        last: f.u,
                    });
                }
            } else {
                absent = 0.;
            }
            previous = f.u;
            all_gains[i].write(g);
        }
        // SAFETY: Pass 1 wrote every element `0..len` before reaching Pass 2.
        let all_gains: &[[[f32; 4]; 2]] =
            unsafe { std::slice::from_raw_parts(all_gains.as_ptr().cast(), len) };
        // Pass 2: routed power, level gate, and masking cost.
        let mut cost = 0.;
        for (i, data) in self.data.iter().enumerate() {
            let f = &data.frame;
            if f.u < min_start {
                if data.level_reject_pure[0] {
                    return Err(Rejection::Level(f.u));
                }
                cost += data.cost_pure[0];
                continue;
            }
            if f.u >= max_end {
                if data.level_reject_pure[1] {
                    return Err(Rejection::Level(f.u));
                }
                cost += data.cost_pure[1];
                continue;
            }
            let g = all_gains[i];
            let progress = g[1][2];
            let p = power(f, g);
            let target = (data.full[0] * (1. - progress) + data.full[1] * progress).max(1e-12);
            let heard =
                (((((p[0][0] + p[0][1]) + p[0][2]) + p[1][0]) + p[1][1]) + p[1][2]).max(1e-12);
            let ratio = heard / target;
            if ratio < 0.25 {
                return Err(Rejection::Level(f.u));
            }
            let delta = 10. * ratio.log10();
            if delta < -6. {
                return Err(Rejection::Level(f.u));
            }
            cost += delta.min(0.).powi(2) + 0.2 * delta.max(0.).powi(2);
            for b in [1, 2] {
                cost += 4. * p[0][b].min(p[1][b]) / (p[0][b] + p[1][b]).max(1e-12);
            }
        }
        for i in 1..len {
            let data = &self.data[i];
            let dt = data.dt;
            for d in 0..2 {
                let before = all_gains[i - 1][d][2];
                let after = all_gains[i][d][2];
                if after != before {
                    let slope = (after - before).abs() / dt;
                    cost += 16. * data.weight[d] * slope.powi(2);
                }
            }
        }
        Ok(cost / len as f32)
    }
}

#[cfg(test)]
mod reference;
#[cfg(test)]
mod tests;
