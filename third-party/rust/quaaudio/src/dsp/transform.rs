//! Cleanroom Lapped Orthogonal Cosine Transforms:
//! 1. Exact Reversible Integer MDCT (`IntMDCT`) via 3-shear Givens lifting with deterministic
//!    Q24 integer polynomial trigonometry (100% bit-exact across x86_64, ARM64, and WASM).
//! 2. Full-bandwidth Floating-Point Adaptive MDCT / IMDCT (`Long`, `LongToShort`, `ShortEight`,
//!    `ShortToLong`) satisfying exact Time-Domain Aliasing Cancellation (TDAC).

use std::f64::consts::PI;
use std::sync::OnceLock;

use crate::format::{FRAME_SAMPLES, SHORT_BLOCKS_PER_FRAME, SHORT_SAMPLES};
use crate::simd::{
    float_dct4_core_simd, imdct_overlap_add_win_simd, int_dct4_stages_12_fwd_fast,
    int_dct4_stages_12_inv_fast, lift_butterfly_fwd_const, lift_butterfly_fwd_const_fast,
    lift_butterfly_inv_const, lift_butterfly_inv_const_fast, lift_fwd_scalar_noflip,
    lift_inv_scalar_noflip, lift_slice_fwd_flip, lift_slice_fwd_flip_fast, lift_slice_fwd_noflip,
    lift_slice_fwd_noflip_fast, lift_slice_inv_flip, lift_slice_inv_flip_fast,
    lift_slice_inv_noflip, lift_slice_inv_noflip_fast, mdct_window_fold_simd,
};

