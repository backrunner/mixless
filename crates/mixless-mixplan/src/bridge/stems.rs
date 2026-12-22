//! Native-tempo handover, fitted to the heard parts rather than an FX preset.
//! Search and band/level prediction happen on the host, never in the callback.
use crate::{grid::Grid, PlanContext};
use mixless_protocol::{MixPlan, MixStage, Polyline, StemMix, StrategyId, TrackAnalysis};

#[derive(Clone, Copy, Debug)]
struct Fade {
    start: f32,
    end: f32,
}

fn ease(x: f32) -> f32 {
    let x = x.clamp(0., 1.);
    x * x * x * (10. + x * (-15. + 6. * x))
}
impl Fade {
    #[inline]
    fn at(self, sec: f32) -> f32 {
        ease((sec - self.start) / (self.end - self.start).max(0.001))
    }
}

#[derive(Clone, Copy)]
struct Frame {
    sec: f32,
    u: f32,
    // Analysis meters merge bass and other instruments. Use the measured low
    // band as a bass proxy, never pretend these are four independent meters.
    bands: [[[f32; 3]; 4]; 2],
    voice: [f32; 2],
    onset: [[f32; 3]; 2],
}
type Shape = [[Fade; 4]; 2];

fn powers(t: &TrackAnalysis, sec: f32, width: f32) -> Option<([[f32; 3]; 4], f32, [f32; 3])> {
    t.stems.as_ref()?;
    let mut bands = [[0.; 3]; 4];
    let mut voice = 0f32;
    let mut onset = [0f32; 3];
    for i in 0..5 {
        let s = (sec + (i as f32 / 4. - 0.5) * width).clamp(0., t.duration_sec - 0.001);
        let (f, power, bass) = crate::level::evidence::frame_with_bass(t, s)?;
        voice = voice.max(f.vocal_activity);
        for part in 0..3 {
            onset[part] = onset[part].max(f.onset[part]);
        }
        if let Some(bass_p) = bass {
            for band in 0..3 {
                bands[0][band] += power[0][band] / 5.;
                bands[1][band] += power[1][band] / 5.;
                bands[2][band] += (power[2][band] - bass_p[band]).max(0.) / 5.;
                bands[3][band] += bass_p[band] / 5.;
            }
        } else {
            for part in 0..3 {
                for band in 0..3 {
                    let target = if part == 2 && band == 0 { 3 } else { part };
                    bands[target][band] += power[part][band] / 5.;
                }
            }
        }
    }
    Some((bands, voice, onset))
}

