//! Evaluate four independent lanes together, keeping each lane's arithmetic
//! order and exact division. Reductions and transcendental functions stay scalar.
use super::super::Shape;

#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
pub(crate) struct Envelopes(Shape);

#[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
impl Envelopes {
    pub fn new(shape: &Shape) -> Self {
        Self(*shape)
    }
    #[inline]
    pub fn at(&self, u: f32) -> [[f32; 4]; 2] {
        super::super::gains(&self.0, u)
    }
    #[inline]
    pub fn at_deck(&self, d: usize, u: f32) -> [f32; 4] {
        std::array::from_fn(|s| {
            let x = self.0[d][s].at(u);
            if d == 0 {
                1. - x
            } else {
                x
            }
        })
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
use std::arch::aarch64::*;

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
struct Deck {
    start: float32x4_t,
    end: float32x4_t,
    width: float32x4_t,
    step: uint32x4_t,
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
pub(crate) struct Envelopes([Deck; 2]);

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
impl Envelopes {
    #[inline]
    pub fn new(shape: &Shape) -> Self {
        // SAFETY: NEON is enabled. Each load reads four initialized f32s.
        Self(shape.map(|lane| unsafe {
            let start = vld1q_f32(lane.map(|f| f.start).as_ptr());
            let end = vld1q_f32(lane.map(|f| f.end).as_ptr());
            // Compare endpoints exactly as Fade::at does. In particular a
            // held vocal (+inf, +inf) has no finite width, and remains muted.
            let step = vcleq_f32(end, start);
            let width = vbslq_f32(step, vdupq_n_f32(1.), vsubq_f32(end, start));
            Deck {
                start,
                end,
                width,
                step,
            }
        }))
    }

    #[inline(always)]
    pub fn at_deck(&self, d: usize, u: f32) -> [f32; 4] {
        // SAFETY: the target enables NEON and each store writes four f32s.
        unsafe {
            let zero = vdupq_n_f32(0.);
            let one = vdupq_n_f32(1.);
            let position = vdupq_n_f32(u);
            let lane = &self.0[d];
            let x = vdivq_f32(vsubq_f32(position, lane.start), lane.width);
            // Comparisons/selects preserve signed zero and NaN behavior of
            // f32::clamp; floating min/max instructions would change -0 to +0.
            let x = vbslq_f32(vcltq_f32(x, zero), zero, x);
            let x = vbslq_f32(vcgtq_f32(x, one), one, x);
            let inner = vaddq_f32(vdupq_n_f32(-15.), vmulq_f32(vdupq_n_f32(6.), x));
            let inner = vaddq_f32(vdupq_n_f32(10.), vmulq_f32(x, inner));
            let smooth = vmulq_f32(vmulq_f32(vmulq_f32(x, x), x), inner);
            let step = vbslq_f32(vcgeq_f32(position, lane.end), one, zero);
            let value = vbslq_f32(lane.step, step, smooth);
            let value = if d == 0 { vsubq_f32(one, value) } else { value };

            let mut result = [0.; 4];
            vst1q_f32(result.as_mut_ptr(), value);
            result
        }
    }

    #[inline(always)]
    pub fn at(&self, u: f32) -> [[f32; 4]; 2] {
        [self.at_deck(0, u), self.at_deck(1, u)]
    }
}

#[inline]
pub(in crate::composition) fn gains(shape: &Shape, u: f32) -> [[f32; 4]; 2] {
    Envelopes::new(shape).at(u)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::Fade;

    #[test]
    fn a_held_singer_remains_closed_at_every_finite_sample() {
        let mut shape = [[Fade { start: 1., end: 4. }; 4]; 2];
        shape[1][0] = Fade {
            start: f32::INFINITY,
            end: f32::INFINITY,
        };
        let envelopes = Envelopes::new(&shape);
        for u in [0., 1., 2., 3., 4., 32.] {
            assert_eq!(envelopes.at(u), super::super::super::gains(&shape, u));
            assert_eq!(envelopes.at(u)[1][0], 0.);
        }
    }

    #[test]
    fn lanes_match_scalar_division_clamping_steps_and_rounding() {
        let mut seed = 23u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as f32 / 16777216.
        };
        for _ in 0..10000 {
            let shape = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    let start = next() * 40. - 4.;
                    Fade {
                        start,
                        end: start + next() * 12. - 1.,
                    }
                })
            });
            let u = next() * 40.;
            assert_eq!(
                gains(&shape, u).map(|g| g.map(f32::to_bits)),
                super::super::super::gains(&shape, u).map(|g| g.map(f32::to_bits))
            );
        }
        for start in [-0., 0., f32::MIN_POSITIVE, -1., 1., 16., f32::MAX] {
            for end in [start, start.next_up(), -start, 0., 16., f32::MAX] {
                let shape = [[Fade { start, end }; 4]; 2];
                for u in [
                    start.next_down(),
                    start,
                    start.next_up(),
                    end,
                    end.next_up(),
                ] {
                    let actual = gains(&shape, u);
                    let expected = super::super::super::gains(&shape, u);
                    for (a, b) in actual.iter().flatten().zip(expected.iter().flatten()) {
                        assert!(a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()));
                    }
                }
            }
        }
    }
}