const LIFT_SHIFT: u32 = 24;
const LIFT_SCALE: i64 = 1 << LIFT_SHIFT;
const LIFT_HALF: i64 = 1 << (LIFT_SHIFT - 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WindowShape {
    Long = 0,
    LongToShort = 1,
    ShortEight = 2,
    ShortToLong = 3,
}

impl WindowShape {
    pub fn from_u8(v: u8) -> Self {
        match v & 3 {
            0 => Self::Long,
            1 => Self::LongToShort,
            2 => Self::ShortEight,
            _ => Self::ShortToLong,
        }
    }
}

/// Deterministic Givens 3-shear lifting parameters for an angle `theta`.
/// Factors `R(theta) = R(theta_reduced) * Flip` where `theta_reduced in [-pi/2, pi/2]`
/// so `|s1| <= 1` and `|s2| <= 1`.
#[derive(Clone, Copy, Debug)]
pub struct LiftingRotor {
    pub flip: bool,
    pub s1_q24: i64,
    pub s2_q24: i64,
}

impl LiftingRotor {
    /// Compute deterministic Q24 shear constants using pure Taylor series in integer-rounded i128
    /// (seeded strictly from fixed-point integer ratios so all targets yield identical Q24 ints).
    pub fn from_pi_ratio(numer: i64, denom: i64) -> Self {
        // Normalize numer / denom * pi into (-1, 1] * pi
        let two_d = 2 * denom;
        let mut rem = numer % two_d;
        if rem > denom {
            rem -= two_d;
        } else if rem <= -denom {
            rem += two_d;
        }
        // Quadrant reduction into [-denom/2, denom/2] * (pi / denom)
        let mut flip = false;
        if 2 * rem > denom {
            rem -= denom;
            flip = true;
        } else if 2 * rem < -denom {
            rem += denom;
            flip = true;
        }

        // Pure integer fixed-point Q48 evaluation of sin(x) and cos(x) for |x| <= pi/2
        // PI in Q48: round(pi * 2^48) = 884279719003555
        const PI_Q48: i128 = 884_279_719_003_555;
        const ONE_Q48: i128 = 1i128 << 48;
        let x_q48: i128 = (PI_Q48 * (rem as i128)) / (denom as i128);

        #[inline]
        fn mul_q48(a: i128, b: i128) -> i128 {
            (a * b + (1i128 << 47)) >> 48
        }

        let x2 = mul_q48(x_q48, x_q48);
        let x3 = mul_q48(x2, x_q48);
        let x4 = mul_q48(x2, x2);
        let x5 = mul_q48(x4, x_q48);
        let x6 = mul_q48(x4, x2);
        let x7 = mul_q48(x6, x_q48);
        let x8 = mul_q48(x4, x4);
        let x9 = mul_q48(x8, x_q48);
        let x10 = mul_q48(x8, x2);
        let x11 = mul_q48(x10, x_q48);

        let sin_q48 = x_q48 - x3 / 6 + x5 / 120 - x7 / 5040 + x9 / 362_880 - x11 / 39_916_800;
        let cos_q48 = ONE_Q48 - x2 / 2 + x4 / 24 - x6 / 720 + x8 / 40_320 - x10 / 3_628_800;

        // tan(x / 2) = sin(x) / (1 + cos(x)); s1 = (cos(x) - 1) / sin(x) = -sin(x) / (1 + cos(x))
        let denom_tan = ONE_Q48 + cos_q48;
        let s1_q48 = if denom_tan == 0 {
            0
        } else {
            -(sin_q48 << 48) / denom_tan
        };
        let s2_q48 = sin_q48;

        let s1_q24 = (((s1_q48 + (1i128 << 23)) >> 24) as i64).clamp(-LIFT_SCALE, LIFT_SCALE);
        let s2_q24 = (((s2_q48 + (1i128 << 23)) >> 24) as i64).clamp(-LIFT_SCALE, LIFT_SCALE);

        Self {
            flip,
            s1_q24,
            s2_q24,
        }
    }

    #[inline]
    pub fn forward(self, x: &mut i32, y: &mut i32) {
        let mut xi = *x as i64;
        let mut yi = *y as i64;
        if self.flip {
            xi = -xi;
            yi = -yi;
        }
        xi += (self.s1_q24 * yi + LIFT_HALF) >> LIFT_SHIFT;
        yi += (self.s2_q24 * xi + LIFT_HALF) >> LIFT_SHIFT;
        xi += (self.s1_q24 * yi + LIFT_HALF) >> LIFT_SHIFT;
        *x = xi as i32;
        *y = yi as i32;
    }

    #[inline]
    pub fn inverse(self, x: &mut i32, y: &mut i32) {
        let mut xi = *x as i64;
        let mut yi = *y as i64;
        xi -= (self.s1_q24 * yi + LIFT_HALF) >> LIFT_SHIFT;
        yi -= (self.s2_q24 * xi + LIFT_HALF) >> LIFT_SHIFT;
        xi -= (self.s1_q24 * yi + LIFT_HALF) >> LIFT_SHIFT;
        if self.flip {
            xi = -xi;
            yi = -yi;
        }
        *x = xi as i32;
        *y = yi as i32;
    }
}

/// Structure-of-Arrays SIMD-ready Q24 lifting tables for exact reversible IntDCT-IV.
struct IntDct4Tables {
    n: usize,
    m: usize,
    bitrev: Vec<usize>,
    pre_s1: Vec<i32>,
    pre_s2: Vec<i32>,
    post_s1: Vec<i32>,
    post_s2: Vec<i32>,
    tw_s1: Vec<i32>,
    tw_s2: Vec<i32>,
    bf_s1: i32,
    bf_s2: i32,
    win_s1: Vec<i32>,
    win_s2: Vec<i32>,
}

impl IntDct4Tables {
    fn new(n: usize) -> Self {
        assert!(n >= 4 && n.is_power_of_two() && n <= FRAME_SAMPLES);
        let m = n / 2;
        let bits = m.trailing_zeros();
        let bitrev = (0..m)
            .map(|i| i.reverse_bits() >> (usize::BITS - bits))
            .collect();

        // Pre-twiddle: phi_k = pi * (4*k + 1) / (8 * M) in (0, pi/2) -> flip always false
        let mut pre_s1 = Vec::with_capacity(m);
        let mut pre_s2 = Vec::with_capacity(m);
        for k in 0..m {
            let r = LiftingRotor::from_pi_ratio((4 * k + 1) as i64, (8 * m) as i64);
            debug_assert!(!r.flip);
            pre_s1.push(r.s1_q24 as i32);
            pre_s2.push(r.s2_q24 as i32);
        }

        // Post-twiddle: psi_r = pi * r / (2 * M) in [0, pi/2) -> flip always false
        let mut post_s1 = Vec::with_capacity(m);
        let mut post_s2 = Vec::with_capacity(m);
        for r_idx in 0..m {
            let r = LiftingRotor::from_pi_ratio(r_idx as i64, (2 * m) as i64);
            debug_assert!(!r.flip);
            post_s1.push(r.s1_q24 as i32);
            post_s2.push(r.s2_q24 as i32);
        }

        // Radix-2 FFT twiddles for pi * (2 * j) / (2 * half):
        // j in 0..=half/2 has flip == false; j in (half/2 + 1)..half has flip == true!
        let mut tw_s1 = Vec::with_capacity(m);
        let mut tw_s2 = Vec::with_capacity(m);
        let mut half = 1usize;
        while half < m {
            for j in 0..half {
                let r = LiftingRotor::from_pi_ratio((2 * j) as i64, (2 * half) as i64);
                debug_assert_eq!(r.flip, j > half / 2);
                tw_s1.push(r.s1_q24 as i32);
                tw_s2.push(r.s2_q24 as i32);
            }
            half *= 2;
        }

        // Unitary radix-2 butterfly: R(-pi/4) -> flip always false
        let bf = LiftingRotor::from_pi_ratio(-1, 4);
        debug_assert!(!bf.flip);

        // Sine window angle alpha_q = pi * (2*q + 1) / (4 * N) in (0, pi/4) -> flip always false
        let mut win_s1 = Vec::with_capacity(m);
        let mut win_s2 = Vec::with_capacity(m);
        for q in 0..m {
            let r = LiftingRotor::from_pi_ratio((2 * q + 1) as i64, (4 * n) as i64);
            debug_assert!(!r.flip);
            win_s1.push(r.s1_q24 as i32);
            win_s2.push(r.s2_q24 as i32);
        }

        Self {
            n,
            m,
            bitrev,
            pre_s1,
            pre_s2,
            post_s1,
            post_s2,
            tw_s1,
            tw_s2,
            bf_s1: bf.s1_q24 as i32,
            bf_s2: bf.s2_q24 as i32,
            win_s1,
            win_s2,
        }
    }

    /// Exact reversible integer DCT-IV of length `n` (zero heap allocation, SIMD Q24 lifting).
    fn forward_dct4(&self, buf: &mut [i32]) {
        debug_assert_eq!(buf.len(), self.n);
        let m = self.m;
        let mut re = [0i32; FRAME_SAMPLES / 2];
        let mut im = [0i32; FRAME_SAMPLES / 2];
        let re = &mut re[..m];
        let im = &mut im[..m];

        // 1. Pack (x[2k], -x[N - 1 - 2k]) while tracking peak magnitude for free!
        // When peak < 2^23 (all 8/16/24-bit audio), unitary transform guarantees all intermediate
        // lifting values stay strictly < 2^29, eliminating per-stage overflow checks.
        let mut mag_or = 0u32;
        for k in 0..m {
            let a = buf[2 * k];
            let b = buf[self.n - 1 - 2 * k].wrapping_neg();
            re[k] = a;
            im[k] = b;
            mag_or |= ((a ^ (a >> 31)) | (b ^ (b >> 31))) as u32;
        }
        let fast = mag_or < (1u32 << 23);
        if fast {
            lift_slice_fwd_noflip_fast(re, im, &self.pre_s1, &self.pre_s2);
        } else {
            lift_slice_fwd_noflip(re, im, &self.pre_s1, &self.pre_s2);
        }

        // 2. Bit-reversal permutation
        for i in 0..m {
            let j = self.bitrev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }

        // 3. Unitary Radix-2 FFT stages (+i * 2 * pi * j * k / M)
        let bf_s1 = self.bf_s1;
        let bf_s2 = self.bf_s2;

        // Stages half = 1 and half = 2 (fused SIMD when fast && m >= 16)
        if fast && m >= 16 && (m & 15) == 0 {
            int_dct4_stages_12_fwd_fast(re, im, bf_s1, bf_s2, self.tw_s1[2], self.tw_s2[2]);
        } else {
            for base in (0..m).step_by(2) {
                let (mut r0, mut r1) = (re[base], re[base + 1]);
                lift_fwd_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
                re[base] = r0;
                re[base + 1] = r1.wrapping_neg();

                let (mut m0, mut m1) = (im[base], im[base + 1]);
                lift_fwd_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
                im[base] = m0;
                im[base + 1] = m1.wrapping_neg();
            }

            if m >= 4 {
                let tw1_s1 = self.tw_s1[2];
                let tw1_s2 = self.tw_s2[2];
                for base in (0..m).step_by(4) {
                    let (mut u1, mut v1) = (re[base + 3], im[base + 3]);
                    lift_fwd_scalar_noflip(&mut u1, &mut v1, tw1_s1, tw1_s2);
                    re[base + 3] = u1;
                    im[base + 3] = v1;

                    for j in 0..2 {
                        let (mut r0, mut r1) = (re[base + j], re[base + j + 2]);
                        lift_fwd_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
                        re[base + j] = r0;
                        re[base + j + 2] = r1.wrapping_neg();

                        let (mut m0, mut m1) = (im[base + j], im[base + j + 2]);
                        lift_fwd_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
                        im[base + j] = m0;
                        im[base + j + 2] = m1.wrapping_neg();
                    }
                }
            }
        }

        // Stages half >= 4 (SIMD twiddles + SIMD butterflies!)
        let mut half = 4usize;
        let mut tw_base = 3usize; // 1 + 2
        while half < m {
            let step = half * 2;
            let split = half / 2 + 1; // 1..split has flip=false, split..half has flip=true
            let s1_noflip = &self.tw_s1[tw_base + 1..tw_base + split];
            let s2_noflip = &self.tw_s2[tw_base + 1..tw_base + split];
            let s1_flip = &self.tw_s1[tw_base + split..tw_base + half];
            let s2_flip = &self.tw_s2[tw_base + split..tw_base + half];

            for base in (0..m).step_by(step) {
                let (r_lo, r_hi) = re[base..base + step].split_at_mut(half);
                let (i_lo, i_hi) = im[base..base + step].split_at_mut(half);

                if fast {
                    lift_slice_fwd_noflip_fast(
                        &mut r_hi[1..split],
                        &mut i_hi[1..split],
                        s1_noflip,
                        s2_noflip,
                    );
                    lift_slice_fwd_flip_fast(
                        &mut r_hi[split..],
                        &mut i_hi[split..],
                        s1_flip,
                        s2_flip,
                    );
                    lift_butterfly_fwd_const_fast(r_lo, r_hi, bf_s1, bf_s2);
                    lift_butterfly_fwd_const_fast(i_lo, i_hi, bf_s1, bf_s2);
                } else {
                    lift_slice_fwd_noflip(
                        &mut r_hi[1..split],
                        &mut i_hi[1..split],
                        s1_noflip,
                        s2_noflip,
                    );
                    lift_slice_fwd_flip(&mut r_hi[split..], &mut i_hi[split..], s1_flip, s2_flip);
                    lift_butterfly_fwd_const(r_lo, r_hi, bf_s1, bf_s2);
                    lift_butterfly_fwd_const(i_lo, i_hi, bf_s1, bf_s2);
                }
            }
            tw_base += half;
            half = step;
        }

        // 4. SIMD post-rotation and unpack
        if fast {
            lift_slice_fwd_noflip_fast(re, im, &self.post_s1, &self.post_s2);
        } else {
            lift_slice_fwd_noflip(re, im, &self.post_s1, &self.post_s2);
        }
        for r in 0..m {
            buf[2 * r] = re[r];
            buf[self.n - 1 - 2 * r] = im[r];
        }
    }

    /// Exact integer inverse of `forward_dct4` (zero heap allocation, SIMD Q24 lifting).
    fn inverse_dct4(&self, buf: &mut [i32]) {
        debug_assert_eq!(buf.len(), self.n);
        let m = self.m;
        let mut re = [0i32; FRAME_SAMPLES / 2];
        let mut im = [0i32; FRAME_SAMPLES / 2];
        let re = &mut re[..m];
        let im = &mut im[..m];

        // Reverse step 4 (track peak magnitude for free!)
        let mut mag_or = 0u32;
        for r in 0..m {
            let a = buf[2 * r];
            let b = buf[self.n - 1 - 2 * r];
            re[r] = a;
            im[r] = b;
            mag_or |= ((a ^ (a >> 31)) | (b ^ (b >> 31))) as u32;
        }
        let fast = mag_or < (1u32 << 23);
        if fast {
            lift_slice_inv_noflip_fast(re, im, &self.post_s1, &self.post_s2);
        } else {
            lift_slice_inv_noflip(re, im, &self.post_s1, &self.post_s2);
        }

        // Reverse step 3: stages from half = m/2 down to 4 (SIMD)
        let bf_s1 = self.bf_s1;
        let bf_s2 = self.bf_s2;
        let mut half = m / 2;
        let mut tw_base = self.tw_s1.len();
        while half >= 4 {
            tw_base -= half;
            let step = half * 2;
            let split = half / 2 + 1;
            let s1_noflip = &self.tw_s1[tw_base + 1..tw_base + split];
            let s2_noflip = &self.tw_s2[tw_base + 1..tw_base + split];
            let s1_flip = &self.tw_s1[tw_base + split..tw_base + half];
            let s2_flip = &self.tw_s2[tw_base + split..tw_base + half];

            for base in (0..m).step_by(step) {
                let (r_lo, r_hi) = re[base..base + step].split_at_mut(half);
                let (i_lo, i_hi) = im[base..base + step].split_at_mut(half);

                if fast {
                    lift_butterfly_inv_const_fast(i_lo, i_hi, bf_s1, bf_s2);
                    lift_butterfly_inv_const_fast(r_lo, r_hi, bf_s1, bf_s2);
                    lift_slice_inv_noflip_fast(
                        &mut r_hi[1..split],
                        &mut i_hi[1..split],
                        s1_noflip,
                        s2_noflip,
                    );
                    lift_slice_inv_flip_fast(
                        &mut r_hi[split..],
                        &mut i_hi[split..],
                        s1_flip,
                        s2_flip,
                    );
                } else {
                    lift_butterfly_inv_const(i_lo, i_hi, bf_s1, bf_s2);
                    lift_butterfly_inv_const(r_lo, r_hi, bf_s1, bf_s2);
                    lift_slice_inv_noflip(
                        &mut r_hi[1..split],
                        &mut i_hi[1..split],
                        s1_noflip,
                        s2_noflip,
                    );
                    lift_slice_inv_flip(&mut r_hi[split..], &mut i_hi[split..], s1_flip, s2_flip);
                }
            }
            half /= 2;
        }

        // Reverse stages half = 2 and half = 1 (fused SIMD when fast && m >= 16)
        if fast && m >= 16 && (m & 15) == 0 {
            int_dct4_stages_12_inv_fast(re, im, bf_s1, bf_s2, self.tw_s1[2], self.tw_s2[2]);
        } else {
            if m >= 4 {
                let tw1_s1 = self.tw_s1[2];
                let tw1_s2 = self.tw_s2[2];
                for base in (0..m).step_by(4) {
                    for j in 0..2 {
                        let (mut m0, mut m1) = (im[base + j], im[base + j + 2].wrapping_neg());
                        lift_inv_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
                        im[base + j] = m0;
                        im[base + j + 2] = m1;

                        let (mut r0, mut r1) = (re[base + j], re[base + j + 2].wrapping_neg());
                        lift_inv_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
                        re[base + j] = r0;
                        re[base + j + 2] = r1;
                    }
                    let (mut u1, mut v1) = (re[base + 3], im[base + 3]);
                    lift_inv_scalar_noflip(&mut u1, &mut v1, tw1_s1, tw1_s2);
                    re[base + 3] = u1;
                    im[base + 3] = v1;
                }
            }

            for base in (0..m).step_by(2) {
                let (mut m0, mut m1) = (im[base], im[base + 1].wrapping_neg());
                lift_inv_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
                im[base] = m0;
                im[base + 1] = m1;

                let (mut r0, mut r1) = (re[base], re[base + 1].wrapping_neg());
                lift_inv_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
                re[base] = r0;
                re[base + 1] = r1;
            }
        }

        // Reverse step 2: bit-reversal is an involution
        for i in 0..m {
            let j = self.bitrev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }

        // Reverse step 1
        if fast {
            lift_slice_inv_noflip_fast(re, im, &self.pre_s1, &self.pre_s2);
        } else {
            lift_slice_inv_noflip(re, im, &self.pre_s1, &self.pre_s2);
        }
        for k in 0..m {
            buf[2 * k] = re[k];
            buf[self.n - 1 - 2 * k] = im[k].wrapping_neg();
        }
    }
}

fn int_tables_long() -> &'static IntDct4Tables {
    static LONG: OnceLock<IntDct4Tables> = OnceLock::new();
    LONG.get_or_init(|| IntDct4Tables::new(FRAME_SAMPLES))
}

