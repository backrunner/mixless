//! Source-only reductions are shared by every shape; accumulation order is unchanged.
use super::{power, Frame, Shape};
use crate::score::Tonality;
pub(super) mod envelopes;
use envelopes::Envelopes;

#[derive(Debug)]
pub(super) enum Rejection {
    /// All the samples in this run failed the foreground test.
    Foreground { first: f32, last: f32 },
    /// A single sample had both vocals audible simultaneously; depends only on voice fades.
    Voice(f32),
    /// The interval contains enough simultaneous tonal material to fail,
    /// possibly on nonconsecutive samples.
    Tonal { first: f32, last: f32 },
    /// Routed power includes drums, so this rejection is shape-specific.
    Level(f32),
}

impl Rejection {
    pub(super) fn independent_of_drums(&self) -> bool {
        matches!(
            self,
            Self::Foreground { .. } | Self::Voice(_) | Self::Tonal { .. }
        )
    }
}

struct Pass1Frame {
    u: f32,
    full_sum_05: f32,
    sounding: [[bool; 4]; 2],
    melody: [f32; 2],
    available: f32,
    vocal: [f32; 2],
    foreground: [f32; 2],
    voice_both: bool,
    absent_pure: [bool; 2],
}

struct Pass2Frame {
    u: f32,
    // Padded to 4 lanes (`[low, mid, high, 0.]`) for NEON vector arithmetic.
    bands: [[[f32; 4]; 4]; 2],
    pure_bands: [[f32; 4]; 2],
    full: [f32; 2],
    level_reject_pure: [bool; 2],
    cost_pure: [f32; 2],
}

struct SlopeFrame {
    weight: [f32; 2],
    dt: f32,
}

pub(super) struct Prepared {
    pass1: Vec<Pass1Frame>,
    pass2: Vec<Pass2Frame>,
    slope: Vec<SlopeFrame>,
    tonality: Tonality,
    monotonic_u: bool,
}
impl Prepared {
    pub(super) fn new(frames: &[Frame], tonality: Tonality) -> Self {
        let len = frames.len();
        let mut pass1 = Vec::with_capacity(len);
        let mut pass2 = Vec::with_capacity(len);
        let mut slope = Vec::with_capacity(len);
        for (i, f) in frames.iter().enumerate() {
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
                let heard =
                    (((((p[0][0] + p[0][1]) + p[0][2]) + p[1][0]) + p[1][1]) + p[1][2]).max(1e-12);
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
            pass1.push(Pass1Frame {
                u: f.u,
                full_sum_05,
                sounding: std::array::from_fn(|d| {
                    std::array::from_fn(|s| f.bands[d][s].iter().sum::<f32>() > full[d] * 0.01)
                }),
                melody,
                available,
                vocal,
                foreground,
                voice_both: f.voice[0].min(f.voice[1]) > 0.35,
                absent_pure,
            });
            let bands4: [[[f32; 4]; 4]; 2] = std::array::from_fn(|d| {
                std::array::from_fn(|s| [f.bands[d][s][0], f.bands[d][s][1], f.bands[d][s][2], 0.])
            });
            let pure_bands: [[f32; 4]; 2] = std::array::from_fn(|d| {
                let b = &f.bands[d];
                [
                    b[0][0] + b[1][0] + b[2][0] + b[3][0],
                    b[0][1] + b[1][1] + b[2][1] + b[3][1],
                    b[0][2] + b[1][2] + b[2][2] + b[3][2],
                    0.,
                ]
            });
            pass2.push(Pass2Frame {
                u: f.u,
                bands: bands4,
                pure_bands,
                full,
                level_reject_pure,
                cost_pure,
            });
            slope.push(SlopeFrame {
                weight: std::array::from_fn(|d| f.bands[d][2].iter().sum::<f32>() / total),
                dt: if i == 0 {
                    0.001
                } else {
                    (f.sec - frames[i - 1].sec).max(0.001)
                },
            });
        }
        let monotonic_u = pass1.windows(2).all(|w| w[0].u <= w[1].u);
        Self {
            pass1,
            pass2,
            slope,
            tonality,
            monotonic_u,
        }
    }
}

struct SharedFrame {
    hp_prefix: [f32; 2],
    g_bass: [f32; 2],
    progress: f32,
    p0: [[f32; 4]; 2],
    p2: [[f32; 4]; 2],
    p3: [[f32; 4]; 2],
}