#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
#[inline]
fn gains(shape: &Shape, sec: f32) -> [[f32; 4]; 2] {
    gains_scalar(shape, sec)
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
#[inline]
fn gains_scalar(shape: &Shape, sec: f32) -> [[f32; 4]; 2] {
    std::array::from_fn(|deck| {
        std::array::from_fn(|part| {
            let x = shape[deck][part].at(sec);
            if deck == 0 {
                1. - x
            } else {
                x
            }
        })
    })
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
fn gains(shape: &Shape, sec: f32) -> [[f32; 4]; 2] {
    use std::arch::aarch64::*;
    let mut result = [[0.; 4]; 2];
    // SAFETY: NEON is enabled for this target; local arrays are 4 initialized f32s.
    unsafe {
        let zero = vdupq_n_f32(0.);
        let one = vdupq_n_f32(1.);
        let min_width = vdupq_n_f32(0.001);
        let position = vdupq_n_f32(sec);
        for d in 0..2 {
            let starts = shape[d].map(|f| f.start);
            let ends = shape[d].map(|f| f.end);
            let start = vld1q_f32(starts.as_ptr());
            let end = vld1q_f32(ends.as_ptr());
            let diff = vsubq_f32(end, start);
            let width = vbslq_f32(vcgtq_f32(diff, min_width), diff, min_width);
            let x = vdivq_f32(vsubq_f32(position, start), width);
            let x = vbslq_f32(vcltq_f32(x, zero), zero, x);
            let x = vbslq_f32(vcgtq_f32(x, one), one, x);
            let inner = vaddq_f32(vdupq_n_f32(-15.), vmulq_f32(vdupq_n_f32(6.), x));
            let inner = vaddq_f32(vdupq_n_f32(10.), vmulq_f32(x, inner));
            let value = vmulq_f32(vmulq_f32(vmulq_f32(x, x), x), inner);
            let value = if d == 0 { vsubq_f32(one, value) } else { value };
            vst1q_f32(result[d].as_mut_ptr(), value);
        }
    }
    result
}

fn band_power(f: &Frame, g: [[f32; 4]; 2]) -> [[f32; 3]; 2] {
    std::array::from_fn(|d| {
        std::array::from_fn(|band| (0..4).map(|s| f.bands[d][s][band] * g[d][s].powi(2)).sum())
    })
}
fn full(f: &Frame, deck: usize) -> f32 {
    f.bands[deck].iter().flatten().sum::<f32>()
}

struct PreparedFrame {
    sec: f32,
    // `[deck][stem] = [band0, band1, band2, rhythmic_power]` so a single
    // 4-lane NEON reduction computes all 3 bands and rhythmic power together.
    stem_power: [[[f32; 4]; 4]; 2],
    pure_deck_sum: [[f32; 4]; 2],
    target: f32,
    onset_min: [f32; 3],
    voice_clash: bool,
}

struct PreparedCost {
    frames: Vec<PreparedFrame>,
    // Exact per-frame loss for prefix frames (`g[0] = 1, g[1] = 0`).
    frame_loss_0: Vec<f32>,
    // Exact running left-to-right loss sum for prefix frames where every fade
    // has `x <= 0` (`g[0] = 1, g[1] = 0`).
    prefix_loss: Vec<f32>,
    // Per-frame loss for suffix frames where every fade has `x >= 1`
    // (`g[0] = 0, g[1] = 1`), added sequentially to preserve exact rounding.
    frame_loss_1: Vec<f32>,
    // Conservative lower bound on `frame_loss_1[i..].sum()` for safe pruning.
    suffix_loss_lb: Vec<f32>,
    // Frame indices where `voice_clash` is true for fast pre-log rejection.
    voice_clash_frames: Vec<usize>,
    monotonic_secs: bool,
}

/// Reusable per-shape frame cache for single-fade coordinate-descent moves.
struct ScoreCache {
    valid: bool,
    g: Vec<[[f32; 4]; 2]>,
    g2: Vec<[[f32; 4]; 2]>,
    deck_sum: Vec<[[f32; 4]; 2]>,
    frame_loss: Vec<f32>,
    prefix_loss: Vec<f32>,
    suffix_lb: Vec<f32>,
}

impl ScoreCache {
    fn new(len: usize) -> Self {
        Self {
            valid: false,
            g: vec![[[0.; 4]; 2]; len],
            g2: vec![[[0.; 4]; 2]; len],
            deck_sum: vec![[[0.; 4]; 2]; len],
            frame_loss: vec![0.; len],
            prefix_loss: vec![0.; len + 1],
            suffix_lb: vec![0.; len + 1],
        }
    }

    fn rebuild_bounds(&mut self) {
        let len = self.frame_loss.len();
        self.prefix_loss[0] = 0.;
        let mut running = 0f32;
        for i in 0..len {
            running += self.frame_loss[i];
            self.prefix_loss[i + 1] = running;
        }
        self.suffix_lb[len] = 0.;
        let mut suffix = 0f64;
        for i in (0..len).rev() {
            suffix += self.frame_loss[i] as f64;
            self.suffix_lb[i] = (suffix * (1.0 - 1e-4)) as f32;
        }
    }
}

impl PreparedCost {
    fn new(frames: &[Frame]) -> Option<Self> {
        let duration = frames.last()?.sec;
        let mut prepared = Vec::with_capacity(frames.len());
        let mut frame_loss_0 = Vec::with_capacity(frames.len());
        let mut prefix_loss = Vec::with_capacity(frames.len() + 1);
        let mut frame_loss_1 = Vec::with_capacity(frames.len());
        let mut voice_clash_frames = Vec::new();
        prefix_loss.push(0f32);
        let mut running_prefix = 0f32;
        let mut monotonic_secs = true;
        let mut prev_sec = f32::NEG_INFINITY;
        for (idx, f) in frames.iter().enumerate() {
            if !(f.sec >= prev_sec) {
                monotonic_secs = false;
            }
            prev_sec = f.sec;
            let x = ease(f.sec / duration);
            let target = (full(f, 0) * (1. - x) + full(f, 1) * x).max(1e-12);
            let stem_power: [[[f32; 4]; 4]; 2] = std::array::from_fn(|d| {
                std::array::from_fn(|s| {
                    let rp = if s == 1 || f.onset[d][s.min(2)] >= 0.4 {
                        f.bands[d][s].iter().sum::<f32>()
                    } else {
                        0.
                    };
                    [f.bands[d][s][0], f.bands[d][s][1], f.bands[d][s][2], rp]
                })
            });
            let pure_deck_sum: [[f32; 4]; 2] =
                std::array::from_fn(|d| Self::deck_power(&stem_power[d], &[1.; 4]));
            // Compute exact deck-0-only and deck-1-only frame losses matching
            // the original band_power -> flatten -> sum accumulation order.
            let pure_loss = |deck: usize| -> f32 {
                let d = &pure_deck_sum[deck];
                let power = ((0f32 + d[0]) + d[1]) + d[2];
                let delta = 10. * (power.max(1e-12) / target).log10();
                delta.min(0.).powi(2) + 0.25 * delta.max(0.).powi(2)
            };
            let loss0 = pure_loss(0);
            frame_loss_0.push(loss0);
            running_prefix += loss0;
            prefix_loss.push(running_prefix);
            frame_loss_1.push(pure_loss(1));
            let voice_clash = f.voice[0].min(f.voice[1]) > 0.35;
            if voice_clash {
                voice_clash_frames.push(idx);
            }
            prepared.push(PreparedFrame {
                sec: f.sec,
                stem_power,
                pure_deck_sum,
                target,
                onset_min: std::array::from_fn(|s| f.onset[0][s].min(f.onset[1][s])),
                voice_clash,
            });
        }
        let mut suffix_loss_lb = vec![0f32; frame_loss_1.len() + 1];
        let mut running_suffix = 0f64;
        for i in (0..frame_loss_1.len()).rev() {
            running_suffix += frame_loss_1[i] as f64;
            // Conservative margin prevents float reassociation from ever pruning
            // a valid shape near `cutoff_sum`.
            suffix_loss_lb[i] = (running_suffix * (1.0 - 1e-4)) as f32;
        }
        Some(Self {
            frames: prepared,
            frame_loss_0,
            prefix_loss,
            frame_loss_1,
            suffix_loss_lb,
            voice_clash_frames,
            monotonic_secs,
        })
    }

    #[inline(always)]
    fn deck_power(sp: &[[f32; 4]; 4], gd: &[f32; 4]) -> [f32; 4] {
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            use std::arch::aarch64::*;
            // SAFETY: NEON is enabled on aarch64; exact left-to-right `vmulq_f32` + `vaddq_f32`
            // (no FMA) preserves bit-exact band and rhythmic sums across all 4 lanes.
            unsafe {
                let p0 = vmulq_f32(vld1q_f32(sp[0].as_ptr()), vdupq_n_f32(gd[0]));
                let p1 = vmulq_f32(vld1q_f32(sp[1].as_ptr()), vdupq_n_f32(gd[1]));
                let p2 = vmulq_f32(vld1q_f32(sp[2].as_ptr()), vdupq_n_f32(gd[2]));
                let p3 = vmulq_f32(vld1q_f32(sp[3].as_ptr()), vdupq_n_f32(gd[3]));
                let acc = vaddq_f32(vaddq_f32(vaddq_f32(p0, p1), p2), p3);
                let mut out = [0f32; 4];
                vst1q_f32(out.as_mut_ptr(), acc);
                out
            }
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        {
            std::array::from_fn(|lane| {
                ((sp[0][lane] * gd[0] + sp[1][lane] * gd[1]) + sp[2][lane] * gd[2])
                    + sp[3][lane] * gd[3]
            })
        }
    }

    #[inline(always)]
    fn frame_gate_and_power_with_sums(
        f: &PreparedFrame,
        g: &[[f32; 4]; 2],
        g2: &[[f32; 4]; 2],
        harmonic: bool,
    ) -> Option<(f32, f32, [[f32; 4]; 2])> {
        if g[0][1] * g[1][1] > 0.0001 || g[0][3] * g[1][3] > 0.0001 {
            return None;
        }
        if !harmonic {
            let a = g[0][0].max(g[0][2]).max(g[0][3]);
            let b = g[1][0].max(g[1][2]).max(g[1][3]);
            if a * b > 0.0001 {
                return None;
            }
        }
        if f.voice_clash && g[0][0] * g[1][0] > 0.01 {
            return None;
        }
        let d0 = Self::deck_power(&f.stem_power[0], &g2[0]);
        let d1 = Self::deck_power(&f.stem_power[1], &g2[1]);
        // Preserve exact band_power -> flatten -> sum addition order.
        let power = (((((0f32 + d0[0]) + d0[1]) + d0[2]) + d1[0]) + d1[1]) + d1[2];
        if d0[3].min(d1[3]) > power.max(1e-12) * 0.01 {
            return None;
        }
        let onset = 6.
            * (f.onset_min[0] * g[0][0] * g[1][0]
                + f.onset_min[1] * g[0][1] * g[1][1]
                + f.onset_min[2] * g[0][2] * g[1][2]);
        Some((power, onset, [d0, d1]))
    }

    #[inline(always)]
    fn frame_gate_and_power(
        f: &PreparedFrame,
        g: &[[f32; 4]; 2],
        g2: &[[f32; 4]; 2],
        harmonic: bool,
    ) -> Option<(f32, f32)> {
        let (power, onset, _) = Self::frame_gate_and_power_with_sums(f, g, g2, harmonic)?;
        Some((power, onset))
    }

    #[inline(always)]
    fn frame_loss_for_with_sums(
        &self,
        f: &PreparedFrame,
        g: &[[f32; 4]; 2],
        g2: &[[f32; 4]; 2],
        harmonic: bool,
    ) -> Option<(f32, [[f32; 4]; 2])> {
        let (power, onset, sums) = Self::frame_gate_and_power_with_sums(f, g, g2, harmonic)?;
        let delta = 10. * (power.max(1e-12) / f.target).log10();
        let mut fl = delta.min(0.).powi(2) + 0.25 * delta.max(0.).powi(2);
        fl += onset;
        Some((fl, sums))
    }

    #[inline]
    fn has_voice_clash(&self, shape: &Shape, first_active: usize, last_active: usize) -> bool {
        if self.voice_clash_frames.is_empty() {
            return false;
        }
        let lo = shape[1][0].start;
        let hi = shape[0][0].start + (shape[0][0].end - shape[0][0].start).max(0.001);
        if hi <= lo {
            return false;
        }
        for &idx in &self.voice_clash_frames {
            if idx < first_active {
                continue;
            }
            if idx >= last_active {
                break;
            }
            let sec = self.frames[idx].sec;
            if sec > lo && sec < hi && (1. - shape[0][0].at(sec)) * shape[1][0].at(sec) > 0.01 {
                return true;
            }
        }
        false
    }

    fn active_span(&self, shape: &Shape) -> (usize, usize) {
        if !self.monotonic_secs {
            return (0, self.frames.len());
        }
        let mut min_start = f32::INFINITY;
        let mut max_end = f32::NEG_INFINITY;
        for d in 0..2 {
            for s in 0..4 {
                let fade = shape[d][s];
                min_start = min_start.min(fade.start);
                let eff_end = fade.start + (fade.end - fade.start).max(0.001);
                max_end = max_end.max(eff_end);
            }
        }
        let first = self.frames.partition_point(|f| f.sec <= min_start);
        let last = first + self.frames[first..].partition_point(|f| f.sec < max_end);
        (first, last)
    }

    fn fade_diff_span(&self, old_f: Fade, new_f: Fade) -> (usize, usize) {
        let lo = old_f.start.min(new_f.start);
        let hi = (old_f.start + (old_f.end - old_f.start).max(0.001))
            .max(new_f.start + (new_f.end - new_f.start).max(0.001));
        let first = self.frames.partition_point(|f| f.sec <= lo);
        let last = first + self.frames[first..].partition_point(|f| f.sec < hi);
        (first, last)
    }

    /// Evaluate `shape` and populate `cache` for incremental single-fade updates.
    /// On infeasibility, returns `Err(Some(fail_idx))` when a specific frame
    /// gate failed so subsequent descent trials can probe that witness first.
    fn score_into_cache(
        &self,
        shape: &Shape,
        harmonic: bool,
        cache: &mut ScoreCache,
    ) -> Result<f32, Option<usize>> {
        cache.valid = false;
        let len = self.frames.len();
        let (first_active, last_active) = self.active_span(shape);
        if self.monotonic_secs && first_active < last_active {
            if self.quick_reject(shape, harmonic, first_active, last_active) {
                return Err(None);
            }
        }
        for i in 0..first_active {
            cache.g[i] = [[1.; 4], [0.; 4]];
            cache.g2[i] = [[1.; 4], [0.; 4]];
            cache.deck_sum[i] = [self.frames[i].pure_deck_sum[0], [0.; 4]];
            cache.frame_loss[i] = self.frame_loss_0[i];
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let (start0, width0, start1, width1) = unsafe { Self::load_neon(shape) };
        for i in first_active..last_active {
            let f = &self.frames[i];
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            let g = unsafe { Self::eval_neon(f.sec, start0, width0, start1, width1) };
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            let g = gains(shape, f.sec);
            let g2 = [
                [
                    g[0][0] * g[0][0],
                    g[0][1] * g[0][1],
                    g[0][2] * g[0][2],
                    g[0][3] * g[0][3],
                ],
                [
                    g[1][0] * g[1][0],
                    g[1][1] * g[1][1],
                    g[1][2] * g[1][2],
                    g[1][3] * g[1][3],
                ],
            ];
            let Some((fl, sums)) = self.frame_loss_for_with_sums(f, &g, &g2, harmonic) else {
                return Err(Some(i));
            };
            cache.g[i] = g;
            cache.g2[i] = g2;
            cache.deck_sum[i] = sums;
            cache.frame_loss[i] = fl;
        }
        for i in last_active..len {
            cache.g[i] = [[0.; 4], [1.; 4]];
            cache.g2[i] = [[0.; 4], [1.; 4]];
            cache.deck_sum[i] = [[0.; 4], self.frames[i].pure_deck_sum[1]];
            cache.frame_loss[i] = self.frame_loss_1[i];
        }
        cache.rebuild_bounds();
        cache.valid = true;
        Ok(cache.prefix_loss[len] / len as f32)
    }

    /// Score a single-fade mutation of the cached feasible `shape`, evaluating
    /// only the frames where the mutated fade can differ while preserving exact
    /// left-to-right float summation order.
    #[allow(clippy::too_many_arguments)]
    fn score_delta(
        &self,
        shape: &Shape,
        deck: usize,
        part: usize,
        new_fade: Fade,
        harmonic: bool,
        cutoff_sum: f32,
        cache: &ScoreCache,
    ) -> Option<f32> {
        let len = self.frames.len();
        let (diff_first, diff_last) = self.fade_diff_span(shape[deck][part], new_fade);
        let suffix_lb = cache.suffix_lb[diff_last];
        let mut loss = cache.prefix_loss[diff_first];
        if loss + suffix_lb >= cutoff_sum {
            return None;
        }
        if diff_first < diff_last {
            let active = &self.frames[diff_first..diff_last];
            if part == 1 || part == 3 {
                let (lo, hi) = if deck == 0 {
                    (shape[1][part].start, new_fade.end)
                } else {
                    (new_fade.start, shape[0][part].end)
                };
                if hi > lo {
                    let mid = 0.5 * (lo + hi);
                    let idx = active.partition_point(|f| f.sec < mid);
                    let mut cand = *shape;
                    cand[deck][part] = new_fade;
                    let clash = |t: f32| (1. - cand[0][part].at(t)) * cand[1][part].at(t) > 0.0001;
                    if (idx < active.len() && active[idx].sec < hi && clash(active[idx].sec))
                        || (idx > 0 && active[idx - 1].sec > lo && clash(active[idx - 1].sec))
                    {
                        return None;
                    }
                }
            } else if part == 0 && !self.voice_clash_frames.is_empty() {
                let mut cand = *shape;
                cand[deck][part] = new_fade;
                if self.has_voice_clash(&cand, diff_first, diff_last) {
                    return None;
                }
            }
        }
        let span = diff_last.saturating_sub(diff_first);
        let mut stack_terms = [std::mem::MaybeUninit::<(f32, f32, bool)>::uninit(); 130];
        let mut heap_terms = if span > stack_terms.len() {
            vec![std::mem::MaybeUninit::<(f32, f32, bool)>::uninit(); span]
        } else {
            Vec::new()
        };
        let terms: &mut [std::mem::MaybeUninit<(f32, f32, bool)>] = if span <= stack_terms.len() {
            &mut stack_terms[..span]
        } else {
            &mut heap_terms
        };
        // Stage 1: verify all clash and rhythmic gates before calling `log10f`,
        // recomputing only the single mutated deck while reusing the other deck's sums.
        let other = 1 - deck;
        for (slot, i) in (diff_first..diff_last).enumerate() {
            let f = &self.frames[i];
            let x = new_fade.at(f.sec);
            let gv = if deck == 0 { 1. - x } else { x };
            let cg = &cache.g[i];
            if gv.to_bits() == cg[deck][part].to_bits() {
                terms[slot].write((cache.frame_loss[i], 0., true));
                continue;
            }
            if (part == 1 || part == 3) && gv * cg[other][part] > 0.0001 {
                return None;
            }
            if !harmonic && part != 1 {
                let mut g_deck = cg[deck];
                g_deck[part] = gv;
                let a = g_deck[0].max(g_deck[2]).max(g_deck[3]);
                let b = cg[other][0].max(cg[other][2]).max(cg[other][3]);
                if a * b > 0.0001 {
                    return None;
                }
            }
            if part == 0 && f.voice_clash && gv * cg[other][0] > 0.01 {
                return None;
            }
            let mut gd = cache.g2[i][deck];
            gd[part] = gv * gv;
            let changed_sum = Self::deck_power(&f.stem_power[deck], &gd);
            let other_sum = cache.deck_sum[i][other];
            let (d0, d1) = if deck == 0 {
                (changed_sum, other_sum)
            } else {
                (other_sum, changed_sum)
            };
            let power = (((((0f32 + d0[0]) + d0[1]) + d0[2]) + d1[0]) + d1[1]) + d1[2];
            if d0[3].min(d1[3]) > power.max(1e-12) * 0.01 {
                return None;
            }
            let mut g_pair = *cg;
            g_pair[deck][part] = gv;
            let onset = 6.
                * (f.onset_min[0] * g_pair[0][0] * g_pair[1][0]
                    + f.onset_min[1] * g_pair[0][1] * g_pair[1][1]
                    + f.onset_min[2] * g_pair[0][2] * g_pair[1][2]);
            terms[slot].write((power, onset, false));
        }
        // Stage 2: accumulate exact left-to-right frame losses with pruning.
        for (slot, i) in (diff_first..diff_last).enumerate() {
            // SAFETY: Stage 1 initialized every slot in `0..span`.
            let (a, b, cached) = unsafe { terms[slot].assume_init() };
            let fl = if cached {
                a
            } else {
                let delta = 10. * (a.max(1e-12) / self.frames[i].target).log10();
                let mut fl = delta.min(0.).powi(2) + 0.25 * delta.max(0.).powi(2);
                fl += b;
                fl
            };
            loss += fl;
            if loss + suffix_lb >= cutoff_sum {
                return None;
            }
        }
        for &fl in &cache.frame_loss[diff_last..] {
            loss += fl;
            if loss >= cutoff_sum {
                return None;
            }
        }
        Some(loss / len as f32)
    }

    /// Update `cache` in-place after accepting a single-fade mutation.
    fn update_cache_delta(
        &self,
        old_fade: Fade,
        deck: usize,
        part: usize,
        new_fade: Fade,
        harmonic: bool,
        cache: &mut ScoreCache,
    ) {
        let (diff_first, diff_last) = self.fade_diff_span(old_fade, new_fade);
        for i in diff_first..diff_last {
            let f = &self.frames[i];
            let x = new_fade.at(f.sec);
            let gv = if deck == 0 { 1. - x } else { x };
            cache.g[i][deck][part] = gv;
            cache.g2[i][deck][part] = gv * gv;
            let (fl, sums) = self
                .frame_loss_for_with_sums(f, &cache.g[i], &cache.g2[i], harmonic)
                .expect("accepted delta must be feasible");
            cache.deck_sum[i] = sums;
            cache.frame_loss[i] = fl;
        }
        cache.rebuild_bounds();
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[inline(always)]
    unsafe fn load_neon(
        shape: &Shape,
    ) -> (
        std::arch::aarch64::float32x4_t,
        std::arch::aarch64::float32x4_t,
        std::arch::aarch64::float32x4_t,
        std::arch::aarch64::float32x4_t,
    ) {
        use std::arch::aarch64::*;
        let min_w = vdupq_n_f32(0.001);
        let s0 = vld1q_f32(shape[0].map(|f| f.start).as_ptr());
        let e0 = vld1q_f32(shape[0].map(|f| f.end).as_ptr());
        let d0 = vsubq_f32(e0, s0);
        let w0 = vbslq_f32(vcgtq_f32(d0, min_w), d0, min_w);
        let s1 = vld1q_f32(shape[1].map(|f| f.start).as_ptr());
        let e1 = vld1q_f32(shape[1].map(|f| f.end).as_ptr());
        let d1 = vsubq_f32(e1, s1);
        let w1 = vbslq_f32(vcgtq_f32(d1, min_w), d1, min_w);
        (s0, w0, s1, w1)
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[inline(always)]
    unsafe fn eval_neon(
        sec: f32,
        start0: std::arch::aarch64::float32x4_t,
        width0: std::arch::aarch64::float32x4_t,
        start1: std::arch::aarch64::float32x4_t,
        width1: std::arch::aarch64::float32x4_t,
    ) -> [[f32; 4]; 2] {
        use std::arch::aarch64::*;
        let zero = vdupq_n_f32(0.);
        let one = vdupq_n_f32(1.);
        let pos = vdupq_n_f32(sec);
        let eval = |start: float32x4_t, width: float32x4_t, invert: bool| -> [f32; 4] {
            let x = vdivq_f32(vsubq_f32(pos, start), width);
            let x = vbslq_f32(vcltq_f32(x, zero), zero, x);
            let x = vbslq_f32(vcgtq_f32(x, one), one, x);
            let inner = vaddq_f32(vdupq_n_f32(-15.), vmulq_f32(vdupq_n_f32(6.), x));
            let inner = vaddq_f32(vdupq_n_f32(10.), vmulq_f32(x, inner));
            let value = vmulq_f32(vmulq_f32(vmulq_f32(x, x), x), inner);
            let value = if invert { vsubq_f32(one, value) } else { value };
            let mut out = [0f32; 4];
            vst1q_f32(out.as_mut_ptr(), value);
            out
        };
        [eval(start0, width0, true), eval(start1, width1, false)]
    }

    fn quick_reject(
        &self,
        shape: &Shape,
        harmonic: bool,
        first_active: usize,
        last_active: usize,
    ) -> bool {
        let active = &self.frames[first_active..last_active];
        let probe_conflict = |lo: f32, hi: f32, check: fn(&Shape, f32) -> bool| -> bool {
            if hi <= lo {
                return false;
            }
            let mid = 0.5 * (lo + hi);
            let idx = active.partition_point(|f| f.sec < mid);
            (idx < active.len() && active[idx].sec < hi && check(shape, active[idx].sec))
                || (idx > 0 && active[idx - 1].sec > lo && check(shape, active[idx - 1].sec))
        };
        if probe_conflict(shape[1][1].start, shape[0][1].end, |s, t| {
            (1. - s[0][1].at(t)) * s[1][1].at(t) > 0.0001
        }) || probe_conflict(shape[1][3].start, shape[0][3].end, |s, t| {
            (1. - s[0][3].at(t)) * s[1][3].at(t) > 0.0001
        }) {
            return true;
        }
        if !harmonic {
            let lo = shape[1][0]
                .start
                .min(shape[1][2].start)
                .min(shape[1][3].start);
            let hi = shape[0][0].end.max(shape[0][2].end).max(shape[0][3].end);
            if probe_conflict(lo, hi, |s, t| {
                let a = (1. - s[0][0].at(t))
                    .max(1. - s[0][2].at(t))
                    .max(1. - s[0][3].at(t));
                let b = s[1][0].at(t).max(s[1][2].at(t)).max(s[1][3].at(t));
                a * b > 0.0001
            }) {
                return true;
            }
        }
        self.has_voice_clash(shape, first_active, last_active)
    }

    #[cfg(test)]
    fn score(&self, shape: &Shape, harmonic: bool, cutoff_sum: f32) -> Option<f32> {
        self.score_with_witness(shape, harmonic, cutoff_sum, &mut None)
    }

    /// Exact cost with optional safe upper-bound pruning and witness-first
    /// gate rejection. Every frame adds a nonnegative finite term, so exceeding
    /// `cutoff_sum` guarantees the final score exceeds the improvement floor.
    fn score_with_witness(
        &self,
        shape: &Shape,
        harmonic: bool,
        cutoff_sum: f32,
        witness: &mut Option<usize>,
    ) -> Option<f32> {
        let len = self.frames.len();
        let (first_active, last_active) = self.active_span(shape);
        let suffix_lb = self.suffix_loss_lb[last_active];
        let mut loss = self.prefix_loss[first_active];
        if loss + suffix_lb >= cutoff_sum {
            return None;
        }
        if self.monotonic_secs
            && first_active < last_active
            && self.quick_reject(shape, harmonic, first_active, last_active)
        {
            return None;
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let (start0, width0, start1, width1) = unsafe { Self::load_neon(shape) };
        if let Some(w) = *witness {
            if w >= first_active && w < last_active {
                let f = &self.frames[w];
                #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
                let g = unsafe { Self::eval_neon(f.sec, start0, width0, start1, width1) };
                #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
                let g = gains(shape, f.sec);
                let g2 = [
                    [
                        g[0][0] * g[0][0],
                        g[0][1] * g[0][1],
                        g[0][2] * g[0][2],
                        g[0][3] * g[0][3],
                    ],
                    [
                        g[1][0] * g[1][0],
                        g[1][1] * g[1][1],
                        g[1][2] * g[1][2],
                        g[1][3] * g[1][3],
                    ],
                ];
                if Self::frame_gate_and_power(f, &g, &g2, harmonic).is_none() {
                    return None;
                }
            }
        }
        let span = last_active.saturating_sub(first_active);
        let mut stack_terms = [std::mem::MaybeUninit::<(f32, f32)>::uninit(); 130];
        let mut heap_terms = if span > stack_terms.len() {
            vec![std::mem::MaybeUninit::<(f32, f32)>::uninit(); span]
        } else {
            Vec::new()
        };
        let terms: &mut [std::mem::MaybeUninit<(f32, f32)>] = if span <= stack_terms.len() {
            &mut stack_terms[..span]
        } else {
            &mut heap_terms
        };
        for (slot, f) in self.frames[first_active..last_active].iter().enumerate() {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            let g = unsafe { Self::eval_neon(f.sec, start0, width0, start1, width1) };
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            let g = gains(shape, f.sec);
            let g2 = [
                [
                    g[0][0] * g[0][0],
                    g[0][1] * g[0][1],
                    g[0][2] * g[0][2],
                    g[0][3] * g[0][3],
                ],
                [
                    g[1][0] * g[1][0],
                    g[1][1] * g[1][1],
                    g[1][2] * g[1][2],
                    g[1][3] * g[1][3],
                ],
            ];
            let Some(pair) = Self::frame_gate_and_power(f, &g, &g2, harmonic) else {
                *witness = Some(first_active + slot);
                return None;
            };
            terms[slot].write(pair);
        }
        for (slot, f) in self.frames[first_active..last_active].iter().enumerate() {
            // SAFETY: Stage 1 initialized every slot in `0..span`.
            let (power, onset) = unsafe { terms[slot].assume_init() };
            let delta = 10. * (power.max(1e-12) / f.target).log10();
            let mut fl = delta.min(0.).powi(2) + 0.25 * delta.max(0.).powi(2);
            fl += onset;
            loss += fl;
            if loss + suffix_lb >= cutoff_sum {
                return None;
            }
        }
        for &fl in &self.frame_loss_1[last_active..] {
            loss += fl;
            if loss >= cutoff_sum {
                return None;
            }
        }
        Some(loss / len as f32)
    }
}

#[cfg(test)]
fn cost(frames: &[Frame], shape: &Shape, harmonic: bool) -> Option<f32> {
    let duration = frames.last()?.sec;
    let mut loss = 0.;
    for f in frames {
        let g = gains_scalar(shape, f.sec);
        if g[0][1] * g[1][1] > 0.0001 || g[0][3] * g[1][3] > 0.0001 {
            return None;
        }
        if !harmonic {
            let a = g[0][0].max(g[0][2]).max(g[0][3]);
            let b = g[1][0].max(g[1][2]).max(g[1][3]);
            if a * b > 0.0001 {
                return None;
            }
        }
        if f.voice[0].min(f.voice[1]) > 0.35 && g[0][0] * g[1][0] > 0.01 {
            return None;
        }
        let bp = band_power(f, g);
        let power: f32 = bp.iter().flatten().sum();
        let rhythmic = |deck: usize| -> f32 {
            (0..4)
                .filter(|&s| s == 1 || f.onset[deck][s.min(2)] >= 0.4)
                .map(|s| f.bands[deck][s].iter().sum::<f32>() * g[deck][s].powi(2))
                .sum()
        };
        if rhythmic(0).min(rhythmic(1)) > power.max(1e-12) * 0.01 {
            return None;
        }
        let x = ease(f.sec / duration);
        let target = (full(f, 0) * (1. - x) + full(f, 1) * x).max(1e-12);
        let delta = 10. * (power.max(1e-12) / target).log10();
        loss += delta.min(0.).powi(2) + 0.25 * delta.max(0.).powi(2);
        loss += 6.
            * (0..3)
                .map(|s| f.onset[0][s].min(f.onset[1][s]) * g[0][s] * g[1][s])
                .sum::<f32>();
    }
    Some(loss / frames.len() as f32)
}

struct Rhythm {
    beat: [f32; 2],
    boundaries: Vec<f32>,
    manual_out: bool,
    earliest_incoming_peak: f32,
}

fn rhythm(plan: &MixPlan, ctx: &PlanContext<'_>, duration: f32) -> Option<Rhythm> {
    let (ga, gb) = (Grid(ctx.outgoing), Grid(ctx.incoming));
    let beat = [
        60. / (ga.bpm(ga.beat(plan.t_in_a)) * ctx.offset_a.rate),
        60. / (gb.bpm(gb.beat(plan.t_in_b)) * ctx.offset_b.rate),
    ];
    // Rhythm can restart only on B's own downbeat. Both decks keep native
    // rates; mapping their unrelated clocks to the same bar would be false.
    let mut boundaries: Vec<f32> = ctx
        .incoming
        .tempo
        .downbeats
        .iter()
        .map(|s| (*s - plan.t_in_b) / ctx.offset_b.rate)
        .filter(|s| *s >= 2. * beat[0] && *s <= duration - 2. * beat[1])
        .collect();
    if boundaries.len() > 12 {
        boundaries = (0..12)
            .map(|i| boundaries[i * (boundaries.len() - 1) / 11])
            .collect();
    }
    let manual_out =
        crate::constraints::user_range(ctx.cues_out, ctx.outgoing.sample_rate).is_some();
    let manual_in = crate::constraints::user_range(ctx.cues_in, ctx.incoming.sample_rate).is_some();
    let earliest_incoming_peak = if manual_in {
        f32::INFINITY
    } else {
        crate::drops::peaks(ctx.incoming)
            .into_iter()
            .filter(|p| p.0 >= plan.t_in_b - 0.05 && p.0 < plan.t_end_b - 0.05)
            .map(|p| p.0)
            .fold(f32::INFINITY, f32::min)
    };
    // Keep the same twelve proposals, then discard kit changes that cannot
    // be legal. The kit's two-beat reveal can only get longer in descent.
    boundaries.retain(|&at| {
        let complete = plan.t_in_b + (at + 2. * beat[1]).min(duration) * ctx.offset_b.rate;
        (manual_out
            || !crate::drops::inside_peak(ctx.outgoing, plan.t_in_a + at * ctx.offset_a.rate))
            && complete <= earliest_incoming_peak + 0.05
    });
    (!boundaries.is_empty()).then_some(Rhythm {
        beat,
        boundaries,
        manual_out,
        earliest_incoming_peak,
    })
}

fn fit(
    plan: &MixPlan,
    ctx: &PlanContext<'_>,
    frames: &[Frame],
    harmonic: bool,
    rhythm: Rhythm,
) -> Option<Shape> {
    let Rhythm {
        beat,
        boundaries,
        manual_out,
        earliest_incoming_peak,
    } = rhythm;
    let duration = frames.last()?.sec;
    let frame_count = frames.len() as f32;
    let (ga, gb) = (Grid(ctx.outgoing), Grid(ctx.incoming));
    // Voice endpoints `shape[0][0].end` and `shape[1][0].start` follow
    // measured complete breath gates (`gate_out <= gate_in`) and are never
    // stretched across active syllables by coordinate descent.
    let min_sec = 2. * beat[0];
    let max_sec = duration - 2. * beat[1];
    let voice_present = [
        frames.iter().any(|f| f.voice[0] >= 0.2),
        frames.iter().any(|f| f.voice[1] >= 0.2),
    ];
    let has_vocals = voice_present[0] || voice_present[1];
    let clean_vocal_fade =
        |track: &TrackAnalysis, base: f32, rate: f32, lo: f32, hi: f32| -> bool {
            let lo = (lo - 0.10).max(0.);
            let hi = (hi + 0.12).min(duration);
            hi > lo + 0.01
                && (0..=6).all(|k| {
                    let s = lo + (hi - lo) * k as f32 / 6.;
                    super::vocal_rest_at(track, base + s * rate)
                })
        };
    let gates: Vec<(f32, f32, f32, f32)> = if !has_vocals {
        let mut simul: Vec<(f32, f32, f32, f32)> = frames
            .iter()
            .step_by((frames.len() / 24).max(1))
            .map(|f| f.sec)
            .filter(|s| *s > min_sec && *s < max_sec)
            .filter(|&gate| {
                crate::vocals::safe_exit(ctx.outgoing, plan.t_in_a + gate * ctx.offset_a.rate)
                    && crate::vocals::safe_entry(
                        ctx.incoming,
                        plan.t_in_b + gate * ctx.offset_b.rate,
                    )
            })
            .map(|g| (g, 2. * beat[0], g, 2. * beat[1]))
            .collect();
        if simul.len() > 12 {
            simul = (0..12).map(|i| simul[i * (simul.len() - 1) / 11]).collect();
        }
        simul
    } else {
        let mut out_gates: Vec<(f32, f32)> = Vec::new();
        let mut in_gates: Vec<(f32, f32)> = Vec::new();
        let mut simul: Vec<(f32, f32, f32, f32)> = Vec::new();
        let out_widths = [2. * beat[0], beat[0], (0.5 * beat[0]).max(0.16)];
        let in_widths = [2. * beat[1], beat[1], (0.5 * beat[1]).max(0.16)];
        for f in frames {
            let s = f.sec;
            if s <= min_sec || s >= max_sec {
                continue;
            }
            let out_w = crate::vocals::safe_exit(ctx.outgoing, plan.t_in_a + s * ctx.offset_a.rate)
                .then(|| {
                    if !voice_present[0] {
                        Some(2. * beat[0])
                    } else {
                        out_widths.into_iter().find(|&w| {
                            s >= w
                                && crate::vocals::safe_exit(
                                    ctx.outgoing,
                                    plan.t_in_a + (s - w) * ctx.offset_a.rate,
                                )
                                && clean_vocal_fade(
                                    ctx.outgoing,
                                    plan.t_in_a,
                                    ctx.offset_a.rate,
                                    s - w,
                                    s,
                                )
                        })
                    }
                })
                .flatten();
            let in_w = crate::vocals::safe_entry(ctx.incoming, plan.t_in_b + s * ctx.offset_b.rate)
                .then(|| {
                    if !voice_present[1] {
                        Some(2. * beat[1])
                    } else {
                        in_widths.into_iter().find(|&w| {
                            s + w <= duration
                                && clean_vocal_fade(
                                    ctx.incoming,
                                    plan.t_in_b,
                                    ctx.offset_b.rate,
                                    s,
                                    s + w,
                                )
                        })
                    }
                })
                .flatten();
            if let Some(wo) = out_w {
                out_gates.push((s, wo));
            }
            if let Some(wi) = in_w {
                in_gates.push((s, wi));
            }
            if let (Some(wo), Some(wi)) = (out_w, in_w) {
                simul.push((s, wo, s, wi));
            }
        }
        let subsample = |pts: &[(f32, f32)], cap: usize| -> Vec<(f32, f32)> {
            if pts.len() <= cap {
                pts.to_vec()
            } else {
                (0..cap)
                    .map(|i| pts[i * (pts.len() - 1) / (cap - 1)])
                    .collect()
            }
        };
        let mut pairs: Vec<(f32, f32, f32, f32)> = if simul.len() <= 8 {
            simul
        } else {
            (0..8).map(|i| simul[i * (simul.len() - 1) / 7]).collect()
        };
        if !out_gates.is_empty() && !in_gates.is_empty() {
            let outs = subsample(&out_gates, 5);
            let ins = subsample(&in_gates, 5);
            for &(go, wo) in &outs {
                for &(gi, wi) in &ins {
                    if go + 0.05 < gi
                        && !pairs
                            .iter()
                            .any(|&(eo, _, ei, _)| (eo - go).abs() < 0.05 && (ei - gi).abs() < 0.05)
                    {
                        pairs.push((go, wo, gi, wi));
                    }
                }
            }
            if pairs.len() > 20 {
                pairs.truncate(20);
            }
        }
        pairs
    };
    if gates.is_empty() {
        return None;
    }
    let prepared = PreparedCost::new(frames)?;
    let mut score_cache = ScoreCache::new(frames.len());
    // Each voice fade is anchored to its gate. Changing the kit boundary or
    // another part cannot change whether this exact width cuts a syllable.
    let mut vocal_width_ok = vec![[[None; 3]; 2]; gates.len()];
    let n_bars = plan.summary.as_ref()?.length_bars as f32;
    let mut melody_search = crate::melody::Search::new(ctx, plan, n_bars);
    let mut best = None;
    let mut best_cost = f32::INFINITY;
    for rhythm in boundaries {
        // The tonal exchange is independent of the kit. It may happen before
        // or after it, while the other parts carry the measured energy.
        for (&(gate_out, w_out, gate_in, w_in), widths) in gates.iter().zip(&mut vocal_width_ok) {
            let tonal_gate = 0.5 * (gate_out + gate_in);
            let mut shape = [[Fade {
                start: 0.,
                end: duration,
            }; 4]; 2];
            for part in 0..4 {
                if part == 0 {
                    shape[0][0] = Fade {
                        start: (gate_out - w_out).max(0.),
                        end: gate_out,
                    };
                    shape[1][0] = Fade {
                        start: gate_in,
                        end: (gate_in + w_in).min(duration),
                    };
                    continue;
                }
                let centre = if part == 1 || part == 3 {
                    rhythm
                } else {
                    tonal_gate
                };
                let overlap = harmonic && part == 2;
                shape[0][part] = Fade {
                    start: (centre - 2. * beat[0]).max(0.),
                    end: if overlap {
                        (centre + beat[0]).min(duration)
                    } else if !harmonic && part != 1 {
                        centre.min(tonal_gate)
                    } else {
                        centre
                    },
                };
                shape[1][part] = Fade {
                    start: if overlap {
                        (centre - beat[1]).max(0.)
                    } else if !harmonic && part != 1 {
                        centre.max(tonal_gate)
                    } else {
                        centre
                    },
                    end: (centre.max(if !harmonic && part != 1 {
                        tonal_gate
                    } else {
                        0.
                    }) + 2. * beat[1])
                        .min(duration),
                };
                if !overlap {
                    shape[0][part].start = (shape[0][part].end - 2. * beat[0]).max(0.);
                }
            }
            // Coordinate descent only keeps or increases `shape[1][part].end`,
            // and melody fitting only replaces part 2. Reject impossible peaks now.
            if earliest_incoming_peak.is_finite()
                && [0, 1, 3].into_iter().any(|part| {
                    plan.t_in_b + shape[1][part].end * ctx.offset_b.rate
                        > earliest_incoming_peak + 0.05
                })
            {
                continue;
            }
            // A 1e-4 cost tie tolerance keeps roundoff from changing the
            // chosen curves when a recording is rescaled.
            // Coordinate descent gives each part/deck its own fade width.
            // Evaluate the complete sum, including the energy left by the
            // other parts, instead of four independently attractive holes.
            let mut witness = None;
            let mut score = match prepared.score_into_cache(&shape, harmonic, &mut score_cache) {
                Ok(s) => s,
                Err(w) => {
                    witness = w;
                    f32::INFINITY
                }
            };
            for _ in 0..2 {
                let pass_start = score;
                for part in [2, 0, 1, 3] {
                    for deck in 0..2 {
                        let mut chosen = shape;
                        let mut changed = false;
                        let mut previous = None;
                        for (i, beats) in [2., 4., 8.].into_iter().enumerate() {
                            let mut candidate = shape;
                            let fade = &mut candidate[deck][part];
                            if deck == 0 {
                                fade.start = (fade.end - beats * beat[0]).max(0.);
                            } else {
                                fade.end = (fade.start + beats * beat[1]).min(duration);
                            }
                            // Only this endpoint can change. Clipping at the track
                            // boundary can make two consecutive widths identical.
                            let endpoint =
                                |f: Fade| if deck == 0 { f.start } else { f.end }.to_bits();
                            let key = endpoint(*fade);
                            if previous.replace(key) == Some(key)
                                || key == endpoint(shape[deck][part])
                            {
                                continue;
                            }
                            if part == 0 && voice_present[deck] {
                                let ok = widths[deck][i].get_or_insert_with(|| {
                                    let (track, base, rate) = if deck == 0 {
                                        (ctx.outgoing, plan.t_in_a, ctx.offset_a.rate)
                                    } else {
                                        (ctx.incoming, plan.t_in_b, ctx.offset_b.rate)
                                    };
                                    (deck != 0
                                        || crate::vocals::safe_exit(
                                            track,
                                            base + fade.start * rate,
                                        ))
                                        && clean_vocal_fade(track, base, rate, fade.start, fade.end)
                                });
                                if !*ok {
                                    continue;
                                }
                            }
                            let cutoff = if score.is_finite() {
                                (score - 0.00005) * frame_count
                            } else {
                                f32::INFINITY
                            };
                            let eval = if score_cache.valid && prepared.monotonic_secs {
                                prepared.score_delta(
                                    &shape,
                                    deck,
                                    part,
                                    candidate[deck][part],
                                    harmonic,
                                    cutoff,
                                    &score_cache,
                                )
                            } else {
                                prepared.score_with_witness(
                                    &candidate,
                                    harmonic,
                                    cutoff,
                                    &mut witness,
                                )
                            };
                            if let Some(c) = eval.filter(|c| *c < score - 0.0001) {
                                score = c;
                                chosen = candidate;
                                changed = true;
                            }
                        }
                        if changed {
                            if score_cache.valid && prepared.monotonic_secs {
                                prepared.update_cache_delta(
                                    shape[deck][part],
                                    deck,
                                    part,
                                    chosen[deck][part],
                                    harmonic,
                                    &mut score_cache,
                                );
                            } else {
                                let _ =
                                    prepared.score_into_cache(&chosen, harmonic, &mut score_cache);
                            }
                            shape = chosen;
                        }
                    }
                }
                // Only a strict cost improvement can change the shape. A full
                // pass without one would repeat the very same trials.
                if score == pass_start {
                    break;
                }
            }
            if !manual_out {
                let mut valid = true;
                let ceil_out = shape[1][0]
                    .start
                    .min(shape[1][3].start)
                    .min(duration - (3.1 * beat[1]).min(duration * 0.45));
                for d in 0..2 {
                    let f = shape[d][2];
                    let desired = (at_bar(&plan.clock, f.start), at_bar(&plan.clock, f.end));
                    let (source, g_local) = if d == 0 {
                        (&plan.outgoing_source, &ga)
                    } else {
                        (&plan.incoming_source, &gb)
                    };
                    let w_struct = melody_search.windows(d == 0, desired);
                    let w_notes = melody_search.note_windows(d == 0, desired);
                    let mut choices =
                        w_struct
                            .iter()
                            .chain(w_notes.iter())
                            .copied()
                            .filter(|&(u0, u1)| {
                                let (s0, s1) = (source.sample(u0), source.sample(u1));
                                (g_local.beat(s1) - g_local.beat(s0)) >= g_local.meter() * 0.75
                            });
                    let picked = if !harmonic && d == 0 {
                        choices.find(|w| plan.clock.sample(w.1) <= ceil_out + 0.001)
                    } else {
                        let floor = shape[0][0].end.max(shape[0][2].end).max(shape[0][3].end);
                        choices
                            .find(|w| harmonic || d == 0 || plan.clock.sample(w.0) >= floor - 0.001)
                    };
                    if let Some((start, end)) = picked {
                        shape[d][2] = Fade {
                            start: plan.clock.sample(start),
                            end: plan.clock.sample(end),
                        };
                    } else {
                        valid = false;
                    }
                }
                if !valid {
                    continue;
                }
                if shape[0].iter().any(|f| {
                    crate::drops::inside_peak(
                        ctx.outgoing,
                        plan.t_in_a + (f.start + 0.05) * ctx.offset_a.rate,
                    )
                }) {
                    continue;
                }
            }
            // An incoming peak must arrive complete; do not spend its first
            // phrase hidden behind the outgoing song's part envelopes.
            if earliest_incoming_peak.is_finite()
                && shape[1].iter().any(|f| {
                    plan.t_in_b + f.end * ctx.offset_b.rate > earliest_incoming_peak + 0.05
                })
            {
                continue;
            }
            let cutoff = if best_cost.is_finite() {
                (best_cost - 0.00005) * frame_count
            } else {
                f32::INFINITY
            };
            if let Some(c) = prepared
                .score_with_witness(&shape, harmonic, cutoff, &mut witness)
                .filter(|c| *c < best_cost - 0.0001)
            {
                best_cost = c;
                best = Some(shape);
            }
        }
    }
    best
}

fn at_bar(clock: &Polyline, sec: f32) -> f32 {
    let right = clock
        .nodes
        .partition_point(|p| p.1 < sec)
        .min(clock.nodes.len() - 1);
    if right == 0 {
        return clock.nodes[0].0;
    }
    let (a, b) = (clock.nodes[right - 1], clock.nodes[right]);
    a.0 + (b.0 - a.0) * ((sec - a.1) / (b.1 - a.1)).clamp(0., 1.)
}

pub(super) fn arrange(plan: &mut MixPlan, ctx: &PlanContext<'_>, harmonic: bool) -> Option<()> {
    let n = plan.summary.as_ref()?.length_bars as f32;
    let duration = plan.clock.sample(n);
    let count = (duration / 0.1).ceil().clamp(64., 256.) as usize;
    let rhythm = rhythm(plan, ctx, duration).or_else(|| miss!())?;
    let mut frames = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let u = n * i as f32 / count as f32;
        let sec = plan.clock.sample(u);
        let a = powers(
            ctx.outgoing,
            plan.outgoing_source.sample(u),
            60. / ctx.outgoing.tempo.global_bpm,
        )?;
        let b = powers(
            ctx.incoming,
            plan.incoming_source.sample(u),
            60. / ctx.incoming.tempo.global_bpm,
        )?;
        frames.push(Frame {
            u,
            sec,
            bands: [a.0, b.0],
            voice: [a.1, b.1],
            onset: [a.2, b.2],
        });
    }
    let shape = fit(plan, ctx, &frames, harmonic, rhythm).or_else(|| miss!())?;
    // Keep the exact fade boundaries. Sampling on a regular grid alone can
    // interpolate a sliver of both kits (or both keys) across their handoff.
    let mut times: Vec<f32> = frames.iter().map(|f| f.sec).collect();
    times.extend(shape.iter().flatten().flat_map(|f| [f.start, f.end]));
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    frames.clear();
    for sec in times {
        let u = at_bar(&plan.clock, sec);
        let a = powers(
            ctx.outgoing,
            plan.outgoing_source.sample(u),
            60. / ctx.outgoing.tempo.global_bpm,
        )?;
        let b = powers(
            ctx.incoming,
            plan.incoming_source.sample(u),
            60. / ctx.incoming.tempo.global_bpm,
        )?;
        frames.push(Frame {
            u,
            sec,
            bands: [a.0, b.0],
            voice: [a.1, b.1],
            onset: [a.2, b.2],
        });
    }
    let last = frames.len() - 1;
    let mut mix = StemMix {
        outgoing: std::array::from_fn(|_| Polyline::default()),
        incoming: std::array::from_fn(|_| Polyline::default()),
    };
    let trim = plan.lanes.gain_b.sample(0.);
    let lanes = &mut plan.lanes;
    for line in [
        &mut lanes.xfader,
        &mut lanes.gain_a,
        &mut lanes.gain_b,
        &mut lanes.eq_a.low,
        &mut lanes.eq_a.mid,
        &mut lanes.eq_a.high,
        &mut lanes.eq_b.low,
        &mut lanes.eq_b.mid,
        &mut lanes.eq_b.high,
    ] {
        line.nodes.clear();
    }
    for filter in [&mut lanes.filter_a, &mut lanes.filter_b] {
        filter.lp_hz = Polyline::constant(20000.);
        filter.hp_hz = Polyline::constant(20.);
    }
    lanes.fx_send_a = Polyline::constant(0.);
    lanes.fx_send_b = Polyline::constant(0.);
    plan.send_fx = None;
    let mut previous_x = -1.;
    let mut previous_eq = [[0f32; 3]; 2];
    let mut previous_gain = [0f32; 2];
    for (i, f) in frames.iter().enumerate() {
        let g = gains(&shape, f.sec);
        let routing = crate::part_routing::route(g);
        for s in 0..4 {
            mix.outgoing[s].nodes.push((f.u, routing.stems[0][s]));
            mix.incoming[s].nodes.push((f.u, routing.stems[1][s]));
        }
        let x = routing.crossfader;
        lanes.xfader.nodes.push((f.u, x));
        let p = band_power(f, g);
        let progress = ease(f.sec / duration);
        let dt = if i == 0 {
            0.
        } else {
            f.sec - frames[i - 1].sec
        };
        let mut eq = [[0f32; 3]; 2];
        for band in 0..3 {
            let total = p[0][band] + p[1][band];
            let target = (0..4)
                .map(|s| f.bands[0][s][band] * (1. - progress) + f.bands[1][s][band] * progress)
                .sum::<f32>();
            let excess = (10. * (total.max(1e-12) / target.max(1e-12)).log10()).clamp(0., 6.);
            for d in 0..2 {
                // Remove shared-band masking from the deck contributing it.
                // Never boost a missing band or change tone at either endpoint.
                let shade = (std::f32::consts::PI * progress).sin().powi(2);
                let cut = -excess * p[d][band] / total.max(1e-12) * shade;
                eq[d][band] = cut
                    .clamp(previous_eq[d][band] - dt, previous_eq[d][band] + dt)
                    .max(-(duration - f.sec));
            }
        }
        let heard = std::array::from_fn::<_, 2, _>(|d| {
            (0..3)
                .map(|band| p[d][band] * 10f32.powf(eq[d][band] / 10.))
                .sum::<f32>()
        });
        let target = full(f, 0) * (1. - progress) + full(f, 1) * progress;
        let total = heard.iter().sum::<f32>();
        for d in 0..2 {
            let over = (10. * (total.max(1e-12) / target.max(1e-12)).log10()).clamp(0., 6.);
            let duck = (-over * heard[d] / total.max(1e-12))
                .clamp(previous_gain[d] - dt, previous_gain[d] + dt)
                .max(-(duration - f.sec));
            previous_gain[d] = duck;
            let level = routing.gain_db + duck + if d == 1 { trim } else { 0. };
            let line = if d == 0 {
                &mut lanes.gain_a
            } else {
                &mut lanes.gain_b
            };
            line.nodes.push((
                f.u,
                if d == 0 && x == 1. && (previous_x == 1. || i == last) {
                    -96.
                } else {
                    level.min(6.)
                },
            ));
            let dest = if d == 0 {
                &mut lanes.eq_a
            } else {
                &mut lanes.eq_b
            };
            for (line, v) in [&mut dest.low, &mut dest.mid, &mut dest.high]
                .into_iter()
                .zip(eq[d])
            {
                line.nodes.push((f.u, v));
            }
        }
        previous_eq = eq;
        previous_x = x;
    }
    plan.requires_stems = true;
    plan.stem_mix = Some(mix);
    let to_bar = |sec: f32| at_bar(&plan.clock, sec);
    let rhythm = shape[1][1].start;
    plan.handoff_bar = Some(to_bar(rhythm));
    plan.summary.as_mut()?.strategy = StrategyId::PhraseBlend;
    plan.stages = vec![
        MixStage {
            start_bar: 0.,
            end_bar: to_bar(shape[0][1].start),
            label: "Introduce incoming parts".into(),
        },
        MixStage {
            start_bar: to_bar(shape[0][1].start),
            end_bar: to_bar(shape[1][1].end),
            label: "Exchange rhythm over the tonal bed".into(),
        },
        MixStage {
            start_bar: to_bar(shape[1][1].end),
            end_bar: n,
            label: "Complete the part and level handover".into(),
        },
    ];
    plan.stages.retain(|s| s.end_bar > s.start_bar);
    // A breakdown can start with a loud impact and naturally settle. Judge
    // added attenuation against the sources at EACH instant, not a straight
    // line from that first transient to the final sample.
    let mut reference = plan.clone();
    reference.stem_mix = None;
    reference.lanes.eq_a = Default::default();
    reference.lanes.eq_b = Default::default();
    reference.lanes.gain_a = Polyline::constant(0.);
    reference.lanes.gain_b = Polyline::constant(trim);
    reference.lanes.xfader.nodes = frames
        .iter()
        .map(|f| (f.u, 2. * ease(f.sec / duration) - 1.))
        .collect();
    if frames.iter().any(|f| {
        crate::level::at(&reference, ctx.outgoing, ctx.incoming, f.u)
            - crate::level::at(plan, ctx.outgoing, ctx.incoming, f.u)
            > 9.
    }) {
        return miss!();
    }

    Some(())
}

#[cfg(test)]
mod tests;
