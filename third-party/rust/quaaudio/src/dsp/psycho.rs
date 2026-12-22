//! Cleanroom Analytical Bark/ERB Critical-Band Psychoacoustic Model & Transient Detector.
//! Covers full Nyquist bandwidth (0 Hz to fs/2) with explicit high-frequency air preservation.

use std::sync::OnceLock;

use crate::dsp::transform::WindowShape;
use crate::format::{FRAME_SAMPLES, SHORT_SAMPLES};

/// Number of perceptual critical bands for Long (1024-bin) frames.
pub const NUM_BANDS: usize = 32;
/// Number of perceptual bands per Short (128-bin) sub-block.
pub const NUM_SHORT_BANDS: usize = 16;

/// Partition 1024 MDCT bins into 32 perceptual Bark/ERB-spaced bands spanning `0..1024` (full Nyquist).
/// Fine 4..8-bin resolution at low/mid frequencies, smooth logarithmic widening in HF up to bin 1024.
pub const LONG_BAND_EDGES: [usize; NUM_BANDS + 1] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 88, 104, 122, 144, 168, 196, 228, 264, 304,
    348, 396, 448, 504, 568, 640, 720, 808, 908, 966, 1024,
];

/// Partition 128 short-block MDCT bins into 16 perceptual bands spanning `0..128`.
pub const SHORT_BAND_EDGES: [usize; NUM_SHORT_BANDS + 1] = [
    0, 2, 4, 6, 8, 12, 16, 22, 28, 36, 46, 58, 72, 88, 106, 117, 128,
];

/// Analytical Zwicker/Traunmüller critical band rate `z(f)` in Bark.
#[inline]
pub fn freq_to_bark(freq_hz: f32) -> f32 {
    let f = freq_hz.max(20.0);
    (26.81 * f / (1960.0 + f) - 0.53).clamp(0.0, 26.5)
}

/// Analytical Terhardt (1979) Absolute Threshold of Hearing (dB), modified with QuaAudio's
/// High-Frequency Air Preservation clamp above 10 kHz so crisp overtones, sibilants, and
/// cymbal shimmer are never prematurely discarded like MP3's sfb21 cutoff.
#[inline]
pub fn perceptual_hearing_weight_db(freq_hz: f32) -> f32 {
    let fk = (freq_hz.max(30.0) * 0.001).min(24.0);
    let terhardt =
        3.64 * fk.powf(-0.8) - 6.5 * (-0.6 * (fk - 3.3).powi(2)).exp() + 1e-3 * fk.powi(4);
    if fk <= 18.5 {
        terhardt.clamp(-6.0, 14.0)
    } else {
        terhardt.clamp(-6.0, 26.0)
    }
}

/// Detect sharp temporal attacks inside the lookahead half (`[1024..2048]`) of a 2048-sample window.
/// High-pass filters adjacent sample differences so drum hits, consonant plosives, and UI clicks
/// trigger short blocks to prevent pre-echo.
pub fn detect_transient_in_lookahead(pcm_2048: &[f32]) -> bool {
    let lookahead = &pcm_2048[FRAME_SAMPLES - SHORT_SAMPLES..2 * FRAME_SAMPLES];
    let sub_len = SHORT_SAMPLES;
    let num_subs = lookahead.len() / sub_len; // 9 sub-segments of 128 samples

    let mut energies = [0.0f32; 9];
    for (s, slot) in energies.iter_mut().enumerate().take(num_subs) {
        let seg = &lookahead[s * sub_len..(s + 1) * sub_len];
        *slot = hp_diff_energy(seg);
    }

    let mut running_avg = energies[0];
    for &e in &energies[1..num_subs] {
        if e > 15.0 * running_avg && e > 4e-4 * (sub_len as f32) {
            return true;
        }
        running_avg = 0.65 * running_avg + 0.35 * e;
    }
    false
}

