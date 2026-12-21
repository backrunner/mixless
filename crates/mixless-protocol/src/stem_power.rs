//! Short-time stereo Gram matrices. Energy from several correlated or
//! phase-inverted sources cannot be estimated by summing per-stem dB values.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StemPower {
    /// RMS of each mixer source, in StemKind index order.
    pub rms: [f32; 6],
    /// Low, mid, high. Six squared magnitudes followed by fifteen signed
    /// cross-products in lexicographic pair order (0,1), (0,2), ... (4,5).
    pub bands: [[f32; 21]; 3],
}

impl StemPower {
    pub fn projected(&self, band: usize, gains: [f32; 6]) -> f32 {
        let m = &self.bands[band];
        let mut power = 0.;
        let mut next = 6;
        for (i, &g) in gains.iter().enumerate() {
            power += g * g * m[i];
            for &other in &gains[i + 1..] {
                power += 2. * g * other * m[next];
                next += 1;
            }
        }
        power.max(0.)
    }

    /// The keyboard and residual parts alone. This projection is used
    /// frequently in the candidate search, before auditioning a finalist.
    pub fn backing_power(&self, band: usize, other: f32, keys: f32) -> f32 {
        let m = &self.bands[band];
        // Entry 16 holds the signed product for the pair (2, 4).
        (other * other * m[2] + 2. * other * keys * m[16] + keys * keys * m[4]).max(0.)
    }

    /// Signed share of a lane in the original signal, including its
    /// covariance with the other five. The six shares sum to dry power.
    pub fn contribution(&self, band: usize, lane: usize) -> f32 {
        let m = &self.bands[band];
        let mut value = m[lane];
        let mut next = 6;
        for i in 0..6 {
            for j in i + 1..6 {
                if i == lane || j == lane {
                    value += m[next];
                }
                next += 1;
            }
        }
        value
    }

    pub(crate) fn valid(&self) -> bool {
        self.rms
            .iter()
            .all(|&x| x.is_finite() && (0.0..=128.).contains(&x))
            && self.bands.iter().all(|band| {
                if !band[..6]
                    .iter()
                    .all(|&v| v.is_finite() && (0.0..=16384.).contains(&v))
                {
                    return false;
                }
                let mut next = 6;
                for i in 0..6 {
                    for j in i + 1..6 {
                        let v = band[next];
                        if !v.is_finite() || v * v > band[i] * band[j] * 1.00001 + 1e-24 {
                            return false;
                        }
                        next += 1;
                    }
                }
                true
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_projection_matches_the_full_signed_mix() {
        for polarity in [-1., 1.] {
            let mut p = StemPower::default();
            let m = &mut p.bands[1];
            m[2] = 0.81;
            m[4] = 0.09;
            m[16] = 0.27 * polarity;
            assert!(p.valid());
            for (a, b) in [(0., 1.), (1., 0.), (0.2, 0.6), (1., 1.)] {
                assert_eq!(
                    p.backing_power(1, a, b),
                    p.projected(1, [0., 0., a, 0., b, 0.])
                );
            }
        }
    }

    #[test]
    fn signed_cross_terms_keep_cancelling_stems_quiet() {
        let mut p = StemPower::default();
        let m = &mut p.bands[0];
        m[0] = 1.;
        m[1] = 1.;
        m[6] = -1.;
        assert!(p.valid());
        assert_eq!(p.projected(0, [1.; 6]), 0.);
        assert_eq!(p.projected(0, [1., 0.5, 1., 1., 1., 1.]), 0.25);
        p.bands[0][6] = 1.1;
        assert!(!p.valid());
    }
}