fn int_tables_short() -> &'static IntDct4Tables {
    static SHORT: OnceLock<IntDct4Tables> = OnceLock::new();
    SHORT.get_or_init(|| IntDct4Tables::new(SHORT_SAMPLES))
}

/// Forward exact reversible Lapped IntMDCT over a cluster of `k * FRAME_SAMPLES` samples.
/// Zero heap allocations (in-place rolling half-block shift + SIMD Q24 Givens lifting).
pub fn int_mdct_cluster_forward(samples: &mut [i32], short_flags: &[bool]) {
    let n = FRAME_SAMPLES;
    let half = n / 2;
    let num_frames = samples.len() / n;
    debug_assert_eq!(samples.len(), num_frames * n);
    debug_assert_eq!(short_flags.len(), num_frames);
    if num_frames == 0 {
        return;
    }

    let tbl_long = int_tables_long();
    let tbl_short = int_tables_short();

    // 1 + 2. Fused intra-block Princen-Bradley Givens folding & lapped ring shift with O(1) stack memory
    let mut first_top = [0i32; FRAME_SAMPLES / 2];
    let mut cur_top = [0i32; FRAME_SAMPLES / 2];
    let mut cur_bot = [0i32; FRAME_SAMPLES / 2];

    for m in 0..num_frames {
        let base = m * n;
        let mut mag_or = 0u32;
        for q in 0..half {
            let a = samples[base + q];
            let b = samples[base + n - 1 - q].wrapping_neg();
            cur_top[q] = a;
            cur_bot[q] = b;
            mag_or |= ((a ^ (a >> 31)) | (b ^ (b >> 31))) as u32;
        }
        if mag_or < (1u32 << 28) {
            lift_slice_fwd_noflip_fast(
                &mut cur_top,
                &mut cur_bot,
                &tbl_long.win_s1,
                &tbl_long.win_s2,
            );
        } else {
            lift_slice_fwd_noflip(
                &mut cur_top,
                &mut cur_bot,
                &tbl_long.win_s1,
                &tbl_long.win_s2,
            );
        }

        // Write bots[m] into samples[m*n + half .. m*n + n]
        samples[base + half..base + n].copy_from_slice(&cur_bot);

        if m == 0 {
            first_top = cur_top;
        } else {
            let prev_base = (m - 1) * n;
            for q in 0..half {
                samples[prev_base + half - 1 - q] = cur_top[q].wrapping_neg();
            }
        }
    }
    // Close the ring cleanly with first_top -> last frame's first half
    let last_base = (num_frames - 1) * n;
    for q in 0..half {
        samples[last_base + half - 1 - q] = first_top[q].wrapping_neg();
    }

    // 3. Transform each folded frame with Long (1024) or 8xShort (128) reversible IntDCT-IV
    for m in 0..num_frames {
        let frame = &mut samples[m * n..(m + 1) * n];
        if short_flags[m] {
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                tbl_short.forward_dct4(&mut frame[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES]);
            }
        } else {
            tbl_long.forward_dct4(frame);
        }
    }
}