#[inline]
fn hp_diff_energy(seg: &[f32]) -> f32 {
    let n = seg.len();
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let coef = vdupq_n_f32(0.92);
            let mut acc = vdupq_n_f32(0.0);
            let mut i = 1;
            let p = seg.as_ptr();
            while i + 4 <= n {
                let cur = vld1q_f32(p.add(i));
                let prev = vld1q_f32(p.add(i - 1));
                let diff = vfmsq_f32(cur, prev, coef);
                acc = vfmaq_f32(acc, diff, diff);
                i += 4;
            }
            let mut hp = 1e-9f32 + vaddvq_f32(acc);
            while i < n {
                let d = seg[i] - 0.92 * seg[i - 1];
                hp += d * d;
                i += 1;
            }
            return hp;
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 9 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { hp_diff_energy_avx2(seg) };
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let coef = f32x4_splat(0.92);
            let mut acc = f32x4_splat(0.0);
            let mut i = 1;
            let p = seg.as_ptr();
            while i + 4 <= n {
                let cur = v128_load(p.add(i) as *const v128);
                let prev = v128_load(p.add(i - 1) as *const v128);
                let diff = f32x4_sub(cur, f32x4_mul(prev, coef));
                acc = f32x4_add(acc, f32x4_mul(diff, diff));
                i += 4;
            }
            let mut hp = 1e-9f32
                + f32x4_extract_lane::<0>(acc)
                + f32x4_extract_lane::<1>(acc)
                + f32x4_extract_lane::<2>(acc)
                + f32x4_extract_lane::<3>(acc);
            while i < n {
                let d = seg[i] - 0.92 * seg[i - 1];
                hp += d * d;
                i += 1;
            }
            return hp;
        }
    }
    #[allow(unreachable_code)]
    {
        let mut hp_energy = 1e-9f32;
        for i in 1..n {
            let diff = seg[i] - 0.92 * seg[i - 1];
            hp_energy += diff * diff;
        }
        hp_energy
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hp_diff_energy_avx2(seg: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = seg.len();
    let coef = _mm256_set1_ps(0.92);
    let mut acc = _mm256_setzero_ps();
    let mut i = 1;
    let p = seg.as_ptr();
    while i + 8 <= n {
        let cur = _mm256_loadu_ps(p.add(i));
        let prev = _mm256_loadu_ps(p.add(i - 1));
        let diff = _mm256_fnmadd_ps(prev, coef, cur);
        acc = _mm256_fmadd_ps(diff, diff, acc);
        i += 8;
    }
    let lo = _mm256_castps256_ps128(acc);
    let hi = _mm256_extractf128_ps(acc, 1);
    let s4 = _mm_add_ps(lo, hi);
    let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
    let mut hp = 1e-9f32 + _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)));
    while i < n {
        let d = seg[i] - 0.92 * seg[i - 1];
        hp += d * d;
        i += 1;
    }
    hp
}

/// Plan TDAC-valid `WindowShape` sequence across all frames of a cluster/track.
pub fn plan_window_shapes(frame_count: usize, wants_short: &[bool]) -> Vec<WindowShape> {
    let mut shapes = vec![WindowShape::Long; frame_count];
    let mut in_short = false;
    for i in 0..frame_count {
        let next_short = if i + 1 < frame_count {
            wants_short[i + 1]
        } else {
            false
        };
        let curr_short = wants_short[i];

        if !in_short {
            if curr_short {
                shapes[i] = WindowShape::ShortEight;
                in_short = true;
            } else if next_short {
                shapes[i] = WindowShape::LongToShort;
                in_short = true;
            } else {
                shapes[i] = WindowShape::Long;
            }
        } else if curr_short || next_short {
            shapes[i] = WindowShape::ShortEight;
            in_short = true;
        } else {
            shapes[i] = WindowShape::ShortToLong;
            in_short = false;
        }
    }
    shapes
}

/// Quantize band RMS energy into 0.5 dB logarithmic integer steps (`u8` in `0..=255`).
/// `0` denotes complete silence (`rms < 1e-6`).
#[inline]
pub fn quantize_band_rms(rms: f32) -> u8 {
    if rms <= 1e-6 {
        return 0;
    }
    let db = 20.0 * rms.log10();
    let q = ((db + 110.0) * 2.0).round() as i32;
    q.clamp(1, 255) as u8
}

fn dequant_rms_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for q in 1..256 {
            let db = (q as f32) * 0.5 - 110.0;
            t[q] = 10.0f32.powf(db * 0.05);
        }
        t
    })
}

#[inline]
pub fn dequantize_band_rms(q: u8) -> f32 {
    dequant_rms_lut()[q as usize]
}

/// Fast branchless IEEE-754 natural logarithm for strictly positive finite `x >= 1e-14`
/// (accuracy < 3e-6 across entire float range, vectorization-friendly).
#[inline(always)]
fn fast_ln_pos_f32(x: f32) -> f32 {
    let bits = x.to_bits();
    let exp = ((bits >> 23) as i32) - 127;
    let m = f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000);
    let t = (m - 1.0) / (m + 1.0);
    let t2 = t * t;
    // ln(m) = 2*t*(1 + t^2/3 + t^4/5 + t^6/7)
    let poly = 1.0 + t2 * ((1.0 / 3.0) + t2 * ((1.0 / 5.0) + t2 * (1.0 / 7.0)));
    (exp as f32) * std::f32::consts::LN_2 + 2.0 * t * poly
}

