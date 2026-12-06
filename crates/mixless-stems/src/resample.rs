//! Offline band-limited conversion; preserves sample-zero timing and stereo.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

const RADIUS: i64 = 32;
const TAPS: usize = (RADIUS * 2) as usize;
const PHASES: usize = 1024;

fn build_phase(cutoff: f64, phase: usize) -> [f32; TAPS] {
    let fraction = phase as f64 / PHASES as f64;
    let mut weights = [0f32; TAPS];
    let mut sum = 0f32;
    for (i, tap) in (-RADIUS + 1..=RADIUS).enumerate() {
        let d = tap as f64 - fraction;
        let x = std::f64::consts::PI * d * cutoff;
        let sinc = if x.abs() < 1e-10 {
            cutoff
        } else {
            x.sin() / (std::f64::consts::PI * d)
        };
        let w = 0.5 + 0.5 * (std::f64::consts::PI * d / RADIUS as f64).cos();
        let val = (sinc * w) as f32;
        weights[i] = val;
        sum += val;
    }
    for w in &mut weights {
        *w /= sum;
    }
    weights
}

fn kernel_2x_phase0() -> &'static [f32; TAPS] {
    static KERNEL: OnceLock<[f32; TAPS]> = OnceLock::new();
    KERNEL.get_or_init(|| build_phase(0.94 / 2.0, 0))
}

fn kernels_for(from: u32, to: u32) -> Arc<Vec<[f32; TAPS]>> {
    static CACHE: OnceLock<Mutex<HashMap<(u32, u32), Arc<Vec<[f32; TAPS]>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = cache.lock().expect("resample cache").get(&(from, to)) {
        return Arc::clone(existing);
    }
    let ratio = from as f64 / to as f64;
    let cutoff = 0.94 / ratio.max(1.);
    let table = Arc::new(
        (0..PHASES)
            .map(|phase| build_phase(cutoff, phase))
            .collect::<Vec<_>>(),
    );
    let mut guard = cache.lock().expect("resample cache");
    Arc::clone(guard.entry((from, to)).or_insert(table))
}

#[inline]
fn dot64_mono(src: &[f32], weights: &[f32; TAPS]) -> f32 {
    debug_assert!(src.len() >= TAPS);
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is always available on aarch64 and both slices have >= 64 f32s.
        unsafe {
            let sp = src.as_ptr();
            let wp = weights.as_ptr();
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            let mut k = 0usize;
            while k < TAPS {
                acc0 = vfmaq_f32(acc0, vld1q_f32(sp.add(k)), vld1q_f32(wp.add(k)));
                acc1 = vfmaq_f32(acc1, vld1q_f32(sp.add(k + 4)), vld1q_f32(wp.add(k + 4)));
                acc2 = vfmaq_f32(acc2, vld1q_f32(sp.add(k + 8)), vld1q_f32(wp.add(k + 8)));
                acc3 = vfmaq_f32(acc3, vld1q_f32(sp.add(k + 12)), vld1q_f32(wp.add(k + 12)));
                k += 16;
            }
            vaddvq_f32(vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3)))
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let mut sum = 0f32;
        for k in 0..TAPS {
            sum += src[k] * weights[k];
        }
        sum
    }
}

#[inline]
fn dot64_stereo(src: &[f32], weights: &[f32; TAPS]) -> (f32, f32) {
    debug_assert!(src.len() >= TAPS * 2);
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is always available on aarch64; `src` has >= 128 f32s, `weights` has 64.
        unsafe {
            let sp = src.as_ptr();
            let wp = weights.as_ptr();
            let mut acc_l0 = vdupq_n_f32(0.0);
            let mut acc_r0 = vdupq_n_f32(0.0);
            let mut acc_l1 = vdupq_n_f32(0.0);
            let mut acc_r1 = vdupq_n_f32(0.0);
            let mut k = 0usize;
            while k < TAPS {
                let s0 = vld2q_f32(sp.add(k * 2));
                let w0 = vld1q_f32(wp.add(k));
                acc_l0 = vfmaq_f32(acc_l0, s0.0, w0);
                acc_r0 = vfmaq_f32(acc_r0, s0.1, w0);
                let s1 = vld2q_f32(sp.add((k + 4) * 2));
                let w1 = vld1q_f32(wp.add(k + 4));
                acc_l1 = vfmaq_f32(acc_l1, s1.0, w1);
                acc_r1 = vfmaq_f32(acc_r1, s1.1, w1);
                k += 8;
            }
            (
                vaddvq_f32(vaddq_f32(acc_l0, acc_l1)),
                vaddvq_f32(vaddq_f32(acc_r0, acc_r1)),
            )
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let mut l = 0f32;
        let mut r = 0f32;
        for k in 0..TAPS {
            let w = weights[k];
            l += src[k * 2] * w;
            r += src[k * 2 + 1] * w;
        }
        (l, r)
    }
}

