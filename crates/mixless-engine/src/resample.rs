#[cfg(test)]
use crate::decode::AudioBuffer;
use crate::source::SampleSource;
use std::sync::OnceLock;

const TAPS: usize = 48;
const PHASES: usize = 128;
const RATE_STEPS: usize = 21;

fn static_kernels() -> &'static [f32] {
    static KERNELS: OnceLock<Box<[f32]>> = OnceLock::new();
    KERNELS.get_or_init(|| {
        let mut kernels = Vec::with_capacity(RATE_STEPS * (PHASES + 1) * TAPS);
        for rate_index in 0..RATE_STEPS {
            let rate = 2.0f64.powf(rate_index as f64 / 4.0);
            let cutoff = 0.90 / rate;
            for phase in 0..=PHASES {
                let fraction = phase as f64 / PHASES as f64;
                let start = kernels.len();
                let mut total = 0.0;
                for tap in 0..TAPS {
                    let distance = tap as f64 - (TAPS / 2 - 1) as f64 - fraction;
                    let argument = std::f64::consts::PI * distance * cutoff;
                    let sinc = if argument.abs() < 1e-10 {
                        cutoff
                    } else {
                        argument.sin() / (std::f64::consts::PI * distance)
                    };
                    let window_phase = std::f64::consts::TAU * tap as f64 / (TAPS - 1) as f64;
                    let window =
                        0.42 - 0.5 * window_phase.cos() + 0.08 * (2.0 * window_phase).cos();
                    let weight = (sinc * window) as f32;
                    total += weight;
                    kernels.push(weight);
                }
                for weight in &mut kernels[start..] {
                    *weight /= total;
                }
            }
        }
        kernels.into_boxed_slice()
    })
}

pub(crate) struct Resampler {
    kernels: &'static [f32],
}

impl Resampler {
    pub fn new() -> Self {
        Self {
            kernels: static_kernels(),
        }
    }

    pub fn stereo_at(&self, buffer: &impl SampleSource, frame: f64, speed: f64) -> (f32, f32) {
        if !frame.is_finite()
            || frame < 0.0
            || frame >= buffer.frames() as f64
            || buffer.frames() == 0
        {
            return (0.0, 0.0);
        }
        if speed.abs() <= 1.0 {
            return buffer.stereo_at(frame);
        }
        let rate_position = (speed.abs().log2() * 4.0).clamp(0.0, (RATE_STEPS - 1) as f64);
        let rate_index = rate_position as usize;
        let next_rate = (rate_index + 1).min(RATE_STEPS - 1);
        let rate_fraction = (rate_position - rate_index as f64) as f32;
        let phase = frame.fract() * PHASES as f64;
        let phase_index = phase as usize;
        let fraction = (phase - phase_index as f64) as f32;
        let first = (rate_index * (PHASES + 1) + phase_index) * TAPS;
        let second = first + TAPS;
        let next_first = (next_rate * (PHASES + 1) + phase_index) * TAPS;
        let next_second = next_first + TAPS;
        let center = frame.floor() as i64;
        let start_frame = center - (TAPS / 2 - 1) as i64;
        let end_frame = start_frame + TAPS as i64;

        let (left, right) = if let Some(contiguous) = buffer
            .contiguous()
            .filter(|_| start_frame >= 0 && end_frame <= buffer.frames() as i64)
        {
            let src = &contiguous[start_frame as usize * 2..end_frame as usize * 2];
            convolve48_contiguous(
                src,
                &self.kernels[first..first + TAPS],
                &self.kernels[second..second + TAPS],
                &self.kernels[next_first..next_first + TAPS],
                &self.kernels[next_second..next_second + TAPS],
                fraction,
                rate_fraction,
            )
        } else {
            let mut left = 0.0;
            let mut right = 0.0;
            let max_idx = buffer.frames() as i64 - 1;
            for tap in 0..TAPS {
                let index = (start_frame + tap as i64).clamp(0, max_idx) as usize;
                let lower = self.kernels[first + tap]
                    + fraction * (self.kernels[second + tap] - self.kernels[first + tap]);
                let upper = self.kernels[next_first + tap]
                    + fraction * (self.kernels[next_second + tap] - self.kernels[next_first + tap]);
                let weight = lower + rate_fraction * (upper - lower);
                let sample = buffer.sample(index);
                left += sample[0] * weight;
                right += sample[1] * weight;
            }
            (left, right)
        };

        let blend = ((speed.abs() - 1.0) * 20.0).min(1.0) as f32;
        if blend < 1.0 {
            let (dry_left, dry_right) = buffer.stereo_at(frame);
            (
                dry_left + blend * (left - dry_left),
                dry_right + blend * (right - dry_right),
            )
        } else {
            (left, right)
        }
    }
}