/// Compute band tonality `0..=7` from spectral crest & geometric/arithmetic flatness.
pub fn compute_band_tonality(bins: &[f32]) -> u8 {
    if bins.is_empty() {
        return 0;
    }
    let n = bins.len() as f32;
    let mut sum_sq: f32;
    let mut log_sum: f32;
    let mut peak_sq: f32;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let eps = vdupq_n_f32(1e-14);
            let one = vdupq_n_f32(1.0);
            let two = vdupq_n_f32(2.0);
            let ln2 = vdupq_n_f32(std::f32::consts::LN_2);
            let c3 = vdupq_n_f32(1.0 / 3.0);
            let c5 = vdupq_n_f32(1.0 / 5.0);
            let c7 = vdupq_n_f32(1.0 / 7.0);
            let mant_mask = vdupq_n_u32(0x007F_FFFF);
            let exp_one = vdupq_n_u32(0x3F80_0000);
            let exp_bias = vdupq_n_s32(127);

            let mut vsum = vdupq_n_f32(0.0);
            let mut vlog = vdupq_n_f32(0.0);
            let mut vpeak = vdupq_n_f32(0.0);
            let mut i = 0;
            let len = bins.len();
            let ptr = bins.as_ptr();
            while i + 4 <= len {
                let v = vld1q_f32(ptr.add(i));
                let e = vfmaq_f32(eps, v, v);
                vsum = vaddq_f32(vsum, e);
                vpeak = vmaxq_f32(vpeak, e);

                let bits = vreinterpretq_u32_f32(e);
                let exp_i = vsubq_s32(vreinterpretq_s32_u32(vshrq_n_u32::<23>(bits)), exp_bias);
                let m = vreinterpretq_f32_u32(vorrq_u32(vandq_u32(bits, mant_mask), exp_one));
                let t = vdivq_f32(vsubq_f32(m, one), vaddq_f32(m, one));
                let t2 = vmulq_f32(t, t);
                let p = vfmaq_f32(one, t2, vfmaq_f32(c3, t2, vfmaq_f32(c5, t2, c7)));
                let lnv = vfmaq_f32(vmulq_f32(vcvtq_f32_s32(exp_i), ln2), vmulq_f32(two, t), p);
                vlog = vaddq_f32(vlog, lnv);
                i += 4;
            }
            sum_sq = vaddvq_f32(vsum);
            log_sum = vaddvq_f32(vlog);
            peak_sq = vmaxvq_f32(vpeak);
            while i < len {
                let v = bins[i];
                let e = v * v + 1e-14;
                sum_sq += e;
                log_sum += fast_ln_pos_f32(e);
                if e > peak_sq {
                    peak_sq = e;
                }
                i += 1;
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if bins.len() >= 8
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("fma")
        {
            let (s, l, p) = unsafe { band_tonality_stats_avx2(bins) };
            sum_sq = s;
            log_sum = l;
            peak_sq = p;
        } else {
            sum_sq = 0.0f32;
            log_sum = 0.0f32;
            peak_sq = 0.0f32;
            for &v in bins {
                let e = v * v + 1e-14;
                sum_sq += e;
                log_sum += fast_ln_pos_f32(e);
                if e > peak_sq {
                    peak_sq = e;
                }
            }
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let eps = f32x4_splat(1e-14);
            let one = f32x4_splat(1.0);
            let two = f32x4_splat(2.0);
            let ln2 = f32x4_splat(std::f32::consts::LN_2);
            let c3 = f32x4_splat(1.0 / 3.0);
            let c5 = f32x4_splat(1.0 / 5.0);
            let c7 = f32x4_splat(1.0 / 7.0);
            let mant_mask = u32x4_splat(0x007F_FFFF);
            let exp_one = u32x4_splat(0x3F80_0000);
            let exp_bias = i32x4_splat(127);

            let mut vsum = f32x4_splat(0.0);
            let mut vlog = f32x4_splat(0.0);
            let mut vpeak = f32x4_splat(0.0);
            let mut i = 0;
            let len = bins.len();
            let ptr = bins.as_ptr();
            while i + 4 <= len {
                let v = v128_load(ptr.add(i) as *const v128);
                let e = f32x4_add(f32x4_mul(v, v), eps);
                vsum = f32x4_add(vsum, e);
                vpeak = f32x4_pmax(vpeak, e);

                let exp_i = i32x4_sub(u32x4_shr(e, 23), exp_bias);
                let m = v128_or(v128_and(e, mant_mask), exp_one);
                let t = f32x4_div(f32x4_sub(m, one), f32x4_add(m, one));
                let t2 = f32x4_mul(t, t);
                let p = f32x4_add(
                    one,
                    f32x4_mul(
                        t2,
                        f32x4_add(c3, f32x4_mul(t2, f32x4_add(c5, f32x4_mul(t2, c7)))),
                    ),
                );
                let lnv = f32x4_add(
                    f32x4_mul(f32x4_convert_i32x4(exp_i), ln2),
                    f32x4_mul(f32x4_mul(two, t), p),
                );
                vlog = f32x4_add(vlog, lnv);
                i += 4;
            }
            sum_sq = f32x4_extract_lane::<0>(vsum)
                + f32x4_extract_lane::<1>(vsum)
                + f32x4_extract_lane::<2>(vsum)
                + f32x4_extract_lane::<3>(vsum);
            log_sum = f32x4_extract_lane::<0>(vlog)
                + f32x4_extract_lane::<1>(vlog)
                + f32x4_extract_lane::<2>(vlog)
                + f32x4_extract_lane::<3>(vlog);
            peak_sq = f32x4_extract_lane::<0>(vpeak)
                .max(f32x4_extract_lane::<1>(vpeak))
                .max(f32x4_extract_lane::<2>(vpeak))
                .max(f32x4_extract_lane::<3>(vpeak));
            while i < len {
                let v = bins[i];
                let e = v * v + 1e-14;
                sum_sq += e;
                log_sum += fast_ln_pos_f32(e);
                if e > peak_sq {
                    peak_sq = e;
                }
                i += 1;
            }
        }
    }

    #[cfg(not(any(
        target_arch = "aarch64",
        target_arch = "x86_64",
        all(target_arch = "wasm32", target_feature = "simd128")
    )))]
    {
        sum_sq = 0.0f32;
        log_sum = 0.0f32;
        peak_sq = 0.0f32;
        for &v in bins {
            let e = v * v + 1e-14;
            sum_sq += e;
            log_sum += fast_ln_pos_f32(e);
            if e > peak_sq {
                peak_sq = e;
            }
        }
    }

    let arith = sum_sq / n;
    if arith <= 1e-12 {
        return 0;
    }
    let geom = (log_sum / n).exp();
    let flatness = (geom / arith).clamp(0.0, 1.0);
    let crest = (peak_sq / arith).min(16.0) / 16.0;
    let tonality = (0.65 * (1.0 - flatness.sqrt()) + 0.35 * crest).clamp(0.0, 1.0);
    (tonality * 7.0).round() as u8
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn band_tonality_stats_avx2(bins: &[f32]) -> (f32, f32, f32) {
    use std::arch::x86_64::*;
    let eps = _mm256_set1_ps(1e-14);
    let one = _mm256_set1_ps(1.0);
    let two = _mm256_set1_ps(2.0);
    let ln2 = _mm256_set1_ps(std::f32::consts::LN_2);
    let c3 = _mm256_set1_ps(1.0 / 3.0);
    let c5 = _mm256_set1_ps(1.0 / 5.0);
    let c7 = _mm256_set1_ps(1.0 / 7.0);
    let mant_mask = _mm256_set1_epi32(0x007F_FFFF);
    let exp_one = _mm256_set1_epi32(0x3F80_0000);
    let exp_bias = _mm256_set1_epi32(127);

    let mut vsum = _mm256_setzero_ps();
    let mut vlog = _mm256_setzero_ps();
    let mut vpeak = _mm256_setzero_ps();
    let mut i = 0;
    let len = bins.len();
    let ptr = bins.as_ptr();
    while i + 8 <= len {
        let v = _mm256_loadu_ps(ptr.add(i));
        let e = _mm256_fmadd_ps(v, v, eps);
        vsum = _mm256_add_ps(vsum, e);
        vpeak = _mm256_max_ps(vpeak, e);

        let bits = _mm256_castps_si256(e);
        let exp_i = _mm256_sub_epi32(_mm256_srli_epi32(bits, 23), exp_bias);
        let m = _mm256_castsi256_ps(_mm256_or_si256(_mm256_and_si256(bits, mant_mask), exp_one));
        let t = _mm256_div_ps(_mm256_sub_ps(m, one), _mm256_add_ps(m, one));
        let t2 = _mm256_mul_ps(t, t);
        let p = _mm256_fmadd_ps(
            t2,
            _mm256_fmadd_ps(t2, _mm256_fmadd_ps(t2, c7, c5), c3),
            one,
        );
        let lnv = _mm256_fmadd_ps(
            _mm256_mul_ps(two, t),
            p,
            _mm256_mul_ps(_mm256_cvtepi32_ps(exp_i), ln2),
        );
        vlog = _mm256_add_ps(vlog, lnv);
        i += 8;
    }
    let hsum = |v: __m256| -> f32 {
        let lo = _mm256_castps256_ps128(v);
        let hi = _mm256_extractf128_ps(v, 1);
        let s4 = _mm_add_ps(lo, hi);
        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
        _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)))
    };
    let hmax = |v: __m256| -> f32 {
        let lo = _mm256_castps256_ps128(v);
        let hi = _mm256_extractf128_ps(v, 1);
        let m4 = _mm_max_ps(lo, hi);
        let m2 = _mm_max_ps(m4, _mm_movehl_ps(m4, m4));
        _mm_cvtss_f32(_mm_max_ss(m2, _mm_shuffle_ps(m2, m2, 1)))
    };
    let mut sum_sq = hsum(vsum);
    let mut log_sum = hsum(vlog);
    let mut peak_sq = hmax(vpeak);
    while i < len {
        let v = bins[i];
        let e = v * v + 1e-14;
        sum_sq += e;
        log_sum += fast_ln_pos_f32(e);
        if e > peak_sq {
            peak_sq = e;
        }
        i += 1;
    }
    (sum_sq, log_sum, peak_sq)
}

