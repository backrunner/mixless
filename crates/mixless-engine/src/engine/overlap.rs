//! Zero-allocation cross-deck dynamic spectral ducking & soft-knee headroom glue
//! active exclusively during synchronized two-deck AutoMix overlaps.
//!
//! When two tracks overlap, static 1 dB/s EQ curves cannot prevent brief
//! kick-on-kick low-end doubling or concurrent vocal/presence masking. This
//! stage gently attenuates the non-dominant deck's overlapping sub/bass
//! (< 160 Hz, up to -2.5 dB) and vocal presence (1–3.5 kHz, up to -1.5 dB)
//! only when both decks simultaneously carry energy in that band, then applies
//! a zero-latency soft-knee ceiling shaper across the top 1.5 dB of headroom.

use crate::dsp::{flush_small, Biquad};

pub(super) struct OverlapDucker {
    low_lp: [[Biquad; 2]; 2],
    pres_bp: [[Biquad; 2]; 2],
    low_env: [f32; 2],
    pres_env: [f32; 2],
    low_gain: [f32; 2],
    pres_gain: [f32; 2],
    attack: f32,
    release: f32,
    smooth: f32,
}

impl OverlapDucker {
    pub(super) fn new(sr: f32) -> Self {
        let lp = Biquad::lowpass(sr, 160.0, std::f32::consts::FRAC_1_SQRT_2);
        // Bandpass approximation via cascaded HP(1000) / LP(3500) would use 2
        // filters; single 2nd-order LP at 3500 minus LP at 1000 is cheaper and
        // phase-gentle. Store LP(3500) and LP(1000) per deck/channel cleanly.
        let lp_hi = Biquad::lowpass(sr, 3500.0, std::f32::consts::FRAC_1_SQRT_2);
        let lp_lo = Biquad::lowpass(sr, 1000.0, std::f32::consts::FRAC_1_SQRT_2);
        let coeff = |ms: f32| 1.0 - (-1.0 / (sr * ms * 0.001).max(1.0)).exp();
        Self {
            low_lp: [[lp; 2]; 2],
            pres_bp: [[lp_hi, lp_lo]; 2],
            low_env: [0.0; 2],
            pres_env: [0.0; 2],
            low_gain: [1.0; 2],
            pres_gain: [1.0; 2],
            attack: coeff(5.0),
            release: coeff(95.0),
            smooth: coeff(12.0),
        }
    }

    pub(super) fn reset(&mut self) {
        self.low_env = [0.0; 2];
        self.pres_env = [0.0; 2];
        self.low_gain = [1.0; 2];
        self.pres_gain = [1.0; 2];
    }

    /// Process two already crossfader-scaled stereo deck signals `[al, ar]` and
    /// `[bl, br]` during an active AutoMix overlap. `dominant` is the deck index
    /// (0 or 1) holding musical foreground priority (e.g. crossfader > 0 => 1).
    #[inline]
    pub(super) fn process(
        &mut self,
        a: [f32; 2],
        b: [f32; 2],
        dominant: usize,
        active: bool,
    ) -> ([f32; 2], [f32; 2]) {
        if !active {
            // Relax smoothly back to unity so exiting overlap never clicks.
            if (self.low_gain[0] - 1.0).abs() > 1e-4
                || (self.low_gain[1] - 1.0).abs() > 1e-4
                || (self.pres_gain[0] - 1.0).abs() > 1e-4
                || (self.pres_gain[1] - 1.0).abs() > 1e-4
            {
                for d in 0..2 {
                    self.low_gain[d] += self.smooth * (1.0 - self.low_gain[d]);
                    self.pres_gain[d] += self.smooth * (1.0 - self.pres_gain[d]);
                    self.low_env[d] *= 0.995;
                    self.pres_env[d] *= 0.995;
                }
            }
            return (a, b);
        }

        let decks = [a, b];
        let mut low = [[0.0f32; 2]; 2];
        let mut pres_mono = [0.0f32; 2];
        for d in 0..2 {
            low[d][0] = self.low_lp[d][0].process(decks[d][0]);
            low[d][1] = self.low_lp[d][1].process(decks[d][1]);
            let mono = 0.5 * (decks[d][0] + decks[d][1]);
            let p_hi = self.pres_bp[d][0].process(mono);
            let p_lo = self.pres_bp[d][1].process(mono);
            pres_mono[d] = p_hi - p_lo;

            let low_lvl = low[d][0].abs().max(low[d][1].abs());
            let k_l = if low_lvl > self.low_env[d] {
                self.attack
            } else {
                self.release
            };
            self.low_env[d] = flush_small(self.low_env[d] + k_l * (low_lvl - self.low_env[d]));

            let p_lvl = pres_mono[d].abs();
            let k_p = if p_lvl > self.pres_env[d] {
                self.attack
            } else {
                self.release
            };
            self.pres_env[d] = flush_small(self.pres_env[d] + k_p * (p_lvl - self.pres_env[d]));
        }

        // Duck only the subordinate deck, and only when BOTH decks have
        // simultaneous energy in that band (never duck solo low-end!).
        let sub = 1 - dominant.min(1);
        let dom = 1 - sub;
        let low_overlap = (self.low_env[dom].min(self.low_env[sub]) / 0.14).clamp(0.0, 1.0);
        // Up to -2.5 dB (linear ~0.75) on overlapping low band
        let target_low_sub = 1.0 - 0.25 * low_overlap;
        let pres_overlap = (self.pres_env[dom].min(self.pres_env[sub]) / 0.10).clamp(0.0, 1.0);
        // Up to -1.5 dB (linear ~0.84) on overlapping presence band
        let target_pres_sub = 1.0 - 0.16 * pres_overlap;

        let target_low = if sub == 0 {
            [target_low_sub, 1.0]
        } else {
            [1.0, target_low_sub]
        };
        let target_pres = if sub == 0 {
            [target_pres_sub, 1.0]
        } else {
            [1.0, target_pres_sub]
        };

        let mut out = decks;
        for d in 0..2 {
            self.low_gain[d] += self.smooth * (target_low[d] - self.low_gain[d]);
            self.pres_gain[d] += self.smooth * (target_pres[d] - self.pres_gain[d]);
            let lg_delta = self.low_gain[d] - 1.0; // <= 0
            let pg_delta = self.pres_gain[d] - 1.0; // <= 0
                                                    // Subtract only the ducked fraction of the low band and presence band.
            out[d][0] += low[d][0] * lg_delta + pres_mono[d] * pg_delta;
            out[d][1] += low[d][1] * lg_delta + pres_mono[d] * pg_delta;
        }
        (out[0], out[1])
    }

    /// Zero-latency soft-knee stereo-linked headroom glue across [0.80, 0.97]
    /// during active overlaps, smoothing dual-kick transient peaks before the
    /// master peak limiter engages.
    #[inline]
    pub(super) fn soft_knee_sum(sample: [f32; 2]) -> [f32; 2] {
        const KNEE: f32 = 0.80;
        const CEIL: f32 = 0.97;
        let pk = sample[0].abs().max(sample[1].abs());
        if pk <= KNEE {
            return sample;
        }
        let over = pk - KNEE;
        let span = CEIL - KNEE;
        let shaped = KNEE + span * (over / span).tanh();
        let scale = shaped / pk;
        [sample[0] * scale, sample[1] * scale]
    }
}