#[inline]
fn convolve48_contiguous(
    src: &[f32],
    k00: &[f32],
    k01: &[f32],
    k10: &[f32],
    k11: &[f32],
    fraction: f32,
    rate_fraction: f32,
) -> (f32, f32) {
    debug_assert_eq!(src.len(), TAPS * 2);
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is always available on aarch64 and slices have TAPS (48) / TAPS*2 elements.
        unsafe {
            let sp = src.as_ptr();
            let p00 = k00.as_ptr();
            let p01 = k01.as_ptr();
            let p10 = k10.as_ptr();
            let p11 = k11.as_ptr();
            let vf = vdupq_n_f32(fraction);
            let vr = vdupq_n_f32(rate_fraction);
            let mut acc_l0 = vdupq_n_f32(0.0);
            let mut acc_r0 = vdupq_n_f32(0.0);
            let mut acc_l1 = vdupq_n_f32(0.0);
            let mut acc_r1 = vdupq_n_f32(0.0);
            let mut tap = 0usize;
            while tap < TAPS {
                let lo0 = vfmaq_f32(
                    vld1q_f32(p00.add(tap)),
                    vsubq_f32(vld1q_f32(p01.add(tap)), vld1q_f32(p00.add(tap))),
                    vf,
                );
                let hi0 = vfmaq_f32(
                    vld1q_f32(p10.add(tap)),
                    vsubq_f32(vld1q_f32(p11.add(tap)), vld1q_f32(p10.add(tap))),
                    vf,
                );
                let w0 = vfmaq_f32(lo0, vsubq_f32(hi0, lo0), vr);
                let s0 = vld2q_f32(sp.add(tap * 2));
                acc_l0 = vfmaq_f32(acc_l0, s0.0, w0);
                acc_r0 = vfmaq_f32(acc_r0, s0.1, w0);

                let t2 = tap + 4;
                let lo1 = vfmaq_f32(
                    vld1q_f32(p00.add(t2)),
                    vsubq_f32(vld1q_f32(p01.add(t2)), vld1q_f32(p00.add(t2))),
                    vf,
                );
                let hi1 = vfmaq_f32(
                    vld1q_f32(p10.add(t2)),
                    vsubq_f32(vld1q_f32(p11.add(t2)), vld1q_f32(p10.add(t2))),
                    vf,
                );
                let w1 = vfmaq_f32(lo1, vsubq_f32(hi1, lo1), vr);
                let s1 = vld2q_f32(sp.add(t2 * 2));
                acc_l1 = vfmaq_f32(acc_l1, s1.0, w1);
                acc_r1 = vfmaq_f32(acc_r1, s1.1, w1);

                tap += 8;
            }
            (
                vaddvq_f32(vaddq_f32(acc_l0, acc_l1)),
                vaddvq_f32(vaddq_f32(acc_r0, acc_r1)),
            )
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let mut left = 0.0f32;
        let mut right = 0.0f32;
        for tap in 0..TAPS {
            let lower = k00[tap] + fraction * (k01[tap] - k00[tap]);
            let upper = k10[tap] + fraction * (k11[tap] - k10[tap]);
            let weight = lower + rate_fraction * (upper - lower);
            left += src[tap * 2] * weight;
            right += src[tap * 2 + 1] * weight;
        }
        (left, right)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_scratching_rejects_above_nyquist_content() {
        let resampler = Resampler::new();
        let mut samples = Vec::new();
        for frame in 0..4800 {
            let sample = (std::f32::consts::TAU * 15000.0 * frame as f32 / 48000.0).sin();
            samples.extend_from_slice(&[sample, sample]);
        }
        let buffer = AudioBuffer {
            loudness: Default::default(),
            samples,
            frames: 4800,
            sample_rate: 48000,
        };
        for direction in [-2.0, 2.0] {
            let mut energy = 0.0;
            for frame in 0..1000 {
                let position = if direction > 0.0 {
                    100.0 + frame as f64 * 2.0
                } else {
                    4700.0 - frame as f64 * 2.0
                };
                let sample = resampler.stereo_at(&buffer, position, direction).0;
                energy += sample * sample;
            }
            assert!((energy / 1000.0).sqrt() < 0.01);
        }
    }

    #[test]
    fn resampler_preserves_dc_and_bounds() {
        let resampler = Resampler::new();
        let buffer = AudioBuffer {
            loudness: Default::default(),
            samples: vec![0.25; 2000],
            frames: 1000,
            sample_rate: 48000,
        };
        for rate in [1.01, 1.3, 2.0, 4.0, 8.0] {
            for frame in [0.0, 100.37, 998.5] {
                assert!((resampler.stereo_at(&buffer, frame, rate).0 - 0.25).abs() < 1e-5);
            }
        }
        assert_eq!(resampler.stereo_at(&buffer, -1.0, 2.0), (0.0, 0.0));
    }
}