/// Precomputed band geometry (center frequency, Bark rate, and Terhardt ATH weight)
/// to avoid recomputing transcendental ATH/Bark weights on every frame.
#[derive(Clone, Copy)]
pub(crate) struct BandPsychoGeom {
    pub(crate) num_bands: usize,
    pub(crate) centers_freq: [f32; NUM_BANDS],
    pub(crate) centers_bark: [f32; NUM_BANDS],
    pub(crate) ath_db: [f32; NUM_BANDS],
    pub(crate) width_norm_db: [f32; NUM_BANDS],
    pub(crate) abs_ath_dbfs: [f32; NUM_BANDS],
}

impl BandPsychoGeom {
    pub(crate) fn new(band_edges: &[usize], sample_rate: u32, total_bins: usize) -> Self {
        let num_bands = (band_edges.len().saturating_sub(1)).min(NUM_BANDS);
        let nyquist = sample_rate as f32 * 0.5;
        let inv_bins = nyquist / (total_bins as f32);
        let mut centers_freq = [0.0f32; NUM_BANDS];
        let mut centers_bark = [0.0f32; NUM_BANDS];
        let mut ath_db = [0.0f32; NUM_BANDS];
        let mut width_norm_db = [0.0f32; NUM_BANDS];
        let mut abs_ath_dbfs = [-90.0f32; NUM_BANDS];
        for b in 0..num_bands {
            let mid_bin = 0.5 * (band_edges[b] + band_edges[b + 1]) as f32;
            let freq = mid_bin * inv_bins;
            centers_freq[b] = freq;
            centers_bark[b] = freq_to_bark(freq);
            ath_db[b] = perceptual_hearing_weight_db(freq);
            let width = (band_edges[b + 1] - band_edges[b]).max(1) as f32;
            width_norm_db[b] = 10.0 * (width / (total_bins.max(1) as f32)).log10();
            let fk = (freq.max(30.0) * 0.001).min(24.0);
            let terhardt_spl =
                3.64 * fk.powf(-0.8) - 6.5 * (-0.6 * (fk - 3.3).powi(2)).exp() + 1e-3 * fk.powi(4);
            let max_spl = if fk < 1.0 { 18.0 } else { 50.0 };
            abs_ath_dbfs[b] = terhardt_spl.clamp(-6.5, max_spl) - 88.0;
        }
        Self {
            num_bands,
            centers_freq,
            centers_bark,
            ath_db,
            width_norm_db,
            abs_ath_dbfs,
        }
    }