/// Exact bit-for-bit inverse of `int_mdct_cluster_forward` (zero heap allocations).
pub fn int_mdct_cluster_inverse(coeffs: &mut [i32], short_flags: &[bool]) {
    let n = FRAME_SAMPLES;
    let half = n / 2;
    let num_frames = coeffs.len() / n;
    debug_assert_eq!(coeffs.len(), num_frames * n);
    debug_assert_eq!(short_flags.len(), num_frames);
    if num_frames == 0 {
        return;
    }

    let tbl_long = int_tables_long();
    let tbl_short = int_tables_short();

    // 1. Inverse IntDCT-IV per frame
    for m in 0..num_frames {
        let frame = &mut coeffs[m * n..(m + 1) * n];
        if short_flags[m] {
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                tbl_short.inverse_dct4(&mut frame[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES]);
            }
        } else {
            tbl_long.inverse_dct4(frame);
        }
    }

    // 2 + 3. Fused inverse lapped shift & inverse Givens window folding in O(1) stack memory.
    // Note: tops[0] comes from last frame's first half; tops[m] (m >= 1) comes from frame m-1's first half.
    // Reading backward from m = num_frames - 1 down to 0 never overwrites an unread frame's first half
    // except frame 0's needed tops[0] from last frame — so we capture tops[0] first!
    let mut top0 = [0i32; FRAME_SAMPLES / 2];
    let last_base = (num_frames - 1) * n;
    for q in 0..half {
        top0[q] = coeffs[last_base + half - 1 - q].wrapping_neg();
    }

    let mut cur_top = [0i32; FRAME_SAMPLES / 2];
    let mut cur_bot = [0i32; FRAME_SAMPLES / 2];

    for m in (0..num_frames).rev() {
        let base = m * n;
        let mut mag_or = 0u32;
        if m == 0 {
            for q in 0..half {
                let a = top0[q];
                let b = coeffs[base + half + q];
                cur_top[q] = a;
                cur_bot[q] = b;
                mag_or |= ((a ^ (a >> 31)) | (b ^ (b >> 31))) as u32;
            }
        } else {
            let prev_base = (m - 1) * n;
            for q in 0..half {
                let a = coeffs[prev_base + half - 1 - q].wrapping_neg();
                let b = coeffs[base + half + q];
                cur_top[q] = a;
                cur_bot[q] = b;
                mag_or |= ((a ^ (a >> 31)) | (b ^ (b >> 31))) as u32;
            }
        }
        if mag_or < (1u32 << 28) {
            lift_slice_inv_noflip_fast(
                &mut cur_top,
                &mut cur_bot,
                &tbl_long.win_s1,
                &tbl_long.win_s2,
            );
        } else {
            lift_slice_inv_noflip(
                &mut cur_top,
                &mut cur_bot,
                &tbl_long.win_s1,
                &tbl_long.win_s2,
            );
        }
        coeffs[base..base + half].copy_from_slice(&cur_top);
        for q in 0..half {
            coeffs[base + n - 1 - q] = cur_bot[q].wrapping_neg();
        }
    }
}

