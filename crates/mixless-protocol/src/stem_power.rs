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
    #[inline]
    pub fn projected(&self, band: usize, gains: [f32; 6]) -> f32 {
        let m = &self.bands[band];
        let [g0, g1, g2, g3, g4, g5] = gains;
        let mut power = 0.;
        power += g0 * g0 * m[0];
        power += 2. * g0 * g1 * m[6];
        power += 2. * g0 * g2 * m[7];
        power += 2. * g0 * g3 * m[8];
        power += 2. * g0 * g4 * m[9];
        power += 2. * g0 * g5 * m[10];
        power += g1 * g1 * m[1];
        power += 2. * g1 * g2 * m[11];
        power += 2. * g1 * g3 * m[12];
        power += 2. * g1 * g4 * m[13];
        power += 2. * g1 * g5 * m[14];
        power += g2 * g2 * m[2];
        power += 2. * g2 * g3 * m[15];
        power += 2. * g2 * g4 * m[16];
        power += 2. * g2 * g5 * m[17];
        power += g3 * g3 * m[3];
        power += 2. * g3 * g4 * m[18];
        power += 2. * g3 * g5 * m[19];
        power += g4 * g4 * m[4];
        power += 2. * g4 * g5 * m[20];
        power += g5 * g5 * m[5];
        power.max(0.)
    }

    /// The keyboard and residual parts alone. This projection is used
    /// frequently in the candidate search, before auditioning a finalist.
    #[inline]
    pub fn backing_power(&self, band: usize, other: f32, keys: f32) -> f32 {
        let m = &self.bands[band];
        // Entry 16 holds the signed product for the pair (2, 4).
        (other * other * m[2] + 2. * other * keys * m[16] + keys * keys * m[4]).max(0.)
    }

    /// Signed share of a lane in the original signal, including its
    /// covariance with the other five. The six shares sum to dry power.
    #[inline]
    pub fn contribution(&self, band: usize, lane: usize) -> f32 {
        let m = &self.bands[band];
        match lane {
            0 => m[0] + m[6] + m[7] + m[8] + m[9] + m[10],
            1 => m[1] + m[6] + m[11] + m[12] + m[13] + m[14],
            2 => m[2] + m[7] + m[11] + m[15] + m[16] + m[17],
            3 => m[3] + m[8] + m[12] + m[15] + m[18] + m[19],
            4 => m[4] + m[9] + m[13] + m[16] + m[18] + m[20],
            5 => m[5] + m[10] + m[14] + m[17] + m[19] + m[20],
            _ => m[lane],
        }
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