    /// V2 Physical Parseval critical-band dBFS joint M/S water-filling masking model.
    /// Outputs base per-bin quantization step in dB (`step_db_out[b]`), before adding `global_q_db`.
    #[inline]
    pub(crate) fn compute_joint_step_db_into(
        &self,
        mid_rms_q: &[u8],
        side_rms_q: Option<&[u8]>,
        post_mask_db: &mut [f32],
        decay_db: f32,
        step_db_out: &mut [f32],
    ) {
        let num_bands = self.num_bands;
        let mut band_e_dbfs = [-120.0f32; NUM_BANDS];
        let mut masker_base = [-1e9f32; NUM_BANDS];
        let mut up_slope = [0.0f32; NUM_BANDS];

        for m in 0..num_bands {
            let qm = mid_rms_q[m];
            let qs = side_rms_q.map_or(0, |s| s[m]);
            if qm != 0 || qs != 0 {
                let rm = dequantize_band_rms(qm);
                let rs = dequantize_band_rms(qs);
                let e_sq = (rm * rm + rs * rs).max(1e-16);
                band_e_dbfs[m] = 10.0 * e_sq.log10() + self.width_norm_db[m];
            }
        }

        for m in 0..num_bands {
            let e_dbfs = band_e_dbfs[m];
            if e_dbfs > -119.0 {
                let left_e = if m > 0 { band_e_dbfs[m - 1] } else { e_dbfs };
                let right_e = if m + 1 < num_bands {
                    band_e_dbfs[m + 1]
                } else {
                    e_dbfs
                };
                let prominence = (e_dbfs - 0.5 * (left_e + right_e)).clamp(0.0, 12.0);
                let masker_drop = 18.5 + 0.55 * prominence;
                masker_base[m] = e_dbfs - masker_drop;
                up_slope[m] = -24.0 + 0.12 * (e_dbfs + 65.0).clamp(0.0, 50.0);
            }
        }

        for b in 0..num_bands {
            let qm = mid_rms_q[b];
            let qs = side_rms_q.map_or(0, |s| s[b]);
            if qm == 0 && qs == 0 {
                step_db_out[b] = 40.0;
                post_mask_db[b] = (post_mask_db[b] - decay_db).max(-120.0);
                continue;
            }

            let zb = self.centers_bark[b];
            let mut masked_e = max_zwicker_spread(
                zb,
                &self.centers_bark[..num_bands],
                &masker_base[..num_bands],
                &up_slope[..num_bands],
            );

            if self.centers_freq[b] < 10_000.0 {
                let temp_mask = post_mask_db[b] - decay_db - 12.0;
                if temp_mask > masked_e {
                    masked_e = temp_mask;
                }
            }
            post_mask_db[b] = (post_mask_db[b] - decay_db).max(band_e_dbfs[b]);

            if self.abs_ath_dbfs[b] > masked_e {
                masked_e = self.abs_ath_dbfs[b];
            }

            let f = self.centers_freq[b];
            let hf_tilt_db = if f <= 3500.0 {
                0.0
            } else {
                (9.5 * ((f / 3500.0).log2() / 2.6)).clamp(0.0, 10.5)
            };

            let pure_wf_bin_db = masked_e - self.width_norm_db[b] + hf_tilt_db;
            let sig_bin_db = band_e_dbfs[b] - self.width_norm_db[b] - 18.0 + 0.5 * hf_tilt_db;
            step_db_out[b] = 0.88 * pure_wf_bin_db + 0.12 * sig_bin_db + 5.0;
        }
    }