// ============================================================================
// Floating-Point Adaptive MDCT / IMDCT (for Perceptual Spatial VBR Mode)
// ============================================================================

struct FloatDct4Tables {
    n: usize,
    m: usize,
    bitrev: Vec<usize>,
    pre_cos: Vec<f32>,
    pre_sin: Vec<f32>,
    post_cos: Vec<f32>,
    post_sin: Vec<f32>,
    fft_cos: Vec<f32>,
    fft_sin: Vec<f32>,
}

impl FloatDct4Tables {
    fn new(n: usize) -> Self {
        let m = n / 2;
        let bits = m.trailing_zeros();
        let bitrev = (0..m)
            .map(|i| i.reverse_bits() >> (usize::BITS - bits))
            .collect();

        let norm = (1.0 / (m as f64).sqrt()) as f32;

        let mut pre_cos = Vec::with_capacity(m);
        let mut pre_sin = Vec::with_capacity(m);
        for k in 0..m {
            let phi = PI * (k as f64 + 0.25) / (2.0 * m as f64);
            pre_cos.push(phi.cos() as f32);
            pre_sin.push(phi.sin() as f32);
        }

        // Fold normalization factor `1/sqrt(M)` directly into post_cos / post_sin!
        let mut post_cos = Vec::with_capacity(m);
        let mut post_sin = Vec::with_capacity(m);
        for r in 0..m {
            let psi = PI * (r as f64) / (2.0 * m as f64);
            post_cos.push((psi.cos() as f32) * norm);
            post_sin.push((psi.sin() as f32) * norm);
        }

        let mut fft_cos = Vec::with_capacity(m);
        let mut fft_sin = Vec::with_capacity(m);
        let mut half = 1usize;
        while half < m {
            for j in 0..half {
                let theta = PI * (j as f64) / (half as f64);
                fft_cos.push(theta.cos() as f32);
                fft_sin.push(theta.sin() as f32);
            }
            half *= 2;
        }

        Self {
            n,
            m,
            bitrev,
            pre_cos,
            pre_sin,
            post_cos,
            post_sin,
            fft_cos,
            fft_sin,
        }
    }