#[derive(Default)]
pub(super) struct PreparedShared {
    min_start: f32,
    max_end: f32,
    active_start: usize,
    active_end: usize,
    frames: Vec<SharedFrame>,
    slope_terms: Vec<f32>,
}

#[inline(always)]
fn eval_fade_exact(fade: super::Fade, u: f32, invert: bool) -> f32 {
    let v = if fade.end <= fade.start {
        f32::from(u >= fade.end)
    } else if u <= fade.start {
        0.
    } else if u >= fade.end {
        1.
    } else {
        fade.at(u)
    };
    if invert {
        1. - v
    } else {
        v
    }
}

#[inline(always)]
pub(super) fn next_deck_change<const K: usize>(
    fades: &[super::Fade; 4],
    parts: [usize; K],
    u: f32,
) -> f32 {
    let mut next = f32::INFINITY;
    for s in parts {
        let f = fades[s];
        if f.start.is_nan() || f.end.is_nan() {
            return f32::NEG_INFINITY;
        }
        if f.end <= f.start {
            if u < f.end {
                next = next.min(f.end);
            }
        } else if u < f.start {
            next = next.min(f.start);
        } else if u < f.end {
            return f32::NEG_INFINITY;
        }
    }
    next
}

const HP20_DENOM4: [f32; 4] = [
    super::HP20_DENOM[0],
    super::HP20_DENOM[1],
    super::HP20_DENOM[2],
    1.,
];
const HP250_DENOM4: [f32; 4] = [
    super::HP250_DENOM[0],
    super::HP250_DENOM[1],
    super::HP250_DENOM[2],
    1.,
];

#[inline(always)]
fn hp_denom4(hp: f32) -> [f32; 4] {
    if hp == 20. {
        HP20_DENOM4
    } else if hp == 250. {
        HP250_DENOM4
    } else {
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            use std::arch::aarch64::*;
            const FREQS: [f32; 4] = [70., 600., 5000., 1.];
            // SAFETY: NEON is enabled on aarch64; exact IEEE-754 `vdivq_f32`/`vmulq_f32`/`vaddq_f32`.
            unsafe {
                let r = vdivq_f32(vdupq_n_f32(hp), vld1q_f32(FREQS.as_ptr()));
                let r2 = vmulq_f32(r, r);
                let r4 = vmulq_f32(r2, r2);
                let d = vaddq_f32(vdupq_n_f32(1.), r4);
                let mut out = [0f32; 4];
                vst1q_f32(out.as_mut_ptr(), d);
                out
            }
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        {
            let r0 = hp / 70.;
            let r1 = hp / 600.;
            let r2 = hp / 5000.;
            [
                1. + (r0 * r0) * (r0 * r0),
                1. + (r1 * r1) * (r1 * r1),
                1. + (r2 * r2) * (r2 * r2),
                1.,
            ]
        }
    }
}

#[inline(always)]
fn div4(s: [f32; 4], d: [f32; 4]) -> [f32; 4] {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is enabled on aarch64; lane-wise IEEE-754 `vdivq_f32`.
        unsafe {
            let v = vdivq_f32(vld1q_f32(s.as_ptr()), vld1q_f32(d.as_ptr()));
            let mut out = [0f32; 4];
            vst1q_f32(out.as_mut_ptr(), v);
            out
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        [s[0] / d[0], s[1] / d[1], s[2] / d[2], 0.]
    }
}

#[inline(always)]
fn hp_denom_for_exp(exp: f32) -> [f32; 4] {
    if exp == 0. {
        HP20_DENOM4
    } else if exp == 1. {
        HP250_DENOM4
    } else {
        hp_denom4(20. * 12.5f32.powf(exp))
    }
}

#[inline(always)]
fn scale_band4_sq(b: [f32; 4], g2: f32) -> [f32; 4] {
    if g2 == 0. {
        [0.; 4]
    } else if g2 == 1. {
        b
    } else {
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            use std::arch::aarch64::*;
            // SAFETY: NEON is enabled on aarch64; exact lane-wise `vmulq_f32`.
            unsafe {
                let v = vmulq_f32(vld1q_f32(b.as_ptr()), vdupq_n_f32(g2));
                let mut out = [0f32; 4];
                vst1q_f32(out.as_mut_ptr(), v);
                out
            }
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        {
            [b[0] * g2, b[1] * g2, b[2] * g2, 0.]
        }
    }
}