    /// Zero-allocation simultaneous Zwicker spreading + temporal post-masking into `offsets_out`.
    #[inline]
    pub(crate) fn compute_offsets_into(
        &self,
        band_rms_q: &[u8],
        band_tonality: &[u8],
        post_mask_db: &mut [f32],
        decay_db: f32,
        offsets_out: &mut [f32],
    ) {
        let num_bands = self.num_bands;
        debug_assert_eq!(band_rms_q.len(), num_bands);
        debug_assert_eq!(band_tonality.len(), num_bands);

        let mut band_db = [-120.0f32; NUM_BANDS];
        let mut masker_base = [-1e9f32; NUM_BANDS];
        let mut up_slope = [0.0f32; NUM_BANDS];

        for m in 0..num_bands {
            let q = band_rms_q[m];
            if q != 0 {
                let db = (q as f32) * 0.5 - 110.0;
                band_db[m] = db;
                let masker_drop = 8.0 + (band_tonality[m] as f32) * 1.1;
                masker_base[m] = db - masker_drop;
                up_slope[m] = -22.0 + 0.15 * (db + 60.0).clamp(0.0, 40.0);
            }
        }

        for b in 0..num_bands {
            if band_rms_q[b] == 0 {
                offsets_out[b] = 40.0;
                post_mask_db[b] = (post_mask_db[b] - decay_db).max(-120.0);
                continue;
            }

            let zb = self.centers_bark[b];
            let mut masked_level = max_zwicker_spread(
                zb,
                &self.centers_bark[..num_bands],
                &masker_base[..num_bands],
                &up_slope[..num_bands],
            );

            if self.centers_freq[b] < 10_000.0 {
                let temp_mask = post_mask_db[b] - decay_db - 6.5;
                if temp_mask > masked_level {
                    masked_level = temp_mask;
                }
            }
            post_mask_db[b] = (post_mask_db[b] - decay_db).max(band_db[b]);

            let tonality_boost = -(band_tonality[b] as f32) * 0.65;
            let smr = (band_db[b] - masked_level).clamp(-10.0, 30.0);
            offsets_out[b] = 0.35 * self.ath_db[b] - 0.30 * smr + tonality_boost;
        }
    }
}