    /// Orthonormal self-inverse DCT-IV (`DCT4(DCT4(x)) == x`), zero heap allocation & SIMD FFT.
    fn dct4(&self, buf: &mut [f32]) {
        debug_assert_eq!(buf.len(), self.n);
        let m = self.m;
        let mut re = [0.0f32; FRAME_SAMPLES / 2];
        let mut im = [0.0f32; FRAME_SAMPLES / 2];
        let re = &mut re[..m];
        let im = &mut im[..m];

        // 1. Pre-rotation fused with bit-reversal scatter!
        for k in 0..m {
            let a = buf[2 * k];
            let b = -buf[self.n - 1 - 2 * k];
            let c = self.pre_cos[k];
            let s = self.pre_sin[k];
            let dst = self.bitrev[k];
            re[dst] = a * c - b * s;
            im[dst] = a * s + b * c;
        }

        // 2..5. Single-dispatch SIMD Radix-4 + Radix-2 butterflies + contiguous Post-rotation unpack
        float_dct4_core_simd(
            re,
            im,
            &self.fft_cos,
            &self.fft_sin,
            &self.post_cos,
            &self.post_sin,
            buf,
        );
    }
}

struct FloatMdctWindows {
    long: Vec<f32>,
    short: Vec<f32>,
    long_to_short: Vec<f32>,
    short_to_long: Vec<f32>,
    dct_long: FloatDct4Tables,
    dct_short: FloatDct4Tables,
}