#[inline(always)]
fn scale_band4(b: [f32; 4], g: f32) -> [f32; 4] {
    if g == 0. {
        [0.; 4]
    } else if g == 1. {
        b
    } else {
        scale_band4_sq(b, g * g)
    }
}

#[inline(always)]
fn combine_shared_deck(
    p0: [f32; 4],
    b1: [f32; 4],
    g1_sq: f32,
    p2: [f32; 4],
    p3: [f32; 4],
) -> [f32; 4] {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is enabled on aarch64; exact left-to-right `((p0 + b1*g1_sq) + p2) + p3`
        // without FMA preserves bit-exact IEEE-754 rounding.
        unsafe {
            let p1 = vmulq_f32(vld1q_f32(b1.as_ptr()), vdupq_n_f32(g1_sq));
            let s = vaddq_f32(
                vaddq_f32(
                    vaddq_f32(vld1q_f32(p0.as_ptr()), p1),
                    vld1q_f32(p2.as_ptr()),
                ),
                vld1q_f32(p3.as_ptr()),
            );
            let mut out = [0f32; 4];
            vst1q_f32(out.as_mut_ptr(), s);
            out
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        [
            ((p0[0] + b1[0] * g1_sq) + p2[0]) + p3[0],
            ((p0[1] + b1[1] * g1_sq) + p2[1]) + p3[1],
            ((p0[2] + b1[2] * g1_sq) + p2[2]) + p3[2],
            0.,
        ]
    }
}