pub fn convert(input: &[f32], channels: usize, from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return input.to_vec();
    }
    let frames = input.len() / channels;
    let n = (frames as u64 * to as u64).div_ceil(from as u64) as usize;
    let mut out = vec![0.; n * channels];
    if frames == 0 {
        return out;
    }

    // Fast path for exact 2:1 mono decimation (44100 -> 22050 used by Basic Pitch):
    // every output sample falls on an exact integer frame (phase 0).
    if channels == 1 && from == to.saturating_mul(2) {
        let weights = kernel_2x_phase0();
        let max_center = frames as i64 - 1 - RADIUS;
        for (f, dst) in out.iter_mut().enumerate() {
            let center = (f * 2) as i64;
            if center >= RADIUS - 1 && center <= max_center {
                let start = (center - (RADIUS - 1)) as usize;
                *dst = dot64_mono(&input[start..start + TAPS], weights);
            } else {
                let mut sum = 0f32;
                for (i, tap) in (-RADIUS + 1..=RADIUS).enumerate() {
                    let source = (center + tap).clamp(0, frames as i64 - 1) as usize;
                    sum += input[source] * weights[i];
                }
                *dst = sum;
            }
        }
        return out;
    }

    let ratio = from as f64 / to as f64;
    let kernels = kernels_for(from, to);
    let max_center = frames as i64 - 1 - RADIUS;
    for f in 0..n {
        let at = f as f64 * ratio;
        let center = at.floor() as i64;
        let weights = &kernels[((at.fract() * PHASES as f64) as usize).min(PHASES - 1)];
        if center >= RADIUS - 1 && center <= max_center {
            let start = (center - (RADIUS - 1)) as usize;
            match channels {
                1 => {
                    out[f] = dot64_mono(&input[start..start + TAPS], weights);
                    continue;
                }
                2 => {
                    let (l, r) = dot64_stereo(&input[start * 2..(start + TAPS) * 2], weights);
                    out[f * 2] = l;
                    out[f * 2 + 1] = r;
                    continue;
                }
                _ => {}
            }
        }
        for (tap, weight) in (-RADIUS + 1..=RADIUS).zip(weights) {
            let source = (center + tap).clamp(0, frames as i64 - 1) as usize;
            for c in 0..channels {
                out[f * channels + c] += input[source * channels + c] * weight;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conversion_preserves_alignment_and_rejects_aliasing() {
        let signal: Vec<_> = (0..48000)
            .flat_map(|i| {
                [
                    0.25,
                    (std::f32::consts::TAU * 18000. * i as f32 / 48000.).sin(),
                ]
            })
            .collect();
        let out = convert(&signal, 2, 48000, 22050);
        assert_eq!(out.len(), 44100);
        assert!(out.chunks_exact(2).all(|s| (s[0] - 0.25).abs() < 1e-5));
        assert!(
            out.chunks_exact(2)
                .skip(50)
                .take(21000)
                .map(|s| s[1] * s[1])
                .sum::<f32>()
                / 21000.
                < 0.0001
        );
    }

    #[test]
    fn mono_2x_decimation_matches_general_polyphase_path() {
        let mono: Vec<f32> = (0..4410)
            .map(|i| {
                0.3 * (std::f32::consts::TAU * 440. * i as f32 / 44100.).sin()
                    + 0.2 * (std::f32::consts::TAU * 15000. * i as f32 / 44100.).cos()
            })
            .collect();
        let fast = convert(&mono, 1, 44100, 22050);
        let stereo: Vec<f32> = mono.iter().flat_map(|&v| [v, v]).collect();
        let general = convert(&stereo, 2, 44100, 22050);
        assert_eq!(fast.len() * 2, general.len());
        let max_diff = fast
            .iter()
            .enumerate()
            .map(|(i, &v)| (v - general[i * 2]).abs())
            .fold(0f32, f32::max);
        assert!(max_diff < 1e-6, "max_diff={max_diff}");
    }
}