impl FloatMdctWindows {
    fn new() -> Self {
        let n = FRAME_SAMPLES;
        let ns = SHORT_SAMPLES;

        // Smooth Princen-Bradley sine-squared window: sin(pi/2 * sin^2(pi*(i+0.5)/(2*L)))
        let pb_slope = |len: usize| -> Vec<f32> {
            (0..2 * len)
                .map(|i| {
                    let t = PI * (i as f64 + 0.5) / (2.0 * len as f64);
                    let s = t.sin();
                    (0.5 * PI * s * s).sin() as f32
                })
                .collect()
        };

        let long = pb_slope(n);
        let short = pb_slope(ns);

        let short_offset = n / 2 - ns / 2; // 448
        let mut long_to_short = vec![0.0f32; 2 * n];
        long_to_short[0..n].copy_from_slice(&long[0..n]);
        for v in &mut long_to_short[n..n + short_offset] {
            *v = 1.0;
        }
        long_to_short[n + short_offset..n + short_offset + ns].copy_from_slice(&short[ns..2 * ns]);

        let mut short_to_long = vec![0.0f32; 2 * n];
        short_to_long[short_offset..short_offset + ns].copy_from_slice(&short[0..ns]);
        for v in &mut short_to_long[short_offset + ns..n] {
            *v = 1.0;
        }
        short_to_long[n..2 * n].copy_from_slice(&long[n..2 * n]);

        Self {
            long,
            short,
            long_to_short,
            short_to_long,
            dct_long: FloatDct4Tables::new(n),
            dct_short: FloatDct4Tables::new(ns),
        }
    }
}