#[inline(always)]
fn power_from_bands_bounded(
    bands: &[[[f32; 4]; 4]; 2],
    pure_bands: &[[f32; 4]; 2],
    g: [[f32; 4]; 2],
    target: f32,
) -> Option<([[f32; 4]; 2], f32)> {
    #[inline(always)]
    fn sum_deck(bands: &[[f32; 4]; 4], pure: [f32; 4], gd: [f32; 4]) -> [f32; 4] {
        let g0 = gd[0] * gd[0];
        let g1 = gd[1] * gd[1];
        let g2 = gd[2] * gd[2];
        let g3 = gd[3] * gd[3];
        if g0 == 0. && g1 == 0. && g2 == 0. && g3 == 0. {
            return [0.; 4];
        }
        if g0 == 1. && g1 == 1. && g2 == 1. && g3 == 1. {
            return pure;
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            use std::arch::aarch64::*;
            // SAFETY: NEON is enabled on aarch64; exact left-to-right `vmulq_f32` + `vaddq_f32`
            // (no FMA) preserves bit-exact sums for all 3 bands simultaneously.
            unsafe {
                let p0 = vmulq_f32(vld1q_f32(bands[0].as_ptr()), vdupq_n_f32(g0));
                let p1 = vmulq_f32(vld1q_f32(bands[1].as_ptr()), vdupq_n_f32(g1));
                let p2 = vmulq_f32(vld1q_f32(bands[2].as_ptr()), vdupq_n_f32(g2));
                let p3 = vmulq_f32(vld1q_f32(bands[3].as_ptr()), vdupq_n_f32(g3));
                let sum = vaddq_f32(vaddq_f32(vaddq_f32(p0, p1), p2), p3);
                let mut out = [0f32; 4];
                vst1q_f32(out.as_mut_ptr(), sum);
                out
            }
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        {
            [
                bands[0][0] * g0 + bands[1][0] * g1 + bands[2][0] * g2 + bands[3][0] * g3,
                bands[0][1] * g0 + bands[1][1] * g1 + bands[2][1] * g2 + bands[3][1] * g3,
                bands[0][2] * g0 + bands[1][2] * g1 + bands[2][2] * g2 + bands[3][2] * g3,
                0.,
            ]
        }
    }
    let s0 = sum_deck(&bands[0], pure_bands[0], g[0]);
    let s1 = sum_deck(&bands[1], pure_bands[1], g[1]);
    let exp0 = (1. - g[0][0]) * (1. - g[0][2]) * (1. - g[0][3]) * g[0][1] * g[1][3];
    let exp1 = (1. - g[1][0]) * (1. - g[1][2]) * (1. - g[1][3]) * g[1][1] * g[0][3];
    // Highpass only attenuates (`hp >= 20` for `exp >= 0`), so if even the
    // unattenuated `hp = 20` upper bound fails -6 dB, skip `powf(12.5, exp)`.
    if ((exp0 > 0. && exp0 != 1.) || (exp1 > 0. && exp1 != 1.)) && exp0 >= 0. && exp1 >= 0. {
        let p0_hi = div4(s0, HP20_DENOM4);
        let p1_hi = div4(s1, HP20_DENOM4);
        let heard_hi =
            (((((p0_hi[0] + p0_hi[1]) + p0_hi[2]) + p1_hi[0]) + p1_hi[1]) + p1_hi[2]).max(1e-12);
        if heard_hi / target < 0.2511885 {
            return None;
        }
    }
    let p = [
        div4(s0, hp_denom_for_exp(exp0)),
        div4(s1, hp_denom_for_exp(exp1)),
    ];
    let heard = (((((p[0][0] + p[0][1]) + p[0][2]) + p[1][0]) + p[1][1]) + p[1][2]).max(1e-12);
    let ratio = heard / target;
    if ratio_rejected(ratio) {
        return None;
    }
    Some((p, ratio))
}

#[inline(always)]
fn ratio_rejected(ratio: f32) -> bool {
    // 10^(-0.6) = 0.251188643...; avoid `log10f` outside the 1-ULP boundary band.
    if ratio < 0.2511886 {
        return true;
    }
    if ratio < 0.2511887 {
        return 10. * ratio.log10() < -6.;
    }
    false
}

impl Prepared {
    /// Validate all drum-independent gates once across a batch of drum
    /// variants and precompute their shared non-drum power terms into `out`.
    pub(super) fn prepare_shared(
        &self,
        shape: &Shape,
        out: &mut PreparedShared,
    ) -> Result<(), Rejection> {
        let tonality = self.tonality;
        let len = self.pass1.len();
        let mut absent = 0.;
        let mut absent_start = 0.;
        let mut shared_start = 0.;
        let mut previous = 0.;
        let mut shared = 0.;
        let floor = if tonality == Tonality::Unknown {
            0.25
        } else {
            0.01
        };
        let mut deck_min = [f32::INFINITY; 2];
        let mut deck_max = [f32::NEG_INFINITY; 2];
        for d in 0..2 {
            for s in [0, 2, 3] {
                let fade = shape[d][s];
                deck_min[d] = deck_min[d].min(fade.start).min(fade.end);
                deck_max[d] = deck_max[d].max(fade.start).max(fade.end);
            }
        }
        let min_start = deck_min[0].min(deck_min[1]);
        let max_end = deck_max[0].max(deck_max[1]);
        let envelopes = Envelopes::new(shape);
        let mut stack_g = [std::mem::MaybeUninit::<[[f32; 3]; 2]>::uninit(); 130];
        let mut heap_g = if len > stack_g.len() {
            vec![std::mem::MaybeUninit::<[[f32; 3]; 2]>::uninit(); len]
        } else {
            Vec::new()
        };
        let all_g: &mut [std::mem::MaybeUninit<[[f32; 3]; 2]>] = if len <= stack_g.len() {
            &mut stack_g[..len]
        } else {
            &mut heap_g
        };
        let use_span = self.monotonic_u
            && min_start.is_finite()
            && max_end.is_finite()
            && min_start <= max_end;
        let mut active_start = if use_span { len } else { 0 };
        let mut active_end = if use_span { len } else { len };
        let mut flat_until = [deck_min[0], deck_min[1]];
        let mut cached_g = [[1f32, 1., 1.], [0f32, 0., 0.]];
        for (i, data) in self.pass1.iter().enumerate() {
            let u = data.u;
            if u < min_start {
                if data.absent_pure[0] {
                    if absent == 0. {
                        absent_start = u;
                    }
                    absent += u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = u;
                if !use_span {
                    all_g[i].write([[1f32, 1., 1.], [0f32, 0., 0.]]);
                }
                continue;
            }
            if use_span && active_start == len {
                active_start = i;
            }
            if u >= max_end {
                if use_span && active_end == len {
                    active_end = i;
                }
                if data.absent_pure[1] {
                    if absent == 0. {
                        absent_start = u;
                    }
                    absent += u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = u;
                if !use_span {
                    all_g[i].write([[0f32, 0., 0.], [1f32, 1., 1.]]);
                }
                continue;
            }
            for d in 0..2 {
                if u >= flat_until[d] {
                    if u >= deck_max[d] {
                        cached_g[d] = if d == 0 { [0.; 3] } else { [1.; 3] };
                        flat_until[d] = f32::INFINITY;
                    } else {
                        let gd = envelopes.at_deck(d, u);
                        cached_g[d] = [gd[0], gd[2], gd[3]];
                        flat_until[d] = next_deck_change(&shape[d], [0, 2, 3], u);
                    }
                }
            }
            let g0 = cached_g[0];
            let g1 = cached_g[1];
            if tonality != Tonality::Compatible {
                let sounding = |d: usize, s: usize| data.sounding[d][s];
                if sounding(0, 0) && sounding(1, 0) && g0[0] * g1[0] > 0.0001 {
                    return Err(Rejection::Voice(u));
                }
                let tonal = |d: usize, gd: [f32; 3]| {
                    let mut m = 0f32;
                    if sounding(d, 0) {
                        m = m.max(gd[0]);
                    }
                    if sounding(d, 2) {
                        m = m.max(gd[1]);
                    }
                    if sounding(d, 3) {
                        m = m.max(gd[2]);
                    }
                    m
                };
                if tonal(0, g0) > floor && tonal(1, g1) > floor {
                    if shared == 0. {
                        shared_start = u;
                    }
                    shared += u - previous;
                    if shared > 1. + 1e-4 {
                        return Err(Rejection::Tonal {
                            first: shared_start,
                            last: u,
                        });
                    }
                }
            }
            if data.voice_both && g0[0] * g1[0] > 0.01 {
                return Err(Rejection::Voice(u));
            }
            let progress = g1[1];
            let bed = data.melody[0] * (g0[1] * g0[1]) + data.melody[1] * (g1[1] * g1[1]);
            let voice = data.vocal[0] * (g0[0] * g0[0]) + data.vocal[1] * (g1[0] * g1[0]);
            let expected = data.foreground[0] * (1. - progress) + data.foreground[1] * progress;
            if (data.available > data.full_sum_05
                && bed < data.available * 0.0001
                && voice < data.available * 0.125)
                || (expected > data.full_sum_05 && bed + voice < expected * 0.25)
            {
                if absent == 0. {
                    absent_start = u;
                }
                absent += u - previous;
                if absent >= 1. {
                    return Err(Rejection::Foreground {
                        first: absent_start,
                        last: u,
                    });
                }
            } else {
                absent = 0.;
            }
            previous = u;
            all_g[i].write([g0, g1]);
        }
        if active_end < active_start {
            active_end = active_start;
        }
        out.min_start = min_start;
        out.max_end = max_end;
        out.active_start = active_start;
        out.active_end = active_end;
        let active_len = active_end - active_start;
        out.frames.clear();
        if out.frames.capacity() < active_len {
            out.frames.reserve(active_len - out.frames.len());
        }
        out.slope_terms.clear();
        if len > 1 && active_start < len {
            let slope_lo = active_start.max(1);
            let slope_hi = active_end.min(len - 1);
            let melody_at = |idx: usize| -> [f32; 2] {
                if idx < active_start {
                    [1., 0.]
                } else if idx >= active_end {
                    [0., 1.]
                } else {
                    // SAFETY: Pass 1 initialized every index in `active_start..active_end`.
                    let [g0, g1] = unsafe { all_g[idx].assume_init() };
                    [g0[1], g1[1]]
                }
            };
            if slope_lo <= slope_hi {
                let mut prev_melody = melody_at(slope_lo - 1);
                for i in slope_lo..=slope_hi {
                    let cur_melody = melody_at(i);
                    let sl = &self.slope[i];
                    for d in 0..2 {
                        let before = prev_melody[d];
                        let after = cur_melody[d];
                        if after != before {
                            let slope = (after - before).abs() / sl.dt;
                            out.slope_terms.push(16. * sl.weight[d] * slope.powi(2));
                        }
                    }
                    prev_melody = cur_melody;
                }
            }
        }
        for i in active_start..active_end {
            // SAFETY: Pass 1 initialized every index in `active_start..active_end`.
            let [g0, g1] = unsafe { all_g[i].assume_init() };
            let data = &self.pass2[i];
            let bands = &data.bands;
            if data.u < min_start {
                out.frames.push(SharedFrame {
                    hp_prefix: [0., 1.],
                    g_bass: [1., 0.],
                    progress: 0.,
                    p0: [bands[0][0], [0.; 4]],
                    p2: [bands[0][2], [0.; 4]],
                    p3: [bands[0][3], [0.; 4]],
                });
            } else if data.u >= max_end {
                out.frames.push(SharedFrame {
                    hp_prefix: [1., 0.],
                    g_bass: [0., 1.],
                    progress: 1.,
                    p0: [[0.; 4], bands[1][0]],
                    p2: [[0.; 4], bands[1][2]],
                    p3: [[0.; 4], bands[1][3]],
                });
            } else {
                out.frames.push(SharedFrame {
                    hp_prefix: [
                        ((1. - g0[0]) * (1. - g0[1])) * (1. - g0[2]),
                        ((1. - g1[0]) * (1. - g1[1])) * (1. - g1[2]),
                    ],
                    g_bass: [g0[2], g1[2]],
                    progress: g1[1],
                    p0: [
                        scale_band4(bands[0][0], g0[0]),
                        scale_band4(bands[1][0], g1[0]),
                    ],
                    p2: [
                        scale_band4(bands[0][2], g0[1]),
                        scale_band4(bands[1][2], g1[1]),
                    ],
                    p3: [
                        scale_band4(bands[0][3], g0[2]),
                        scale_band4(bands[1][3], g1[2]),
                    ],
                });
            }
        }
        Ok(())
    }

    pub(super) fn score_with_shared(
        &self,
        shape: &Shape,
        shared: &PreparedShared,
    ) -> Result<f32, f32> {
        let len = self.pass2.len();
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
        let mut stack_terms = [std::mem::MaybeUninit::<[f32; 3]>::uninit(); 130];
        let mut heap_terms = if len > stack_terms.len() {
            vec![std::mem::MaybeUninit::<[f32; 3]>::uninit(); len]
        } else {
            Vec::new()
        };
        let terms: &mut [std::mem::MaybeUninit<[f32; 3]>] = if len <= stack_terms.len() {
            &mut stack_terms[..len]
        } else {
            &mut heap_terms
        };
        let active_start = shared.active_start;
        let active_end = shared.active_end;
        // Stage 1: verify every frame clears the -6 dB level gate before calling `log10f`.
        for (i, data) in self.pass2.iter().enumerate() {
            if data.u < min_start {
                if data.level_reject_pure[0] {
                    return Err(data.u);
                }
                continue;
            }
            if data.u >= max_end {
                if data.level_reject_pure[1] {
                    return Err(data.u);
                }
                continue;
            }
            let g01 = eval_fade_exact(drum0, data.u, true);
            let g11 = eval_fade_exact(drum1, data.u, false);
            let g01_sq = g01 * g01;
            let g11_sq = g11 * g11;
            let bands = &data.bands;
            let (s0, s1, target, exp0, exp1) = if i < active_start {
                (
                    combine_shared_deck(bands[0][0], bands[0][1], g01_sq, bands[0][2], bands[0][3]),
                    scale_band4_sq(bands[1][1], g11_sq),
                    data.full[0].max(1e-12),
                    0.,
                    g11,
                )
            } else if i >= active_end {
                (
                    scale_band4_sq(bands[0][1], g01_sq),
                    combine_shared_deck(bands[1][0], bands[1][1], g11_sq, bands[1][2], bands[1][3]),
                    data.full[1].max(1e-12),
                    g01,
                    0.,
                )
            } else {
                let sf = &shared.frames[i - active_start];
                let progress = sf.progress;
                (
                    combine_shared_deck(sf.p0[0], bands[0][1], g01_sq, sf.p2[0], sf.p3[0]),
                    combine_shared_deck(sf.p0[1], bands[1][1], g11_sq, sf.p2[1], sf.p3[1]),
                    (data.full[0] * (1. - progress) + data.full[1] * progress).max(1e-12),
                    (sf.hp_prefix[0] * g01) * sf.g_bass[1],
                    (sf.hp_prefix[1] * g11) * sf.g_bass[0],
                )
            };
            if ((exp0 > 0. && exp0 != 1.) || (exp1 > 0. && exp1 != 1.)) && exp0 >= 0. && exp1 >= 0.
            {
                let p0_hi = div4(s0, HP20_DENOM4);
                let p1_hi = div4(s1, HP20_DENOM4);
                let heard_hi = (((((p0_hi[0] + p0_hi[1]) + p0_hi[2]) + p1_hi[0]) + p1_hi[1])
                    + p1_hi[2])
                    .max(1e-12);
                if heard_hi / target < 0.2511885 {
                    return Err(data.u);
                }
            }
            let p0 = div4(s0, hp_denom_for_exp(exp0));
            let p1 = div4(s1, hp_denom_for_exp(exp1));
            let heard = (((((p0[0] + p0[1]) + p0[2]) + p1[0]) + p1[1]) + p1[2]).max(1e-12);
            let ratio = heard / target;
            if ratio_rejected(ratio) {
                return Err(data.u);
            }
            let m1 = 4. * p0[1].min(p1[1]) / (p0[1] + p1[1]).max(1e-12);
            let m2 = 4. * p0[2].min(p1[2]) / (p0[2] + p1[2]).max(1e-12);
            terms[i].write([ratio, m1, m2]);
        }
        // Stage 2: accumulate exact frame costs in original left-to-right order.
        let mut cost = 0.;
        for (i, data) in self.pass2.iter().enumerate() {
            if data.u < min_start {
                cost += data.cost_pure[0];
                continue;
            }
            if data.u >= max_end {
                cost += data.cost_pure[1];
                continue;
            }
            // SAFETY: Stage 1 initialized `terms[i]` for every active frame.
            let [ratio, m1, m2] = unsafe { terms[i].assume_init() };
            let delta = 10. * ratio.log10();
            cost += delta.min(0.).powi(2) + 0.2 * delta.max(0.).powi(2);
            cost += m1;
            cost += m2;
        }
        for &term in &shared.slope_terms {
            cost += term;
        }
        Ok(cost / len as f32)
    }

    /// Relative power and masking, independent of mastering gain. The reference
    /// follows the actual foreground exchange, not a line from the first sample
    /// to a quiet incoming intro: that line would fade an ongoing outgoing peak.
    pub(super) fn score(&self, shape: &Shape) -> Result<f32, Rejection> {
        let tonality = self.tonality;
        let len = self.pass1.len();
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
        let mut deck_min = [f32::INFINITY; 2];
        let mut deck_max = [f32::NEG_INFINITY; 2];
        for d in 0..2 {
            for s in 0..4 {
                let fade = shape[d][s];
                let lo = fade.start.min(fade.end);
                let hi = fade.start.max(fade.end);
                deck_min[d] = deck_min[d].min(lo);
                deck_max[d] = deck_max[d].max(hi);
                if s != 1 {
                    min_start_shared = min_start_shared.min(lo);
                    max_end_shared = max_end_shared.max(hi);
                }
            }
        }
        let min_start = deck_min[0].min(deck_min[1]);
        let max_end = deck_max[0].max(deck_max[1]);
        let envelopes = Envelopes::new(shape);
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
        let mut flat_until = [deck_min[0], deck_min[1]];
        let mut cached_g = [[1f32; 4], [0f32; 4]];
        for (i, data) in self.pass1.iter().enumerate() {
            let u = data.u;
            if u < min_start_shared {
                if data.absent_pure[0] {
                    if absent == 0. {
                        absent_start = u;
                    }
                    absent += u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = u;
                if !(u < min_start) {
                    all_gains[i].write([
                        [1., eval_fade_exact(shape[0][1], u, true), 1., 1.],
                        [0., eval_fade_exact(shape[1][1], u, false), 0., 0.],
                    ]);
                }
                continue;
            }
            if u >= max_end_shared {
                if data.absent_pure[1] {
                    if absent == 0. {
                        absent_start = u;
                    }
                    absent += u - previous;
                    if absent >= 1. {
                        return Err(Rejection::Foreground {
                            first: absent_start,
                            last: u,
                        });
                    }
                } else {
                    absent = 0.;
                }
                previous = u;
                if !(u >= max_end) {
                    all_gains[i].write([
                        [0., eval_fade_exact(shape[0][1], u, true), 0., 0.],
                        [1., eval_fade_exact(shape[1][1], u, false), 1., 1.],
                    ]);
                }
                continue;
            }
            for d in 0..2 {
                if u >= flat_until[d] {
                    if u >= deck_max[d] {
                        cached_g[d] = if d == 0 { [0.; 4] } else { [1.; 4] };
                        flat_until[d] = f32::INFINITY;
                    } else {
                        cached_g[d] = envelopes.at_deck(d, u);
                        flat_until[d] = next_deck_change(&shape[d], [0, 1, 2, 3], u);
                    }
                }
            }
            let g = cached_g;
            if tonality != Tonality::Compatible {
                let sounding = |d: usize, s: usize| data.sounding[d][s];
                if sounding(0, 0) && sounding(1, 0) && g[0][0] * g[1][0] > 0.0001 {
                    return Err(Rejection::Voice(u));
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
                        shared_start = u;
                    }
                    shared += u - previous;
                    if shared > 1. + 1e-4 {
                        return Err(Rejection::Tonal {
                            first: shared_start,
                            last: u,
                        });
                    }
                }
            }
            if data.voice_both && g[0][0] * g[1][0] > 0.01 {
                return Err(Rejection::Voice(u));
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
                    absent_start = u;
                }
                absent += u - previous;
                if absent >= 1. {
                    return Err(Rejection::Foreground {
                        first: absent_start,
                        last: u,
                    });
                }
            } else {
                absent = 0.;
            }
            previous = u;
            all_gains[i].write(g);
        }
        // Pass 2a: check level gate across all frames before calling `log10f`.
        let mut stack_terms = [std::mem::MaybeUninit::<[f32; 3]>::uninit(); 130];
        let mut heap_terms = if len > stack_terms.len() {
            vec![std::mem::MaybeUninit::<[f32; 3]>::uninit(); len]
        } else {
            Vec::new()
        };
        let terms: &mut [std::mem::MaybeUninit<[f32; 3]>] = if len <= stack_terms.len() {
            &mut stack_terms[..len]
        } else {
            &mut heap_terms
        };
        for (i, data) in self.pass2.iter().enumerate() {
            if data.u < min_start {
                if data.level_reject_pure[0] {
                    return Err(Rejection::Level(data.u));
                }
                continue;
            }
            if data.u >= max_end {
                if data.level_reject_pure[1] {
                    return Err(Rejection::Level(data.u));
                }
                continue;
            }
            // SAFETY: Pass 1 initialized `all_gains[i]` for every frame where
            // `!(u < min_start) && !(u >= max_end)`.
            let g = unsafe { all_gains[i].assume_init() };
            let progress = g[1][2];
            let target = (data.full[0] * (1. - progress) + data.full[1] * progress).max(1e-12);
            let Some((p, ratio)) =
                power_from_bands_bounded(&data.bands, &data.pure_bands, g, target)
            else {
                return Err(Rejection::Level(data.u));
            };
            let m1 = 4. * p[0][1].min(p[1][1]) / (p[0][1] + p[1][1]).max(1e-12);
            let m2 = 4. * p[0][2].min(p[1][2]) / (p[0][2] + p[1][2]).max(1e-12);
            terms[i].write([ratio, m1, m2]);
        }
        // Pass 2b: routed power and masking cost in exact left-to-right order.
        let mut cost = 0.;
        for (i, data) in self.pass2.iter().enumerate() {
            if data.u < min_start {
                cost += data.cost_pure[0];
                continue;
            }
            if data.u >= max_end {
                cost += data.cost_pure[1];
                continue;
            }
            // SAFETY: Pass 2a initialized `terms[i]` for every active frame.
            let [ratio, m1, m2] = unsafe { terms[i].assume_init() };
            let delta = 10. * ratio.log10();
            cost += delta.min(0.).powi(2) + 0.2 * delta.max(0.).powi(2);
            cost += m1;
            cost += m2;
        }
        if len > 1 {
            let melody_at = |idx: usize| -> [f32; 2] {
                let u = self.pass2[idx].u;
                if u < min_start {
                    [1., 0.]
                } else if u >= max_end {
                    [0., 1.]
                } else {
                    // SAFETY: Pass 1 initialized `all_gains[idx]` for active frames.
                    let g = unsafe { all_gains[idx].assume_init() };
                    [g[0][2], g[1][2]]
                }
            };
            let mut prev_mel = melody_at(0);
            for i in 1..len {
                let cur_mel = melody_at(i);
                let data = &self.slope[i];
                let dt = data.dt;
                for d in 0..2 {
                    let before = prev_mel[d];
                    let after = cur_mel[d];
                    if after != before {
                        let slope = (after - before).abs() / dt;
                        cost += 16. * data.weight[d] * slope.powi(2);
                    }
                }
                prev_mel = cur_mel;
            }
        }
        Ok(cost / len as f32)
    }
}

#[cfg(test)]
mod reference;
#[cfg(test)]
mod tests;