#[inline(always)]
fn max_zwicker_spread(zb: f32, centers_bark: &[f32], masker_base: &[f32], up_slope: &[f32]) -> f32 {
    let n = centers_bark.len();

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vzb = vdupq_n_f32(zb);
            let vzero = vdupq_n_f32(0.0);
            let vdown = vdupq_n_f32(27.0);
            let mut vmax = vdupq_n_f32(-120.0);
            let mut m = 0;
            while m + 4 <= n {
                let zm = vld1q_f32(centers_bark.as_ptr().add(m));
                let mb = vld1q_f32(masker_base.as_ptr().add(m));
                let us = vld1q_f32(up_slope.as_ptr().add(m));
                let dz = vsubq_f32(vzb, zm);
                let ge = vcgeq_f32(dz, vzero);
                let slope = vbslq_f32(ge, us, vdown);
                let spread = vfmaq_f32(mb, slope, dz);
                vmax = vmaxq_f32(vmax, spread);
                m += 4;
            }
            let mut best = vmaxvq_f32(vmax);
            while m < n {
                let dz = zb - centers_bark[m];
                let slope = if dz >= 0.0 { up_slope[m] } else { 27.0 };
                let spread = masker_base[m] + slope * dz;
                if spread > best {
                    best = spread;
                }
                m += 1;
            }
            return best;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { max_zwicker_spread_avx2(zb, centers_bark, masker_base, up_slope) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vzb = f32x4_splat(zb);
            let vzero = f32x4_splat(0.0);
            let vdown = f32x4_splat(27.0);
            let mut vmax = f32x4_splat(-120.0);
            let mut m = 0;
            while m + 4 <= n {
                let zm = v128_load(centers_bark.as_ptr().add(m) as *const v128);
                let mb = v128_load(masker_base.as_ptr().add(m) as *const v128);
                let us = v128_load(up_slope.as_ptr().add(m) as *const v128);
                let dz = f32x4_sub(vzb, zm);
                let ge = f32x4_ge(dz, vzero);
                let slope = v128_bitselect(us, vdown, ge);
                let spread = f32x4_add(mb, f32x4_mul(slope, dz));
                vmax = f32x4_pmax(vmax, spread);
                m += 4;
            }
            let mut best = f32x4_extract_lane::<0>(vmax)
                .max(f32x4_extract_lane::<1>(vmax))
                .max(f32x4_extract_lane::<2>(vmax))
                .max(f32x4_extract_lane::<3>(vmax));
            while m < n {
                let dz = zb - centers_bark[m];
                let slope = if dz >= 0.0 { up_slope[m] } else { 27.0 };
                let spread = masker_base[m] + slope * dz;
                if spread > best {
                    best = spread;
                }
                m += 1;
            }
            return best;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut best = -120.0f32;
        for m in 0..n {
            let dz = zb - centers_bark[m];
            let slope = if dz >= 0.0 { up_slope[m] } else { 27.0 };
            let spread = masker_base[m] + slope * dz;
            if spread > best {
                best = spread;
            }
        }
        best
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn max_zwicker_spread_avx2(
    zb: f32,
    centers_bark: &[f32],
    masker_base: &[f32],
    up_slope: &[f32],
) -> f32 {
    use std::arch::x86_64::*;
    let n = centers_bark.len();
    let vzb = _mm256_set1_ps(zb);
    let vzero = _mm256_setzero_ps();
    let vdown = _mm256_set1_ps(27.0);
    let mut vmax = _mm256_set1_ps(-120.0);
    let mut m = 0;
    while m + 8 <= n {
        let zm = _mm256_loadu_ps(centers_bark.as_ptr().add(m));
        let mb = _mm256_loadu_ps(masker_base.as_ptr().add(m));
        let us = _mm256_loadu_ps(up_slope.as_ptr().add(m));
        let dz = _mm256_sub_ps(vzb, zm);
        let ge = _mm256_cmp_ps(dz, vzero, _CMP_GE_OQ);
        let slope = _mm256_blendv_ps(vdown, us, ge);
        let spread = _mm256_fmadd_ps(slope, dz, mb);
        vmax = _mm256_max_ps(vmax, spread);
        m += 8;
    }
    let lo = _mm256_castps256_ps128(vmax);
    let hi = _mm256_extractf128_ps(vmax, 1);
    let m4 = _mm_max_ps(lo, hi);
    let m2 = _mm_max_ps(m4, _mm_movehl_ps(m4, m4));
    let mut best = _mm_cvtss_f32(_mm_max_ss(m2, _mm_shuffle_ps(m2, m2, 1)));
    while m < n {
        let dz = zb - centers_bark[m];
        let slope = if dz >= 0.0 { up_slope[m] } else { 27.0 };
        let spread = masker_base[m] + slope * dz;
        if spread > best {
            best = spread;
        }
        m += 1;
    }
    best
}

/// Cached standard geometry for common sample rates (48 kHz & 44.1 kHz).
#[inline]
pub(crate) fn get_long_psycho_geom(sample_rate: u32) -> BandPsychoGeom {
    match sample_rate {
        48_000 => {
            static G48: OnceLock<BandPsychoGeom> = OnceLock::new();
            *G48.get_or_init(|| BandPsychoGeom::new(&LONG_BAND_EDGES, 48_000, FRAME_SAMPLES))
        }
        44_100 => {
            static G44: OnceLock<BandPsychoGeom> = OnceLock::new();
            *G44.get_or_init(|| BandPsychoGeom::new(&LONG_BAND_EDGES, 44_100, FRAME_SAMPLES))
        }
        sr => BandPsychoGeom::new(&LONG_BAND_EDGES, sr, FRAME_SAMPLES),
    }
}

#[inline]
pub(crate) fn get_short_psycho_geom(sample_rate: u32) -> BandPsychoGeom {
    match sample_rate {
        48_000 => {
            static G48: OnceLock<BandPsychoGeom> = OnceLock::new();
            *G48.get_or_init(|| BandPsychoGeom::new(&SHORT_BAND_EDGES, 48_000, SHORT_SAMPLES))
        }
        44_100 => {
            static G44: OnceLock<BandPsychoGeom> = OnceLock::new();
            *G44.get_or_init(|| BandPsychoGeom::new(&SHORT_BAND_EDGES, 44_100, SHORT_SAMPLES))
        }
        sr => BandPsychoGeom::new(&SHORT_BAND_EDGES, sr, SHORT_SAMPLES),
    }
}

/// Compute simultaneous Bark-scale perceptual masking offset (in dB) per band for VBR bit allocation.
pub fn compute_perceptual_step_offsets_db(
    band_edges: &[usize],
    band_rms_q: &[u8],
    band_tonality: &[u8],
    sample_rate: u32,
    total_bins: usize,
) -> Vec<f32> {
    let mut unused_post = [-120.0f32; NUM_BANDS];
    let n = band_rms_q.len();
    compute_perceptual_step_offsets_temporal_db(
        band_edges,
        band_rms_q,
        band_tonality,
        sample_rate,
        total_bins,
        &mut unused_post[..n],
        120.0,
    )
}

/// Compute combined simultaneous Zwicker spreading + temporal post-masking perceptual offsets (dB).
pub fn compute_perceptual_step_offsets_temporal_db(
    band_edges: &[usize],
    band_rms_q: &[u8],
    band_tonality: &[u8],
    sample_rate: u32,
    total_bins: usize,
    post_mask_db: &mut [f32],
    decay_db: f32,
) -> Vec<f32> {
    let num_bands = band_rms_q.len();
    let geom = if total_bins == FRAME_SAMPLES && band_edges == LONG_BAND_EDGES {
        get_long_psycho_geom(sample_rate)
    } else if total_bins == SHORT_SAMPLES && band_edges == SHORT_BAND_EDGES {
        get_short_psycho_geom(sample_rate)
    } else {
        BandPsychoGeom::new(band_edges, sample_rate, total_bins)
    };
    let mut offsets = vec![0.0f32; num_bands];
    geom.compute_offsets_into(
        band_rms_q,
        band_tonality,
        post_mask_db,
        decay_db,
        &mut offsets,
    );
    offsets
}