fn float_mdct_ctx() -> &'static FloatMdctWindows {
    static CTX: OnceLock<FloatMdctWindows> = OnceLock::new();
    CTX.get_or_init(FloatMdctWindows::new)
}

fn mdct_single(windowed_slice: &[f32], win: &[f32], dct: &FloatDct4Tables, out: &mut [f32]) {
    mdct_window_fold_simd(windowed_slice, win, out);
    dct.dct4(out);
}

fn imdct_overlap_add_single(
    spec: &[f32],
    win: &[f32],
    dct: &FloatDct4Tables,
    ola_slice: &mut [f32],
) {
    let n = dct.n;
    let mut f = [0.0f32; FRAME_SAMPLES];
    let f = &mut f[..n];
    f.copy_from_slice(spec);
    dct.dct4(f);
    imdct_overlap_add_win_simd(f, win, ola_slice);
}

/// Forward floating-point MDCT for a 2048-sample frame (`pcm_2048`) producing 1024 coefficients.
/// In `ShortEight` mode, outputs 8 contiguous 128-bin short spectra (`out_1024[sb*128..(sb+1)*128]`).
pub fn float_mdct_frame(pcm_2048: &[f32], shape: WindowShape, out_1024: &mut [f32]) {
    debug_assert_eq!(pcm_2048.len(), 2 * FRAME_SAMPLES);
    debug_assert_eq!(out_1024.len(), FRAME_SAMPLES);
    let ctx = float_mdct_ctx();
    match shape {
        WindowShape::Long => mdct_single(pcm_2048, &ctx.long, &ctx.dct_long, out_1024),
        WindowShape::LongToShort => {
            mdct_single(pcm_2048, &ctx.long_to_short, &ctx.dct_long, out_1024)
        }
        WindowShape::ShortToLong => {
            mdct_single(pcm_2048, &ctx.short_to_long, &ctx.dct_long, out_1024)
        }
        WindowShape::ShortEight => {
            let offset = FRAME_SAMPLES / 2 - SHORT_SAMPLES / 2; // 448
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                let start = offset + sb * SHORT_SAMPLES;
                mdct_single(
                    &pcm_2048[start..start + 2 * SHORT_SAMPLES],
                    &ctx.short,
                    &ctx.dct_short,
                    &mut out_1024[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES],
                );
            }
        }
    }
}

/// Inverse floating-point IMDCT + overlap-add into a 2048-sample accumulator slice.
pub fn float_imdct_overlap_add(spec_1024: &[f32], shape: WindowShape, ola_2048: &mut [f32]) {
    debug_assert_eq!(spec_1024.len(), FRAME_SAMPLES);
    debug_assert_eq!(ola_2048.len(), 2 * FRAME_SAMPLES);
    let ctx = float_mdct_ctx();
    match shape {
        WindowShape::Long => {
            imdct_overlap_add_single(spec_1024, &ctx.long, &ctx.dct_long, ola_2048)
        }
        WindowShape::LongToShort => {
            imdct_overlap_add_single(spec_1024, &ctx.long_to_short, &ctx.dct_long, ola_2048)
        }
        WindowShape::ShortToLong => {
            imdct_overlap_add_single(spec_1024, &ctx.short_to_long, &ctx.dct_long, ola_2048)
        }
        WindowShape::ShortEight => {
            let offset = FRAME_SAMPLES / 2 - SHORT_SAMPLES / 2;
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                let start = offset + sb * SHORT_SAMPLES;
                imdct_overlap_add_single(
                    &spec_1024[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES],
                    &ctx.short,
                    &ctx.dct_short,
                    &mut ola_2048[start..start + 2 * SHORT_SAMPLES],
                );
            }
        }
    }
}
