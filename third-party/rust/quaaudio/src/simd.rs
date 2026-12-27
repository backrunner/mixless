//! Multi-architecture cleanroom SIMD kernels with runtime/compile-time ISA dispatch:
//! - `aarch64`: ARM NEON (`128-bit`) + hardware IEEE 802.3 `crc` instructions
//! - `x86_64`: runtime dispatch for `AVX2 + FMA` (`256-bit`), `SSE4.1` (`128-bit`), and `PCLMULQDQ` CRC-32
//! - `wasm32`: WebAssembly `simd128` (`128-bit`) when compiled with `+simd128`
//! - Portable scalar fallback on all targets (also serves as bit-exact verification reference)
//!
//! Every integer kernel (CRC-32, Q24 Givens lifting, Mid/Side lifting, LPC-8 dot product, L1 SAD)
//! is mathematically bit-exact against its scalar definition across all ISAs.

const LIFT_SHIFT: u32 = 24;
const LIFT_HALF: i64 = 1 << (LIFT_SHIFT - 1);

// ============================================================================
// 1. IEEE 802.3 CRC-32 (Hardware ARMv8 CRC / x86_64 PCLMULQDQ / Slicing-by-8)
// ============================================================================

/// Compile-time cleanroom Slicing-by-8 tables for IEEE 802.3 CRC-32 (`0xEDB88320`).
const CRC32_SLICE8: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut b = 0;
        while b < 8 {
            c = if (c & 1) != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            b += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1usize;
    while k < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = t[k - 1][j];
            t[k][j] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            j += 1;
        }
        k += 1;
    }
    t
};

#[inline]
pub fn crc32_slicing8_update(mut crc: u32, mut bytes: &[u8]) -> u32 {
    while bytes.len() >= 8 {
        let lo = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) ^ crc;
        let hi = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        crc = CRC32_SLICE8[7][(lo & 0xFF) as usize]
            ^ CRC32_SLICE8[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32_SLICE8[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32_SLICE8[4][(lo >> 24) as usize]
            ^ CRC32_SLICE8[3][(hi & 0xFF) as usize]
            ^ CRC32_SLICE8[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32_SLICE8[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32_SLICE8[0][(hi >> 24) as usize];
        bytes = &bytes[8..];
    }
    for &b in bytes {
        crc = (crc >> 8) ^ CRC32_SLICE8[0][((crc ^ (b as u32)) & 0xFF) as usize];
    }
    crc
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32_aarch64_hw(bytes: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d, __crc32h, __crc32w};
    let mut crc = 0xFFFF_FFFFu32;
    let mut ptr = bytes.as_ptr();
    let mut rem = bytes.len();

    while rem >= 32 {
        let v0 = u64::from_le(ptr.cast::<u64>().read_unaligned());
        let v1 = u64::from_le(ptr.add(8).cast::<u64>().read_unaligned());
        let v2 = u64::from_le(ptr.add(16).cast::<u64>().read_unaligned());
        let v3 = u64::from_le(ptr.add(24).cast::<u64>().read_unaligned());
        crc = __crc32d(crc, v0);
        crc = __crc32d(crc, v1);
        crc = __crc32d(crc, v2);
        crc = __crc32d(crc, v3);
        ptr = ptr.add(32);
        rem -= 32;
    }
    while rem >= 8 {
        let v = u64::from_le(ptr.cast::<u64>().read_unaligned());
        crc = __crc32d(crc, v);
        ptr = ptr.add(8);
        rem -= 8;
    }
    if rem >= 4 {
        let v = u32::from_le(ptr.cast::<u32>().read_unaligned());
        crc = __crc32w(crc, v);
        ptr = ptr.add(4);
        rem -= 4;
    }
    if rem >= 2 {
        let v = u16::from_le(ptr.cast::<u16>().read_unaligned());
        crc = __crc32h(crc, v);
        ptr = ptr.add(2);
        rem -= 2;
    }
    if rem == 1 {
        crc = __crc32b(crc, *ptr);
    }
    !crc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq,sse4.1")]
unsafe fn crc32_x86_pclmul(bytes: &[u8]) -> u32 {
    use std::arch::x86_64::*;

    // Fold 64 bytes per iteration over GF(2)[x] modulo IEEE 802.3 CRC-32 polynomial.
    // Standard bit-reflected folding constants for P(x) = x^32 + ... + 1 (0x1_04C1_1DB7):
    //   k1 = x^(512+32) mod P (reflected) = 0x154442bd4
    //   k2 = x^(512-32) mod P (reflected) = 0x1c6e41596
    //   k3 = x^(128+32) mod P (reflected) = 0x1751997d0
    //   k4 = x^(128-32) mod P (reflected) = 0x0ccaa009e
    //   k5 = x^64 mod P (reflected)       = 0x163cd6124
    //   mu = floor(x^64 / P) (reflected)  = 0x1f7011641
    //   p  = P (reflected, 33-bit)        = 0x1db710641
    if bytes.len() < 64 {
        return !crc32_slicing8_update(0xFFFF_FFFFu32, bytes);
    }

    let mut ptr = bytes.as_ptr();
    let mut rem = bytes.len();

    let mut x0 = _mm_loadu_si128(ptr as *const __m128i);
    let mut x1 = _mm_loadu_si128(ptr.add(16) as *const __m128i);
    let mut x2 = _mm_loadu_si128(ptr.add(32) as *const __m128i);
    let mut x3 = _mm_loadu_si128(ptr.add(48) as *const __m128i);
    ptr = ptr.add(64);
    rem -= 64;

    x0 = _mm_xor_si128(x0, _mm_cvtsi32_si128(!0u32 as i32));

    let k1k2 = _mm_set_epi64x(
        0x0000_0001_c6e4_1596u64 as i64,
        0x0000_0001_5444_2bd4u64 as i64,
    );
    while rem >= 64 {
        let y0 = _mm_loadu_si128(ptr as *const __m128i);
        let y1 = _mm_loadu_si128(ptr.add(16) as *const __m128i);
        let y2 = _mm_loadu_si128(ptr.add(32) as *const __m128i);
        let y3 = _mm_loadu_si128(ptr.add(48) as *const __m128i);
        ptr = ptr.add(64);
        rem -= 64;

        let t0 = _mm_clmulepi64_si128(x0, k1k2, 0x11);
        let t1 = _mm_clmulepi64_si128(x1, k1k2, 0x11);
        let t2 = _mm_clmulepi64_si128(x2, k1k2, 0x11);
        let t3 = _mm_clmulepi64_si128(x3, k1k2, 0x11);

        x0 = _mm_xor_si128(_mm_xor_si128(_mm_clmulepi64_si128(x0, k1k2, 0x00), t0), y0);
        x1 = _mm_xor_si128(_mm_xor_si128(_mm_clmulepi64_si128(x1, k1k2, 0x00), t1), y1);
        x2 = _mm_xor_si128(_mm_xor_si128(_mm_clmulepi64_si128(x2, k1k2, 0x00), t2), y2);
        x3 = _mm_xor_si128(_mm_xor_si128(_mm_clmulepi64_si128(x3, k1k2, 0x00), t3), y3);
    }

    // Fold 4x128 -> 1x128
    let k3k4 = _mm_set_epi64x(
        0x0000_0000_ccaa_009eu64 as i64,
        0x0000_0001_7519_97d0u64 as i64,
    );
    let fold128 = |a: __m128i, b: __m128i| -> __m128i {
        let hi = _mm_clmulepi64_si128(a, k3k4, 0x11);
        let lo = _mm_clmulepi64_si128(a, k3k4, 0x00);
        _mm_xor_si128(_mm_xor_si128(lo, hi), b)
    };
    let mut acc = fold128(x0, x1);
    acc = fold128(acc, x2);
    acc = fold128(acc, x3);

    while rem >= 16 {
        let y = _mm_loadu_si128(ptr as *const __m128i);
        ptr = ptr.add(16);
        rem -= 16;
        acc = fold128(acc, y);
    }

    // Fold 128 -> 64 -> 32 via Barrett reduction
    let k5 = _mm_set_epi64x(0, 0x0000_0001_63cd_6124u64 as i64);
    let t = _mm_clmulepi64_si128(acc, k3k4, 0x10);
    let acc64 = _mm_xor_si128(_mm_srli_si128(acc, 8), t);
    let mask32 = _mm_set_epi32(0, !0, 0, !0);
    let low32 = _mm_and_si128(acc64, mask32);
    let shifted = _mm_srli_si128(acc64, 4);
    let acc_red = _mm_xor_si128(shifted, _mm_clmulepi64_si128(low32, k5, 0x00));

    let mu_p = _mm_set_epi64x(
        0x0000_0001_db71_0641u64 as i64,
        0x0000_0001_f701_1641u64 as i64,
    );
    let tmp1 = _mm_clmulepi64_si128(_mm_and_si128(acc_red, mask32), mu_p, 0x00);
    let tmp2 = _mm_clmulepi64_si128(_mm_and_si128(tmp1, mask32), mu_p, 0x10);
    let crc = _mm_extract_epi32(_mm_xor_si128(acc_red, tmp2), 1) as u32;

    if rem > 0 {
        let tail = std::slice::from_raw_parts(ptr, rem);
        !crc32_slicing8_update(crc, tail)
    } else {
        !crc
    }
}

/// Fast IEEE 802.3 CRC-32 with automatic hardware acceleration.
#[inline]
pub fn crc32_fast(bytes: &[u8]) -> u32 {
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("crc") {
            return unsafe { crc32_aarch64_hw(bytes) };
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 64
            && std::is_x86_feature_detected!("pclmulqdq")
            && std::is_x86_feature_detected!("sse4.1")
        {
            return unsafe { crc32_x86_pclmul(bytes) };
        }
    }
    !crc32_slicing8_update(0xFFFF_FFFFu32, bytes)
}

/// Fast deterministic IEEE 802.3 CRC-32 over little-endian `i32` PCM samples.
#[inline]
pub fn crc32_i32_fast(samples: &[i32]) -> u32 {
    #[cfg(target_endian = "little")]
    {
        let byte_slice =
            unsafe { std::slice::from_raw_parts(samples.as_ptr() as *const u8, samples.len() * 4) };
        crc32_fast(byte_slice)
    }
    #[cfg(not(target_endian = "little"))]
    {
        let mut crc = 0xFFFF_FFFFu32;
        for &s in samples {
            crc = crc32_slicing8_update(crc, &s.to_le_bytes());
        }
        !crc
    }
}

// ============================================================================
// 2. Bit-Exact Q24 3-Shear Integer Givens Lifting (IntMDCT SIMD)
// ============================================================================

/// Scalar bit-exact reference for a single Q24 3-shear rotation (no flip).
#[inline(always)]
pub fn lift_fwd_scalar_noflip(x: &mut i32, y: &mut i32, s1: i32, s2: i32) {
    let mut xi = *x as i64;
    let mut yi = *y as i64;
    let s1 = s1 as i64;
    let s2 = s2 as i64;
    xi += (s1 * yi + LIFT_HALF) >> LIFT_SHIFT;
    yi += (s2 * xi + LIFT_HALF) >> LIFT_SHIFT;
    xi += (s1 * yi + LIFT_HALF) >> LIFT_SHIFT;
    *x = xi as i32;
    *y = yi as i32;
}

#[inline(always)]
pub fn lift_inv_scalar_noflip(x: &mut i32, y: &mut i32, s1: i32, s2: i32) {
    let mut xi = *x as i64;
    let mut yi = *y as i64;
    let s1 = s1 as i64;
    let s2 = s2 as i64;
    xi -= (s1 * yi + LIFT_HALF) >> LIFT_SHIFT;
    yi -= (s2 * xi + LIFT_HALF) >> LIFT_SHIFT;
    xi -= (s1 * yi + LIFT_HALF) >> LIFT_SHIFT;
    *x = xi as i32;
    *y = yi as i32;
}

/// Guard threshold: when `|x|, |y| < 2^29`, all intermediate 3-shear values stay strictly
/// within `i32` (`< 2^30.5 < 2^31`), guaranteeing 100% bit-exact parity between 32x32->64 SIMD
/// and full `i64` scalar arithmetic.
#[allow(dead_code)]
const LIFT_SAFE_MASK: u32 = 0xE000_0000;

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "wasm32", target_feature = "simd128")
))]
#[inline(always)]
fn i32_pair_safe4(a: &[i32], b: &[i32]) -> bool {
    let mut acc = 0u32;
    for i in 0..4 {
        let va = a[i];
        let vb = b[i];
        acc |= (va ^ (va >> 31)) as u32;
        acc |= (vb ^ (vb >> 31)) as u32;
    }
    (acc & LIFT_SAFE_MASK) == 0
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn neon_mul_rshr24(
    s: std::arch::aarch64::int32x4_t,
    v: std::arch::aarch64::int32x4_t,
) -> std::arch::aarch64::int32x4_t {
    use std::arch::aarch64::*;
    let p_lo = vmull_s32(vget_low_s32(s), vget_low_s32(v));
    let p_hi = vmull_high_s32(s, v);
    let r_lo = vrshrn_n_s64::<24>(p_lo);
    let r_hi = vrshrn_n_s64::<24>(p_hi);
    vcombine_s32(r_lo, r_hi)
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn neon_lift_fwd4(
    x: std::arch::aarch64::int32x4_t,
    y: std::arch::aarch64::int32x4_t,
    s1: std::arch::aarch64::int32x4_t,
    s2: std::arch::aarch64::int32x4_t,
) -> (std::arch::aarch64::int32x4_t, std::arch::aarch64::int32x4_t) {
    use std::arch::aarch64::*;
    let x1 = vaddq_s32(x, neon_mul_rshr24(s1, y));
    let y1 = vaddq_s32(y, neon_mul_rshr24(s2, x1));
    let x2 = vaddq_s32(x1, neon_mul_rshr24(s1, y1));
    (x2, y1)
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn neon_lift_inv4(
    x: std::arch::aarch64::int32x4_t,
    y: std::arch::aarch64::int32x4_t,
    s1: std::arch::aarch64::int32x4_t,
    s2: std::arch::aarch64::int32x4_t,
) -> (std::arch::aarch64::int32x4_t, std::arch::aarch64::int32x4_t) {
    use std::arch::aarch64::*;
    let x1 = vsubq_s32(x, neon_mul_rshr24(s1, y));
    let y1 = vsubq_s32(y, neon_mul_rshr24(s2, x1));
    let x2 = vsubq_s32(x1, neon_mul_rshr24(s1, y1));
    (x2, y1)
}

/// 2x interleaved forward Q24 3-shear lifting (8 lanes) to hide the ~18-cycle shear latency chain.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn neon_lift_fwd8(
    x0: std::arch::aarch64::int32x4_t,
    y0: std::arch::aarch64::int32x4_t,
    x1: std::arch::aarch64::int32x4_t,
    y1: std::arch::aarch64::int32x4_t,
    s1_0: std::arch::aarch64::int32x4_t,
    s2_0: std::arch::aarch64::int32x4_t,
    s1_1: std::arch::aarch64::int32x4_t,
    s2_1: std::arch::aarch64::int32x4_t,
) -> (
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
) {
    use std::arch::aarch64::*;
    let ax0 = vaddq_s32(x0, neon_mul_rshr24(s1_0, y0));
    let ax1 = vaddq_s32(x1, neon_mul_rshr24(s1_1, y1));
    let ay0 = vaddq_s32(y0, neon_mul_rshr24(s2_0, ax0));
    let ay1 = vaddq_s32(y1, neon_mul_rshr24(s2_1, ax1));
    let bx0 = vaddq_s32(ax0, neon_mul_rshr24(s1_0, ay0));
    let bx1 = vaddq_s32(ax1, neon_mul_rshr24(s1_1, ay1));
    (bx0, ay0, bx1, ay1)
}

/// 2x interleaved inverse Q24 3-shear lifting (8 lanes).
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn neon_lift_inv8(
    x0: std::arch::aarch64::int32x4_t,
    y0: std::arch::aarch64::int32x4_t,
    x1: std::arch::aarch64::int32x4_t,
    y1: std::arch::aarch64::int32x4_t,
    s1_0: std::arch::aarch64::int32x4_t,
    s2_0: std::arch::aarch64::int32x4_t,
    s1_1: std::arch::aarch64::int32x4_t,
    s2_1: std::arch::aarch64::int32x4_t,
) -> (
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
    std::arch::aarch64::int32x4_t,
) {
    use std::arch::aarch64::*;
    let ax0 = vsubq_s32(x0, neon_mul_rshr24(s1_0, y0));
    let ax1 = vsubq_s32(x1, neon_mul_rshr24(s1_1, y1));
    let ay0 = vsubq_s32(y0, neon_mul_rshr24(s2_0, ax0));
    let ay1 = vsubq_s32(y1, neon_mul_rshr24(s2_1, ax1));
    let bx0 = vsubq_s32(ax0, neon_mul_rshr24(s1_0, ay0));
    let bx1 = vsubq_s32(ax1, neon_mul_rshr24(s1_1, ay1));
    (bx0, ay0, bx1, ay1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_mul_rshr24_4(
    s: std::arch::x86_64::__m256i,
    v: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    // s and v contain 4 sign-extended i64s (low 32 bits valid i32).
    // Since |s*v| < 2^55, biasing by 1<<62 converts signed >> 24 into unsigned >> 24!
    let prod = _mm256_mul_epi32(s, v);
    let bias_plus_half = _mm256_set1_epi64x((1i64 << 62) + LIFT_HALF);
    let unbias = _mm256_set1_epi64x(1i64 << (62 - 24));
    let shifted = _mm256_srli_epi64(_mm256_add_epi64(prod, bias_plus_half), 24);
    _mm256_sub_epi64(shifted, unbias)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_pack4_i64_to_i32(v: std::arch::x86_64::__m256i) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let lo = _mm256_castsi256_si128(v);
    let hi = _mm256_extracti128_si256(v, 1);
    let lo_f = _mm_castsi128_ps(lo);
    let hi_f = _mm_castsi128_ps(hi);
    _mm_castps_si128(_mm_shuffle_ps(lo_f, hi_f, 0x88))
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
unsafe fn wasm_mul_rshr24(
    s: core::arch::wasm32::v128,
    v: core::arch::wasm32::v128,
) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    let half = i64x2_splat(LIFT_HALF);
    let p_lo = i64x2_extmul_low_i32x4(s, v);
    let p_hi = i64x2_extmul_high_i32x4(s, v);
    let r_lo = i64x2_shr(i64x2_add(p_lo, half), 24);
    let r_hi = i64x2_shr(i64x2_add(p_hi, half), 24);
    i32x4_shuffle::<0, 2, 4, 6>(r_lo, r_hi)
}

/// Fast check-free forward 3-shear lifting when caller has verified `|x|, |y| < 2^29`
/// (guarantees 100% bit-exact parity with scalar `i64` arithmetic with zero per-vector checks).
#[inline]
pub fn lift_slice_fwd_noflip_fast(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    let n = x.len();
    debug_assert_eq!(y.len(), n);
    debug_assert_eq!(s1.len(), n);
    debug_assert_eq!(s2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let mut i = 0;
        unsafe {
            while i + 8 <= n {
                let vx0 = vld1q_s32(x.as_ptr().add(i));
                let vy0 = vld1q_s32(y.as_ptr().add(i));
                let vx1 = vld1q_s32(x.as_ptr().add(i + 4));
                let vy1 = vld1q_s32(y.as_ptr().add(i + 4));
                let vs1_0 = vld1q_s32(s1.as_ptr().add(i));
                let vs2_0 = vld1q_s32(s2.as_ptr().add(i));
                let vs1_1 = vld1q_s32(s1.as_ptr().add(i + 4));
                let vs2_1 = vld1q_s32(s2.as_ptr().add(i + 4));
                let (rx0, ry0, rx1, ry1) =
                    neon_lift_fwd8(vx0, vy0, vx1, vy1, vs1_0, vs2_0, vs1_1, vs2_1);
                vst1q_s32(x.as_mut_ptr().add(i), rx0);
                vst1q_s32(y.as_mut_ptr().add(i), ry0);
                vst1q_s32(x.as_mut_ptr().add(i + 4), rx1);
                vst1q_s32(y.as_mut_ptr().add(i + 4), ry1);
                i += 8;
            }
            while i + 4 <= n {
                let vx = vld1q_s32(x.as_ptr().add(i));
                let vy = vld1q_s32(y.as_ptr().add(i));
                let vs1 = vld1q_s32(s1.as_ptr().add(i));
                let vs2 = vld1q_s32(s2.as_ptr().add(i));
                let (rx, ry) = neon_lift_fwd4(vx, vy, vs1, vs2);
                vst1q_s32(x.as_mut_ptr().add(i), rx);
                vst1q_s32(y.as_mut_ptr().add(i), ry);
                i += 4;
            }
        }
        while i < n {
            lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_slice_fwd_noflip_fast_avx2(x, y, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let mut i = 0;
        unsafe {
            while i + 4 <= n {
                let vx = v128_load(x.as_ptr().add(i) as *const v128);
                let vy = v128_load(y.as_ptr().add(i) as *const v128);
                let vs1 = v128_load(s1.as_ptr().add(i) as *const v128);
                let vs2 = v128_load(s2.as_ptr().add(i) as *const v128);
                let x1 = i32x4_add(vx, wasm_mul_rshr24(vs1, vy));
                let y1 = i32x4_add(vy, wasm_mul_rshr24(vs2, x1));
                let x2 = i32x4_add(x1, wasm_mul_rshr24(vs1, y1));
                v128_store(x.as_mut_ptr().add(i) as *mut v128, x2);
                v128_store(y.as_mut_ptr().add(i) as *mut v128, y1);
                i += 4;
            }
        }
        while i < n {
            lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    lift_slice_fwd_noflip(x, y, s1, s2);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_slice_fwd_noflip_fast_avx2(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    use std::arch::x86_64::*;
    let n = x.len();
    let mut i = 0;
    while i + 4 <= n {
        let vx = _mm256_cvtepi32_epi64(_mm_loadu_si128(x.as_ptr().add(i) as *const __m128i));
        let vy = _mm256_cvtepi32_epi64(_mm_loadu_si128(y.as_ptr().add(i) as *const __m128i));
        let vs1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s1.as_ptr().add(i) as *const __m128i));
        let vs2 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s2.as_ptr().add(i) as *const __m128i));
        let x1 = _mm256_add_epi64(vx, avx2_mul_rshr24_4(vs1, vy));
        let y1 = _mm256_add_epi64(vy, avx2_mul_rshr24_4(vs2, x1));
        let x2 = _mm256_add_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
        _mm_storeu_si128(
            x.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(x2),
        );
        _mm_storeu_si128(
            y.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(y1),
        );
        i += 4;
    }
    while i < n {
        lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
        i += 1;
    }
}

#[inline]
pub fn lift_slice_inv_noflip_fast(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    let n = x.len();
    debug_assert_eq!(y.len(), n);
    debug_assert_eq!(s1.len(), n);
    debug_assert_eq!(s2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let mut i = 0;
        unsafe {
            while i + 8 <= n {
                let vx0 = vld1q_s32(x.as_ptr().add(i));
                let vy0 = vld1q_s32(y.as_ptr().add(i));
                let vx1 = vld1q_s32(x.as_ptr().add(i + 4));
                let vy1 = vld1q_s32(y.as_ptr().add(i + 4));
                let vs1_0 = vld1q_s32(s1.as_ptr().add(i));
                let vs2_0 = vld1q_s32(s2.as_ptr().add(i));
                let vs1_1 = vld1q_s32(s1.as_ptr().add(i + 4));
                let vs2_1 = vld1q_s32(s2.as_ptr().add(i + 4));
                let (rx0, ry0, rx1, ry1) =
                    neon_lift_inv8(vx0, vy0, vx1, vy1, vs1_0, vs2_0, vs1_1, vs2_1);
                vst1q_s32(x.as_mut_ptr().add(i), rx0);
                vst1q_s32(y.as_mut_ptr().add(i), ry0);
                vst1q_s32(x.as_mut_ptr().add(i + 4), rx1);
                vst1q_s32(y.as_mut_ptr().add(i + 4), ry1);
                i += 8;
            }
            while i + 4 <= n {
                let vx = vld1q_s32(x.as_ptr().add(i));
                let vy = vld1q_s32(y.as_ptr().add(i));
                let vs1 = vld1q_s32(s1.as_ptr().add(i));
                let vs2 = vld1q_s32(s2.as_ptr().add(i));
                let (rx, ry) = neon_lift_inv4(vx, vy, vs1, vs2);
                vst1q_s32(x.as_mut_ptr().add(i), rx);
                vst1q_s32(y.as_mut_ptr().add(i), ry);
                i += 4;
            }
        }
        while i < n {
            lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_slice_inv_noflip_fast_avx2(x, y, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let mut i = 0;
        unsafe {
            while i + 4 <= n {
                let vx = v128_load(x.as_ptr().add(i) as *const v128);
                let vy = v128_load(y.as_ptr().add(i) as *const v128);
                let vs1 = v128_load(s1.as_ptr().add(i) as *const v128);
                let vs2 = v128_load(s2.as_ptr().add(i) as *const v128);
                let x1 = i32x4_sub(vx, wasm_mul_rshr24(vs1, vy));
                let y1 = i32x4_sub(vy, wasm_mul_rshr24(vs2, x1));
                let x2 = i32x4_sub(x1, wasm_mul_rshr24(vs1, y1));
                v128_store(x.as_mut_ptr().add(i) as *mut v128, x2);
                v128_store(y.as_mut_ptr().add(i) as *mut v128, y1);
                i += 4;
            }
        }
        while i < n {
            lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    lift_slice_inv_noflip(x, y, s1, s2);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_slice_inv_noflip_fast_avx2(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    use std::arch::x86_64::*;
    let n = x.len();
    let mut i = 0;
    while i + 4 <= n {
        let vx = _mm256_cvtepi32_epi64(_mm_loadu_si128(x.as_ptr().add(i) as *const __m128i));
        let vy = _mm256_cvtepi32_epi64(_mm_loadu_si128(y.as_ptr().add(i) as *const __m128i));
        let vs1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s1.as_ptr().add(i) as *const __m128i));
        let vs2 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s2.as_ptr().add(i) as *const __m128i));
        let x1 = _mm256_sub_epi64(vx, avx2_mul_rshr24_4(vs1, vy));
        let y1 = _mm256_sub_epi64(vy, avx2_mul_rshr24_4(vs2, x1));
        let x2 = _mm256_sub_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
        _mm_storeu_si128(
            x.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(x2),
        );
        _mm_storeu_si128(
            y.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(y1),
        );
        i += 4;
    }
    while i < n {
        lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
        i += 1;
    }
}

#[inline]
pub fn lift_butterfly_fwd_const_fast(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vs1 = vdupq_n_s32(s1);
            let vs2 = vdupq_n_s32(s2);
            let mut i = 0;
            while i + 8 <= n {
                let va0 = vld1q_s32(a.as_ptr().add(i));
                let vb0 = vld1q_s32(b.as_ptr().add(i));
                let va1 = vld1q_s32(a.as_ptr().add(i + 4));
                let vb1 = vld1q_s32(b.as_ptr().add(i + 4));
                let (ra0, rb0, ra1, rb1) = neon_lift_fwd8(va0, vb0, va1, vb1, vs1, vs2, vs1, vs2);
                vst1q_s32(a.as_mut_ptr().add(i), ra0);
                vst1q_s32(b.as_mut_ptr().add(i), vnegq_s32(rb0));
                vst1q_s32(a.as_mut_ptr().add(i + 4), ra1);
                vst1q_s32(b.as_mut_ptr().add(i + 4), vnegq_s32(rb1));
                i += 8;
            }
            while i + 4 <= n {
                let va = vld1q_s32(a.as_ptr().add(i));
                let vb = vld1q_s32(b.as_ptr().add(i));
                let (ra, rb) = neon_lift_fwd4(va, vb, vs1, vs2);
                vst1q_s32(a.as_mut_ptr().add(i), ra);
                vst1q_s32(b.as_mut_ptr().add(i), vnegq_s32(rb));
                i += 4;
            }
            while i < n {
                lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                b[i] = b[i].wrapping_neg();
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_butterfly_fwd_const_fast_avx2(a, b, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vs1 = i32x4_splat(s1);
            let vs2 = i32x4_splat(s2);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = v128_load(b.as_ptr().add(i) as *const v128);
                let x1 = i32x4_add(va, wasm_mul_rshr24(vs1, vb));
                let y1 = i32x4_add(vb, wasm_mul_rshr24(vs2, x1));
                let x2 = i32x4_add(x1, wasm_mul_rshr24(vs1, y1));
                v128_store(a.as_mut_ptr().add(i) as *mut v128, x2);
                v128_store(b.as_mut_ptr().add(i) as *mut v128, i32x4_neg(y1));
                i += 4;
            }
            while i < n {
                lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                b[i] = b[i].wrapping_neg();
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    lift_butterfly_fwd_const(a, b, s1, s2);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_butterfly_fwd_const_fast_avx2(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let vs1 = _mm256_set1_epi64x(s1 as i64);
    let vs2 = _mm256_set1_epi64x(s2 as i64);
    let zero = _mm256_setzero_si256();
    let mut i = 0;
    while i + 4 <= n {
        let va = _mm256_cvtepi32_epi64(_mm_loadu_si128(a.as_ptr().add(i) as *const __m128i));
        let vb = _mm256_cvtepi32_epi64(_mm_loadu_si128(b.as_ptr().add(i) as *const __m128i));
        let x1 = _mm256_add_epi64(va, avx2_mul_rshr24_4(vs1, vb));
        let y1 = _mm256_add_epi64(vb, avx2_mul_rshr24_4(vs2, x1));
        let x2 = _mm256_add_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
        let ny1 = _mm256_sub_epi64(zero, y1);
        _mm_storeu_si128(
            a.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(x2),
        );
        _mm_storeu_si128(
            b.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(ny1),
        );
        i += 4;
    }
    while i < n {
        lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
        b[i] = b[i].wrapping_neg();
        i += 1;
    }
}

#[inline]
pub fn lift_butterfly_inv_const_fast(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vs1 = vdupq_n_s32(s1);
            let vs2 = vdupq_n_s32(s2);
            let mut i = 0;
            while i + 8 <= n {
                let va0 = vld1q_s32(a.as_ptr().add(i));
                let vb0 = vnegq_s32(vld1q_s32(b.as_ptr().add(i)));
                let va1 = vld1q_s32(a.as_ptr().add(i + 4));
                let vb1 = vnegq_s32(vld1q_s32(b.as_ptr().add(i + 4)));
                let (ra0, rb0, ra1, rb1) = neon_lift_inv8(va0, vb0, va1, vb1, vs1, vs2, vs1, vs2);
                vst1q_s32(a.as_mut_ptr().add(i), ra0);
                vst1q_s32(b.as_mut_ptr().add(i), rb0);
                vst1q_s32(a.as_mut_ptr().add(i + 4), ra1);
                vst1q_s32(b.as_mut_ptr().add(i + 4), rb1);
                i += 8;
            }
            while i + 4 <= n {
                let va = vld1q_s32(a.as_ptr().add(i));
                let vb = vnegq_s32(vld1q_s32(b.as_ptr().add(i)));
                let (ra, rb) = neon_lift_inv4(va, vb, vs1, vs2);
                vst1q_s32(a.as_mut_ptr().add(i), ra);
                vst1q_s32(b.as_mut_ptr().add(i), rb);
                i += 4;
            }
            while i < n {
                b[i] = b[i].wrapping_neg();
                lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_butterfly_inv_const_fast_avx2(a, b, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vs1 = i32x4_splat(s1);
            let vs2 = i32x4_splat(s2);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = i32x4_neg(v128_load(b.as_ptr().add(i) as *const v128));
                let x1 = i32x4_sub(va, wasm_mul_rshr24(vs1, vb));
                let y1 = i32x4_sub(vb, wasm_mul_rshr24(vs2, x1));
                let x2 = i32x4_sub(x1, wasm_mul_rshr24(vs1, y1));
                v128_store(a.as_mut_ptr().add(i) as *mut v128, x2);
                v128_store(b.as_mut_ptr().add(i) as *mut v128, y1);
                i += 4;
            }
            while i < n {
                b[i] = b[i].wrapping_neg();
                lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    lift_butterfly_inv_const(a, b, s1, s2);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_butterfly_inv_const_fast_avx2(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let vs1 = _mm256_set1_epi64x(s1 as i64);
    let vs2 = _mm256_set1_epi64x(s2 as i64);
    let zero = _mm256_setzero_si256();
    let mut i = 0;
    while i + 4 <= n {
        let va = _mm256_cvtepi32_epi64(_mm_loadu_si128(a.as_ptr().add(i) as *const __m128i));
        let vb_raw = _mm256_cvtepi32_epi64(_mm_loadu_si128(b.as_ptr().add(i) as *const __m128i));
        let vb = _mm256_sub_epi64(zero, vb_raw);
        let x1 = _mm256_sub_epi64(va, avx2_mul_rshr24_4(vs1, vb));
        let y1 = _mm256_sub_epi64(vb, avx2_mul_rshr24_4(vs2, x1));
        let x2 = _mm256_sub_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
        _mm_storeu_si128(
            a.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(x2),
        );
        _mm_storeu_si128(
            b.as_mut_ptr().add(i) as *mut __m128i,
            avx2_pack4_i64_to_i32(y1),
        );
        i += 4;
    }
    while i < n {
        b[i] = b[i].wrapping_neg();
        lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
        i += 1;
    }
}

#[inline]
pub fn lift_slice_fwd_flip_fast(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    for v in x.iter_mut() {
        *v = v.wrapping_neg();
    }
    for v in y.iter_mut() {
        *v = v.wrapping_neg();
    }
    lift_slice_fwd_noflip_fast(x, y, s1, s2);
}

#[inline]
pub fn lift_slice_inv_flip_fast(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    lift_slice_inv_noflip_fast(x, y, s1, s2);
    for v in x.iter_mut() {
        *v = v.wrapping_neg();
    }
    for v in y.iter_mut() {
        *v = v.wrapping_neg();
    }
}

/// Check whether all elements of `a` and `b` have magnitude `< (1 << shift_limit)` so
/// 32-bit SIMD arithmetic is 100% overflow-free without per-vector branch checks.
#[cfg(target_arch = "aarch64")]
#[inline]
fn slices_within_mask(a: &[i32], b: &[i32], bad_mask: u32) -> bool {
    let n = a.len();
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut acc = vdupq_n_s32(0);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_s32(a.as_ptr().add(i));
                let vb = vld1q_s32(b.as_ptr().add(i));
                let ma = veorq_s32(va, vshrq_n_s32::<31>(va));
                let mb = veorq_s32(vb, vshrq_n_s32::<31>(vb));
                acc = vorrq_s32(acc, vorrq_s32(ma, mb));
                i += 4;
            }
            let mut scalar =
                vmaxvq_u32(vandq_u32(vreinterpretq_u32_s32(acc), vdupq_n_u32(bad_mask)));
            while i < n {
                let va = a[i];
                let vb = b[i];
                scalar |= (((va ^ (va >> 31)) | (vb ^ (vb >> 31))) as u32) & bad_mask;
                i += 1;
            }
            return scalar == 0;
        }
    }
    #[allow(unreachable_code)]
    {
        let mut acc = 0u32;
        for i in 0..n {
            let va = a[i];
            let vb = b[i];
            acc |= ((va ^ (va >> 31)) | (vb ^ (vb >> 31))) as u32;
        }
        (acc & bad_mask) == 0
    }
}

/// Apply forward 3-shear lifting with per-element `(s1, s2)` (all `flip == false`) over contiguous slices.
pub fn lift_slice_fwd_noflip(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    let n = x.len();
    debug_assert_eq!(y.len(), n);
    debug_assert_eq!(s1.len(), n);
    debug_assert_eq!(s2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if n >= 4 && slices_within_mask(x, y, LIFT_SAFE_MASK) {
            let mut i = 0;
            unsafe {
                while i + 4 <= n {
                    let vx = vld1q_s32(x.as_ptr().add(i));
                    let vy = vld1q_s32(y.as_ptr().add(i));
                    let vs1 = vld1q_s32(s1.as_ptr().add(i));
                    let vs2 = vld1q_s32(s2.as_ptr().add(i));
                    let (rx, ry) = neon_lift_fwd4(vx, vy, vs1, vs2);
                    vst1q_s32(x.as_mut_ptr().add(i), rx);
                    vst1q_s32(y.as_mut_ptr().add(i), ry);
                    i += 4;
                }
            }
            while i < n {
                lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
                i += 1;
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_slice_fwd_noflip_avx2(x, y, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let mut i = 0;
        while i + 4 <= n {
            if i32_pair_safe4(&x[i..i + 4], &y[i..i + 4]) {
                unsafe {
                    let vx = v128_load(x.as_ptr().add(i) as *const v128);
                    let vy = v128_load(y.as_ptr().add(i) as *const v128);
                    let vs1 = v128_load(s1.as_ptr().add(i) as *const v128);
                    let vs2 = v128_load(s2.as_ptr().add(i) as *const v128);
                    let x1 = i32x4_add(vx, wasm_mul_rshr24(vs1, vy));
                    let y1 = i32x4_add(vy, wasm_mul_rshr24(vs2, x1));
                    let x2 = i32x4_add(x1, wasm_mul_rshr24(vs1, y1));
                    v128_store(x.as_mut_ptr().add(i) as *mut v128, x2);
                    v128_store(y.as_mut_ptr().add(i) as *mut v128, y1);
                }
            } else {
                for k in i..i + 4 {
                    lift_fwd_scalar_noflip(&mut x[k], &mut y[k], s1[k], s2[k]);
                }
            }
            i += 4;
        }
        while i < n {
            lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_slice_fwd_noflip_avx2(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    use std::arch::x86_64::*;
    let n = x.len();
    let mut i = 0;
    while i + 4 <= n {
        if i32_pair_safe4(&x[i..i + 4], &y[i..i + 4]) {
            let vx = _mm256_cvtepi32_epi64(_mm_loadu_si128(x.as_ptr().add(i) as *const __m128i));
            let vy = _mm256_cvtepi32_epi64(_mm_loadu_si128(y.as_ptr().add(i) as *const __m128i));
            let vs1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s1.as_ptr().add(i) as *const __m128i));
            let vs2 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s2.as_ptr().add(i) as *const __m128i));
            let x1 = _mm256_add_epi64(vx, avx2_mul_rshr24_4(vs1, vy));
            let y1 = _mm256_add_epi64(vy, avx2_mul_rshr24_4(vs2, x1));
            let x2 = _mm256_add_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
            _mm_storeu_si128(
                x.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(x2),
            );
            _mm_storeu_si128(
                y.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(y1),
            );
        } else {
            for k in i..i + 4 {
                lift_fwd_scalar_noflip(&mut x[k], &mut y[k], s1[k], s2[k]);
            }
        }
        i += 4;
    }
    while i < n {
        lift_fwd_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
        i += 1;
    }
}

/// Apply inverse 3-shear lifting with per-element `(s1, s2)` (all `flip == false`) over contiguous slices.
pub fn lift_slice_inv_noflip(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    let n = x.len();
    debug_assert_eq!(y.len(), n);
    debug_assert_eq!(s1.len(), n);
    debug_assert_eq!(s2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if n >= 4 && slices_within_mask(x, y, LIFT_SAFE_MASK) {
            let mut i = 0;
            unsafe {
                while i + 4 <= n {
                    let vx = vld1q_s32(x.as_ptr().add(i));
                    let vy = vld1q_s32(y.as_ptr().add(i));
                    let vs1 = vld1q_s32(s1.as_ptr().add(i));
                    let vs2 = vld1q_s32(s2.as_ptr().add(i));
                    let (rx, ry) = neon_lift_inv4(vx, vy, vs1, vs2);
                    vst1q_s32(x.as_mut_ptr().add(i), rx);
                    vst1q_s32(y.as_mut_ptr().add(i), ry);
                    i += 4;
                }
            }
            while i < n {
                lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
                i += 1;
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_slice_inv_noflip_avx2(x, y, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let mut i = 0;
        while i + 4 <= n {
            if i32_pair_safe4(&x[i..i + 4], &y[i..i + 4]) {
                unsafe {
                    let vx = v128_load(x.as_ptr().add(i) as *const v128);
                    let vy = v128_load(y.as_ptr().add(i) as *const v128);
                    let vs1 = v128_load(s1.as_ptr().add(i) as *const v128);
                    let vs2 = v128_load(s2.as_ptr().add(i) as *const v128);
                    let x1 = i32x4_sub(vx, wasm_mul_rshr24(vs1, vy));
                    let y1 = i32x4_sub(vy, wasm_mul_rshr24(vs2, x1));
                    let x2 = i32x4_sub(x1, wasm_mul_rshr24(vs1, y1));
                    v128_store(x.as_mut_ptr().add(i) as *mut v128, x2);
                    v128_store(y.as_mut_ptr().add(i) as *mut v128, y1);
                }
            } else {
                for k in i..i + 4 {
                    lift_inv_scalar_noflip(&mut x[k], &mut y[k], s1[k], s2[k]);
                }
            }
            i += 4;
        }
        while i < n {
            lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_slice_inv_noflip_avx2(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    use std::arch::x86_64::*;
    let n = x.len();
    let mut i = 0;
    while i + 4 <= n {
        if i32_pair_safe4(&x[i..i + 4], &y[i..i + 4]) {
            let vx = _mm256_cvtepi32_epi64(_mm_loadu_si128(x.as_ptr().add(i) as *const __m128i));
            let vy = _mm256_cvtepi32_epi64(_mm_loadu_si128(y.as_ptr().add(i) as *const __m128i));
            let vs1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s1.as_ptr().add(i) as *const __m128i));
            let vs2 = _mm256_cvtepi32_epi64(_mm_loadu_si128(s2.as_ptr().add(i) as *const __m128i));
            let x1 = _mm256_sub_epi64(vx, avx2_mul_rshr24_4(vs1, vy));
            let y1 = _mm256_sub_epi64(vy, avx2_mul_rshr24_4(vs2, x1));
            let x2 = _mm256_sub_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
            _mm_storeu_si128(
                x.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(x2),
            );
            _mm_storeu_si128(
                y.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(y1),
            );
        } else {
            for k in i..i + 4 {
                lift_inv_scalar_noflip(&mut x[k], &mut y[k], s1[k], s2[k]);
            }
        }
        i += 4;
    }
    while i < n {
        lift_inv_scalar_noflip(&mut x[i], &mut y[i], s1[i], s2[i]);
        i += 1;
    }
}

/// Apply forward unitary butterfly with constant rotor `(s1, s2)` (`flip == false`), negating output `b`:
/// `(a, b) -> R(-pi/4)*(a, b), b = -b`.
pub fn lift_butterfly_fwd_const(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if n >= 4 && slices_within_mask(a, b, LIFT_SAFE_MASK) {
            unsafe {
                let vs1 = vdupq_n_s32(s1);
                let vs2 = vdupq_n_s32(s2);
                let mut i = 0;
                while i + 4 <= n {
                    let va = vld1q_s32(a.as_ptr().add(i));
                    let vb = vld1q_s32(b.as_ptr().add(i));
                    let (ra, rb) = neon_lift_fwd4(va, vb, vs1, vs2);
                    vst1q_s32(a.as_mut_ptr().add(i), ra);
                    vst1q_s32(b.as_mut_ptr().add(i), vnegq_s32(rb));
                    i += 4;
                }
                while i < n {
                    lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                    b[i] = b[i].wrapping_neg();
                    i += 1;
                }
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_butterfly_fwd_const_avx2(a, b, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let vs1 = i32x4_splat(s1);
        let vs2 = i32x4_splat(s2);
        let mut i = 0;
        while i + 4 <= n {
            if i32_pair_safe4(&a[i..i + 4], &b[i..i + 4]) {
                unsafe {
                    let va = v128_load(a.as_ptr().add(i) as *const v128);
                    let vb = v128_load(b.as_ptr().add(i) as *const v128);
                    let x1 = i32x4_add(va, wasm_mul_rshr24(vs1, vb));
                    let y1 = i32x4_add(vb, wasm_mul_rshr24(vs2, x1));
                    let x2 = i32x4_add(x1, wasm_mul_rshr24(vs1, y1));
                    v128_store(a.as_mut_ptr().add(i) as *mut v128, x2);
                    v128_store(b.as_mut_ptr().add(i) as *mut v128, i32x4_neg(y1));
                }
            } else {
                for k in i..i + 4 {
                    lift_fwd_scalar_noflip(&mut a[k], &mut b[k], s1, s2);
                    b[k] = b[k].wrapping_neg();
                }
            }
            i += 4;
        }
        while i < n {
            lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
            b[i] = b[i].wrapping_neg();
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
        b[i] = b[i].wrapping_neg();
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_butterfly_fwd_const_avx2(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let vs1 = _mm256_set1_epi64x(s1 as i64);
    let vs2 = _mm256_set1_epi64x(s2 as i64);
    let zero = _mm256_setzero_si256();
    let mut i = 0;
    while i + 4 <= n {
        if i32_pair_safe4(&a[i..i + 4], &b[i..i + 4]) {
            let va = _mm256_cvtepi32_epi64(_mm_loadu_si128(a.as_ptr().add(i) as *const __m128i));
            let vb = _mm256_cvtepi32_epi64(_mm_loadu_si128(b.as_ptr().add(i) as *const __m128i));
            let x1 = _mm256_add_epi64(va, avx2_mul_rshr24_4(vs1, vb));
            let y1 = _mm256_add_epi64(vb, avx2_mul_rshr24_4(vs2, x1));
            let x2 = _mm256_add_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
            let ny1 = _mm256_sub_epi64(zero, y1);
            _mm_storeu_si128(
                a.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(x2),
            );
            _mm_storeu_si128(
                b.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(ny1),
            );
        } else {
            for k in i..i + 4 {
                lift_fwd_scalar_noflip(&mut a[k], &mut b[k], s1, s2);
                b[k] = b[k].wrapping_neg();
            }
        }
        i += 4;
    }
    while i < n {
        lift_fwd_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
        b[i] = b[i].wrapping_neg();
        i += 1;
    }
}

/// Apply inverse unitary butterfly with constant rotor `(s1, s2)` (`flip == false`), negating input `b`.
pub fn lift_butterfly_inv_const(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if n >= 4 && slices_within_mask(a, b, LIFT_SAFE_MASK) {
            unsafe {
                let vs1 = vdupq_n_s32(s1);
                let vs2 = vdupq_n_s32(s2);
                let mut i = 0;
                while i + 4 <= n {
                    let va = vld1q_s32(a.as_ptr().add(i));
                    let vb = vnegq_s32(vld1q_s32(b.as_ptr().add(i)));
                    let (ra, rb) = neon_lift_inv4(va, vb, vs1, vs2);
                    vst1q_s32(a.as_mut_ptr().add(i), ra);
                    vst1q_s32(b.as_mut_ptr().add(i), rb);
                    i += 4;
                }
                while i < n {
                    b[i] = b[i].wrapping_neg();
                    lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
                    i += 1;
                }
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lift_butterfly_inv_const_avx2(a, b, s1, s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let vs1 = i32x4_splat(s1);
        let vs2 = i32x4_splat(s2);
        let mut i = 0;
        while i + 4 <= n {
            if i32_pair_safe4(&a[i..i + 4], &b[i..i + 4]) {
                unsafe {
                    let va = v128_load(a.as_ptr().add(i) as *const v128);
                    let vb = i32x4_neg(v128_load(b.as_ptr().add(i) as *const v128));
                    let x1 = i32x4_sub(va, wasm_mul_rshr24(vs1, vb));
                    let y1 = i32x4_sub(vb, wasm_mul_rshr24(vs2, x1));
                    let x2 = i32x4_sub(x1, wasm_mul_rshr24(vs1, y1));
                    v128_store(a.as_mut_ptr().add(i) as *mut v128, x2);
                    v128_store(b.as_mut_ptr().add(i) as *mut v128, y1);
                }
            } else {
                for k in i..i + 4 {
                    b[k] = b[k].wrapping_neg();
                    lift_inv_scalar_noflip(&mut a[k], &mut b[k], s1, s2);
                }
            }
            i += 4;
        }
        while i < n {
            b[i] = b[i].wrapping_neg();
            lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
            i += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        b[i] = b[i].wrapping_neg();
        lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lift_butterfly_inv_const_avx2(a: &mut [i32], b: &mut [i32], s1: i32, s2: i32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let vs1 = _mm256_set1_epi64x(s1 as i64);
    let vs2 = _mm256_set1_epi64x(s2 as i64);
    let zero = _mm256_setzero_si256();
    let mut i = 0;
    while i + 4 <= n {
        if i32_pair_safe4(&a[i..i + 4], &b[i..i + 4]) {
            let va = _mm256_cvtepi32_epi64(_mm_loadu_si128(a.as_ptr().add(i) as *const __m128i));
            let vb_raw =
                _mm256_cvtepi32_epi64(_mm_loadu_si128(b.as_ptr().add(i) as *const __m128i));
            let vb = _mm256_sub_epi64(zero, vb_raw);
            let x1 = _mm256_sub_epi64(va, avx2_mul_rshr24_4(vs1, vb));
            let y1 = _mm256_sub_epi64(vb, avx2_mul_rshr24_4(vs2, x1));
            let x2 = _mm256_sub_epi64(x1, avx2_mul_rshr24_4(vs1, y1));
            _mm_storeu_si128(
                a.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(x2),
            );
            _mm_storeu_si128(
                b.as_mut_ptr().add(i) as *mut __m128i,
                avx2_pack4_i64_to_i32(y1),
            );
        } else {
            for k in i..i + 4 {
                b[k] = b[k].wrapping_neg();
                lift_inv_scalar_noflip(&mut a[k], &mut b[k], s1, s2);
            }
        }
        i += 4;
    }
    while i < n {
        b[i] = b[i].wrapping_neg();
        lift_inv_scalar_noflip(&mut a[i], &mut b[i], s1, s2);
        i += 1;
    }
}

/// Apply forward 3-shear lifting where ALL elements have `flip == true` (negate inputs before shearing).
pub fn lift_slice_fwd_flip(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    for v in x.iter_mut() {
        *v = v.wrapping_neg();
    }
    for v in y.iter_mut() {
        *v = v.wrapping_neg();
    }
    lift_slice_fwd_noflip(x, y, s1, s2);
}

/// Apply inverse 3-shear lifting where ALL elements have `flip == true` (negate outputs after shearing).
pub fn lift_slice_inv_flip(x: &mut [i32], y: &mut [i32], s1: &[i32], s2: &[i32]) {
    lift_slice_inv_noflip(x, y, s1, s2);
    for v in x.iter_mut() {
        *v = v.wrapping_neg();
    }
    for v in y.iter_mut() {
        *v = v.wrapping_neg();
    }
}

// ============================================================================
// 3. Floating-Point Radix-2 FFT Butterfly & Vector DSP Kernels
// ============================================================================

/// Vectorized complex Radix-2 FFT butterfly stage for `half >= 4`:
/// `tr = r1*c - i1*s; ti = r1*s + i1*c; r0' = r0+tr; i0' = i0+ti; r1' = r0-tr; i1' = i0-ti`.
#[allow(dead_code)]
#[inline]
pub fn fft_radix2_butterfly_slice(
    r0: &mut [f32],
    i0: &mut [f32],
    r1: &mut [f32],
    i1: &mut [f32],
    cos: &[f32],
    sin: &[f32],
) {
    let n = r0.len();
    debug_assert_eq!(i0.len(), n);
    debug_assert_eq!(r1.len(), n);
    debug_assert_eq!(i1.len(), n);
    debug_assert_eq!(cos.len(), n);
    debug_assert_eq!(sin.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let mut j = 0;
        while j + 4 <= n {
            unsafe {
                let vr0 = vld1q_f32(r0.as_ptr().add(j));
                let vi0 = vld1q_f32(i0.as_ptr().add(j));
                let vr1 = vld1q_f32(r1.as_ptr().add(j));
                let vi1 = vld1q_f32(i1.as_ptr().add(j));
                let vc = vld1q_f32(cos.as_ptr().add(j));
                let vs = vld1q_f32(sin.as_ptr().add(j));
                let tr = vfmsq_f32(vmulq_f32(vr1, vc), vi1, vs);
                let ti = vfmaq_f32(vmulq_f32(vr1, vs), vi1, vc);
                vst1q_f32(r0.as_mut_ptr().add(j), vaddq_f32(vr0, tr));
                vst1q_f32(i0.as_mut_ptr().add(j), vaddq_f32(vi0, ti));
                vst1q_f32(r1.as_mut_ptr().add(j), vsubq_f32(vr0, tr));
                vst1q_f32(i1.as_mut_ptr().add(j), vsubq_f32(vi0, ti));
            }
            j += 4;
        }
        while j < n {
            let c = cos[j];
            let s = sin[j];
            let tr = r1[j] * c - i1[j] * s;
            let ti = r1[j] * s + i1[j] * c;
            let a = r0[j];
            let b = i0[j];
            r0[j] = a + tr;
            i0[j] = b + ti;
            r1[j] = a - tr;
            i1[j] = b - ti;
            j += 1;
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            unsafe {
                fft_radix2_butterfly_avx2(r0, i0, r1, i1, cos, sin);
            }
            return;
        }
        unsafe {
            fft_radix2_butterfly_sse2(r0, i0, r1, i1, cos, sin);
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let mut j = 0;
        while j + 4 <= n {
            unsafe {
                let vr0 = v128_load(r0.as_ptr().add(j) as *const v128);
                let vi0 = v128_load(i0.as_ptr().add(j) as *const v128);
                let vr1 = v128_load(r1.as_ptr().add(j) as *const v128);
                let vi1 = v128_load(i1.as_ptr().add(j) as *const v128);
                let vc = v128_load(cos.as_ptr().add(j) as *const v128);
                let vs = v128_load(sin.as_ptr().add(j) as *const v128);
                let tr = f32x4_sub(f32x4_mul(vr1, vc), f32x4_mul(vi1, vs));
                let ti = f32x4_add(f32x4_mul(vr1, vs), f32x4_mul(vi1, vc));
                v128_store(r0.as_mut_ptr().add(j) as *mut v128, f32x4_add(vr0, tr));
                v128_store(i0.as_mut_ptr().add(j) as *mut v128, f32x4_add(vi0, ti));
                v128_store(r1.as_mut_ptr().add(j) as *mut v128, f32x4_sub(vr0, tr));
                v128_store(i1.as_mut_ptr().add(j) as *mut v128, f32x4_sub(vi0, ti));
            }
            j += 4;
        }
        while j < n {
            let c = cos[j];
            let s = sin[j];
            let tr = r1[j] * c - i1[j] * s;
            let ti = r1[j] * s + i1[j] * c;
            let a = r0[j];
            let b = i0[j];
            r0[j] = a + tr;
            i0[j] = b + ti;
            r1[j] = a - tr;
            i1[j] = b - ti;
            j += 1;
        }
        return;
    }

    #[allow(unreachable_code)]
    for j in 0..n {
        let c = cos[j];
        let s = sin[j];
        let tr = r1[j] * c - i1[j] * s;
        let ti = r1[j] * s + i1[j] * c;
        let a = r0[j];
        let b = i0[j];
        r0[j] = a + tr;
        i0[j] = b + ti;
        r1[j] = a - tr;
        i1[j] = b - ti;
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
#[target_feature(enable = "avx2,fma")]
unsafe fn fft_radix2_butterfly_avx2(
    r0: &mut [f32],
    i0: &mut [f32],
    r1: &mut [f32],
    i1: &mut [f32],
    cos: &[f32],
    sin: &[f32],
) {
    use std::arch::x86_64::*;
    let n = r0.len();
    let mut j = 0;
    while j + 8 <= n {
        let vr0 = _mm256_loadu_ps(r0.as_ptr().add(j));
        let vi0 = _mm256_loadu_ps(i0.as_ptr().add(j));
        let vr1 = _mm256_loadu_ps(r1.as_ptr().add(j));
        let vi1 = _mm256_loadu_ps(i1.as_ptr().add(j));
        let vc = _mm256_loadu_ps(cos.as_ptr().add(j));
        let vs = _mm256_loadu_ps(sin.as_ptr().add(j));
        let tr = _mm256_fnmadd_ps(vi1, vs, _mm256_mul_ps(vr1, vc));
        let ti = _mm256_fmadd_ps(vi1, vc, _mm256_mul_ps(vr1, vs));
        _mm256_storeu_ps(r0.as_mut_ptr().add(j), _mm256_add_ps(vr0, tr));
        _mm256_storeu_ps(i0.as_mut_ptr().add(j), _mm256_add_ps(vi0, ti));
        _mm256_storeu_ps(r1.as_mut_ptr().add(j), _mm256_sub_ps(vr0, tr));
        _mm256_storeu_ps(i1.as_mut_ptr().add(j), _mm256_sub_ps(vi0, ti));
        j += 8;
    }
    if j < n {
        fft_radix2_butterfly_sse2(
            &mut r0[j..],
            &mut i0[j..],
            &mut r1[j..],
            &mut i1[j..],
            &cos[j..],
            &sin[j..],
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
#[target_feature(enable = "sse2")]
unsafe fn fft_radix2_butterfly_sse2(
    r0: &mut [f32],
    i0: &mut [f32],
    r1: &mut [f32],
    i1: &mut [f32],
    cos: &[f32],
    sin: &[f32],
) {
    use std::arch::x86_64::*;
    let n = r0.len();
    let mut j = 0;
    while j + 4 <= n {
        let vr0 = _mm_loadu_ps(r0.as_ptr().add(j));
        let vi0 = _mm_loadu_ps(i0.as_ptr().add(j));
        let vr1 = _mm_loadu_ps(r1.as_ptr().add(j));
        let vi1 = _mm_loadu_ps(i1.as_ptr().add(j));
        let vc = _mm_loadu_ps(cos.as_ptr().add(j));
        let vs = _mm_loadu_ps(sin.as_ptr().add(j));
        let tr = _mm_sub_ps(_mm_mul_ps(vr1, vc), _mm_mul_ps(vi1, vs));
        let ti = _mm_add_ps(_mm_mul_ps(vr1, vs), _mm_mul_ps(vi1, vc));
        _mm_storeu_ps(r0.as_mut_ptr().add(j), _mm_add_ps(vr0, tr));
        _mm_storeu_ps(i0.as_mut_ptr().add(j), _mm_add_ps(vi0, ti));
        _mm_storeu_ps(r1.as_mut_ptr().add(j), _mm_sub_ps(vr0, tr));
        _mm_storeu_ps(i1.as_mut_ptr().add(j), _mm_sub_ps(vi0, ti));
        j += 4;
    }
    while j < n {
        let c = cos[j];
        let s = sin[j];
        let tr = r1[j] * c - i1[j] * s;
        let ti = r1[j] * s + i1[j] * c;
        let a = r0[j];
        let b = i0[j];
        r0[j] = a + tr;
        i0[j] = b + ti;
        r1[j] = a - tr;
        i1[j] = b - ti;
        j += 1;
    }
}

// ============================================================================
// 4. L1 Distance over 32-Byte Vectors (Acoustic TSP & LBG Envelope VQ)
// ============================================================================

/// Exact L1 distance (`sum |a[i] - b[i]|`) over 32-byte arrays.
/// Uses `_mm256_sad_epu8` (AVX2), `_mm_sad_epu8` (SSE2), `vabdq_u8`+`vaddlvq_u16` (NEON), or WASM `simd128`.
#[inline]
pub fn l1_dist_u8_32(a: &[u8; 32], b: &[u8; 32]) -> u32 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let a0 = vld1q_u8(a.as_ptr());
        let b0 = vld1q_u8(b.as_ptr());
        let a1 = vld1q_u8(a.as_ptr().add(16));
        let b1 = vld1q_u8(b.as_ptr().add(16));
        let d0 = vabdq_u8(a0, b0);
        let d1 = vabdq_u8(a1, b1);
        let s16 = vpadalq_u8(vpaddlq_u8(d0), d1);
        return vaddlvq_u16(s16);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            return unsafe { l1_dist_u8_32_avx2(a, b) };
        }
        return unsafe { l1_dist_u8_32_sse2(a, b) };
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    unsafe {
        use core::arch::wasm32::*;
        let a0 = v128_load(a.as_ptr() as *const v128);
        let b0 = v128_load(b.as_ptr() as *const v128);
        let a1 = v128_load(a.as_ptr().add(16) as *const v128);
        let b1 = v128_load(b.as_ptr().add(16) as *const v128);
        let d0 = v128_or(u8x16_sub_sat(a0, b0), u8x16_sub_sat(b0, a0));
        let d1 = v128_or(u8x16_sub_sat(a1, b1), u8x16_sub_sat(b1, a1));
        let p = i16x8_add(
            i16x8_extadd_pairwise_u8x16(d0),
            i16x8_extadd_pairwise_u8x16(d1),
        );
        let q = i32x4_extadd_pairwise_i16x8(p);
        let sum = i32x4_extract_lane::<0>(q)
            + i32x4_extract_lane::<1>(q)
            + i32x4_extract_lane::<2>(q)
            + i32x4_extract_lane::<3>(q);
        return sum as u32;
    }

    #[allow(unreachable_code)]
    {
        let mut d = 0u32;
        for i in 0..32 {
            d += (a[i] as i32 - b[i] as i32).unsigned_abs();
        }
        d
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn l1_dist_u8_32_avx2(a: &[u8; 32], b: &[u8; 32]) -> u32 {
    use std::arch::x86_64::*;
    let va = _mm256_loadu_si256(a.as_ptr() as *const __m256i);
    let vb = _mm256_loadu_si256(b.as_ptr() as *const __m256i);
    let sad = _mm256_sad_epu8(va, vb);
    let lo = _mm256_castsi256_si128(sad);
    let hi = _mm256_extracti128_si256(sad, 1);
    let sum128 = _mm_add_epi64(lo, hi);
    let hi64 = _mm_srli_si128(sum128, 8);
    _mm_cvtsi128_si32(_mm_add_epi64(sum128, hi64)) as u32
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn l1_dist_u8_32_sse2(a: &[u8; 32], b: &[u8; 32]) -> u32 {
    use std::arch::x86_64::*;
    let a0 = _mm_loadu_si128(a.as_ptr() as *const __m128i);
    let b0 = _mm_loadu_si128(b.as_ptr() as *const __m128i);
    let a1 = _mm_loadu_si128(a.as_ptr().add(16) as *const __m128i);
    let b1 = _mm_loadu_si128(b.as_ptr().add(16) as *const __m128i);
    let s = _mm_add_epi64(_mm_sad_epu8(a0, b0), _mm_sad_epu8(a1, b1));
    let hi = _mm_srli_si128(s, 8);
    _mm_cvtsi128_si32(_mm_add_epi64(s, hi)) as u32
}

// ============================================================================
// 5. Float DSP Vector Kernels (Spatial, Psycho, PCM Conversion, Autocorrelation)
// ============================================================================

/// Fast vectorized `i32 -> f32` scaled and clamped to `[-1.0, 1.0]`.
pub fn pcm_i32_to_f32_into(src: &[i32], scale: f32, dst: &mut [f32]) {
    let n = src.len();
    debug_assert_eq!(dst.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vscale = vdupq_n_f32(scale);
            let vlo = vdupq_n_f32(-1.0);
            let vhi = vdupq_n_f32(1.0);
            let mut i = 0;
            while i + 8 <= n {
                let s0 = vcvtq_f32_s32(vld1q_s32(src.as_ptr().add(i)));
                let s1 = vcvtq_f32_s32(vld1q_s32(src.as_ptr().add(i + 4)));
                let f0 = vminq_f32(vmaxq_f32(vmulq_f32(s0, vscale), vlo), vhi);
                let f1 = vminq_f32(vmaxq_f32(vmulq_f32(s1, vscale), vlo), vhi);
                vst1q_f32(dst.as_mut_ptr().add(i), f0);
                vst1q_f32(dst.as_mut_ptr().add(i + 4), f1);
                i += 8;
            }
            while i < n {
                dst[i] = (src[i] as f32 * scale).clamp(-1.0, 1.0);
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                pcm_i32_to_f32_avx2(src, scale, dst);
            }
            return;
        }
        unsafe {
            pcm_i32_to_f32_sse2(src, scale, dst);
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vscale = f32x4_splat(scale);
            let vlo = f32x4_splat(-1.0);
            let vhi = f32x4_splat(1.0);
            let mut i = 0;
            while i + 4 <= n {
                let s = f32x4_convert_i32x4(v128_load(src.as_ptr().add(i) as *const v128));
                let f = f32x4_pmin(f32x4_pmax(f32x4_mul(s, vscale), vlo), vhi);
                v128_store(dst.as_mut_ptr().add(i) as *mut v128, f);
                i += 4;
            }
            while i < n {
                dst[i] = (src[i] as f32 * scale).clamp(-1.0, 1.0);
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        dst[i] = (src[i] as f32 * scale).clamp(-1.0, 1.0);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcm_i32_to_f32_avx2(src: &[i32], scale: f32, dst: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = src.len();
    let vscale = _mm256_set1_ps(scale);
    let vlo = _mm256_set1_ps(-1.0);
    let vhi = _mm256_set1_ps(1.0);
    let mut i = 0;
    while i + 8 <= n {
        let s = _mm256_cvtepi32_ps(_mm256_loadu_si256(src.as_ptr().add(i) as *const __m256i));
        let f = _mm256_min_ps(_mm256_max_ps(_mm256_mul_ps(s, vscale), vlo), vhi);
        _mm256_storeu_ps(dst.as_mut_ptr().add(i), f);
        i += 8;
    }
    while i < n {
        dst[i] = (src[i] as f32 * scale).clamp(-1.0, 1.0);
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn pcm_i32_to_f32_sse2(src: &[i32], scale: f32, dst: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = src.len();
    let vscale = _mm_set1_ps(scale);
    let vlo = _mm_set1_ps(-1.0);
    let vhi = _mm_set1_ps(1.0);
    let mut i = 0;
    while i + 4 <= n {
        let s = _mm_cvtepi32_ps(_mm_loadu_si128(src.as_ptr().add(i) as *const __m128i));
        let f = _mm_min_ps(_mm_max_ps(_mm_mul_ps(s, vscale), vlo), vhi);
        _mm_storeu_ps(dst.as_mut_ptr().add(i), f);
        i += 4;
    }
    while i < n {
        dst[i] = (src[i] as f32 * scale).clamp(-1.0, 1.0);
        i += 1;
    }
}

/// Vectorized reversible Mid/Side integer lifting (`S = L - R, M = R + (S >> 1) = floor((L + R) / 2)`).
/// Overflow-free and 100% bit-exact for ALL `(L: i32, R: i32)` pairs across every ISA.
pub fn lossless_ms_forward_simd(left: &mut [i32], right: &mut [i32]) {
    let n = left.len();
    debug_assert_eq!(right.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // vhaddq_s32(L, R) computes exact floor((L + R) / 2) = R + ((L - R) >> 1) in infinite precision!
        unsafe {
            let mut i = 0;
            while i + 8 <= n {
                let vl0 = vld1q_s32(left.as_ptr().add(i));
                let vr0 = vld1q_s32(right.as_ptr().add(i));
                let vl1 = vld1q_s32(left.as_ptr().add(i + 4));
                let vr1 = vld1q_s32(right.as_ptr().add(i + 4));
                let s0 = vsubq_s32(vl0, vr0);
                let m0 = vhaddq_s32(vl0, vr0);
                let s1 = vsubq_s32(vl1, vr1);
                let m1 = vhaddq_s32(vl1, vr1);
                vst1q_s32(left.as_mut_ptr().add(i), m0);
                vst1q_s32(right.as_mut_ptr().add(i), s0);
                vst1q_s32(left.as_mut_ptr().add(i + 4), m1);
                vst1q_s32(right.as_mut_ptr().add(i + 4), s1);
                i += 8;
            }
            while i < n {
                let s = (left[i] as i64) - (right[i] as i64);
                let m = (right[i] as i64) + (s >> 1);
                left[i] = m as i32;
                right[i] = s as i32;
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lossless_ms_forward_avx2(left, right);
            }
            return;
        }
        unsafe {
            lossless_ms_forward_sse2(left, right);
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        // Branchless overflow-free identity: floor((L + R) / 2) = (L >> 1) + (R >> 1) + (L & R & 1).
        unsafe {
            let one = i32x4_splat(1);
            let mut i = 0;
            while i + 4 <= n {
                let vl = v128_load(left.as_ptr().add(i) as *const v128);
                let vr = v128_load(right.as_ptr().add(i) as *const v128);
                let s = i32x4_sub(vl, vr);
                let carry = v128_and(v128_and(vl, vr), one);
                let m = i32x4_add(i32x4_add(i32x4_shr(vl, 1), i32x4_shr(vr, 1)), carry);
                v128_store(left.as_mut_ptr().add(i) as *mut v128, m);
                v128_store(right.as_mut_ptr().add(i) as *mut v128, s);
                i += 4;
            }
            while i < n {
                let s = (left[i] as i64) - (right[i] as i64);
                let m = (right[i] as i64) + (s >> 1);
                left[i] = m as i32;
                right[i] = s as i32;
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for (l, r) in left.iter_mut().zip(right.iter_mut()) {
        let s = (*l as i64) - (*r as i64);
        let m = (*r as i64) + (s >> 1);
        *l = m as i32;
        *r = s as i32;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lossless_ms_forward_avx2(left: &mut [i32], right: &mut [i32]) {
    use std::arch::x86_64::*;
    let n = left.len();
    let one = _mm256_set1_epi32(1);
    let mut i = 0;
    while i + 8 <= n {
        let vl = _mm256_loadu_si256(left.as_ptr().add(i) as *const __m256i);
        let vr = _mm256_loadu_si256(right.as_ptr().add(i) as *const __m256i);
        let s = _mm256_sub_epi32(vl, vr);
        let carry = _mm256_and_si256(_mm256_and_si256(vl, vr), one);
        let m = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_srai_epi32(vl, 1), _mm256_srai_epi32(vr, 1)),
            carry,
        );
        _mm256_storeu_si256(left.as_mut_ptr().add(i) as *mut __m256i, m);
        _mm256_storeu_si256(right.as_mut_ptr().add(i) as *mut __m256i, s);
        i += 8;
    }
    if i < n {
        lossless_ms_forward_sse2(&mut left[i..], &mut right[i..]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn lossless_ms_forward_sse2(left: &mut [i32], right: &mut [i32]) {
    use std::arch::x86_64::*;
    let n = left.len();
    let one = _mm_set1_epi32(1);
    let mut i = 0;
    while i + 4 <= n {
        let vl = _mm_loadu_si128(left.as_ptr().add(i) as *const __m128i);
        let vr = _mm_loadu_si128(right.as_ptr().add(i) as *const __m128i);
        let s = _mm_sub_epi32(vl, vr);
        let carry = _mm_and_si128(_mm_and_si128(vl, vr), one);
        let m = _mm_add_epi32(
            _mm_add_epi32(_mm_srai_epi32(vl, 1), _mm_srai_epi32(vr, 1)),
            carry,
        );
        _mm_storeu_si128(left.as_mut_ptr().add(i) as *mut __m128i, m);
        _mm_storeu_si128(right.as_mut_ptr().add(i) as *mut __m128i, s);
        i += 4;
    }
    while i < n {
        let s = (left[i] as i64) - (right[i] as i64);
        let m = (right[i] as i64) + (s >> 1);
        left[i] = m as i32;
        right[i] = s as i32;
        i += 1;
    }
}

/// Vectorized inverse Mid/Side integer lifting (`R = M - (S >> 1), L = R + S`).
/// Note: Because `S` is already `i32`, `S >> 1` and wrapping add/sub are 100% bit-exact for ALL `i32` values!
pub fn lossless_ms_inverse_simd(mid: &mut [i32], side: &mut [i32]) {
    let n = mid.len();
    debug_assert_eq!(side.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut i = 0;
            while i + 8 <= n {
                let vm0 = vld1q_s32(mid.as_ptr().add(i));
                let vs0 = vld1q_s32(side.as_ptr().add(i));
                let vm1 = vld1q_s32(mid.as_ptr().add(i + 4));
                let vs1 = vld1q_s32(side.as_ptr().add(i + 4));
                let r0 = vsubq_s32(vm0, vshrq_n_s32::<1>(vs0));
                let l0 = vaddq_s32(r0, vs0);
                let r1 = vsubq_s32(vm1, vshrq_n_s32::<1>(vs1));
                let l1 = vaddq_s32(r1, vs1);
                vst1q_s32(mid.as_mut_ptr().add(i), l0);
                vst1q_s32(side.as_mut_ptr().add(i), r0);
                vst1q_s32(mid.as_mut_ptr().add(i + 4), l1);
                vst1q_s32(side.as_mut_ptr().add(i + 4), r1);
                i += 8;
            }
            while i < n {
                let sv = side[i];
                let r = mid[i].wrapping_sub(sv >> 1);
                mid[i] = r.wrapping_add(sv);
                side[i] = r;
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                lossless_ms_inverse_avx2(mid, side);
            }
            return;
        }
        unsafe {
            lossless_ms_inverse_sse2(mid, side);
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut i = 0;
            while i + 4 <= n {
                let vm = v128_load(mid.as_ptr().add(i) as *const v128);
                let vs = v128_load(side.as_ptr().add(i) as *const v128);
                let r = i32x4_sub(vm, i32x4_shr(vs, 1));
                let l = i32x4_add(r, vs);
                v128_store(mid.as_mut_ptr().add(i) as *mut v128, l);
                v128_store(side.as_mut_ptr().add(i) as *mut v128, r);
                i += 4;
            }
            while i < n {
                let sv = side[i];
                let r = mid[i].wrapping_sub(sv >> 1);
                mid[i] = r.wrapping_add(sv);
                side[i] = r;
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for (m, s) in mid.iter_mut().zip(side.iter_mut()) {
        let sv = *s;
        let r = m.wrapping_sub(sv >> 1);
        *m = r.wrapping_add(sv);
        *s = r;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lossless_ms_inverse_avx2(mid: &mut [i32], side: &mut [i32]) {
    use std::arch::x86_64::*;
    let n = mid.len();
    let mut i = 0;
    while i + 8 <= n {
        let vm = _mm256_loadu_si256(mid.as_ptr().add(i) as *const __m256i);
        let vs = _mm256_loadu_si256(side.as_ptr().add(i) as *const __m256i);
        let r = _mm256_sub_epi32(vm, _mm256_srai_epi32(vs, 1));
        let l = _mm256_add_epi32(r, vs);
        _mm256_storeu_si256(mid.as_mut_ptr().add(i) as *mut __m256i, l);
        _mm256_storeu_si256(side.as_mut_ptr().add(i) as *mut __m256i, r);
        i += 8;
    }
    if i < n {
        lossless_ms_inverse_sse2(&mut mid[i..], &mut side[i..]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn lossless_ms_inverse_sse2(mid: &mut [i32], side: &mut [i32]) {
    use std::arch::x86_64::*;
    let n = mid.len();
    let mut i = 0;
    while i + 4 <= n {
        let vm = _mm_loadu_si128(mid.as_ptr().add(i) as *const __m128i);
        let vs = _mm_loadu_si128(side.as_ptr().add(i) as *const __m128i);
        let r = _mm_sub_epi32(vm, _mm_srai_epi32(vs, 1));
        let l = _mm_add_epi32(r, vs);
        _mm_storeu_si128(mid.as_mut_ptr().add(i) as *mut __m128i, l);
        _mm_storeu_si128(side.as_mut_ptr().add(i) as *mut __m128i, r);
        i += 4;
    }
    while i < n {
        let sv = side[i];
        let r = mid[i].wrapping_sub(sv >> 1);
        mid[i] = r.wrapping_add(sv);
        side[i] = r;
        i += 1;
    }
}

/// Fast stereo orthogonal M/S rotation `(L, R) -> ((L+R)/sqrt2, (L-R)/sqrt2)` (self-inverse).
pub fn ms_ortho_f32_inplace(a: &mut [f32], b: &mut [f32]) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);
    #[allow(unused_variables)]
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let k = vdupq_n_f32(inv_sqrt2);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_f32(a.as_ptr().add(i));
                let vb = vld1q_f32(b.as_ptr().add(i));
                vst1q_f32(a.as_mut_ptr().add(i), vmulq_f32(vaddq_f32(va, vb), k));
                vst1q_f32(b.as_mut_ptr().add(i), vmulq_f32(vsubq_f32(va, vb), k));
                i += 4;
            }
            while i < n {
                let x = a[i];
                let y = b[i];
                a[i] = (x + y) * inv_sqrt2;
                b[i] = (x - y) * inv_sqrt2;
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                ms_ortho_f32_avx2(a, b);
            }
            return;
        }
        unsafe {
            ms_ortho_f32_sse2(a, b);
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let k = f32x4_splat(inv_sqrt2);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = v128_load(b.as_ptr().add(i) as *const v128);
                v128_store(
                    a.as_mut_ptr().add(i) as *mut v128,
                    f32x4_mul(f32x4_add(va, vb), k),
                );
                v128_store(
                    b.as_mut_ptr().add(i) as *mut v128,
                    f32x4_mul(f32x4_sub(va, vb), k),
                );
                i += 4;
            }
            while i < n {
                let x = a[i];
                let y = b[i];
                a[i] = (x + y) * inv_sqrt2;
                b[i] = (x - y) * inv_sqrt2;
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        let x = a[i];
        let y = b[i];
        a[i] = (x + y) * inv_sqrt2;
        b[i] = (x - y) * inv_sqrt2;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn ms_ortho_f32_avx2(a: &mut [f32], b: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = a.len();
    let k = _mm256_set1_ps(std::f32::consts::FRAC_1_SQRT_2);
    let mut i = 0;
    while i + 8 <= n {
        let va = _mm256_loadu_ps(a.as_ptr().add(i));
        let vb = _mm256_loadu_ps(b.as_ptr().add(i));
        _mm256_storeu_ps(
            a.as_mut_ptr().add(i),
            _mm256_mul_ps(_mm256_add_ps(va, vb), k),
        );
        _mm256_storeu_ps(
            b.as_mut_ptr().add(i),
            _mm256_mul_ps(_mm256_sub_ps(va, vb), k),
        );
        i += 8;
    }
    while i < n {
        let x = a[i];
        let y = b[i];
        a[i] = (x + y) * std::f32::consts::FRAC_1_SQRT_2;
        b[i] = (x - y) * std::f32::consts::FRAC_1_SQRT_2;
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn ms_ortho_f32_sse2(a: &mut [f32], b: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = a.len();
    let k = _mm_set1_ps(std::f32::consts::FRAC_1_SQRT_2);
    let mut i = 0;
    while i + 4 <= n {
        let va = _mm_loadu_ps(a.as_ptr().add(i));
        let vb = _mm_loadu_ps(b.as_ptr().add(i));
        _mm_storeu_ps(a.as_mut_ptr().add(i), _mm_mul_ps(_mm_add_ps(va, vb), k));
        _mm_storeu_ps(b.as_mut_ptr().add(i), _mm_mul_ps(_mm_sub_ps(va, vb), k));
        i += 4;
    }
    while i < n {
        let x = a[i];
        let y = b[i];
        a[i] = (x + y) * std::f32::consts::FRAC_1_SQRT_2;
        b[i] = (x - y) * std::f32::consts::FRAC_1_SQRT_2;
        i += 1;
    }
}

/// Compute `(dot(a, b), sum_sq(a))` in a single SIMD pass.
#[inline]
pub fn dot_and_norm_f32(a: &[f32], b: &[f32]) -> (f32, f32) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut vdot = vdupq_n_f32(0.0);
            let mut vnorm = vdupq_n_f32(0.0);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_f32(a.as_ptr().add(i));
                let vb = vld1q_f32(b.as_ptr().add(i));
                vdot = vfmaq_f32(vdot, va, vb);
                vnorm = vfmaq_f32(vnorm, va, va);
                i += 4;
            }
            let mut dot = vaddvq_f32(vdot);
            let mut norm = vaddvq_f32(vnorm);
            while i < n {
                dot += a[i] * b[i];
                norm += a[i] * a[i];
                i += 1;
            }
            return (dot, norm);
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { dot_and_norm_f32_avx2(a, b) };
        }
        if n >= 4 {
            return unsafe { dot_and_norm_f32_sse2(a, b) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut vdot = f32x4_splat(0.0);
            let mut vnorm = f32x4_splat(0.0);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = v128_load(b.as_ptr().add(i) as *const v128);
                vdot = f32x4_add(vdot, f32x4_mul(va, vb));
                vnorm = f32x4_add(vnorm, f32x4_mul(va, va));
                i += 4;
            }
            let mut dot = f32x4_extract_lane::<0>(vdot)
                + f32x4_extract_lane::<1>(vdot)
                + f32x4_extract_lane::<2>(vdot)
                + f32x4_extract_lane::<3>(vdot);
            let mut norm = f32x4_extract_lane::<0>(vnorm)
                + f32x4_extract_lane::<1>(vnorm)
                + f32x4_extract_lane::<2>(vnorm)
                + f32x4_extract_lane::<3>(vnorm);
            while i < n {
                dot += a[i] * b[i];
                norm += a[i] * a[i];
                i += 1;
            }
            return (dot, norm);
        }
    }

    #[allow(unreachable_code)]
    {
        let mut dot = 0.0f32;
        let mut norm = 0.0f32;
        for i in 0..n {
            dot += a[i] * b[i];
            norm += a[i] * a[i];
        }
        (dot, norm)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_and_norm_f32_avx2(a: &[f32], b: &[f32]) -> (f32, f32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let mut vdot = _mm256_setzero_ps();
    let mut vnorm = _mm256_setzero_ps();
    let mut i = 0;
    while i + 8 <= n {
        let va = _mm256_loadu_ps(a.as_ptr().add(i));
        let vb = _mm256_loadu_ps(b.as_ptr().add(i));
        vdot = _mm256_fmadd_ps(va, vb, vdot);
        vnorm = _mm256_fmadd_ps(va, va, vnorm);
        i += 8;
    }
    let hsum = |v: __m256| -> f32 {
        let lo = _mm256_castps256_ps128(v);
        let hi = _mm256_extractf128_ps(v, 1);
        let s = _mm_add_ps(lo, hi);
        let sh = _mm_movehl_ps(s, s);
        let s2 = _mm_add_ps(s, sh);
        let sh2 = _mm_shuffle_ps(s2, s2, 1);
        _mm_cvtss_f32(_mm_add_ss(s2, sh2))
    };
    let mut dot = hsum(vdot);
    let mut norm = hsum(vnorm);
    if i + 4 <= n {
        let va = _mm_loadu_ps(a.as_ptr().add(i));
        let vb = _mm_loadu_ps(b.as_ptr().add(i));
        let pd = _mm_mul_ps(va, vb);
        let pn = _mm_mul_ps(va, va);
        let sd = _mm_add_ps(pd, _mm_movehl_ps(pd, pd));
        let sn = _mm_add_ps(pn, _mm_movehl_ps(pn, pn));
        dot += _mm_cvtss_f32(_mm_add_ss(sd, _mm_shuffle_ps(sd, sd, 1)));
        norm += _mm_cvtss_f32(_mm_add_ss(sn, _mm_shuffle_ps(sn, sn, 1)));
        i += 4;
    }
    while i < n {
        dot += a[i] * b[i];
        norm += a[i] * a[i];
        i += 1;
    }
    (dot, norm)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn dot_and_norm_f32_sse2(a: &[f32], b: &[f32]) -> (f32, f32) {
    use std::arch::x86_64::*;
    let n = a.len();
    let mut vdot = _mm_setzero_ps();
    let mut vnorm = _mm_setzero_ps();
    let mut i = 0;
    while i + 4 <= n {
        let va = _mm_loadu_ps(a.as_ptr().add(i));
        let vb = _mm_loadu_ps(b.as_ptr().add(i));
        vdot = _mm_add_ps(vdot, _mm_mul_ps(va, vb));
        vnorm = _mm_add_ps(vnorm, _mm_mul_ps(va, va));
        i += 4;
    }
    let sd = _mm_add_ps(vdot, _mm_movehl_ps(vdot, vdot));
    let sn = _mm_add_ps(vnorm, _mm_movehl_ps(vnorm, vnorm));
    let mut dot = _mm_cvtss_f32(_mm_add_ss(sd, _mm_shuffle_ps(sd, sd, 1)));
    let mut norm = _mm_cvtss_f32(_mm_add_ss(sn, _mm_shuffle_ps(sn, sn, 1)));
    while i < n {
        dot += a[i] * b[i];
        norm += a[i] * a[i];
        i += 1;
    }
    (dot, norm)
}

/// Compute `sum(a[i]^2)` via SIMD.
#[inline]
pub fn sum_sq_f32(a: &[f32]) -> f32 {
    #[allow(unused_variables)]
    let n = a.len();
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut acc = vdupq_n_f32(0.0);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_f32(a.as_ptr().add(i));
                acc = vfmaq_f32(acc, va, va);
                i += 4;
            }
            let mut s = vaddvq_f32(acc);
            while i < n {
                s += a[i] * a[i];
                i += 1;
            }
            return s;
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { sum_sq_f32_avx2(a) };
        }
        if n >= 4 {
            return unsafe { sum_sq_f32_sse2(a) };
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut acc = f32x4_splat(0.0);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                acc = f32x4_add(acc, f32x4_mul(va, va));
                i += 4;
            }
            let mut s = f32x4_extract_lane::<0>(acc)
                + f32x4_extract_lane::<1>(acc)
                + f32x4_extract_lane::<2>(acc)
                + f32x4_extract_lane::<3>(acc);
            while i < n {
                s += a[i] * a[i];
                i += 1;
            }
            return s;
        }
    }
    #[allow(unreachable_code)]
    {
        let mut s = 0.0f32;
        for &v in a {
            s += v * v;
        }
        s
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn sum_sq_f32_avx2(a: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let mut acc = _mm256_setzero_ps();
    let mut i = 0;
    while i + 8 <= n {
        let va = _mm256_loadu_ps(a.as_ptr().add(i));
        acc = _mm256_fmadd_ps(va, va, acc);
        i += 8;
    }
    let lo = _mm256_castps256_ps128(acc);
    let hi = _mm256_extractf128_ps(acc, 1);
    let s4 = _mm_add_ps(lo, hi);
    let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
    let mut s = _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)));
    while i < n {
        s += a[i] * a[i];
        i += 1;
    }
    s
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn sum_sq_f32_sse2(a: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let mut acc = _mm_setzero_ps();
    let mut i = 0;
    while i + 4 <= n {
        let va = _mm_loadu_ps(a.as_ptr().add(i));
        acc = _mm_add_ps(acc, _mm_mul_ps(va, va));
        i += 4;
    }
    let s2 = _mm_add_ps(acc, _mm_movehl_ps(acc, acc));
    let mut s = _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)));
    while i < n {
        s += a[i] * a[i];
        i += 1;
    }
    s
}

/// Vectorized `dst[i] += alpha * src[i]`.
#[inline]
pub fn axpy_f32(dst: &mut [f32], src: &[f32], alpha: f32) {
    let n = dst.len();
    debug_assert_eq!(src.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let va = vdupq_n_f32(alpha);
            let mut i = 0;
            while i + 4 <= n {
                let vd = vld1q_f32(dst.as_ptr().add(i));
                let vs = vld1q_f32(src.as_ptr().add(i));
                vst1q_f32(dst.as_mut_ptr().add(i), vfmaq_f32(vd, vs, va));
                i += 4;
            }
            while i < n {
                dst[i] += alpha * src[i];
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            unsafe {
                axpy_f32_avx2(dst, src, alpha);
            }
            return;
        }
        if n >= 4 {
            unsafe {
                axpy_f32_sse2(dst, src, alpha);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let va = f32x4_splat(alpha);
            let mut i = 0;
            while i + 4 <= n {
                let vd = v128_load(dst.as_ptr().add(i) as *const v128);
                let vs = v128_load(src.as_ptr().add(i) as *const v128);
                v128_store(
                    dst.as_mut_ptr().add(i) as *mut v128,
                    f32x4_add(vd, f32x4_mul(vs, va)),
                );
                i += 4;
            }
            while i < n {
                dst[i] += alpha * src[i];
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        dst[i] += alpha * src[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn axpy_f32_avx2(dst: &mut [f32], src: &[f32], alpha: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let va = _mm256_set1_ps(alpha);
    let mut i = 0;
    while i + 8 <= n {
        let vd = _mm256_loadu_ps(dst.as_ptr().add(i));
        let vs = _mm256_loadu_ps(src.as_ptr().add(i));
        _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_fmadd_ps(vs, va, vd));
        i += 8;
    }
    if i + 4 <= n {
        let va4 = _mm_set1_ps(alpha);
        let vd = _mm_loadu_ps(dst.as_ptr().add(i));
        let vs = _mm_loadu_ps(src.as_ptr().add(i));
        _mm_storeu_ps(dst.as_mut_ptr().add(i), _mm_fmadd_ps(vs, va4, vd));
        i += 4;
    }
    while i < n {
        dst[i] += alpha * src[i];
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn axpy_f32_sse2(dst: &mut [f32], src: &[f32], alpha: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let va = _mm_set1_ps(alpha);
    let mut i = 0;
    while i + 4 <= n {
        let vd = _mm_loadu_ps(dst.as_ptr().add(i));
        let vs = _mm_loadu_ps(src.as_ptr().add(i));
        _mm_storeu_ps(dst.as_mut_ptr().add(i), _mm_add_ps(vd, _mm_mul_ps(vs, va)));
        i += 4;
    }
    while i < n {
        dst[i] += alpha * src[i];
        i += 1;
    }
}

/// Vectorized `dst[i] *= gain`.
#[inline]
pub fn scale_f32(dst: &mut [f32], gain: f32) {
    #[allow(unused_variables)]
    let n = dst.len();
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vg = vdupq_n_f32(gain);
            let mut i = 0;
            while i + 4 <= n {
                let vd = vld1q_f32(dst.as_ptr().add(i));
                vst1q_f32(dst.as_mut_ptr().add(i), vmulq_f32(vd, vg));
                i += 4;
            }
            while i < n {
                dst[i] *= gain;
                i += 1;
            }
        }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                scale_f32_avx2(dst, gain);
            }
            return;
        }
        if n >= 4 {
            unsafe {
                scale_f32_sse2(dst, gain);
            }
            return;
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vg = f32x4_splat(gain);
            let mut i = 0;
            while i + 4 <= n {
                let vd = v128_load(dst.as_ptr().add(i) as *const v128);
                v128_store(dst.as_mut_ptr().add(i) as *mut v128, f32x4_mul(vd, vg));
                i += 4;
            }
            while i < n {
                dst[i] *= gain;
                i += 1;
            }
        }
        return;
    }
    #[allow(unreachable_code)]
    for v in dst.iter_mut() {
        *v *= gain;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scale_f32_avx2(dst: &mut [f32], gain: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let vg = _mm256_set1_ps(gain);
    let mut i = 0;
    while i + 8 <= n {
        let vd = _mm256_loadu_ps(dst.as_ptr().add(i));
        _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_mul_ps(vd, vg));
        i += 8;
    }
    while i < n {
        dst[i] *= gain;
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scale_f32_sse2(dst: &mut [f32], gain: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let vg = _mm_set1_ps(gain);
    let mut i = 0;
    while i + 4 <= n {
        let vd = _mm_loadu_ps(dst.as_ptr().add(i));
        _mm_storeu_ps(dst.as_mut_ptr().add(i), _mm_mul_ps(vd, vg));
        i += 4;
    }
    while i < n {
        dst[i] *= gain;
        i += 1;
    }
}

/// Vectorized order-8 autocorrelation `r[0..=8]` of windowed `f64` samples (for Levinson-Durbin LPC-8).
pub fn autocorr_lpc8_f64(win: &[f64]) -> [f64; 9] {
    let n = win.len();
    let mut r = [0.0f64; 9];

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            for lag in 0..=8 {
                let mut acc0 = vdupq_n_f64(0.0);
                let mut acc1 = vdupq_n_f64(0.0);
                let mut i = lag;
                let a = win.as_ptr();
                while i + 4 <= n {
                    let x0 = vld1q_f64(a.add(i));
                    let y0 = vld1q_f64(a.add(i - lag));
                    let x1 = vld1q_f64(a.add(i + 2));
                    let y1 = vld1q_f64(a.add(i + 2 - lag));
                    acc0 = vfmaq_f64(acc0, x0, y0);
                    acc1 = vfmaq_f64(acc1, x1, y1);
                    i += 4;
                }
                let mut s = vaddvq_f64(vaddq_f64(acc0, acc1));
                while i < n {
                    s += win[i] * win[i - lag];
                    i += 1;
                }
                r[lag] = s;
            }
        }
        return r;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { autocorr_lpc8_f64_avx2(win) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            for lag in 0..=8 {
                let mut acc = f64x2_splat(0.0);
                let mut i = lag;
                let a = win.as_ptr();
                while i + 2 <= n {
                    let x = v128_load(a.add(i) as *const v128);
                    let y = v128_load(a.add(i - lag) as *const v128);
                    acc = f64x2_add(acc, f64x2_mul(x, y));
                    i += 2;
                }
                let mut s = f64x2_extract_lane::<0>(acc) + f64x2_extract_lane::<1>(acc);
                while i < n {
                    s += win[i] * win[i - lag];
                    i += 1;
                }
                r[lag] = s;
            }
        }
        return r;
    }

    #[allow(unreachable_code)]
    {
        for lag in 0..=8 {
            let mut s = 0.0f64;
            for i in lag..n {
                s += win[i] * win[i - lag];
            }
            r[lag] = s;
        }
        r
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn autocorr_lpc8_f64_avx2(win: &[f64]) -> [f64; 9] {
    use std::arch::x86_64::*;
    let n = win.len();
    let mut r = [0.0f64; 9];
    let a = win.as_ptr();
    for lag in 0..=8 {
        let mut acc = _mm256_setzero_pd();
        let mut i = lag;
        while i + 4 <= n {
            let x = _mm256_loadu_pd(a.add(i));
            let y = _mm256_loadu_pd(a.add(i - lag));
            acc = _mm256_fmadd_pd(x, y, acc);
            i += 4;
        }
        let lo = _mm256_castpd256_pd128(acc);
        let hi = _mm256_extractf128_pd(acc, 1);
        let sum2 = _mm_add_pd(lo, hi);
        let sh = _mm_unpackhi_pd(sum2, sum2);
        let mut s = _mm_cvtsd_f64(_mm_add_sd(sum2, sh));
        while i < n {
            s += win[i] * win[i - lag];
            i += 1;
        }
        r[lag] = s;
    }
    r
}

/// Bit-exact 8-tap integer dot product `sum_{m=0..8} (h[m] as i64) * (q[m] as i64)` via SIMD.
#[inline(always)]
pub fn lpc8_dot_i32(h: &[i32; 8], q: &[i32; 8]) -> i64 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let h0 = vld1q_s32(h.as_ptr());
        let h1 = vld1q_s32(h.as_ptr().add(4));
        let q0 = vld1q_s32(q.as_ptr());
        let q1 = vld1q_s32(q.as_ptr().add(4));
        let acc = vmlal_high_s32(vmull_s32(vget_low_s32(h0), vget_low_s32(q0)), h0, q0);
        let acc = vmlal_s32(acc, vget_low_s32(h1), vget_low_s32(q1));
        let acc = vmlal_high_s32(acc, h1, q1);
        return vaddvq_s64(acc);
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    unsafe {
        use core::arch::wasm32::*;
        let h0 = v128_load(h.as_ptr() as *const v128);
        let h1 = v128_load(h.as_ptr().add(4) as *const v128);
        let q0 = v128_load(q.as_ptr() as *const v128);
        let q1 = v128_load(q.as_ptr().add(4) as *const v128);
        let p0 = i64x2_add(
            i64x2_extmul_low_i32x4(h0, q0),
            i64x2_extmul_high_i32x4(h0, q0),
        );
        let p1 = i64x2_add(
            i64x2_extmul_low_i32x4(h1, q1),
            i64x2_extmul_high_i32x4(h1, q1),
        );
        let s = i64x2_add(p0, p1);
        return i64x2_extract_lane::<0>(s) + i64x2_extract_lane::<1>(s);
    }
    #[allow(unreachable_code)]
    {
        (h[0] as i64) * (q[0] as i64)
            + (h[1] as i64) * (q[1] as i64)
            + (h[2] as i64) * (q[2] as i64)
            + (h[3] as i64) * (q[3] as i64)
            + (h[4] as i64) * (q[4] as i64)
            + (h[5] as i64) * (q[5] as i64)
            + (h[6] as i64) * (q[6] as i64)
            + (h[7] as i64) * (q[7] as i64)
    }
}

/// Vectorized block LPC-8 encoder for `s >= 8`: computes 4 predictions in parallel with exact `i64`
/// 8-tap FIR, stores ZigZag residuals into `out_zz[..len]`, and returns exact L1 residual cost.
pub fn lpc8_encode_block_simd(
    samples: &[i32],
    s: usize,
    len: usize,
    q_rev: &[i32; 8],
    out_zz: &mut [u32],
) -> u64 {
    debug_assert!(s >= 8 && s + len <= samples.len());
    debug_assert!(out_zz.len() >= len);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vq_lo = [
                vdup_n_s32(q_rev[0]),
                vdup_n_s32(q_rev[1]),
                vdup_n_s32(q_rev[2]),
                vdup_n_s32(q_rev[3]),
                vdup_n_s32(q_rev[4]),
                vdup_n_s32(q_rev[5]),
                vdup_n_s32(q_rev[6]),
                vdup_n_s32(q_rev[7]),
            ];
            let vq_hi = [
                vdupq_n_s32(q_rev[0]),
                vdupq_n_s32(q_rev[1]),
                vdupq_n_s32(q_rev[2]),
                vdupq_n_s32(q_rev[3]),
                vdupq_n_s32(q_rev[4]),
                vdupq_n_s32(q_rev[5]),
                vdupq_n_s32(q_rev[6]),
                vdupq_n_s32(q_rev[7]),
            ];
            let base = samples.as_ptr().add(s - 8);
            let mut cost_acc = vdupq_n_u64(0);
            let mut i = 0;
            if len >= 4 {
                let mut w0 = vld1q_s32(base);
                let mut w1 = vld1q_s32(base.add(4));
                while i + 4 <= len {
                    let w2 = vld1q_s32(base.add(i + 8));
                    let t1 = vextq_s32::<1>(w0, w1);
                    let t2 = vextq_s32::<2>(w0, w1);
                    let t3 = vextq_s32::<3>(w0, w1);
                    let t5 = vextq_s32::<1>(w1, w2);
                    let t6 = vextq_s32::<2>(w1, w2);
                    let t7 = vextq_s32::<3>(w1, w2);

                    let mut alo = vmull_s32(vget_low_s32(w0), vq_lo[0]);
                    let mut ahi = vmull_high_s32(w0, vq_hi[0]);
                    alo = vmlal_s32(alo, vget_low_s32(t1), vq_lo[1]);
                    ahi = vmlal_high_s32(ahi, t1, vq_hi[1]);
                    alo = vmlal_s32(alo, vget_low_s32(t2), vq_lo[2]);
                    ahi = vmlal_high_s32(ahi, t2, vq_hi[2]);
                    alo = vmlal_s32(alo, vget_low_s32(t3), vq_lo[3]);
                    ahi = vmlal_high_s32(ahi, t3, vq_hi[3]);
                    alo = vmlal_s32(alo, vget_low_s32(w1), vq_lo[4]);
                    ahi = vmlal_high_s32(ahi, w1, vq_hi[4]);
                    alo = vmlal_s32(alo, vget_low_s32(t5), vq_lo[5]);
                    ahi = vmlal_high_s32(ahi, t5, vq_hi[5]);
                    alo = vmlal_s32(alo, vget_low_s32(t6), vq_lo[6]);
                    ahi = vmlal_high_s32(ahi, t6, vq_hi[6]);
                    alo = vmlal_s32(alo, vget_low_s32(t7), vq_lo[7]);
                    ahi = vmlal_high_s32(ahi, t7, vq_hi[7]);

                    let plo = vrshrn_n_s64::<10>(alo);
                    let phi = vrshrn_n_s64::<10>(ahi);
                    let pred = vcombine_s32(plo, phi);
                    let res = vsubq_s32(w2, pred);
                    let zz = vreinterpretq_u32_s32(veorq_s32(
                        vshlq_n_s32::<1>(res),
                        vshrq_n_s32::<31>(res),
                    ));
                    vst1q_u32(out_zz.as_mut_ptr().add(i), zz);

                    let dlo = vabsq_s64(vsubl_s32(vget_low_s32(w2), plo));
                    let dhi = vabsq_s64(vsubl_high_s32(w2, pred));
                    cost_acc = vaddq_u64(cost_acc, vreinterpretq_u64_s64(vaddq_s64(dlo, dhi)));

                    w0 = w1;
                    w1 = w2;
                    i += 4;
                }
            }
            let mut cost = vaddvq_u64(cost_acc);
            while i < len {
                let v = samples[s + i];
                let win: &[i32; 8] = samples[s + i - 8..s + i].try_into().unwrap();
                let pred = ((lpc8_dot_i32(win, q_rev) + 512) >> 10) as i32;
                cost += ((v as i64) - (pred as i64)).unsigned_abs();
                let d = v.wrapping_sub(pred);
                out_zz[i] = ((d << 1) ^ (d >> 31)) as u32;
                i += 1;
            }
            return cost;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if len >= 4 && std::is_x86_feature_detected!("avx2") {
            return unsafe { lpc8_encode_block_avx2(samples, s, len, q_rev, out_zz) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vq = [
                i32x4_splat(q_rev[0]),
                i32x4_splat(q_rev[1]),
                i32x4_splat(q_rev[2]),
                i32x4_splat(q_rev[3]),
                i32x4_splat(q_rev[4]),
                i32x4_splat(q_rev[5]),
                i32x4_splat(q_rev[6]),
                i32x4_splat(q_rev[7]),
            ];
            let half = i64x2_splat(512);
            let base = samples.as_ptr().add(s - 8);
            let mut cost_acc = i64x2_splat(0);
            let mut i = 0;
            while i + 4 <= len {
                let mut alo = half;
                let mut ahi = half;
                for m in 0..8 {
                    let xm = v128_load(base.add(i + m) as *const v128);
                    alo = i64x2_add(alo, i64x2_extmul_low_i32x4(xm, vq[m]));
                    ahi = i64x2_add(ahi, i64x2_extmul_high_i32x4(xm, vq[m]));
                }
                let plo = i64x2_shr(alo, 10);
                let phi = i64x2_shr(ahi, 10);
                let pred = i32x4_shuffle::<0, 2, 4, 6>(plo, phi);
                let vv = v128_load(base.add(i + 8) as *const v128);
                let res = i32x4_sub(vv, pred);
                let zz = v128_xor(i32x4_shl(res, 1), i32x4_shr(res, 31));
                v128_store(out_zz.as_mut_ptr().add(i) as *mut v128, zz);

                let dlo = i64x2_abs(i64x2_sub(
                    i64x2_extend_low_i32x4(vv),
                    i64x2_extend_low_i32x4(pred),
                ));
                let dhi = i64x2_abs(i64x2_sub(
                    i64x2_extend_high_i32x4(vv),
                    i64x2_extend_high_i32x4(pred),
                ));
                cost_acc = i64x2_add(cost_acc, i64x2_add(dlo, dhi));
                i += 4;
            }
            let mut cost = (i64x2_extract_lane::<0>(cost_acc) as u64)
                + (i64x2_extract_lane::<1>(cost_acc) as u64);
            while i < len {
                let v = samples[s + i];
                let win: &[i32; 8] = samples[s + i - 8..s + i].try_into().unwrap();
                let pred = ((lpc8_dot_i32(win, q_rev) + 512) >> 10) as i32;
                cost += ((v as i64) - (pred as i64)).unsigned_abs();
                let d = v.wrapping_sub(pred);
                out_zz[i] = ((d << 1) ^ (d >> 31)) as u32;
                i += 1;
            }
            return cost;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut cost = 0u64;
        for i in 0..len {
            let v = samples[s + i];
            let win: &[i32; 8] = samples[s + i - 8..s + i].try_into().unwrap();
            let pred = ((lpc8_dot_i32(win, q_rev) + 512) >> 10) as i32;
            cost += ((v as i64) - (pred as i64)).unsigned_abs();
            let d = v.wrapping_sub(pred);
            out_zz[i] = ((d << 1) ^ (d >> 31)) as u32;
        }
        cost
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lpc8_encode_block_avx2(
    samples: &[i32],
    s: usize,
    len: usize,
    q_rev: &[i32; 8],
    out_zz: &mut [u32],
) -> u64 {
    use std::arch::x86_64::*;
    let vq = [
        _mm256_set1_epi64x(q_rev[0] as i64),
        _mm256_set1_epi64x(q_rev[1] as i64),
        _mm256_set1_epi64x(q_rev[2] as i64),
        _mm256_set1_epi64x(q_rev[3] as i64),
        _mm256_set1_epi64x(q_rev[4] as i64),
        _mm256_set1_epi64x(q_rev[5] as i64),
        _mm256_set1_epi64x(q_rev[6] as i64),
        _mm256_set1_epi64x(q_rev[7] as i64),
    ];
    let bias_plus_half = _mm256_set1_epi64x((1i64 << 62) + 512);
    let unbias = _mm256_set1_epi64x(1i64 << (62 - 10));
    let zero = _mm256_setzero_si256();
    let mut cost_acc = _mm256_setzero_si256();
    let base = samples.as_ptr().add(s - 8);
    let mut i = 0;
    while i + 4 <= len {
        let mut acc = bias_plus_half;
        for m in 0..8 {
            let xm = _mm256_cvtepi32_epi64(_mm_loadu_si128(base.add(i + m) as *const __m128i));
            acc = _mm256_add_epi64(acc, _mm256_mul_epi32(xm, vq[m]));
        }
        let pred64 = _mm256_sub_epi64(_mm256_srli_epi64(acc, 10), unbias);
        let pred32 = avx2_pack4_i64_to_i32(pred64);
        let vv32 = _mm_loadu_si128(base.add(i + 8) as *const __m128i);
        let res32 = _mm_sub_epi32(vv32, pred32);
        let zz = _mm_xor_si128(_mm_slli_epi32(res32, 1), _mm_srai_epi32(res32, 31));
        _mm_storeu_si128(out_zz.as_mut_ptr().add(i) as *mut __m128i, zz);

        let diff64 = _mm256_sub_epi64(_mm256_cvtepi32_epi64(vv32), _mm256_cvtepi32_epi64(pred32));
        let sign = _mm256_cmpgt_epi64(zero, diff64);
        let abs64 = _mm256_sub_epi64(_mm256_xor_si256(diff64, sign), sign);
        cost_acc = _mm256_add_epi64(cost_acc, abs64);
        i += 4;
    }
    let s128 = _mm_add_epi64(
        _mm256_castsi256_si128(cost_acc),
        _mm256_extracti128_si256(cost_acc, 1),
    );
    let mut cost = _mm_cvtsi128_si64(_mm_add_epi64(s128, _mm_srli_si128(s128, 8))) as u64;
    while i < len {
        let v = samples[s + i];
        let win: &[i32; 8] = samples[s + i - 8..s + i].try_into().unwrap();
        let pred = ((lpc8_dot_i32(win, q_rev) + 512) >> 10) as i32;
        cost += ((v as i64) - (pred as i64)).unsigned_abs();
        let d = v.wrapping_sub(pred);
        out_zz[i] = ((d << 1) ^ (d >> 31)) as u32;
        i += 1;
    }
    cost
}

/// Vectorized block LPC-8 decoder for `s >= 8` with register-pinned `q_rev` coefficients.
pub fn lpc8_decode_block_simd(out_chan: &mut [i32], s: usize, zz: &[u32], q_rev: &[i32; 8]) {
    let len = zz.len();
    debug_assert!(s >= 8 && s + len <= out_chan.len());

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let q0 = vld1q_s32(q_rev.as_ptr());
            let q1 = vld1q_s32(q_rev.as_ptr().add(4));
            let q0_lo = vget_low_s32(q0);
            let q1_lo = vget_low_s32(q1);
            let base = out_chan.as_mut_ptr().add(s);
            for i in 0..len {
                let h0 = vld1q_s32(base.add(i).sub(8));
                let h1 = vld1q_s32(base.add(i).sub(4));
                let acc = vmlal_high_s32(vmull_s32(vget_low_s32(h0), q0_lo), h0, q0);
                let acc = vmlal_s32(acc, vget_low_s32(h1), q1_lo);
                let acc = vmlal_high_s32(acc, h1, q1);
                let pred = ((vaddvq_s64(acc) + 512) >> 10) as i32;
                let u = *zz.get_unchecked(i);
                let res = ((u >> 1) as i32) ^ -((u & 1) as i32);
                *base.add(i) = res.wrapping_add(pred);
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            unsafe {
                lpc8_decode_block_avx2(out_chan, s, zz, q_rev);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let q0 = v128_load(q_rev.as_ptr() as *const v128);
            let q1 = v128_load(q_rev.as_ptr().add(4) as *const v128);
            let base = out_chan.as_mut_ptr().add(s);
            for i in 0..len {
                let h0 = v128_load(base.add(i).sub(8) as *const v128);
                let h1 = v128_load(base.add(i).sub(4) as *const v128);
                let p0 = i64x2_add(
                    i64x2_extmul_low_i32x4(h0, q0),
                    i64x2_extmul_high_i32x4(h0, q0),
                );
                let p1 = i64x2_add(
                    i64x2_extmul_low_i32x4(h1, q1),
                    i64x2_extmul_high_i32x4(h1, q1),
                );
                let sum = i64x2_add(p0, p1);
                let acc = i64x2_extract_lane::<0>(sum) + i64x2_extract_lane::<1>(sum);
                let pred = ((acc + 512) >> 10) as i32;
                let u = *zz.get_unchecked(i);
                let res = ((u >> 1) as i32) ^ -((u & 1) as i32);
                *base.add(i) = res.wrapping_add(pred);
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..len {
        let win: &[i32; 8] = out_chan[s + i - 8..s + i].try_into().unwrap();
        let pred = ((lpc8_dot_i32(win, q_rev) + 512) >> 10) as i32;
        let u = zz[i];
        let res = ((u >> 1) as i32) ^ -((u & 1) as i32);
        out_chan[s + i] = res.wrapping_add(pred);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lpc8_decode_block_avx2(out_chan: &mut [i32], s: usize, zz: &[u32], q_rev: &[i32; 8]) {
    use std::arch::x86_64::*;
    let q0 = _mm256_cvtepi32_epi64(_mm_loadu_si128(q_rev.as_ptr() as *const __m128i));
    let q1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(q_rev.as_ptr().add(4) as *const __m128i));
    let base = out_chan.as_mut_ptr().add(s);
    for (i, &u) in zz.iter().enumerate() {
        let h0 = _mm256_cvtepi32_epi64(_mm_loadu_si128(base.add(i).sub(8) as *const __m128i));
        let h1 = _mm256_cvtepi32_epi64(_mm_loadu_si128(base.add(i).sub(4) as *const __m128i));
        let sum = _mm256_add_epi64(_mm256_mul_epi32(h0, q0), _mm256_mul_epi32(h1, q1));
        let s128 = _mm_add_epi64(
            _mm256_castsi256_si128(sum),
            _mm256_extracti128_si256(sum, 1),
        );
        let acc = _mm_cvtsi128_si64(_mm_add_epi64(s128, _mm_srli_si128(s128, 8)));
        let pred = ((acc + 512) >> 10) as i32;
        let res = ((u >> 1) as i32) ^ -((u & 1) as i32);
        *base.add(i) = res.wrapping_add(pred);
    }
}

/// Bit-exact L1 norm of `a[i] - b[i]` (`sum |(a[i] as i64) - (b[i] as i64)|`).
#[inline]
pub fn sad_i32_diff(a: &[i32], b: &[i32]) -> u64 {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut acc = vdupq_n_u64(0);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_s32(a.as_ptr().add(i));
                let vb = vld1q_s32(b.as_ptr().add(i));
                let d_lo = vabsq_s64(vsubl_s32(vget_low_s32(va), vget_low_s32(vb)));
                let d_hi = vabsq_s64(vsubl_high_s32(va, vb));
                acc = vaddq_u64(acc, vreinterpretq_u64_s64(vaddq_s64(d_lo, d_hi)));
                i += 4;
            }
            let mut s = vaddvq_u64(acc);
            while i < n {
                s += ((a[i] as i64) - (b[i] as i64)).unsigned_abs();
                i += 1;
            }
            return s;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            return unsafe { sad_i32_diff_avx2(a, b) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut acc = i64x2_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = v128_load(b.as_ptr().add(i) as *const v128);
                let d_lo = i64x2_abs(i64x2_sub(
                    i64x2_extend_low_i32x4(va),
                    i64x2_extend_low_i32x4(vb),
                ));
                let d_hi = i64x2_abs(i64x2_sub(
                    i64x2_extend_high_i32x4(va),
                    i64x2_extend_high_i32x4(vb),
                ));
                acc = i64x2_add(acc, i64x2_add(d_lo, d_hi));
                i += 4;
            }
            let mut s =
                (i64x2_extract_lane::<0>(acc) as u64) + (i64x2_extract_lane::<1>(acc) as u64);
            while i < n {
                s += ((a[i] as i64) - (b[i] as i64)).unsigned_abs();
                i += 1;
            }
            return s;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut s = 0u64;
        for i in 0..n {
            s += ((a[i] as i64) - (b[i] as i64)).unsigned_abs();
        }
        s
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sad_i32_diff_avx2(a: &[i32], b: &[i32]) -> u64 {
    use std::arch::x86_64::*;
    let n = a.len();
    let safe_mask = _mm256_set1_epi32(0xC000_0000u32 as i32);
    let mut s = 0u64;
    let mut i = 0;
    while i + 8 <= n {
        let va = _mm256_loadu_si256(a.as_ptr().add(i) as *const __m256i);
        let vb = _mm256_loadu_si256(b.as_ptr().add(i) as *const __m256i);
        let mag = _mm256_or_si256(
            _mm256_xor_si256(va, _mm256_srai_epi32(va, 31)),
            _mm256_xor_si256(vb, _mm256_srai_epi32(vb, 31)),
        );
        if _mm256_testz_si256(mag, safe_mask) != 0 {
            let d = _mm256_abs_epi32(_mm256_sub_epi32(va, vb));
            let lo = _mm256_cvtepu32_epi64(_mm256_castsi256_si128(d));
            let hi = _mm256_cvtepu32_epi64(_mm256_extracti128_si256(d, 1));
            let sum = _mm256_add_epi64(lo, hi);
            let s128 = _mm_add_epi64(
                _mm256_castsi256_si128(sum),
                _mm256_extracti128_si256(sum, 1),
            );
            let s64 = _mm_add_epi64(s128, _mm_srli_si128(s128, 8));
            s += _mm_cvtsi128_si64(s64) as u64;
        } else {
            for k in i..i + 8 {
                s += ((a[k] as i64) - (b[k] as i64)).unsigned_abs();
            }
        }
        i += 8;
    }
    while i < n {
        s += ((a[i] as i64) - (b[i] as i64)).unsigned_abs();
        i += 1;
    }
    s
}

/// Bit-exact L1 norm of `a[i] + b[i]` (`sum |(a[i] as i64) + (b[i] as i64)|`).
#[inline]
pub fn sad_i32_sum(a: &[i32], b: &[i32]) -> u64 {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut acc = vdupq_n_u64(0);
            let mut i = 0;
            while i + 4 <= n {
                let va = vld1q_s32(a.as_ptr().add(i));
                let vb = vld1q_s32(b.as_ptr().add(i));
                let s_lo = vabsq_s64(vaddl_s32(vget_low_s32(va), vget_low_s32(vb)));
                let s_hi = vabsq_s64(vaddl_high_s32(va, vb));
                acc = vaddq_u64(acc, vreinterpretq_u64_s64(vaddq_s64(s_lo, s_hi)));
                i += 4;
            }
            let mut s = vaddvq_u64(acc);
            while i < n {
                s += ((a[i] as i64) + (b[i] as i64)).unsigned_abs();
                i += 1;
            }
            return s;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            return unsafe { sad_i32_sum_avx2(a, b) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut acc = i64x2_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let va = v128_load(a.as_ptr().add(i) as *const v128);
                let vb = v128_load(b.as_ptr().add(i) as *const v128);
                let s_lo = i64x2_abs(i64x2_add(
                    i64x2_extend_low_i32x4(va),
                    i64x2_extend_low_i32x4(vb),
                ));
                let s_hi = i64x2_abs(i64x2_add(
                    i64x2_extend_high_i32x4(va),
                    i64x2_extend_high_i32x4(vb),
                ));
                acc = i64x2_add(acc, i64x2_add(s_lo, s_hi));
                i += 4;
            }
            let mut s =
                (i64x2_extract_lane::<0>(acc) as u64) + (i64x2_extract_lane::<1>(acc) as u64);
            while i < n {
                s += ((a[i] as i64) + (b[i] as i64)).unsigned_abs();
                i += 1;
            }
            return s;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut s = 0u64;
        for i in 0..n {
            s += ((a[i] as i64) + (b[i] as i64)).unsigned_abs();
        }
        s
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sad_i32_sum_avx2(a: &[i32], b: &[i32]) -> u64 {
    use std::arch::x86_64::*;
    let n = a.len();
    let safe_mask = _mm256_set1_epi32(0xC000_0000u32 as i32);
    let mut s = 0u64;
    let mut i = 0;
    while i + 8 <= n {
        let va = _mm256_loadu_si256(a.as_ptr().add(i) as *const __m256i);
        let vb = _mm256_loadu_si256(b.as_ptr().add(i) as *const __m256i);
        let mag = _mm256_or_si256(
            _mm256_xor_si256(va, _mm256_srai_epi32(va, 31)),
            _mm256_xor_si256(vb, _mm256_srai_epi32(vb, 31)),
        );
        if _mm256_testz_si256(mag, safe_mask) != 0 {
            let d = _mm256_abs_epi32(_mm256_add_epi32(va, vb));
            let lo = _mm256_cvtepu32_epi64(_mm256_castsi256_si128(d));
            let hi = _mm256_cvtepu32_epi64(_mm256_extracti128_si256(d, 1));
            let sum = _mm256_add_epi64(lo, hi);
            let s128 = _mm_add_epi64(
                _mm256_castsi256_si128(sum),
                _mm256_extracti128_si256(sum, 1),
            );
            let s64 = _mm_add_epi64(s128, _mm_srli_si128(s128, 8));
            s += _mm_cvtsi128_si64(s64) as u64;
        } else {
            for k in i..i + 8 {
                s += ((a[k] as i64) + (b[k] as i64)).unsigned_abs();
            }
        }
        i += 8;
    }
    while i < n {
        s += ((a[i] as i64) + (b[i] as i64)).unsigned_abs();
        i += 1;
    }
    s
}

/// Fast SIMD `match_length` for LZ77: checks first 8 bytes via scalar `u64`, then vectors for long runs.
#[inline]
pub fn match_length_fast(buf: &[u8], a: usize, b: usize, max_len: usize) -> usize {
    let mut l = 0usize;
    let ptr = buf.as_ptr();

    // Fast path for the common short match (< 8 bytes): avoids SIMD setup overhead.
    if l + 8 <= max_len {
        let va = unsafe { ptr.add(a).cast::<u64>().read_unaligned() };
        let vb = unsafe { ptr.add(b).cast::<u64>().read_unaligned() };
        if va != vb {
            let diff = (va ^ vb).to_le();
            return (diff.trailing_zeros() as usize) >> 3;
        }
        l = 8;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if max_len - l >= 32 && std::is_x86_feature_detected!("avx2") {
            return unsafe { match_length_avx2_tail(ptr, a, b, l, max_len) };
        }
        if max_len - l >= 16 {
            return unsafe { match_length_sse2_tail(ptr, a, b, l, max_len) };
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        while l + 16 <= max_len {
            unsafe {
                let va = vld1q_u8(ptr.add(a + l));
                let vb = vld1q_u8(ptr.add(b + l));
                let diff = veorq_u8(va, vb);
                if vmaxvq_u32(vreinterpretq_u32_u8(diff)) != 0 {
                    let lo = vgetq_lane_u64::<0>(vreinterpretq_u64_u8(diff)).to_le();
                    if lo != 0 {
                        return l + ((lo.trailing_zeros() as usize) >> 3);
                    }
                    let hi = vgetq_lane_u64::<1>(vreinterpretq_u64_u8(diff)).to_le();
                    return l + 8 + ((hi.trailing_zeros() as usize) >> 3);
                }
            }
            l += 16;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        while l + 16 <= max_len {
            unsafe {
                let va = v128_load(ptr.add(a + l) as *const v128);
                let vb = v128_load(ptr.add(b + l) as *const v128);
                let eq = i8x16_eq(va, vb);
                let mask = i8x16_bitmask(eq) as u32;
                if mask != 0xFFFF {
                    return l + ((!mask).trailing_zeros() as usize);
                }
            }
            l += 16;
        }
    }

    while l + 8 <= max_len {
        let va = unsafe { ptr.add(a + l).cast::<u64>().read_unaligned() };
        let vb = unsafe { ptr.add(b + l).cast::<u64>().read_unaligned() };
        if va != vb {
            let diff = (va ^ vb).to_le();
            return l + ((diff.trailing_zeros() as usize) >> 3);
        }
        l += 8;
    }
    while l < max_len && buf[a + l] == buf[b + l] {
        l += 1;
    }
    l
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn match_length_avx2_tail(
    ptr: *const u8,
    a: usize,
    b: usize,
    mut l: usize,
    max_len: usize,
) -> usize {
    use std::arch::x86_64::*;
    while l + 32 <= max_len {
        let va = _mm256_loadu_si256(ptr.add(a + l) as *const __m256i);
        let vb = _mm256_loadu_si256(ptr.add(b + l) as *const __m256i);
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(va, vb)) as u32;
        if mask != 0xFFFF_FFFF {
            return l + ((!mask).trailing_zeros() as usize);
        }
        l += 32;
    }
    match_length_sse2_tail(ptr, a, b, l, max_len)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn match_length_sse2_tail(
    ptr: *const u8,
    a: usize,
    b: usize,
    mut l: usize,
    max_len: usize,
) -> usize {
    use std::arch::x86_64::*;
    while l + 16 <= max_len {
        let va = _mm_loadu_si128(ptr.add(a + l) as *const __m128i);
        let vb = _mm_loadu_si128(ptr.add(b + l) as *const __m128i);
        let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(va, vb)) as u32;
        if mask != 0xFFFF {
            return l + ((!mask).trailing_zeros() as usize);
        }
        l += 16;
    }
    while l + 8 <= max_len {
        let va = ptr.add(a + l).cast::<u64>().read_unaligned();
        let vb = ptr.add(b + l).cast::<u64>().read_unaligned();
        if va != vb {
            let diff = (va ^ vb).to_le();
            return l + ((diff.trailing_zeros() as usize) >> 3);
        }
        l += 8;
    }
    while l < max_len && *ptr.add(a + l) == *ptr.add(b + l) {
        l += 1;
    }
    l
}

/// Fast stereo deinterleave `[L0, R0, L1, R1, ...]` -> `left`, `right` (`i32`), returning whether any sample is nonzero.
pub fn deinterleave_stereo_i32(interleaved: &[i32], left: &mut [i32], right: &mut [i32]) -> bool {
    let n = left.len();
    debug_assert_eq!(right.len(), n);
    debug_assert_eq!(interleaved.len(), n * 2);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut or_acc = vdupq_n_s32(0);
            let mut i = 0;
            while i + 4 <= n {
                let pair = vld2q_s32(interleaved.as_ptr().add(i * 2));
                vst1q_s32(left.as_mut_ptr().add(i), pair.0);
                vst1q_s32(right.as_mut_ptr().add(i), pair.1);
                or_acc = vorrq_s32(or_acc, vorrq_s32(pair.0, pair.1));
                i += 4;
            }
            let mut any = vmaxvq_u32(vreinterpretq_u32_s32(or_acc)) != 0;
            while i < n {
                let l = interleaved[i * 2];
                let r = interleaved[i * 2 + 1];
                left[i] = l;
                right[i] = r;
                if (l | r) != 0 {
                    any = true;
                }
                i += 1;
            }
            return any;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        unsafe {
            let mut or_acc = _mm_setzero_si128();
            let mut i = 0;
            while i + 4 <= n {
                let v0 = _mm_loadu_si128(interleaved.as_ptr().add(i * 2) as *const __m128i);
                let v1 = _mm_loadu_si128(interleaved.as_ptr().add(i * 2 + 4) as *const __m128i);
                let f0 = _mm_castsi128_ps(v0);
                let f1 = _mm_castsi128_ps(v1);
                let l = _mm_castps_si128(_mm_shuffle_ps(f0, f1, 0x88));
                let r = _mm_castps_si128(_mm_shuffle_ps(f0, f1, 0xDD));
                _mm_storeu_si128(left.as_mut_ptr().add(i) as *mut __m128i, l);
                _mm_storeu_si128(right.as_mut_ptr().add(i) as *mut __m128i, r);
                or_acc = _mm_or_si128(or_acc, _mm_or_si128(v0, v1));
                i += 4;
            }
            let mut any = _mm_movemask_epi8(_mm_cmpeq_epi8(or_acc, _mm_setzero_si128())) != 0xFFFF;
            while i < n {
                let l = interleaved[i * 2];
                let r = interleaved[i * 2 + 1];
                left[i] = l;
                right[i] = r;
                if (l | r) != 0 {
                    any = true;
                }
                i += 1;
            }
            return any;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut or_acc = i32x4_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let v0 = v128_load(interleaved.as_ptr().add(i * 2) as *const v128);
                let v1 = v128_load(interleaved.as_ptr().add(i * 2 + 4) as *const v128);
                let l = i32x4_shuffle::<0, 2, 4, 6>(v0, v1);
                let r = i32x4_shuffle::<1, 3, 5, 7>(v0, v1);
                v128_store(left.as_mut_ptr().add(i) as *mut v128, l);
                v128_store(right.as_mut_ptr().add(i) as *mut v128, r);
                or_acc = v128_or(or_acc, v128_or(v0, v1));
                i += 4;
            }
            let mut any = v128_any_true(or_acc);
            while i < n {
                let l = interleaved[i * 2];
                let r = interleaved[i * 2 + 1];
                left[i] = l;
                right[i] = r;
                if (l | r) != 0 {
                    any = true;
                }
                i += 1;
            }
            return any;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut or_all = 0i32;
        for i in 0..n {
            let l = interleaved[i * 2];
            let r = interleaved[i * 2 + 1];
            left[i] = l;
            right[i] = r;
            or_all |= l | r;
        }
        or_all != 0
    }
}

/// Fast stereo interleave `left`, `right` -> `[L0, R0, L1, R1, ...]` (`i32`).
pub fn interleave_stereo_i32(left: &[i32], right: &[i32], dst: &mut [i32]) {
    let n = left.len();
    debug_assert_eq!(right.len(), n);
    debug_assert_eq!(dst.len(), n * 2);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut i = 0;
            while i + 4 <= n {
                let pair = int32x4x2_t(
                    vld1q_s32(left.as_ptr().add(i)),
                    vld1q_s32(right.as_ptr().add(i)),
                );
                vst2q_s32(dst.as_mut_ptr().add(i * 2), pair);
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i];
                dst[i * 2 + 1] = right[i];
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        unsafe {
            let mut i = 0;
            while i + 4 <= n {
                let vl = _mm_loadu_si128(left.as_ptr().add(i) as *const __m128i);
                let vr = _mm_loadu_si128(right.as_ptr().add(i) as *const __m128i);
                let out0 = _mm_unpacklo_epi32(vl, vr);
                let out1 = _mm_unpackhi_epi32(vl, vr);
                _mm_storeu_si128(dst.as_mut_ptr().add(i * 2) as *mut __m128i, out0);
                _mm_storeu_si128(dst.as_mut_ptr().add(i * 2 + 4) as *mut __m128i, out1);
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i];
                dst[i * 2 + 1] = right[i];
                i += 1;
            }
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut i = 0;
            while i + 4 <= n {
                let vl = v128_load(left.as_ptr().add(i) as *const v128);
                let vr = v128_load(right.as_ptr().add(i) as *const v128);
                let out0 = i32x4_shuffle::<0, 4, 1, 5>(vl, vr);
                let out1 = i32x4_shuffle::<2, 6, 3, 7>(vl, vr);
                v128_store(dst.as_mut_ptr().add(i * 2) as *mut v128, out0);
                v128_store(dst.as_mut_ptr().add(i * 2 + 4) as *mut v128, out1);
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i];
                dst[i * 2 + 1] = right[i];
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        dst[i * 2] = left[i];
        dst[i * 2 + 1] = right[i];
    }
}

/// Fast stereo interleave + clamp to `[-1.0, 1.0]` for `f32`.
pub fn interleave_stereo_clamp_f32(left: &[f32], right: &[f32], dst: &mut [f32]) {
    let n = left.len();
    debug_assert_eq!(right.len(), n);
    debug_assert_eq!(dst.len(), n * 2);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vlo = vdupq_n_f32(-1.0);
            let vhi = vdupq_n_f32(1.0);
            let mut i = 0;
            while i + 4 <= n {
                let vl = vminq_f32(vmaxq_f32(vld1q_f32(left.as_ptr().add(i)), vlo), vhi);
                let vr = vminq_f32(vmaxq_f32(vld1q_f32(right.as_ptr().add(i)), vlo), vhi);
                vst2q_f32(dst.as_mut_ptr().add(i * 2), float32x4x2_t(vl, vr));
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i].clamp(-1.0, 1.0);
                dst[i * 2 + 1] = right[i].clamp(-1.0, 1.0);
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        unsafe {
            let vlo = _mm_set1_ps(-1.0);
            let vhi = _mm_set1_ps(1.0);
            let mut i = 0;
            while i + 4 <= n {
                let vl = _mm_min_ps(_mm_max_ps(_mm_loadu_ps(left.as_ptr().add(i)), vlo), vhi);
                let vr = _mm_min_ps(_mm_max_ps(_mm_loadu_ps(right.as_ptr().add(i)), vlo), vhi);
                let out0 = _mm_unpacklo_ps(vl, vr);
                let out1 = _mm_unpackhi_ps(vl, vr);
                _mm_storeu_ps(dst.as_mut_ptr().add(i * 2), out0);
                _mm_storeu_ps(dst.as_mut_ptr().add(i * 2 + 4), out1);
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i].clamp(-1.0, 1.0);
                dst[i * 2 + 1] = right[i].clamp(-1.0, 1.0);
                i += 1;
            }
        }
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vlo = f32x4_splat(-1.0);
            let vhi = f32x4_splat(1.0);
            let mut i = 0;
            while i + 4 <= n {
                let vl = f32x4_pmin(
                    f32x4_pmax(v128_load(left.as_ptr().add(i) as *const v128), vlo),
                    vhi,
                );
                let vr = f32x4_pmin(
                    f32x4_pmax(v128_load(right.as_ptr().add(i) as *const v128), vlo),
                    vhi,
                );
                let out0 = i32x4_shuffle::<0, 4, 1, 5>(vl, vr);
                let out1 = i32x4_shuffle::<2, 6, 3, 7>(vl, vr);
                v128_store(dst.as_mut_ptr().add(i * 2) as *mut v128, out0);
                v128_store(dst.as_mut_ptr().add(i * 2 + 4) as *mut v128, out1);
                i += 4;
            }
            while i < n {
                dst[i * 2] = left[i].clamp(-1.0, 1.0);
                dst[i * 2 + 1] = right[i].clamp(-1.0, 1.0);
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        dst[i * 2] = left[i].clamp(-1.0, 1.0);
        dst[i * 2 + 1] = right[i].clamp(-1.0, 1.0);
    }
}

/// Fast dead-zone perceptual quantizer + ZigZag encoder over a band slice, returning `any_nonzero`.
/// Exact match to:
/// `mag = |v| * inv_step; qi = if mag <= dead_zone { 0 } else { sign * floor(mag - dead_zone + 0.5).min(32767) }`.
#[inline]
pub fn quantize_band_zigzag(
    spec: &[f32],
    inv_step: f32,
    dead_zone: f32,
    out_zz: &mut [u32],
) -> bool {
    let n = spec.len();
    debug_assert_eq!(out_zz.len(), n);
    let bias = 0.5 - dead_zone;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vinv = vdupq_n_f32(inv_step);
            let vdz = vdupq_n_f32(dead_zone);
            let vbias = vdupq_n_f32(bias);
            let vmax = vdupq_n_f32(32767.0);
            let vzero_f = vdupq_n_f32(0.0);
            let vzero_i = vdupq_n_s32(0);
            let mut or_acc = vdupq_n_u32(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = vld1q_f32(spec.as_ptr().add(i));
                let mag = vmulq_f32(vabsq_f32(v), vinv);
                let active = vcgtq_f32(mag, vdz);
                let qf = vminq_f32(vrndmq_f32(vaddq_f32(mag, vbias)), vmax);
                let q_pos = vcvtq_s32_f32(qf);
                let is_neg = vcltq_f32(v, vzero_f);
                let qi_signed = vbslq_s32(is_neg, vnegq_s32(q_pos), q_pos);
                let qi = vbslq_s32(active, qi_signed, vzero_i);
                // ZigZag: (qi << 1) ^ (qi >> 31)
                let zz =
                    vreinterpretq_u32_s32(veorq_s32(vshlq_n_s32::<1>(qi), vshrq_n_s32::<31>(qi)));
                vst1q_u32(out_zz.as_mut_ptr().add(i), zz);
                or_acc = vorrq_u32(or_acc, zz);
                i += 4;
            }
            let mut any_nz = vmaxvq_u32(or_acc) != 0;
            while i < n {
                let v = spec[i];
                let mag = v.abs() * inv_step;
                let qi = if mag <= dead_zone {
                    0i32
                } else {
                    let mq = (mag + bias).floor().min(32767.0) as i32;
                    if v < 0.0 {
                        -mq
                    } else {
                        mq
                    }
                };
                let zz = ((qi << 1) ^ (qi >> 31)) as u32;
                out_zz[i] = zz;
                if zz != 0 {
                    any_nz = true;
                }
                i += 1;
            }
            return any_nz;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            return unsafe { quantize_band_zigzag_avx2(spec, inv_step, dead_zone, out_zz) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vinv = f32x4_splat(inv_step);
            let vdz = f32x4_splat(dead_zone);
            let vbias = f32x4_splat(bias);
            let vmax = f32x4_splat(32767.0);
            let vzero = f32x4_splat(0.0);
            let mut or_acc = i32x4_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = v128_load(spec.as_ptr().add(i) as *const v128);
                let mag = f32x4_mul(f32x4_abs(v), vinv);
                let active = f32x4_gt(mag, vdz);
                let qf = f32x4_pmin(f32x4_floor(f32x4_add(mag, vbias)), vmax);
                let q_pos = i32x4_trunc_sat_f32x4(qf);
                let is_neg = f32x4_lt(v, vzero);
                let qi_signed = v128_bitselect(i32x4_neg(q_pos), q_pos, is_neg);
                let qi = v128_and(qi_signed, active);
                let zz = v128_xor(i32x4_shl(qi, 1), i32x4_shr(qi, 31));
                v128_store(out_zz.as_mut_ptr().add(i) as *mut v128, zz);
                or_acc = v128_or(or_acc, zz);
                i += 4;
            }
            let mut any_nz = v128_any_true(or_acc);
            while i < n {
                let v = spec[i];
                let mag = v.abs() * inv_step;
                let qi = if mag <= dead_zone {
                    0i32
                } else {
                    let mq = (mag + bias).floor().min(32767.0) as i32;
                    if v < 0.0 {
                        -mq
                    } else {
                        mq
                    }
                };
                let zz = ((qi << 1) ^ (qi >> 31)) as u32;
                out_zz[i] = zz;
                if zz != 0 {
                    any_nz = true;
                }
                i += 1;
            }
            return any_nz;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut any_nz = false;
        for i in 0..n {
            let v = spec[i];
            let mag = v.abs() * inv_step;
            let qi = if mag <= dead_zone {
                0i32
            } else {
                let mq = (mag + bias).floor().min(32767.0) as i32;
                if v < 0.0 {
                    -mq
                } else {
                    mq
                }
            };
            if qi != 0 {
                any_nz = true;
            }
            out_zz[i] = ((qi << 1) ^ (qi >> 31)) as u32;
        }
        any_nz
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn quantize_band_zigzag_avx2(
    spec: &[f32],
    inv_step: f32,
    dead_zone: f32,
    out_zz: &mut [u32],
) -> bool {
    use std::arch::x86_64::*;
    let n = spec.len();
    let bias = 0.5 - dead_zone;
    let abs_mask = _mm256_set1_ps(f32::from_bits(0x7FFF_FFFF));
    let vinv = _mm256_set1_ps(inv_step);
    let vdz = _mm256_set1_ps(dead_zone);
    let vbias = _mm256_set1_ps(bias);
    let vmax = _mm256_set1_ps(32767.0);
    let vzero = _mm256_setzero_ps();
    let vzero_i = _mm256_setzero_si256();
    let mut or_acc = _mm256_setzero_si256();
    let mut i = 0;
    while i + 8 <= n {
        let v = _mm256_loadu_ps(spec.as_ptr().add(i));
        let mag = _mm256_mul_ps(_mm256_and_ps(v, abs_mask), vinv);
        let active = _mm256_cmp_ps(mag, vdz, _CMP_GT_OQ);
        let qf = _mm256_min_ps(_mm256_floor_ps(_mm256_add_ps(mag, vbias)), vmax);
        let q_pos = _mm256_cvttps_epi32(qf);
        let is_neg = _mm256_castps_si256(_mm256_cmp_ps(v, vzero, _CMP_LT_OQ));
        let q_neg = _mm256_sub_epi32(vzero_i, q_pos);
        let qi_signed = _mm256_blendv_epi8(q_pos, q_neg, is_neg);
        let qi = _mm256_and_si256(qi_signed, _mm256_castps_si256(active));
        let zz = _mm256_xor_si256(_mm256_slli_epi32(qi, 1), _mm256_srai_epi32(qi, 31));
        _mm256_storeu_si256(out_zz.as_mut_ptr().add(i) as *mut __m256i, zz);
        or_acc = _mm256_or_si256(or_acc, zz);
        i += 8;
    }
    let mut any_nz = _mm256_testz_si256(or_acc, or_acc) == 0;
    while i < n {
        let v = spec[i];
        let mag = v.abs() * inv_step;
        let qi = if mag <= dead_zone {
            0i32
        } else {
            let mq = (mag + bias).floor().min(32767.0) as i32;
            if v < 0.0 {
                -mq
            } else {
                mq
            }
        };
        let zz = ((qi << 1) ^ (qi >> 31)) as u32;
        out_zz[i] = zz;
        if zz != 0 {
            any_nz = true;
        }
        i += 1;
    }
    any_nz
}

/// Fast dead-zone dequantizer from ZigZag `u32` directly into `f32` MDCT bins.
#[inline]
pub fn dequantize_band_zigzag(zz: &[u32], step: f32, dead_zone: f32, out_spec: &mut [f32]) {
    let n = zz.len();
    debug_assert_eq!(out_spec.len(), n);
    let adj = dead_zone - 0.5;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vstep = vdupq_n_f32(step);
            let vadj = vdupq_n_f32(adj);
            let vzero = vdupq_n_f32(0.0);
            let vzero_u = vdupq_n_u32(0);
            let vone = vdupq_n_u32(1);
            let sign_bit = vdupq_n_u32(0x8000_0000);
            let mut i = 0;
            while i + 4 <= n {
                let vz = vld1q_u32(zz.as_ptr().add(i));
                // For ZigZag u: |qi| = (u + 1) >> 1, sign bit = (u & 1) << 31
                let abs_qi = vshrq_n_u32::<1>(vaddq_u32(vz, vone));
                let mag = vmulq_f32(vaddq_f32(vcvtq_f32_u32(abs_qi), vadj), vstep);
                let sbit = vshlq_n_u32::<31>(vandq_u32(vz, vone));
                let signed = vreinterpretq_f32_u32(vorrq_u32(vreinterpretq_u32_f32(mag), sbit));
                let nz = vtstq_u32(vz, vz);
                let _ = (vzero_u, sign_bit);
                vst1q_f32(out_spec.as_mut_ptr().add(i), vbslq_f32(nz, signed, vzero));
                i += 4;
            }
            while i < n {
                let u = zz[i];
                if u != 0 {
                    let abs_qi = (u + 1) >> 1;
                    let mag = (abs_qi as f32 + adj) * step;
                    out_spec[i] = if (u & 1) != 0 { -mag } else { mag };
                } else {
                    out_spec[i] = 0.0;
                }
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                dequantize_band_zigzag_avx2(zz, step, dead_zone, out_spec);
            }
            return;
        }
        if n >= 4 {
            unsafe {
                dequantize_band_zigzag_sse2(zz, step, dead_zone, out_spec);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vstep = f32x4_splat(step);
            let vadj = f32x4_splat(adj);
            let vone = u32x4_splat(1);
            let vzero = u32x4_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let vz = v128_load(zz.as_ptr().add(i) as *const v128);
                let abs_qi = u32x4_shr(i32x4_add(vz, vone), 1);
                let mag = f32x4_mul(f32x4_add(f32x4_convert_u32x4(abs_qi), vadj), vstep);
                let sbit = i32x4_shl(v128_and(vz, vone), 31);
                let signed = v128_or(mag, sbit);
                let nz = i32x4_ne(vz, vzero);
                v128_store(
                    out_spec.as_mut_ptr().add(i) as *mut v128,
                    v128_and(signed, nz),
                );
                i += 4;
            }
            while i < n {
                let u = zz[i];
                if u != 0 {
                    let abs_qi = (u + 1) >> 1;
                    let mag = (abs_qi as f32 + adj) * step;
                    out_spec[i] = if (u & 1) != 0 { -mag } else { mag };
                } else {
                    out_spec[i] = 0.0;
                }
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        let u = zz[i];
        if u != 0 {
            let abs_qi = (u + 1) >> 1;
            let mag = (abs_qi as f32 + adj) * step;
            out_spec[i] = if (u & 1) != 0 { -mag } else { mag };
        } else {
            out_spec[i] = 0.0;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dequantize_band_zigzag_avx2(zz: &[u32], step: f32, dead_zone: f32, out_spec: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = zz.len();
    let adj = dead_zone - 0.5;
    let vstep = _mm256_set1_ps(step);
    let vadj = _mm256_set1_ps(adj);
    let vone = _mm256_set1_epi32(1);
    let vzero = _mm256_setzero_si256();
    let mut i = 0;
    while i + 8 <= n {
        let vz = _mm256_loadu_si256(zz.as_ptr().add(i) as *const __m256i);
        let abs_qi = _mm256_srli_epi32(_mm256_add_epi32(vz, vone), 1);
        let mag = _mm256_mul_ps(_mm256_add_ps(_mm256_cvtepi32_ps(abs_qi), vadj), vstep);
        let sbit = _mm256_slli_epi32(_mm256_and_si256(vz, vone), 31);
        let signed = _mm256_or_ps(mag, _mm256_castsi256_ps(sbit));
        let is_zero = _mm256_castsi256_ps(_mm256_cmpeq_epi32(vz, vzero));
        _mm256_storeu_ps(
            out_spec.as_mut_ptr().add(i),
            _mm256_andnot_ps(is_zero, signed),
        );
        i += 8;
    }
    if i + 4 <= n {
        let vstep4 = _mm_set1_ps(step);
        let vadj4 = _mm_set1_ps(adj);
        let vone4 = _mm_set1_epi32(1);
        let vzero4 = _mm_setzero_si128();
        let vz = _mm_loadu_si128(zz.as_ptr().add(i) as *const __m128i);
        let abs_qi = _mm_srli_epi32(_mm_add_epi32(vz, vone4), 1);
        let mag = _mm_mul_ps(_mm_add_ps(_mm_cvtepi32_ps(abs_qi), vadj4), vstep4);
        let sbit = _mm_slli_epi32(_mm_and_si128(vz, vone4), 31);
        let signed = _mm_or_ps(mag, _mm_castsi128_ps(sbit));
        let is_zero = _mm_castsi128_ps(_mm_cmpeq_epi32(vz, vzero4));
        _mm_storeu_ps(out_spec.as_mut_ptr().add(i), _mm_andnot_ps(is_zero, signed));
        i += 4;
    }
    while i < n {
        let u = zz[i];
        if u != 0 {
            let abs_qi = (u + 1) >> 1;
            let mag = (abs_qi as f32 + adj) * step;
            out_spec[i] = if (u & 1) != 0 { -mag } else { mag };
        } else {
            out_spec[i] = 0.0;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn dequantize_band_zigzag_sse2(zz: &[u32], step: f32, dead_zone: f32, out_spec: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = zz.len();
    let adj = dead_zone - 0.5;
    let vstep = _mm_set1_ps(step);
    let vadj = _mm_set1_ps(adj);
    let vone = _mm_set1_epi32(1);
    let vzero = _mm_setzero_si128();
    let mut i = 0;
    while i + 4 <= n {
        let vz = _mm_loadu_si128(zz.as_ptr().add(i) as *const __m128i);
        let abs_qi = _mm_srli_epi32(_mm_add_epi32(vz, vone), 1);
        let mag = _mm_mul_ps(_mm_add_ps(_mm_cvtepi32_ps(abs_qi), vadj), vstep);
        let sbit = _mm_slli_epi32(_mm_and_si128(vz, vone), 31);
        let signed = _mm_or_ps(mag, _mm_castsi128_ps(sbit));
        let is_zero = _mm_castsi128_ps(_mm_cmpeq_epi32(vz, vzero));
        _mm_storeu_ps(out_spec.as_mut_ptr().add(i), _mm_andnot_ps(is_zero, signed));
        i += 4;
    }
    while i < n {
        let u = zz[i];
        if u != 0 {
            let abs_qi = (u + 1) >> 1;
            let mag = (abs_qi as f32 + adj) * step;
            out_spec[i] = if (u & 1) != 0 { -mag } else { mag };
        } else {
            out_spec[i] = 0.0;
        }
        i += 1;
    }
}

/// Unbiased Uniform-Threshold Dead-Zone Quantizer (UTQ) + ZigZag encoder for V2 perceptual VBR:
/// Maps `|v| * inv_step < threshold` to `0`, and `[k - 1 + threshold, k + threshold)` to `k >= 1`
/// via `floor(mag + 1.0 - threshold).min(1_048_575)`.
#[inline]
pub fn quantize_band_utq_zigzag(
    spec: &[f32],
    inv_step: f32,
    threshold: f32,
    out_zz: &mut [u32],
) -> bool {
    let n = spec.len();
    debug_assert_eq!(out_zz.len(), n);
    let bias = 1.0 - threshold;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vinv = vdupq_n_f32(inv_step);
            let vth = vdupq_n_f32(threshold);
            let vbias = vdupq_n_f32(bias);
            let vmax = vdupq_n_f32(1_048_575.0);
            let vzero_f = vdupq_n_f32(0.0);
            let vzero_i = vdupq_n_s32(0);
            let mut or_acc = vdupq_n_u32(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = vld1q_f32(spec.as_ptr().add(i));
                let mag = vmulq_f32(vabsq_f32(v), vinv);
                let active = vcgeq_f32(mag, vth);
                let qf = vminq_f32(vrndmq_f32(vaddq_f32(mag, vbias)), vmax);
                let q_pos = vcvtq_s32_f32(qf);
                let is_neg = vcltq_f32(v, vzero_f);
                let qi_signed = vbslq_s32(is_neg, vnegq_s32(q_pos), q_pos);
                let qi = vbslq_s32(active, qi_signed, vzero_i);
                let zz =
                    vreinterpretq_u32_s32(veorq_s32(vshlq_n_s32::<1>(qi), vshrq_n_s32::<31>(qi)));
                vst1q_u32(out_zz.as_mut_ptr().add(i), zz);
                or_acc = vorrq_u32(or_acc, zz);
                i += 4;
            }
            let mut any_nz = vmaxvq_u32(or_acc) != 0;
            while i < n {
                let v = spec[i];
                let mag = v.abs() * inv_step;
                let qi = if mag < threshold {
                    0i32
                } else {
                    let mq = (mag + bias).floor().min(1_048_575.0) as i32;
                    if v < 0.0 {
                        -mq
                    } else {
                        mq
                    }
                };
                let zz = ((qi << 1) ^ (qi >> 31)) as u32;
                out_zz[i] = zz;
                if zz != 0 {
                    any_nz = true;
                }
                i += 1;
            }
            return any_nz;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 8 && std::is_x86_feature_detected!("avx2") {
            return unsafe { quantize_band_utq_zigzag_avx2(spec, inv_step, threshold, out_zz) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vinv = f32x4_splat(inv_step);
            let vth = f32x4_splat(threshold);
            let vbias = f32x4_splat(bias);
            let vmax = f32x4_splat(1_048_575.0);
            let vzero = f32x4_splat(0.0);
            let mut or_acc = i32x4_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = v128_load(spec.as_ptr().add(i) as *const v128);
                let mag = f32x4_mul(f32x4_abs(v), vinv);
                let active = f32x4_ge(mag, vth);
                let qf = f32x4_pmin(f32x4_floor(f32x4_add(mag, vbias)), vmax);
                let q_pos = i32x4_trunc_sat_f32x4(qf);
                let is_neg = f32x4_lt(v, vzero);
                let qi_signed = v128_bitselect(i32x4_neg(q_pos), q_pos, is_neg);
                let qi = v128_and(qi_signed, active);
                let zz = v128_xor(i32x4_shl(qi, 1), i32x4_shr(qi, 31));
                v128_store(out_zz.as_mut_ptr().add(i) as *mut v128, zz);
                or_acc = v128_or(or_acc, zz);
                i += 4;
            }
            let mut any_nz = v128_any_true(or_acc);
            while i < n {
                let v = spec[i];
                let mag = v.abs() * inv_step;
                let qi = if mag < threshold {
                    0i32
                } else {
                    let mq = (mag + bias).floor().min(1_048_575.0) as i32;
                    if v < 0.0 {
                        -mq
                    } else {
                        mq
                    }
                };
                let zz = ((qi << 1) ^ (qi >> 31)) as u32;
                out_zz[i] = zz;
                if zz != 0 {
                    any_nz = true;
                }
                i += 1;
            }
            return any_nz;
        }
    }

    #[allow(unreachable_code)]
    {
        let mut any_nz = false;
        for i in 0..n {
            let v = spec[i];
            let mag = v.abs() * inv_step;
            let qi = if mag < threshold {
                0i32
            } else {
                let mq = (mag + bias).floor().min(1_048_575.0) as i32;
                if v < 0.0 {
                    -mq
                } else {
                    mq
                }
            };
            if qi != 0 {
                any_nz = true;
            }
            out_zz[i] = ((qi << 1) ^ (qi >> 31)) as u32;
        }
        any_nz
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn quantize_band_utq_zigzag_avx2(
    spec: &[f32],
    inv_step: f32,
    threshold: f32,
    out_zz: &mut [u32],
) -> bool {
    use std::arch::x86_64::*;
    let n = spec.len();
    let bias = 1.0 - threshold;
    let abs_mask = _mm256_set1_ps(f32::from_bits(0x7FFF_FFFF));
    let vinv = _mm256_set1_ps(inv_step);
    let vth = _mm256_set1_ps(threshold);
    let vbias = _mm256_set1_ps(bias);
    let vmax = _mm256_set1_ps(1_048_575.0);
    let vzero = _mm256_setzero_ps();
    let vzero_i = _mm256_setzero_si256();
    let mut or_acc = _mm256_setzero_si256();
    let mut i = 0;
    while i + 8 <= n {
        let v = _mm256_loadu_ps(spec.as_ptr().add(i));
        let mag = _mm256_mul_ps(_mm256_and_ps(v, abs_mask), vinv);
        let active = _mm256_cmp_ps(mag, vth, _CMP_GE_OQ);
        let qf = _mm256_min_ps(_mm256_floor_ps(_mm256_add_ps(mag, vbias)), vmax);
        let q_pos = _mm256_cvttps_epi32(qf);
        let is_neg = _mm256_castps_si256(_mm256_cmp_ps(v, vzero, _CMP_LT_OQ));
        let q_neg = _mm256_sub_epi32(vzero_i, q_pos);
        let qi_signed = _mm256_blendv_epi8(q_pos, q_neg, is_neg);
        let qi = _mm256_and_si256(qi_signed, _mm256_castps_si256(active));
        let zz = _mm256_xor_si256(_mm256_slli_epi32(qi, 1), _mm256_srai_epi32(qi, 31));
        _mm256_storeu_si256(out_zz.as_mut_ptr().add(i) as *mut __m256i, zz);
        or_acc = _mm256_or_si256(or_acc, zz);
        i += 8;
    }
    let mut any_nz = _mm256_testz_si256(or_acc, or_acc) == 0;
    while i < n {
        let v = spec[i];
        let mag = v.abs() * inv_step;
        let qi = if mag < threshold {
            0i32
        } else {
            let mq = (mag + bias).floor().min(1_048_575.0) as i32;
            if v < 0.0 {
                -mq
            } else {
                mq
            }
        };
        let zz = ((qi << 1) ^ (qi >> 31)) as u32;
        out_zz[i] = zz;
        if zz != 0 {
            any_nz = true;
        }
        i += 1;
    }
    any_nz
}

/// Unbiased Laplacian-centroid UTQ dequantizer for V2 perceptual VBR (`(|qi| + threshold - 0.56) * step`).
#[inline]
pub fn dequantize_band_utq_zigzag(zz: &[u32], step: f32, threshold: f32, out_spec: &mut [f32]) {
    dequantize_band_zigzag(zz, step, threshold - 0.06, out_spec);
}

// ============================================================================
// 6. Fused IntDCT-IV Stages 1+2, Float MDCT/IMDCT Window Fold, HF & Spectral Predictor Kernels
// ============================================================================

/// Fused check-free SIMD stages `half=1` and `half=2` for forward `IntDct4Tables::forward_dct4`
/// (`m` must be a multiple of 16 for SIMD fast path, e.g. 64 or 512; caller guarantees `|re|, |im| < 2^28`).
pub fn int_dct4_stages_12_fwd_fast(
    re: &mut [i32],
    im: &mut [i32],
    bf_s1: i32,
    bf_s2: i32,
    tw1_s1: i32,
    tw1_s2: i32,
) {
    let m = re.len();
    debug_assert_eq!(im.len(), m);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if m >= 16 && (m & 15) == 0 {
            unsafe {
                let vbf1 = vdupq_n_s32(bf_s1);
                let vbf2 = vdupq_n_s32(bf_s2);
                let vtw1 = vdupq_n_s32(tw1_s1);
                let vtw2 = vdupq_n_s32(tw1_s2);
                let mut base = 0;
                while base + 16 <= m {
                    let r = vld4q_s32(re.as_ptr().add(base));
                    let iv = vld4q_s32(im.as_ptr().add(base));

                    // Stage half = 1: butterfly (0,1) & (2,3) with 2x ILP
                    let (r0, r1, r2, r3) =
                        neon_lift_fwd8(r.0, r.1, r.2, r.3, vbf1, vbf2, vbf1, vbf2);
                    let r1 = vnegq_s32(r1);
                    let r3 = vnegq_s32(r3);
                    let (i0, i1, i2, i3) =
                        neon_lift_fwd8(iv.0, iv.1, iv.2, iv.3, vbf1, vbf2, vbf1, vbf2);
                    let i1 = vnegq_s32(i1);
                    let i3 = vnegq_s32(i3);

                    // Stage half = 2: twiddle (r3, i3) with tw1, then butterfly (0,2) & (1,3)
                    let (r3, i3) = neon_lift_fwd4(r3, i3, vtw1, vtw2);
                    let (r0, r2, r1, r3) = neon_lift_fwd8(r0, r2, r1, r3, vbf1, vbf2, vbf1, vbf2);
                    let r2 = vnegq_s32(r2);
                    let r3 = vnegq_s32(r3);
                    let (i0, i2, i1, i3) = neon_lift_fwd8(i0, i2, i1, i3, vbf1, vbf2, vbf1, vbf2);
                    let i2 = vnegq_s32(i2);
                    let i3 = vnegq_s32(i3);

                    vst4q_s32(re.as_mut_ptr().add(base), int32x4x4_t(r0, r1, r2, r3));
                    vst4q_s32(im.as_mut_ptr().add(base), int32x4x4_t(i0, i1, i2, i3));
                    base += 16;
                }
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if m >= 16 && (m & 15) == 0 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                int_dct4_stages_12_fwd_fast_avx2(re, im, bf_s1, bf_s2, tw1_s1, tw1_s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        if m >= 16 && (m & 15) == 0 {
            #[inline(always)]
            unsafe fn transpose4(
                v0: v128,
                v1: v128,
                v2: v128,
                v3: v128,
            ) -> (v128, v128, v128, v128) {
                let t0 = i32x4_shuffle::<0, 4, 1, 5>(v0, v1);
                let t1 = i32x4_shuffle::<2, 6, 3, 7>(v0, v1);
                let t2 = i32x4_shuffle::<0, 4, 1, 5>(v2, v3);
                let t3 = i32x4_shuffle::<2, 6, 3, 7>(v2, v3);
                (
                    i32x4_shuffle::<0, 1, 4, 5>(t0, t2),
                    i32x4_shuffle::<2, 3, 6, 7>(t0, t2),
                    i32x4_shuffle::<0, 1, 4, 5>(t1, t3),
                    i32x4_shuffle::<2, 3, 6, 7>(t1, t3),
                )
            }
            #[inline(always)]
            unsafe fn lift_fwd(x: v128, y: v128, s1: v128, s2: v128) -> (v128, v128) {
                let x1 = i32x4_add(x, wasm_mul_rshr24(s1, y));
                let y1 = i32x4_add(y, wasm_mul_rshr24(s2, x1));
                let x2 = i32x4_add(x1, wasm_mul_rshr24(s1, y1));
                (x2, y1)
            }
            unsafe {
                let vbf1 = i32x4_splat(bf_s1);
                let vbf2 = i32x4_splat(bf_s2);
                let vtw1 = i32x4_splat(tw1_s1);
                let vtw2 = i32x4_splat(tw1_s2);
                let mut base = 0;
                while base + 16 <= m {
                    let rp = re.as_ptr().add(base);
                    let ip = im.as_ptr().add(base);
                    let (r0, r1, r2, r3) = transpose4(
                        v128_load(rp as *const v128),
                        v128_load(rp.add(4) as *const v128),
                        v128_load(rp.add(8) as *const v128),
                        v128_load(rp.add(12) as *const v128),
                    );
                    let (i0, i1, i2, i3) = transpose4(
                        v128_load(ip as *const v128),
                        v128_load(ip.add(4) as *const v128),
                        v128_load(ip.add(8) as *const v128),
                        v128_load(ip.add(12) as *const v128),
                    );

                    let (r0, r1) = lift_fwd(r0, r1, vbf1, vbf2);
                    let r1 = i32x4_neg(r1);
                    let (r2, r3) = lift_fwd(r2, r3, vbf1, vbf2);
                    let r3 = i32x4_neg(r3);
                    let (i0, i1) = lift_fwd(i0, i1, vbf1, vbf2);
                    let i1 = i32x4_neg(i1);
                    let (i2, i3) = lift_fwd(i2, i3, vbf1, vbf2);
                    let i3 = i32x4_neg(i3);

                    let (r3, i3) = lift_fwd(r3, i3, vtw1, vtw2);
                    let (r0, r2) = lift_fwd(r0, r2, vbf1, vbf2);
                    let r2 = i32x4_neg(r2);
                    let (r1, r3) = lift_fwd(r1, r3, vbf1, vbf2);
                    let r3 = i32x4_neg(r3);
                    let (i0, i2) = lift_fwd(i0, i2, vbf1, vbf2);
                    let i2 = i32x4_neg(i2);
                    let (i1, i3) = lift_fwd(i1, i3, vbf1, vbf2);
                    let i3 = i32x4_neg(i3);

                    let (o0, o1, o2, o3) = transpose4(r0, r1, r2, r3);
                    let (q0, q1, q2, q3) = transpose4(i0, i1, i2, i3);
                    let rmp = re.as_mut_ptr().add(base);
                    let imp = im.as_mut_ptr().add(base);
                    v128_store(rmp as *mut v128, o0);
                    v128_store(rmp.add(4) as *mut v128, o1);
                    v128_store(rmp.add(8) as *mut v128, o2);
                    v128_store(rmp.add(12) as *mut v128, o3);
                    v128_store(imp as *mut v128, q0);
                    v128_store(imp.add(4) as *mut v128, q1);
                    v128_store(imp.add(8) as *mut v128, q2);
                    v128_store(imp.add(12) as *mut v128, q3);
                    base += 16;
                }
            }
            return;
        }
    }

    #[allow(unreachable_code)]
    {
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
}

/// Fused check-free SIMD inverse stages `half=2` and `half=1` for `IntDct4Tables::inverse_dct4`.
pub fn int_dct4_stages_12_inv_fast(
    re: &mut [i32],
    im: &mut [i32],
    bf_s1: i32,
    bf_s2: i32,
    tw1_s1: i32,
    tw1_s2: i32,
) {
    let m = re.len();
    debug_assert_eq!(im.len(), m);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if m >= 16 && (m & 15) == 0 {
            unsafe {
                let vbf1 = vdupq_n_s32(bf_s1);
                let vbf2 = vdupq_n_s32(bf_s2);
                let vtw1 = vdupq_n_s32(tw1_s1);
                let vtw2 = vdupq_n_s32(tw1_s2);
                let mut base = 0;
                while base + 16 <= m {
                    let r = vld4q_s32(re.as_ptr().add(base));
                    let iv = vld4q_s32(im.as_ptr().add(base));

                    // Reverse stage half = 2
                    let (i0, i2, i1, i3) = neon_lift_inv8(
                        iv.0,
                        vnegq_s32(iv.2),
                        iv.1,
                        vnegq_s32(iv.3),
                        vbf1,
                        vbf2,
                        vbf1,
                        vbf2,
                    );
                    let (r0, r2, r1, r3) = neon_lift_inv8(
                        r.0,
                        vnegq_s32(r.2),
                        r.1,
                        vnegq_s32(r.3),
                        vbf1,
                        vbf2,
                        vbf1,
                        vbf2,
                    );
                    let (r3, i3) = neon_lift_inv4(r3, i3, vtw1, vtw2);

                    // Reverse stage half = 1
                    let (i0, i1, i2, i3) = neon_lift_inv8(
                        i0,
                        vnegq_s32(i1),
                        i2,
                        vnegq_s32(i3),
                        vbf1,
                        vbf2,
                        vbf1,
                        vbf2,
                    );
                    let (r0, r1, r2, r3) = neon_lift_inv8(
                        r0,
                        vnegq_s32(r1),
                        r2,
                        vnegq_s32(r3),
                        vbf1,
                        vbf2,
                        vbf1,
                        vbf2,
                    );

                    vst4q_s32(re.as_mut_ptr().add(base), int32x4x4_t(r0, r1, r2, r3));
                    vst4q_s32(im.as_mut_ptr().add(base), int32x4x4_t(i0, i1, i2, i3));
                    base += 16;
                }
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if m >= 16 && (m & 15) == 0 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                int_dct4_stages_12_inv_fast_avx2(re, im, bf_s1, bf_s2, tw1_s1, tw1_s2);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        if m >= 16 && (m & 15) == 0 {
            #[inline(always)]
            unsafe fn transpose4(
                v0: v128,
                v1: v128,
                v2: v128,
                v3: v128,
            ) -> (v128, v128, v128, v128) {
                let t0 = i32x4_shuffle::<0, 4, 1, 5>(v0, v1);
                let t1 = i32x4_shuffle::<2, 6, 3, 7>(v0, v1);
                let t2 = i32x4_shuffle::<0, 4, 1, 5>(v2, v3);
                let t3 = i32x4_shuffle::<2, 6, 3, 7>(v2, v3);
                (
                    i32x4_shuffle::<0, 1, 4, 5>(t0, t2),
                    i32x4_shuffle::<2, 3, 6, 7>(t0, t2),
                    i32x4_shuffle::<0, 1, 4, 5>(t1, t3),
                    i32x4_shuffle::<2, 3, 6, 7>(t1, t3),
                )
            }
            #[inline(always)]
            unsafe fn lift_inv(x: v128, y: v128, s1: v128, s2: v128) -> (v128, v128) {
                let x1 = i32x4_sub(x, wasm_mul_rshr24(s1, y));
                let y1 = i32x4_sub(y, wasm_mul_rshr24(s2, x1));
                let x2 = i32x4_sub(x1, wasm_mul_rshr24(s1, y1));
                (x2, y1)
            }
            unsafe {
                let vbf1 = i32x4_splat(bf_s1);
                let vbf2 = i32x4_splat(bf_s2);
                let vtw1 = i32x4_splat(tw1_s1);
                let vtw2 = i32x4_splat(tw1_s2);
                let mut base = 0;
                while base + 16 <= m {
                    let rp = re.as_ptr().add(base);
                    let ip = im.as_ptr().add(base);
                    let (r0, r1, r2, r3) = transpose4(
                        v128_load(rp as *const v128),
                        v128_load(rp.add(4) as *const v128),
                        v128_load(rp.add(8) as *const v128),
                        v128_load(rp.add(12) as *const v128),
                    );
                    let (i0, i1, i2, i3) = transpose4(
                        v128_load(ip as *const v128),
                        v128_load(ip.add(4) as *const v128),
                        v128_load(ip.add(8) as *const v128),
                        v128_load(ip.add(12) as *const v128),
                    );

                    let (i0, i2) = lift_inv(i0, i32x4_neg(i2), vbf1, vbf2);
                    let (i1, i3) = lift_inv(i1, i32x4_neg(i3), vbf1, vbf2);
                    let (r0, r2) = lift_inv(r0, i32x4_neg(r2), vbf1, vbf2);
                    let (r1, r3) = lift_inv(r1, i32x4_neg(r3), vbf1, vbf2);
                    let (r3, i3) = lift_inv(r3, i3, vtw1, vtw2);

                    let (i0, i1) = lift_inv(i0, i32x4_neg(i1), vbf1, vbf2);
                    let (i2, i3) = lift_inv(i2, i32x4_neg(i3), vbf1, vbf2);
                    let (r0, r1) = lift_inv(r0, i32x4_neg(r1), vbf1, vbf2);
                    let (r2, r3) = lift_inv(r2, i32x4_neg(r3), vbf1, vbf2);

                    let (o0, o1, o2, o3) = transpose4(r0, r1, r2, r3);
                    let (q0, q1, q2, q3) = transpose4(i0, i1, i2, i3);
                    let rmp = re.as_mut_ptr().add(base);
                    let imp = im.as_mut_ptr().add(base);
                    v128_store(rmp as *mut v128, o0);
                    v128_store(rmp.add(4) as *mut v128, o1);
                    v128_store(rmp.add(8) as *mut v128, o2);
                    v128_store(rmp.add(12) as *mut v128, o3);
                    v128_store(imp as *mut v128, q0);
                    v128_store(imp.add(4) as *mut v128, q1);
                    v128_store(imp.add(8) as *mut v128, q2);
                    v128_store(imp.add(12) as *mut v128, q3);
                    base += 16;
                }
            }
            return;
        }
    }

    #[allow(unreachable_code)]
    {
        if m >= 4 {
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
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_transpose4_i32(
    v0: std::arch::x86_64::__m128i,
    v1: std::arch::x86_64::__m128i,
    v2: std::arch::x86_64::__m128i,
    v3: std::arch::x86_64::__m128i,
) -> (
    std::arch::x86_64::__m128i,
    std::arch::x86_64::__m128i,
    std::arch::x86_64::__m128i,
    std::arch::x86_64::__m128i,
) {
    use std::arch::x86_64::*;
    let t0 = _mm_unpacklo_epi32(v0, v1);
    let t1 = _mm_unpackhi_epi32(v0, v1);
    let t2 = _mm_unpacklo_epi32(v2, v3);
    let t3 = _mm_unpackhi_epi32(v2, v3);
    (
        _mm_unpacklo_epi64(t0, t2),
        _mm_unpackhi_epi64(t0, t2),
        _mm_unpacklo_epi64(t1, t3),
        _mm_unpackhi_epi64(t1, t3),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn int_dct4_stages_12_fwd_fast_avx2(
    re: &mut [i32],
    im: &mut [i32],
    bf_s1: i32,
    bf_s2: i32,
    tw1_s1: i32,
    tw1_s2: i32,
) {
    use std::arch::x86_64::*;
    let m = re.len();
    let vbf1 = _mm256_set1_epi64x(bf_s1 as i64);
    let vbf2 = _mm256_set1_epi64x(bf_s2 as i64);
    let vtw1 = _mm256_set1_epi64x(tw1_s1 as i64);
    let vtw2 = _mm256_set1_epi64x(tw1_s2 as i64);
    let zero = _mm256_setzero_si256();
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn lift_fwd(x: __m256i, y: __m256i, s1: __m256i, s2: __m256i) -> (__m256i, __m256i) {
        let x1 = _mm256_add_epi64(x, avx2_mul_rshr24_4(s1, y));
        let y1 = _mm256_add_epi64(y, avx2_mul_rshr24_4(s2, x1));
        let x2 = _mm256_add_epi64(x1, avx2_mul_rshr24_4(s1, y1));
        (x2, y1)
    }
    let mut base = 0;
    while base + 16 <= m {
        let rp = re.as_ptr().add(base);
        let ip = im.as_ptr().add(base);
        let (tr0, tr1, tr2, tr3) = avx2_transpose4_i32(
            _mm_loadu_si128(rp as *const __m128i),
            _mm_loadu_si128(rp.add(4) as *const __m128i),
            _mm_loadu_si128(rp.add(8) as *const __m128i),
            _mm_loadu_si128(rp.add(12) as *const __m128i),
        );
        let (ti0, ti1, ti2, ti3) = avx2_transpose4_i32(
            _mm_loadu_si128(ip as *const __m128i),
            _mm_loadu_si128(ip.add(4) as *const __m128i),
            _mm_loadu_si128(ip.add(8) as *const __m128i),
            _mm_loadu_si128(ip.add(12) as *const __m128i),
        );
        let (r0, r1) = lift_fwd(
            _mm256_cvtepi32_epi64(tr0),
            _mm256_cvtepi32_epi64(tr1),
            vbf1,
            vbf2,
        );
        let r1 = _mm256_sub_epi64(zero, r1);
        let (r2, r3) = lift_fwd(
            _mm256_cvtepi32_epi64(tr2),
            _mm256_cvtepi32_epi64(tr3),
            vbf1,
            vbf2,
        );
        let r3 = _mm256_sub_epi64(zero, r3);
        let (i0, i1) = lift_fwd(
            _mm256_cvtepi32_epi64(ti0),
            _mm256_cvtepi32_epi64(ti1),
            vbf1,
            vbf2,
        );
        let i1 = _mm256_sub_epi64(zero, i1);
        let (i2, i3) = lift_fwd(
            _mm256_cvtepi32_epi64(ti2),
            _mm256_cvtepi32_epi64(ti3),
            vbf1,
            vbf2,
        );
        let i3 = _mm256_sub_epi64(zero, i3);

        let (r3, i3) = lift_fwd(r3, i3, vtw1, vtw2);
        let (r0, r2) = lift_fwd(r0, r2, vbf1, vbf2);
        let r2 = _mm256_sub_epi64(zero, r2);
        let (r1, r3) = lift_fwd(r1, r3, vbf1, vbf2);
        let r3 = _mm256_sub_epi64(zero, r3);
        let (i0, i2) = lift_fwd(i0, i2, vbf1, vbf2);
        let i2 = _mm256_sub_epi64(zero, i2);
        let (i1, i3) = lift_fwd(i1, i3, vbf1, vbf2);
        let i3 = _mm256_sub_epi64(zero, i3);

        let (o0, o1, o2, o3) = avx2_transpose4_i32(
            avx2_pack4_i64_to_i32(r0),
            avx2_pack4_i64_to_i32(r1),
            avx2_pack4_i64_to_i32(r2),
            avx2_pack4_i64_to_i32(r3),
        );
        let (q0, q1, q2, q3) = avx2_transpose4_i32(
            avx2_pack4_i64_to_i32(i0),
            avx2_pack4_i64_to_i32(i1),
            avx2_pack4_i64_to_i32(i2),
            avx2_pack4_i64_to_i32(i3),
        );
        let rmp = re.as_mut_ptr().add(base);
        let imp = im.as_mut_ptr().add(base);
        _mm_storeu_si128(rmp as *mut __m128i, o0);
        _mm_storeu_si128(rmp.add(4) as *mut __m128i, o1);
        _mm_storeu_si128(rmp.add(8) as *mut __m128i, o2);
        _mm_storeu_si128(rmp.add(12) as *mut __m128i, o3);
        _mm_storeu_si128(imp as *mut __m128i, q0);
        _mm_storeu_si128(imp.add(4) as *mut __m128i, q1);
        _mm_storeu_si128(imp.add(8) as *mut __m128i, q2);
        _mm_storeu_si128(imp.add(12) as *mut __m128i, q3);
        base += 16;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn int_dct4_stages_12_inv_fast_avx2(
    re: &mut [i32],
    im: &mut [i32],
    bf_s1: i32,
    bf_s2: i32,
    tw1_s1: i32,
    tw1_s2: i32,
) {
    use std::arch::x86_64::*;
    let m = re.len();
    let vbf1 = _mm256_set1_epi64x(bf_s1 as i64);
    let vbf2 = _mm256_set1_epi64x(bf_s2 as i64);
    let vtw1 = _mm256_set1_epi64x(tw1_s1 as i64);
    let vtw2 = _mm256_set1_epi64x(tw1_s2 as i64);
    let zero = _mm256_setzero_si256();
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn lift_inv(x: __m256i, y: __m256i, s1: __m256i, s2: __m256i) -> (__m256i, __m256i) {
        let x1 = _mm256_sub_epi64(x, avx2_mul_rshr24_4(s1, y));
        let y1 = _mm256_sub_epi64(y, avx2_mul_rshr24_4(s2, x1));
        let x2 = _mm256_sub_epi64(x1, avx2_mul_rshr24_4(s1, y1));
        (x2, y1)
    }
    let mut base = 0;
    while base + 16 <= m {
        let rp = re.as_ptr().add(base);
        let ip = im.as_ptr().add(base);
        let (tr0, tr1, tr2, tr3) = avx2_transpose4_i32(
            _mm_loadu_si128(rp as *const __m128i),
            _mm_loadu_si128(rp.add(4) as *const __m128i),
            _mm_loadu_si128(rp.add(8) as *const __m128i),
            _mm_loadu_si128(rp.add(12) as *const __m128i),
        );
        let (ti0, ti1, ti2, ti3) = avx2_transpose4_i32(
            _mm_loadu_si128(ip as *const __m128i),
            _mm_loadu_si128(ip.add(4) as *const __m128i),
            _mm_loadu_si128(ip.add(8) as *const __m128i),
            _mm_loadu_si128(ip.add(12) as *const __m128i),
        );
        let (i0, i2) = lift_inv(
            _mm256_cvtepi32_epi64(ti0),
            _mm256_sub_epi64(zero, _mm256_cvtepi32_epi64(ti2)),
            vbf1,
            vbf2,
        );
        let (i1, i3) = lift_inv(
            _mm256_cvtepi32_epi64(ti1),
            _mm256_sub_epi64(zero, _mm256_cvtepi32_epi64(ti3)),
            vbf1,
            vbf2,
        );
        let (r0, r2) = lift_inv(
            _mm256_cvtepi32_epi64(tr0),
            _mm256_sub_epi64(zero, _mm256_cvtepi32_epi64(tr2)),
            vbf1,
            vbf2,
        );
        let (r1, r3) = lift_inv(
            _mm256_cvtepi32_epi64(tr1),
            _mm256_sub_epi64(zero, _mm256_cvtepi32_epi64(tr3)),
            vbf1,
            vbf2,
        );
        let (r3, i3) = lift_inv(r3, i3, vtw1, vtw2);

        let (i0, i1) = lift_inv(i0, _mm256_sub_epi64(zero, i1), vbf1, vbf2);
        let (i2, i3) = lift_inv(i2, _mm256_sub_epi64(zero, i3), vbf1, vbf2);
        let (r0, r1) = lift_inv(r0, _mm256_sub_epi64(zero, r1), vbf1, vbf2);
        let (r2, r3) = lift_inv(r2, _mm256_sub_epi64(zero, r3), vbf1, vbf2);

        let (o0, o1, o2, o3) = avx2_transpose4_i32(
            avx2_pack4_i64_to_i32(r0),
            avx2_pack4_i64_to_i32(r1),
            avx2_pack4_i64_to_i32(r2),
            avx2_pack4_i64_to_i32(r3),
        );
        let (q0, q1, q2, q3) = avx2_transpose4_i32(
            avx2_pack4_i64_to_i32(i0),
            avx2_pack4_i64_to_i32(i1),
            avx2_pack4_i64_to_i32(i2),
            avx2_pack4_i64_to_i32(i3),
        );
        let rmp = re.as_mut_ptr().add(base);
        let imp = im.as_mut_ptr().add(base);
        _mm_storeu_si128(rmp as *mut __m128i, o0);
        _mm_storeu_si128(rmp.add(4) as *mut __m128i, o1);
        _mm_storeu_si128(rmp.add(8) as *mut __m128i, o2);
        _mm_storeu_si128(rmp.add(12) as *mut __m128i, o3);
        _mm_storeu_si128(imp as *mut __m128i, q0);
        _mm_storeu_si128(imp.add(4) as *mut __m128i, q1);
        _mm_storeu_si128(imp.add(8) as *mut __m128i, q2);
        _mm_storeu_si128(imp.add(12) as *mut __m128i, q3);
        base += 16;
    }
}

/// SIMD Float MDCT Princen-Bradley windowing & folding (`2*n` input -> `n` folded output).
pub fn mdct_window_fold_simd(windowed: &[f32], win: &[f32], out: &mut [f32]) {
    let n = out.len();
    let half = n / 2;
    let s3h = 3 * half;
    debug_assert_eq!(windowed.len(), 2 * n);
    debug_assert_eq!(win.len(), 2 * n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let wp = windowed.as_ptr();
            let wn = win.as_ptr();
            let op = out.as_mut_ptr();
            let mut p = 0;
            while p + 4 <= half {
                let a = vmulq_f32(
                    vld1q_f32(wp.add(s3h - 4 - p)),
                    vld1q_f32(wn.add(s3h - 4 - p)),
                );
                let a_rev64 = vrev64q_f32(a);
                let a_rev = vextq_f32::<2>(a_rev64, a_rev64);
                let b = vmulq_f32(vld1q_f32(wp.add(s3h + p)), vld1q_f32(wn.add(s3h + p)));
                vst1q_f32(op.add(p), vnegq_f32(vaddq_f32(a_rev, b)));
                p += 4;
            }
            let mut q = 0;
            while q + 4 <= half {
                let c = vmulq_f32(vld1q_f32(wp.add(q)), vld1q_f32(wn.add(q)));
                let d = vmulq_f32(vld1q_f32(wp.add(n - 4 - q)), vld1q_f32(wn.add(n - 4 - q)));
                let d_rev64 = vrev64q_f32(d);
                let d_rev = vextq_f32::<2>(d_rev64, d_rev64);
                vst1q_f32(op.add(half + q), vsubq_f32(c, d_rev));
                q += 4;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if half >= 8 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                mdct_window_fold_avx2(windowed, win, out);
            }
            return;
        }
        if half >= 4 {
            unsafe {
                mdct_window_fold_sse2(windowed, win, out);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let wp = windowed.as_ptr();
            let wn = win.as_ptr();
            let op = out.as_mut_ptr();
            let mut p = 0;
            while p + 4 <= half {
                let a = f32x4_mul(
                    v128_load(wp.add(s3h - 4 - p) as *const v128),
                    v128_load(wn.add(s3h - 4 - p) as *const v128),
                );
                let a_rev = i32x4_shuffle::<3, 2, 1, 0>(a, a);
                let b = f32x4_mul(
                    v128_load(wp.add(s3h + p) as *const v128),
                    v128_load(wn.add(s3h + p) as *const v128),
                );
                v128_store(op.add(p) as *mut v128, f32x4_neg(f32x4_add(a_rev, b)));
                p += 4;
            }
            let mut q = 0;
            while q + 4 <= half {
                let c = f32x4_mul(
                    v128_load(wp.add(q) as *const v128),
                    v128_load(wn.add(q) as *const v128),
                );
                let d = f32x4_mul(
                    v128_load(wp.add(n - 4 - q) as *const v128),
                    v128_load(wn.add(n - 4 - q) as *const v128),
                );
                let d_rev = i32x4_shuffle::<3, 2, 1, 0>(d, d);
                v128_store(op.add(half + q) as *mut v128, f32x4_sub(c, d_rev));
                q += 4;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    {
        for p in 0..half {
            let u_a = windowed[s3h - 1 - p] * win[s3h - 1 - p];
            let u_b = windowed[s3h + p] * win[s3h + p];
            out[p] = -u_a - u_b;
        }
        for q in 0..half {
            let u_c = windowed[q] * win[q];
            let u_d = windowed[n - 1 - q] * win[n - 1 - q];
            out[half + q] = u_c - u_d;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn mdct_window_fold_avx2(windowed: &[f32], win: &[f32], out: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = out.len();
    let half = n / 2;
    let s3h = 3 * half;
    let rev_idx = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
    let zero = _mm256_setzero_ps();
    let wp = windowed.as_ptr();
    let wn = win.as_ptr();
    let op = out.as_mut_ptr();
    let mut p = 0;
    while p + 8 <= half {
        let a = _mm256_mul_ps(
            _mm256_loadu_ps(wp.add(s3h - 8 - p)),
            _mm256_loadu_ps(wn.add(s3h - 8 - p)),
        );
        let a_rev = _mm256_permutevar8x32_ps(a, rev_idx);
        let b = _mm256_mul_ps(
            _mm256_loadu_ps(wp.add(s3h + p)),
            _mm256_loadu_ps(wn.add(s3h + p)),
        );
        _mm256_storeu_ps(op.add(p), _mm256_sub_ps(zero, _mm256_add_ps(a_rev, b)));
        p += 8;
    }
    let mut q = 0;
    while q + 8 <= half {
        let c = _mm256_mul_ps(_mm256_loadu_ps(wp.add(q)), _mm256_loadu_ps(wn.add(q)));
        let d = _mm256_mul_ps(
            _mm256_loadu_ps(wp.add(n - 8 - q)),
            _mm256_loadu_ps(wn.add(n - 8 - q)),
        );
        let d_rev = _mm256_permutevar8x32_ps(d, rev_idx);
        _mm256_storeu_ps(op.add(half + q), _mm256_sub_ps(c, d_rev));
        q += 8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn mdct_window_fold_sse2(windowed: &[f32], win: &[f32], out: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = out.len();
    let half = n / 2;
    let s3h = 3 * half;
    let zero = _mm_setzero_ps();
    let wp = windowed.as_ptr();
    let wn = win.as_ptr();
    let op = out.as_mut_ptr();
    let mut p = 0;
    while p + 4 <= half {
        let a = _mm_mul_ps(
            _mm_loadu_ps(wp.add(s3h - 4 - p)),
            _mm_loadu_ps(wn.add(s3h - 4 - p)),
        );
        let a_rev = _mm_shuffle_ps(a, a, 0x1B);
        let b = _mm_mul_ps(_mm_loadu_ps(wp.add(s3h + p)), _mm_loadu_ps(wn.add(s3h + p)));
        _mm_storeu_ps(op.add(p), _mm_sub_ps(zero, _mm_add_ps(a_rev, b)));
        p += 4;
    }
    let mut q = 0;
    while q + 4 <= half {
        let c = _mm_mul_ps(_mm_loadu_ps(wp.add(q)), _mm_loadu_ps(wn.add(q)));
        let d = _mm_mul_ps(
            _mm_loadu_ps(wp.add(n - 4 - q)),
            _mm_loadu_ps(wn.add(n - 4 - q)),
        );
        let d_rev = _mm_shuffle_ps(d, d, 0x1B);
        _mm_storeu_ps(op.add(half + q), _mm_sub_ps(c, d_rev));
        q += 4;
    }
}

/// SIMD Float IMDCT windowing & overlap-add (`n` DCT-IV output -> `2*n` OLA accumulator).
pub fn imdct_overlap_add_win_simd(f: &[f32], win: &[f32], ola: &mut [f32]) {
    let n = f.len();
    let half = n / 2;
    let s3h = 3 * half;
    debug_assert_eq!(win.len(), 2 * n);
    debug_assert_eq!(ola.len(), 2 * n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let fp = f.as_ptr();
            let wn = win.as_ptr();
            let op = ola.as_mut_ptr();
            let mut q = 0;
            while q + 4 <= half {
                let vf = vld1q_f32(fp.add(half + q));
                let vf_rev64 = vrev64q_f32(vf);
                let vf_rev = vextq_f32::<2>(vf_rev64, vf_rev64);

                let o0 = vld1q_f32(op.add(q));
                let w0 = vld1q_f32(wn.add(q));
                vst1q_f32(op.add(q), vfmaq_f32(o0, vf, w0));

                let o1 = vld1q_f32(op.add(n - 4 - q));
                let w1 = vld1q_f32(wn.add(n - 4 - q));
                vst1q_f32(op.add(n - 4 - q), vfmsq_f32(o1, vf_rev, w1));
                q += 4;
            }
            let mut p = 0;
            while p + 4 <= half {
                let vp = vld1q_f32(fp.add(p));
                let vp_rev64 = vrev64q_f32(vp);
                let vp_rev = vextq_f32::<2>(vp_rev64, vp_rev64);

                let o0 = vld1q_f32(op.add(s3h - 4 - p));
                let w0 = vld1q_f32(wn.add(s3h - 4 - p));
                vst1q_f32(op.add(s3h - 4 - p), vfmsq_f32(o0, vp_rev, w0));

                let o1 = vld1q_f32(op.add(s3h + p));
                let w1 = vld1q_f32(wn.add(s3h + p));
                vst1q_f32(op.add(s3h + p), vfmsq_f32(o1, vp, w1));
                p += 4;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if half >= 8
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("fma")
        {
            unsafe {
                imdct_overlap_add_win_avx2(f, win, ola);
            }
            return;
        }
        if half >= 4 {
            unsafe {
                imdct_overlap_add_win_sse2(f, win, ola);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let fp = f.as_ptr();
            let wn = win.as_ptr();
            let op = ola.as_mut_ptr();
            let mut q = 0;
            while q + 4 <= half {
                let vf = v128_load(fp.add(half + q) as *const v128);
                let vf_rev = i32x4_shuffle::<3, 2, 1, 0>(vf, vf);

                let o0 = v128_load(op.add(q) as *const v128);
                let w0 = v128_load(wn.add(q) as *const v128);
                v128_store(op.add(q) as *mut v128, f32x4_add(o0, f32x4_mul(vf, w0)));

                let o1 = v128_load(op.add(n - 4 - q) as *const v128);
                let w1 = v128_load(wn.add(n - 4 - q) as *const v128);
                v128_store(
                    op.add(n - 4 - q) as *mut v128,
                    f32x4_sub(o1, f32x4_mul(vf_rev, w1)),
                );
                q += 4;
            }
            let mut p = 0;
            while p + 4 <= half {
                let vp = v128_load(fp.add(p) as *const v128);
                let vp_rev = i32x4_shuffle::<3, 2, 1, 0>(vp, vp);

                let o0 = v128_load(op.add(s3h - 4 - p) as *const v128);
                let w0 = v128_load(wn.add(s3h - 4 - p) as *const v128);
                v128_store(
                    op.add(s3h - 4 - p) as *mut v128,
                    f32x4_sub(o0, f32x4_mul(vp_rev, w0)),
                );

                let o1 = v128_load(op.add(s3h + p) as *const v128);
                let w1 = v128_load(wn.add(s3h + p) as *const v128);
                v128_store(
                    op.add(s3h + p) as *mut v128,
                    f32x4_sub(o1, f32x4_mul(vp, w1)),
                );
                p += 4;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    {
        for q in 0..half {
            let v = f[half + q];
            ola[q] += v * win[q];
            ola[n - 1 - q] -= v * win[n - 1 - q];
        }
        for p in 0..half {
            let v = -f[p];
            ola[s3h - 1 - p] += v * win[s3h - 1 - p];
            ola[s3h + p] += v * win[s3h + p];
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn imdct_overlap_add_win_avx2(f: &[f32], win: &[f32], ola: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = f.len();
    let half = n / 2;
    let s3h = 3 * half;
    let rev_idx = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
    let fp = f.as_ptr();
    let wn = win.as_ptr();
    let op = ola.as_mut_ptr();
    let mut q = 0;
    while q + 8 <= half {
        let vf = _mm256_loadu_ps(fp.add(half + q));
        let vf_rev = _mm256_permutevar8x32_ps(vf, rev_idx);
        let o0 = _mm256_loadu_ps(op.add(q));
        let w0 = _mm256_loadu_ps(wn.add(q));
        _mm256_storeu_ps(op.add(q), _mm256_fmadd_ps(vf, w0, o0));
        let o1 = _mm256_loadu_ps(op.add(n - 8 - q));
        let w1 = _mm256_loadu_ps(wn.add(n - 8 - q));
        _mm256_storeu_ps(op.add(n - 8 - q), _mm256_fnmadd_ps(vf_rev, w1, o1));
        q += 8;
    }
    let mut p = 0;
    while p + 8 <= half {
        let vp = _mm256_loadu_ps(fp.add(p));
        let vp_rev = _mm256_permutevar8x32_ps(vp, rev_idx);
        let o0 = _mm256_loadu_ps(op.add(s3h - 8 - p));
        let w0 = _mm256_loadu_ps(wn.add(s3h - 8 - p));
        _mm256_storeu_ps(op.add(s3h - 8 - p), _mm256_fnmadd_ps(vp_rev, w0, o0));
        let o1 = _mm256_loadu_ps(op.add(s3h + p));
        let w1 = _mm256_loadu_ps(wn.add(s3h + p));
        _mm256_storeu_ps(op.add(s3h + p), _mm256_fnmadd_ps(vp, w1, o1));
        p += 8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn imdct_overlap_add_win_sse2(f: &[f32], win: &[f32], ola: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = f.len();
    let half = n / 2;
    let s3h = 3 * half;
    let fp = f.as_ptr();
    let wn = win.as_ptr();
    let op = ola.as_mut_ptr();
    let mut q = 0;
    while q + 4 <= half {
        let vf = _mm_loadu_ps(fp.add(half + q));
        let vf_rev = _mm_shuffle_ps(vf, vf, 0x1B);
        let o0 = _mm_loadu_ps(op.add(q));
        let w0 = _mm_loadu_ps(wn.add(q));
        _mm_storeu_ps(op.add(q), _mm_add_ps(o0, _mm_mul_ps(vf, w0)));
        let o1 = _mm_loadu_ps(op.add(n - 4 - q));
        let w1 = _mm_loadu_ps(wn.add(n - 4 - q));
        _mm_storeu_ps(op.add(n - 4 - q), _mm_sub_ps(o1, _mm_mul_ps(vf_rev, w1)));
        q += 4;
    }
    let mut p = 0;
    while p + 4 <= half {
        let vp = _mm_loadu_ps(fp.add(p));
        let vp_rev = _mm_shuffle_ps(vp, vp, 0x1B);
        let o0 = _mm_loadu_ps(op.add(s3h - 4 - p));
        let w0 = _mm_loadu_ps(wn.add(s3h - 4 - p));
        _mm_storeu_ps(op.add(s3h - 4 - p), _mm_sub_ps(o0, _mm_mul_ps(vp_rev, w0)));
        let o1 = _mm_loadu_ps(op.add(s3h + p));
        let w1 = _mm_loadu_ps(wn.add(s3h + p));
        _mm_storeu_ps(op.add(s3h + p), _mm_sub_ps(o1, _mm_mul_ps(vp, w1)));
        p += 4;
    }
}

/// Single-pass SIMD computation of `(sum(a[i]^2), count(|a[i]| < 1e-12))` for HF restoration.
#[inline]
pub fn sum_sq_and_zeros_f32(a: &[f32]) -> (f32, usize) {
    #[allow(unused_variables)]
    let n = a.len();

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let eps = vdupq_n_f32(1e-12);
            let mut vsum = vdupq_n_f32(0.0);
            let mut vz = vdupq_n_u32(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = vld1q_f32(a.as_ptr().add(i));
                vsum = vfmaq_f32(vsum, v, v);
                let is_z = vcltq_f32(vabsq_f32(v), eps); // 0xFFFF_FFFF if zero, else 0
                vz = vsubq_u32(vz, is_z); // subtracting -1 adds 1!
                i += 4;
            }
            let mut sq = vaddvq_f32(vsum);
            let mut zeros = vaddvq_u32(vz) as usize;
            while i < n {
                let v = a[i];
                sq += v * v;
                if v.abs() < 1e-12 {
                    zeros += 1;
                }
                i += 1;
            }
            return (sq, zeros);
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { sum_sq_and_zeros_f32_avx2(a) };
        }
        if n >= 4 {
            return unsafe { sum_sq_and_zeros_f32_sse2(a) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let eps = f32x4_splat(1e-12);
            let mut vsum = f32x4_splat(0.0);
            let mut vz = i32x4_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let v = v128_load(a.as_ptr().add(i) as *const v128);
                vsum = f32x4_add(vsum, f32x4_mul(v, v));
                let is_z = f32x4_lt(f32x4_abs(v), eps);
                vz = i32x4_sub(vz, is_z);
                i += 4;
            }
            let mut sq = f32x4_extract_lane::<0>(vsum)
                + f32x4_extract_lane::<1>(vsum)
                + f32x4_extract_lane::<2>(vsum)
                + f32x4_extract_lane::<3>(vsum);
            let mut zeros = (i32x4_extract_lane::<0>(vz)
                + i32x4_extract_lane::<1>(vz)
                + i32x4_extract_lane::<2>(vz)
                + i32x4_extract_lane::<3>(vz)) as usize;
            while i < n {
                let v = a[i];
                sq += v * v;
                if v.abs() < 1e-12 {
                    zeros += 1;
                }
                i += 1;
            }
            return (sq, zeros);
        }
    }

    #[allow(unreachable_code)]
    {
        let mut sq = 0.0f32;
        let mut zeros = 0usize;
        for &v in a {
            sq += v * v;
            if v.abs() < 1e-12 {
                zeros += 1;
            }
        }
        (sq, zeros)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn sum_sq_and_zeros_f32_avx2(a: &[f32]) -> (f32, usize) {
    use std::arch::x86_64::*;
    let n = a.len();
    let abs_mask = _mm256_set1_ps(f32::from_bits(0x7FFF_FFFF));
    let eps = _mm256_set1_ps(1e-12);
    let mut vsum = _mm256_setzero_ps();
    let mut zeros = 0usize;
    let mut i = 0;
    while i + 8 <= n {
        let v = _mm256_loadu_ps(a.as_ptr().add(i));
        vsum = _mm256_fmadd_ps(v, v, vsum);
        let mask = _mm256_movemask_ps(_mm256_cmp_ps(_mm256_and_ps(v, abs_mask), eps, _CMP_LT_OQ));
        zeros += (mask as u32).count_ones() as usize;
        i += 8;
    }
    let lo = _mm256_castps256_ps128(vsum);
    let hi = _mm256_extractf128_ps(vsum, 1);
    let mut s4 = _mm_add_ps(lo, hi);
    if i + 4 <= n {
        let v = _mm_loadu_ps(a.as_ptr().add(i));
        s4 = _mm_fmadd_ps(v, v, s4);
        let abs4 = _mm_set1_ps(f32::from_bits(0x7FFF_FFFF));
        let eps4 = _mm_set1_ps(1e-12);
        let mask = _mm_movemask_ps(_mm_cmplt_ps(_mm_and_ps(v, abs4), eps4));
        zeros += (mask as u32).count_ones() as usize;
        i += 4;
    }
    let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
    let mut sq = _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)));
    while i < n {
        let v = a[i];
        sq += v * v;
        if v.abs() < 1e-12 {
            zeros += 1;
        }
        i += 1;
    }
    (sq, zeros)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn sum_sq_and_zeros_f32_sse2(a: &[f32]) -> (f32, usize) {
    use std::arch::x86_64::*;
    let n = a.len();
    let abs_mask = _mm_set1_ps(f32::from_bits(0x7FFF_FFFF));
    let eps = _mm_set1_ps(1e-12);
    let mut vsum = _mm_setzero_ps();
    let mut zeros = 0usize;
    let mut i = 0;
    while i + 4 <= n {
        let v = _mm_loadu_ps(a.as_ptr().add(i));
        vsum = _mm_add_ps(vsum, _mm_mul_ps(v, v));
        let mask = _mm_movemask_ps(_mm_cmplt_ps(_mm_and_ps(v, abs_mask), eps));
        zeros += (mask as u32).count_ones() as usize;
        i += 4;
    }
    let s2 = _mm_add_ps(vsum, _mm_movehl_ps(vsum, vsum));
    let mut sq = _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps(s2, s2, 1)));
    while i < n {
        let v = a[i];
        sq += v * v;
        if v.abs() < 1e-12 {
            zeros += 1;
        }
        i += 1;
    }
    (sq, zeros)
}

/// Vectorized `dst[i] = src[i] * gain`.
#[inline]
pub fn scale_copy_f32(dst: &mut [f32], src: &[f32], gain: f32) {
    let n = dst.len();
    debug_assert_eq!(src.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vg = vdupq_n_f32(gain);
            let mut i = 0;
            while i + 4 <= n {
                vst1q_f32(
                    dst.as_mut_ptr().add(i),
                    vmulq_f32(vld1q_f32(src.as_ptr().add(i)), vg),
                );
                i += 4;
            }
            while i < n {
                dst[i] = src[i] * gain;
                i += 1;
            }
        }
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") {
            unsafe {
                scale_copy_f32_avx2(dst, src, gain);
            }
            return;
        }
        if n >= 4 {
            unsafe {
                scale_copy_f32_sse2(dst, src, gain);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vg = f32x4_splat(gain);
            let mut i = 0;
            while i + 4 <= n {
                let vs = v128_load(src.as_ptr().add(i) as *const v128);
                v128_store(dst.as_mut_ptr().add(i) as *mut v128, f32x4_mul(vs, vg));
                i += 4;
            }
            while i < n {
                dst[i] = src[i] * gain;
                i += 1;
            }
        }
        return;
    }

    #[allow(unreachable_code)]
    for i in 0..n {
        dst[i] = src[i] * gain;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scale_copy_f32_avx2(dst: &mut [f32], src: &[f32], gain: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let vg = _mm256_set1_ps(gain);
    let mut i = 0;
    while i + 8 <= n {
        _mm256_storeu_ps(
            dst.as_mut_ptr().add(i),
            _mm256_mul_ps(_mm256_loadu_ps(src.as_ptr().add(i)), vg),
        );
        i += 8;
    }
    if i + 4 <= n {
        let vg4 = _mm_set1_ps(gain);
        _mm_storeu_ps(
            dst.as_mut_ptr().add(i),
            _mm_mul_ps(_mm_loadu_ps(src.as_ptr().add(i)), vg4),
        );
        i += 4;
    }
    while i < n {
        dst[i] = src[i] * gain;
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scale_copy_f32_sse2(dst: &mut [f32], src: &[f32], gain: f32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let vg = _mm_set1_ps(gain);
    let mut i = 0;
    while i + 4 <= n {
        _mm_storeu_ps(
            dst.as_mut_ptr().add(i),
            _mm_mul_ps(_mm_loadu_ps(src.as_ptr().add(i)), vg),
        );
        i += 4;
    }
    while i < n {
        dst[i] = src[i] * gain;
        i += 1;
    }
}

/// SIMD single-pass exact `(dot(a, b), sum_sq(b))` for lossless spectral bands (`len <= 128`).
/// Uses fast `i64` SIMD widening accumulation when magnitudes fit safely (`< 2^26`), else exact `i128`.
#[inline]
pub fn dot_and_den_i32_simd(a: &[i32], b: &[i32]) -> (i128, i128) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        if n >= 4 && n <= 128 {
            unsafe {
                let mut or_acc = vdupq_n_s32(0);
                let mut dot_acc = vdupq_n_s64(0);
                let mut den_acc = vdupq_n_s64(0);
                let mut i = 0;
                while i + 4 <= n {
                    let va = vld1q_s32(a.as_ptr().add(i));
                    let vb = vld1q_s32(b.as_ptr().add(i));
                    let ma = veorq_s32(va, vshrq_n_s32::<31>(va));
                    let mb = veorq_s32(vb, vshrq_n_s32::<31>(vb));
                    or_acc = vorrq_s32(or_acc, vorrq_s32(ma, mb));
                    dot_acc = vmlal_s32(dot_acc, vget_low_s32(va), vget_low_s32(vb));
                    dot_acc = vmlal_high_s32(dot_acc, va, vb);
                    den_acc = vmlal_s32(den_acc, vget_low_s32(vb), vget_low_s32(vb));
                    den_acc = vmlal_high_s32(den_acc, vb, vb);
                    i += 4;
                }
                let mut or_scalar = vmaxvq_u32(vreinterpretq_u32_s32(or_acc));
                let mut dot64 = vaddvq_s64(dot_acc);
                let mut den64 = vaddvq_s64(den_acc);
                while i < n {
                    let va = a[i];
                    let vb = b[i];
                    or_scalar |= ((va ^ (va >> 31)) | (vb ^ (vb >> 31))) as u32;
                    dot64 = dot64.wrapping_add((va as i64) * (vb as i64));
                    den64 = den64.wrapping_add((vb as i64) * (vb as i64));
                    i += 1;
                }
                if or_scalar < (1u32 << 26) {
                    return (dot64 as i128, den64 as i128);
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && n <= 128 && std::is_x86_feature_detected!("avx2") {
            if let Some(res) = unsafe { dot_and_den_i32_avx2(a, b) } {
                return res;
            }
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        if n >= 4 && n <= 128 {
            unsafe {
                let mut or_acc = i32x4_splat(0);
                let mut dot_acc = i64x2_splat(0);
                let mut den_acc = i64x2_splat(0);
                let mut i = 0;
                while i + 4 <= n {
                    let va = v128_load(a.as_ptr().add(i) as *const v128);
                    let vb = v128_load(b.as_ptr().add(i) as *const v128);
                    let ma = v128_xor(va, i32x4_shr(va, 31));
                    let mb = v128_xor(vb, i32x4_shr(vb, 31));
                    or_acc = v128_or(or_acc, v128_or(ma, mb));
                    dot_acc = i64x2_add(
                        dot_acc,
                        i64x2_add(
                            i64x2_extmul_low_i32x4(va, vb),
                            i64x2_extmul_high_i32x4(va, vb),
                        ),
                    );
                    den_acc = i64x2_add(
                        den_acc,
                        i64x2_add(
                            i64x2_extmul_low_i32x4(vb, vb),
                            i64x2_extmul_high_i32x4(vb, vb),
                        ),
                    );
                    i += 4;
                }
                let mut or_scalar = (i32x4_extract_lane::<0>(or_acc)
                    | i32x4_extract_lane::<1>(or_acc)
                    | i32x4_extract_lane::<2>(or_acc)
                    | i32x4_extract_lane::<3>(or_acc)) as u32;
                let mut dot64 = i64x2_extract_lane::<0>(dot_acc) + i64x2_extract_lane::<1>(dot_acc);
                let mut den64 = i64x2_extract_lane::<0>(den_acc) + i64x2_extract_lane::<1>(den_acc);
                while i < n {
                    let va = a[i];
                    let vb = b[i];
                    or_scalar |= ((va ^ (va >> 31)) | (vb ^ (vb >> 31))) as u32;
                    dot64 = dot64.wrapping_add((va as i64) * (vb as i64));
                    den64 = den64.wrapping_add((vb as i64) * (vb as i64));
                    i += 1;
                }
                if or_scalar < (1u32 << 26) {
                    return (dot64 as i128, den64 as i128);
                }
            }
        }
    }

    let mut dot: i128 = 0;
    let mut den: i128 = 0;
    for i in 0..n {
        let vb = b[i] as i128;
        dot += (a[i] as i128) * vb;
        den += vb * vb;
    }
    (dot, den)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_and_den_i32_avx2(a: &[i32], b: &[i32]) -> Option<(i128, i128)> {
    use std::arch::x86_64::*;
    let n = a.len();
    let safe_mask = _mm_set1_epi32((!((1u32 << 26) - 1)) as i32);
    let mut or_acc = _mm_setzero_si128();
    let mut dot_acc = _mm256_setzero_si256();
    let mut den_acc = _mm256_setzero_si256();
    let mut i = 0;
    while i + 4 <= n {
        let va128 = _mm_loadu_si128(a.as_ptr().add(i) as *const __m128i);
        let vb128 = _mm_loadu_si128(b.as_ptr().add(i) as *const __m128i);
        let ma = _mm_xor_si128(va128, _mm_srai_epi32(va128, 31));
        let mb = _mm_xor_si128(vb128, _mm_srai_epi32(vb128, 31));
        or_acc = _mm_or_si128(or_acc, _mm_or_si128(ma, mb));
        let va = _mm256_cvtepi32_epi64(va128);
        let vb = _mm256_cvtepi32_epi64(vb128);
        dot_acc = _mm256_add_epi64(dot_acc, _mm256_mul_epi32(va, vb));
        den_acc = _mm256_add_epi64(den_acc, _mm256_mul_epi32(vb, vb));
        i += 4;
    }
    let mut ok = _mm_testz_si128(or_acc, safe_mask) != 0;
    let hsum = |v: __m256i| -> i64 {
        let s128 = _mm_add_epi64(_mm256_castsi256_si128(v), _mm256_extracti128_si256(v, 1));
        _mm_cvtsi128_si64(_mm_add_epi64(s128, _mm_srli_si128(s128, 8)))
    };
    let mut dot64 = hsum(dot_acc);
    let mut den64 = hsum(den_acc);
    while i < n {
        let va = a[i];
        let vb = b[i];
        let m = ((va ^ (va >> 31)) | (vb ^ (vb >> 31))) as u32;
        if m >= (1u32 << 26) {
            ok = false;
        }
        dot64 = dot64.wrapping_add((va as i64) * (vb as i64));
        den64 = den64.wrapping_add((vb as i64) * (vb as i64));
        i += 1;
    }
    if ok {
        Some((dot64 as i128, den64 as i128))
    } else {
        None
    }
}

/// Bit-exact SIMD L1 norm `sum |(f[i] as i64) - ((gi * (w[i] as i64) + 32) >> 6)|`.
#[inline]
pub fn scaled_l1_norm_q6_simd(f: &[i32], w: &[i32], gq: i8) -> u64 {
    let n = f.len();
    debug_assert_eq!(w.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let vg_lo = vdup_n_s32(gq as i32);
            let vg_hi = vdupq_n_s32(gq as i32);
            let v32 = vdupq_n_s64(32);
            let mut acc = vdupq_n_u64(0);
            let mut i = 0;
            while i + 4 <= n {
                let vf = vld1q_s32(f.as_ptr().add(i));
                let vw = vld1q_s32(w.as_ptr().add(i));
                let p_lo = vshrq_n_s64::<6>(vaddq_s64(vmull_s32(vget_low_s32(vw), vg_lo), v32));
                let p_hi = vshrq_n_s64::<6>(vaddq_s64(vmull_high_s32(vw, vg_hi), v32));
                let d_lo = vabsq_s64(vsubq_s64(vmovl_s32(vget_low_s32(vf)), p_lo));
                let d_hi = vabsq_s64(vsubq_s64(vmovl_high_s32(vf), p_hi));
                acc = vaddq_u64(acc, vreinterpretq_u64_s64(vaddq_s64(d_lo, d_hi)));
                i += 4;
            }
            let mut sum = vaddvq_u64(acc);
            let gi = gq as i64;
            while i < n {
                let p = (gi * (w[i] as i64) + 32) >> 6;
                sum += ((f[i] as i64) - p).unsigned_abs();
                i += 1;
            }
            return sum;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let vg = i32x4_splat(gq as i32);
            let v32 = i64x2_splat(32);
            let mut acc = i64x2_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let vf = v128_load(f.as_ptr().add(i) as *const v128);
                let vw = v128_load(w.as_ptr().add(i) as *const v128);
                let p_lo = i64x2_shr(i64x2_add(i64x2_extmul_low_i32x4(vw, vg), v32), 6);
                let p_hi = i64x2_shr(i64x2_add(i64x2_extmul_high_i32x4(vw, vg), v32), 6);
                let d_lo = i64x2_abs(i64x2_sub(i64x2_extend_low_i32x4(vf), p_lo));
                let d_hi = i64x2_abs(i64x2_sub(i64x2_extend_high_i32x4(vf), p_hi));
                acc = i64x2_add(acc, i64x2_add(d_lo, d_hi));
                i += 4;
            }
            let mut sum =
                (i64x2_extract_lane::<0>(acc) as u64) + (i64x2_extract_lane::<1>(acc) as u64);
            let gi = gq as i64;
            while i < n {
                let p = (gi * (w[i] as i64) + 32) >> 6;
                sum += ((f[i] as i64) - p).unsigned_abs();
                i += 1;
            }
            return sum;
        }
    }

    #[allow(unreachable_code)]
    {
        let gi = gq as i64;
        let mut sum = 0u64;
        for i in 0..n {
            let p = (gi * (w[i] as i64) + 32) >> 6;
            sum += ((f[i] as i64) - p).unsigned_abs();
        }
        sum
    }
}

/// Bit-exact SIMD L1 norm `sum |(f[i] as i64) - ((a1*p1[i] + a2*p2[i] + 64) >> 7)|`.
#[inline]
pub fn ar2_l1_norm_q7_simd(f: &[i32], p1: &[i32], p2: &[i32], a1_q7: i16, a2_q7: i16) -> u64 {
    let n = f.len();
    debug_assert_eq!(p1.len(), n);
    debug_assert_eq!(p2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let va1_lo = vdup_n_s32(a1_q7 as i32);
            let va1_hi = vdupq_n_s32(a1_q7 as i32);
            let va2_lo = vdup_n_s32(a2_q7 as i32);
            let va2_hi = vdupq_n_s32(a2_q7 as i32);
            let v64 = vdupq_n_s64(64);
            let mut acc = vdupq_n_u64(0);
            let mut i = 0;
            while i + 4 <= n {
                let vf = vld1q_s32(f.as_ptr().add(i));
                let vp1 = vld1q_s32(p1.as_ptr().add(i));
                let vp2 = vld1q_s32(p2.as_ptr().add(i));
                let lo = vmlal_s32(
                    vmull_s32(vget_low_s32(vp1), va1_lo),
                    vget_low_s32(vp2),
                    va2_lo,
                );
                let hi = vmlal_high_s32(vmull_high_s32(vp1, va1_hi), vp2, va2_hi);
                let p_lo = vshrq_n_s64::<7>(vaddq_s64(lo, v64));
                let p_hi = vshrq_n_s64::<7>(vaddq_s64(hi, v64));
                let d_lo = vabsq_s64(vsubq_s64(vmovl_s32(vget_low_s32(vf)), p_lo));
                let d_hi = vabsq_s64(vsubq_s64(vmovl_high_s32(vf), p_hi));
                acc = vaddq_u64(acc, vreinterpretq_u64_s64(vaddq_s64(d_lo, d_hi)));
                i += 4;
            }
            let mut sum = vaddvq_u64(acc);
            let a1i = a1_q7 as i64;
            let a2i = a2_q7 as i64;
            while i < n {
                let p = (a1i * (p1[i] as i64) + a2i * (p2[i] as i64) + 64) >> 7;
                sum += ((f[i] as i64) - p).unsigned_abs();
                i += 1;
            }
            return sum;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let va1 = i32x4_splat(a1_q7 as i32);
            let va2 = i32x4_splat(a2_q7 as i32);
            let v64 = i64x2_splat(64);
            let mut acc = i64x2_splat(0);
            let mut i = 0;
            while i + 4 <= n {
                let vf = v128_load(f.as_ptr().add(i) as *const v128);
                let vp1 = v128_load(p1.as_ptr().add(i) as *const v128);
                let vp2 = v128_load(p2.as_ptr().add(i) as *const v128);
                let lo = i64x2_add(
                    i64x2_extmul_low_i32x4(vp1, va1),
                    i64x2_extmul_low_i32x4(vp2, va2),
                );
                let hi = i64x2_add(
                    i64x2_extmul_high_i32x4(vp1, va1),
                    i64x2_extmul_high_i32x4(vp2, va2),
                );
                let p_lo = i64x2_shr(i64x2_add(lo, v64), 7);
                let p_hi = i64x2_shr(i64x2_add(hi, v64), 7);
                let d_lo = i64x2_abs(i64x2_sub(i64x2_extend_low_i32x4(vf), p_lo));
                let d_hi = i64x2_abs(i64x2_sub(i64x2_extend_high_i32x4(vf), p_hi));
                acc = i64x2_add(acc, i64x2_add(d_lo, d_hi));
                i += 4;
            }
            let mut sum =
                (i64x2_extract_lane::<0>(acc) as u64) + (i64x2_extract_lane::<1>(acc) as u64);
            let a1i = a1_q7 as i64;
            let a2i = a2_q7 as i64;
            while i < n {
                let p = (a1i * (p1[i] as i64) + a2i * (p2[i] as i64) + 64) >> 7;
                sum += ((f[i] as i64) - p).unsigned_abs();
                i += 1;
            }
            return sum;
        }
    }

    #[allow(unreachable_code)]
    {
        let a1i = a1_q7 as i64;
        let a2i = a2_q7 as i64;
        let mut sum = 0u64;
        for i in 0..n {
            let p = (a1i * (p1[i] as i64) + a2i * (p2[i] as i64) + 64) >> 7;
            sum += ((f[i] as i64) - p).unsigned_abs();
        }
        sum
    }
}

/// SIMD 5-way normal-equation statistics `(suu, svv, suv, syu, syv)` for Forward Band AR(2).
#[inline]
pub fn band_ar2_stats_f64_simd(f: &[i32], p1: &[i32], p2: &[i32]) -> (f64, f64, f64, f64, f64) {
    let n = f.len();
    debug_assert_eq!(p1.len(), n);
    debug_assert_eq!(p2.len(), n);

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        unsafe {
            let mut vuu = vdupq_n_f64(0.0);
            let mut vvv = vdupq_n_f64(0.0);
            let mut vuv = vdupq_n_f64(0.0);
            let mut vyu = vdupq_n_f64(0.0);
            let mut vyv = vdupq_n_f64(0.0);
            let mut i = 0;
            while i + 2 <= n {
                let y = vcvtq_f64_s64(vmovl_s32(vld1_s32(f.as_ptr().add(i))));
                let u = vcvtq_f64_s64(vmovl_s32(vld1_s32(p1.as_ptr().add(i))));
                let v = vcvtq_f64_s64(vmovl_s32(vld1_s32(p2.as_ptr().add(i))));
                vuu = vfmaq_f64(vuu, u, u);
                vvv = vfmaq_f64(vvv, v, v);
                vuv = vfmaq_f64(vuv, u, v);
                vyu = vfmaq_f64(vyu, y, u);
                vyv = vfmaq_f64(vyv, y, v);
                i += 2;
            }
            let mut suu = vaddvq_f64(vuu);
            let mut svv = vaddvq_f64(vvv);
            let mut suv = vaddvq_f64(vuv);
            let mut syu = vaddvq_f64(vyu);
            let mut syv = vaddvq_f64(vyv);
            while i < n {
                let y = f[i] as f64;
                let u = p1[i] as f64;
                let v = p2[i] as f64;
                suu += u * u;
                svv += v * v;
                suv += u * v;
                syu += y * u;
                syv += y * v;
                i += 1;
            }
            return (suu, svv, suv, syu, syv);
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 4 && std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return unsafe { band_ar2_stats_f64_avx2(f, p1, p2) };
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        unsafe {
            let mut vuu = f64x2_splat(0.0);
            let mut vvv = f64x2_splat(0.0);
            let mut vuv = f64x2_splat(0.0);
            let mut vyu = f64x2_splat(0.0);
            let mut vyv = f64x2_splat(0.0);
            let mut i = 0;
            while i + 4 <= n {
                let yf = v128_load(f.as_ptr().add(i) as *const v128);
                let uf = v128_load(p1.as_ptr().add(i) as *const v128);
                let vf = v128_load(p2.as_ptr().add(i) as *const v128);
                let y0 = f64x2_convert_low_i32x4(yf);
                let u0 = f64x2_convert_low_i32x4(uf);
                let v0 = f64x2_convert_low_i32x4(vf);
                vuu = f64x2_add(vuu, f64x2_mul(u0, u0));
                vvv = f64x2_add(vvv, f64x2_mul(v0, v0));
                vuv = f64x2_add(vuv, f64x2_mul(u0, v0));
                vyu = f64x2_add(vyu, f64x2_mul(y0, u0));
                vyv = f64x2_add(vyv, f64x2_mul(y0, v0));
                let y1 = f64x2_convert_low_i32x4(i32x4_shuffle::<2, 3, 2, 3>(yf, yf));
                let u1 = f64x2_convert_low_i32x4(i32x4_shuffle::<2, 3, 2, 3>(uf, uf));
                let v1 = f64x2_convert_low_i32x4(i32x4_shuffle::<2, 3, 2, 3>(vf, vf));
                vuu = f64x2_add(vuu, f64x2_mul(u1, u1));
                vvv = f64x2_add(vvv, f64x2_mul(v1, v1));
                vuv = f64x2_add(vuv, f64x2_mul(u1, v1));
                vyu = f64x2_add(vyu, f64x2_mul(y1, u1));
                vyv = f64x2_add(vyv, f64x2_mul(y1, v1));
                i += 4;
            }
            let mut suu = f64x2_extract_lane::<0>(vuu) + f64x2_extract_lane::<1>(vuu);
            let mut svv = f64x2_extract_lane::<0>(vvv) + f64x2_extract_lane::<1>(vvv);
            let mut suv = f64x2_extract_lane::<0>(vuv) + f64x2_extract_lane::<1>(vuv);
            let mut syu = f64x2_extract_lane::<0>(vyu) + f64x2_extract_lane::<1>(vyu);
            let mut syv = f64x2_extract_lane::<0>(vyv) + f64x2_extract_lane::<1>(vyv);
            while i < n {
                let y = f[i] as f64;
                let u = p1[i] as f64;
                let v = p2[i] as f64;
                suu += u * u;
                svv += v * v;
                suv += u * v;
                syu += y * u;
                syv += y * v;
                i += 1;
            }
            return (suu, svv, suv, syu, syv);
        }
    }

    #[allow(unreachable_code)]
    {
        let (mut suu, mut svv, mut suv, mut syu, mut syv) = (0.0f64, 0.0, 0.0, 0.0, 0.0);
        for i in 0..n {
            let y = f[i] as f64;
            let u = p1[i] as f64;
            let v = p2[i] as f64;
            suu += u * u;
            svv += v * v;
            suv += u * v;
            syu += y * u;
            syv += y * v;
        }
        (suu, svv, suv, syu, syv)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn band_ar2_stats_f64_avx2(f: &[i32], p1: &[i32], p2: &[i32]) -> (f64, f64, f64, f64, f64) {
    use std::arch::x86_64::*;
    let n = f.len();
    let mut vuu = _mm256_setzero_pd();
    let mut vvv = _mm256_setzero_pd();
    let mut vuv = _mm256_setzero_pd();
    let mut vyu = _mm256_setzero_pd();
    let mut vyv = _mm256_setzero_pd();
    let mut i = 0;
    while i + 4 <= n {
        let y = _mm256_cvtepi32_pd(_mm_loadu_si128(f.as_ptr().add(i) as *const __m128i));
        let u = _mm256_cvtepi32_pd(_mm_loadu_si128(p1.as_ptr().add(i) as *const __m128i));
        let v = _mm256_cvtepi32_pd(_mm_loadu_si128(p2.as_ptr().add(i) as *const __m128i));
        vuu = _mm256_fmadd_pd(u, u, vuu);
        vvv = _mm256_fmadd_pd(v, v, vvv);
        vuv = _mm256_fmadd_pd(u, v, vuv);
        vyu = _mm256_fmadd_pd(y, u, vyu);
        vyv = _mm256_fmadd_pd(y, v, vyv);
        i += 4;
    }
    let hsum = |v: __m256d| -> f64 {
        let s2 = _mm_add_pd(_mm256_castpd256_pd128(v), _mm256_extractf128_pd(v, 1));
        _mm_cvtsd_f64(_mm_add_sd(s2, _mm_unpackhi_pd(s2, s2)))
    };
    let mut suu = hsum(vuu);
    let mut svv = hsum(vvv);
    let mut suv = hsum(vuv);
    let mut syu = hsum(vyu);
    let mut syv = hsum(vyv);
    while i < n {
        let y = f[i] as f64;
        let u = p1[i] as f64;
        let v = p2[i] as f64;
        suu += u * u;
        svv += v * v;
        suv += u * v;
        syu += y * u;
        syv += y * v;
        i += 1;
    }
    (suu, svv, suv, syu, syv)
}

// ============================================================================
// 7. Scoped x86_64 FTZ/DAZ Denormal Guard & Fused Single-Dispatch Float DCT-IV
// ============================================================================

/// Scoped RAII guard enabling SSE/AVX Flush-To-Zero (`FTZ`, bit 15) and Denormals-Are-Zero
/// (`DAZ`, bit 6) in `MXCSR` (`0x8040`) during floating-point lossy MDCT/IMDCT DSP on `x86_64`
/// (Intel Core, AMD Ryzen, Steam Deck Zen 2), restoring the caller's exact `MXCSR` on drop.
pub struct ScopedFlushDenormals {
    #[cfg(target_arch = "x86_64")]
    prev_mxcsr: u32,
    #[cfg(target_arch = "x86_64")]
    changed: bool,
}

impl ScopedFlushDenormals {
    #[inline]
    pub fn enter() -> Self {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            let mut prev = 0u32;
            std::arch::asm!(
                "stmxcsr [{}]",
                in(reg) &mut prev,
                options(nostack, preserves_flags),
            );
            let next = prev | 0x8040;
            let changed = next != prev;
            if changed {
                std::arch::asm!(
                    "ldmxcsr [{}]",
                    in(reg) &next,
                    options(readonly, nostack, preserves_flags),
                );
            }
            Self {
                prev_mxcsr: prev,
                changed,
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Self {}
        }
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for ScopedFlushDenormals {
    #[inline]
    fn drop(&mut self) {
        if self.changed {
            unsafe {
                std::arch::asm!(
                    "ldmxcsr [{}]",
                    in(reg) &self.prev_mxcsr,
                    options(readonly, nostack, preserves_flags),
                );
            }
        }
    }
}

/// Fused single-dispatch SIMD floating-point DCT-IV core (Steps 2..5: Radix-4 + all Radix-2
/// butterfly stages + symmetric contiguous Post-rotation unpack).
/// Eliminates 127 per-butterfly CPUID checks and AVX-SSE transitions per frame on x86_64.
pub fn float_dct4_core_simd(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    let m = re.len();
    debug_assert_eq!(im.len(), m);
    debug_assert_eq!(post_cos.len(), m);
    debug_assert_eq!(post_sin.len(), m);
    debug_assert_eq!(buf.len(), 2 * m);

    #[cfg(target_arch = "aarch64")]
    {
        if m >= 8 && (m & 7) == 0 {
            unsafe {
                float_dct4_core_neon(re, im, fft_cos, fft_sin, post_cos, post_sin, buf);
            }
            return;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        if m >= 8 && (m & 7) == 0 {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                unsafe {
                    float_dct4_core_avx2(re, im, fft_cos, fft_sin, post_cos, post_sin, buf);
                }
                return;
            }
            unsafe {
                float_dct4_core_sse2(re, im, fft_cos, fft_sin, post_cos, post_sin, buf);
            }
            return;
        }
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        if m >= 8 && (m & 7) == 0 {
            unsafe {
                float_dct4_core_wasm128(re, im, fft_cos, fft_sin, post_cos, post_sin, buf);
            }
            return;
        }
    }

    float_dct4_core_scalar(re, im, fft_cos, fft_sin, post_cos, post_sin, buf);
}

#[inline]
fn float_dct4_radix4_pass(re: &mut [f32], im: &mut [f32]) {
    let m = re.len();
    if m >= 4 {
        for base in (0..m).step_by(4) {
            let (x0, x1, x2, x3) = (re[base], re[base + 1], re[base + 2], re[base + 3]);
            let (y0, y1, y2, y3) = (im[base], im[base + 1], im[base + 2], im[base + 3]);
            let (a0, a1, a2, a3) = (x0 + x1, x0 - x1, x2 + x3, x2 - x3);
            let (b0, b1, b2, b3) = (y0 + y1, y0 - y1, y2 + y3, y2 - y3);
            re[base] = a0 + a2;
            re[base + 2] = a0 - a2;
            im[base] = b0 + b2;
            im[base + 2] = b0 - b2;
            re[base + 1] = a1 - b3;
            re[base + 3] = a1 + b3;
            im[base + 1] = b1 + a3;
            im[base + 3] = b1 - a3;
        }
    } else {
        for base in (0..m).step_by(2) {
            let (r0, r1, i0, i1) = (re[base], re[base + 1], im[base], im[base + 1]);
            re[base] = r0 + r1;
            re[base + 1] = r0 - r1;
            im[base] = i0 + i1;
            im[base + 1] = i0 - i1;
        }
    }
}

fn float_dct4_core_scalar(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    let m = re.len();
    let n = 2 * m;
    float_dct4_radix4_pass(re, im);
    let mut half = 4usize;
    let mut tw = 3usize;
    while half < m {
        let step = half * 2;
        let cs = &fft_cos[tw..tw + half];
        let sn = &fft_sin[tw..tw + half];
        for base in (0..m).step_by(step) {
            for j in 0..half {
                let c = cs[j];
                let s = sn[j];
                let r1 = re[base + half + j];
                let i1 = im[base + half + j];
                let tr = r1 * c - i1 * s;
                let ti = r1 * s + i1 * c;
                let r0 = re[base + j];
                let i0 = im[base + j];
                re[base + j] = r0 + tr;
                im[base + j] = i0 + ti;
                re[base + half + j] = r0 - tr;
                im[base + half + j] = i0 - ti;
            }
        }
        tw += half;
        half = step;
    }
    for r in 0..m {
        let (u, v, c, s) = (re[r], im[r], post_cos[r], post_sin[r]);
        buf[2 * r] = u * c - v * s;
        buf[n - 1 - 2 * r] = u * s + v * c;
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn float_dct4_core_neon(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    use std::arch::aarch64::*;
    let m = re.len();
    float_dct4_radix4_pass(re, im);

    let mut half = 4usize;
    let mut tw = 3usize;
    while half < m {
        let step = half * 2;
        let cp = fft_cos.as_ptr().add(tw);
        let sp = fft_sin.as_ptr().add(tw);
        for base in (0..m).step_by(step) {
            let r0p = re.as_mut_ptr().add(base);
            let i0p = im.as_mut_ptr().add(base);
            let r1p = r0p.add(half);
            let i1p = i0p.add(half);
            let mut j = 0;
            while j + 4 <= half {
                let vr0 = vld1q_f32(r0p.add(j));
                let vi0 = vld1q_f32(i0p.add(j));
                let vr1 = vld1q_f32(r1p.add(j));
                let vi1 = vld1q_f32(i1p.add(j));
                let vc = vld1q_f32(cp.add(j));
                let vs = vld1q_f32(sp.add(j));
                let tr = vfmsq_f32(vmulq_f32(vr1, vc), vi1, vs);
                let ti = vfmaq_f32(vmulq_f32(vr1, vs), vi1, vc);
                vst1q_f32(r0p.add(j), vaddq_f32(vr0, tr));
                vst1q_f32(i0p.add(j), vaddq_f32(vi0, ti));
                vst1q_f32(r1p.add(j), vsubq_f32(vr0, tr));
                vst1q_f32(i1p.add(j), vsubq_f32(vi0, ti));
                j += 4;
            }
        }
        tw += half;
        half = step;
    }

    // Symmetric contiguous 8-float vector post-rotation (zero scatter!)
    let mut r = 0usize;
    let half_m = m / 2;
    let bp = buf.as_mut_ptr();
    while r < half_m {
        let rb = m - 4 - r;
        let u_lo = vld1q_f32(re.as_ptr().add(r));
        let v_lo = vld1q_f32(im.as_ptr().add(r));
        let c_lo = vld1q_f32(post_cos.as_ptr().add(r));
        let s_lo = vld1q_f32(post_sin.as_ptr().add(r));
        let even_lo = vfmsq_f32(vmulq_f32(u_lo, c_lo), v_lo, s_lo);
        let odd_lo = vfmaq_f32(vmulq_f32(u_lo, s_lo), v_lo, c_lo);

        let u_hi = vld1q_f32(re.as_ptr().add(rb));
        let v_hi = vld1q_f32(im.as_ptr().add(rb));
        let c_hi = vld1q_f32(post_cos.as_ptr().add(rb));
        let s_hi = vld1q_f32(post_sin.as_ptr().add(rb));
        let even_hi = vfmsq_f32(vmulq_f32(u_hi, c_hi), v_hi, s_hi);
        let odd_hi = vfmaq_f32(vmulq_f32(u_hi, s_hi), v_hi, c_hi);

        let odd_hi_r64 = vrev64q_f32(odd_hi);
        let odd_hi_rev = vextq_f32::<2>(odd_hi_r64, odd_hi_r64);
        let odd_lo_r64 = vrev64q_f32(odd_lo);
        let odd_lo_rev = vextq_f32::<2>(odd_lo_r64, odd_lo_r64);

        vst2q_f32(bp.add(2 * r), float32x4x2_t(even_lo, odd_hi_rev));
        vst2q_f32(bp.add(2 * rb), float32x4x2_t(even_hi, odd_lo_rev));
        r += 4;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn float_dct4_core_avx2(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    use std::arch::x86_64::*;
    let m = re.len();
    float_dct4_radix4_pass(re, im);

    let mut half = 4usize;
    let mut tw = 3usize;
    while half < m {
        let step = half * 2;
        let cp = fft_cos.as_ptr().add(tw);
        let sp = fft_sin.as_ptr().add(tw);
        if half == 4 {
            // Pure VEX 128-bit stage inside AVX2+FMA context: zero AVX-SSE transition!
            let vc = _mm_loadu_ps(cp);
            let vs = _mm_loadu_ps(sp);
            for base in (0..m).step_by(8) {
                let r0p = re.as_mut_ptr().add(base);
                let i0p = im.as_mut_ptr().add(base);
                let vr0 = _mm_loadu_ps(r0p);
                let vi0 = _mm_loadu_ps(i0p);
                let vr1 = _mm_loadu_ps(r0p.add(4));
                let vi1 = _mm_loadu_ps(i0p.add(4));
                let tr = _mm_fnmadd_ps(vi1, vs, _mm_mul_ps(vr1, vc));
                let ti = _mm_fmadd_ps(vi1, vc, _mm_mul_ps(vr1, vs));
                _mm_storeu_ps(r0p, _mm_add_ps(vr0, tr));
                _mm_storeu_ps(i0p, _mm_add_ps(vi0, ti));
                _mm_storeu_ps(r0p.add(4), _mm_sub_ps(vr0, tr));
                _mm_storeu_ps(i0p.add(4), _mm_sub_ps(vi0, ti));
            }
        } else {
            for base in (0..m).step_by(step) {
                let r0p = re.as_mut_ptr().add(base);
                let i0p = im.as_mut_ptr().add(base);
                let r1p = r0p.add(half);
                let i1p = i0p.add(half);
                let mut j = 0;
                while j + 8 <= half {
                    let vr0 = _mm256_loadu_ps(r0p.add(j));
                    let vi0 = _mm256_loadu_ps(i0p.add(j));
                    let vr1 = _mm256_loadu_ps(r1p.add(j));
                    let vi1 = _mm256_loadu_ps(i1p.add(j));
                    let vc = _mm256_loadu_ps(cp.add(j));
                    let vs = _mm256_loadu_ps(sp.add(j));
                    let tr = _mm256_fnmadd_ps(vi1, vs, _mm256_mul_ps(vr1, vc));
                    let ti = _mm256_fmadd_ps(vi1, vc, _mm256_mul_ps(vr1, vs));
                    _mm256_storeu_ps(r0p.add(j), _mm256_add_ps(vr0, tr));
                    _mm256_storeu_ps(i0p.add(j), _mm256_add_ps(vi0, ti));
                    _mm256_storeu_ps(r1p.add(j), _mm256_sub_ps(vr0, tr));
                    _mm256_storeu_ps(i1p.add(j), _mm256_sub_ps(vi0, ti));
                    j += 8;
                }
            }
        }
        tw += half;
        half = step;
    }

    let mut r = 0usize;
    let half_m = m / 2;
    let bp = buf.as_mut_ptr();
    while r < half_m {
        let rb = m - 4 - r;
        let u_lo = _mm_loadu_ps(re.as_ptr().add(r));
        let v_lo = _mm_loadu_ps(im.as_ptr().add(r));
        let c_lo = _mm_loadu_ps(post_cos.as_ptr().add(r));
        let s_lo = _mm_loadu_ps(post_sin.as_ptr().add(r));
        let even_lo = _mm_fnmadd_ps(v_lo, s_lo, _mm_mul_ps(u_lo, c_lo));
        let odd_lo = _mm_fmadd_ps(v_lo, c_lo, _mm_mul_ps(u_lo, s_lo));

        let u_hi = _mm_loadu_ps(re.as_ptr().add(rb));
        let v_hi = _mm_loadu_ps(im.as_ptr().add(rb));
        let c_hi = _mm_loadu_ps(post_cos.as_ptr().add(rb));
        let s_hi = _mm_loadu_ps(post_sin.as_ptr().add(rb));
        let even_hi = _mm_fnmadd_ps(v_hi, s_hi, _mm_mul_ps(u_hi, c_hi));
        let odd_hi = _mm_fmadd_ps(v_hi, c_hi, _mm_mul_ps(u_hi, s_hi));

        let odd_hi_rev = _mm_shuffle_ps(odd_hi, odd_hi, 0x1B);
        let odd_lo_rev = _mm_shuffle_ps(odd_lo, odd_lo, 0x1B);

        _mm_storeu_ps(bp.add(2 * r), _mm_unpacklo_ps(even_lo, odd_hi_rev));
        _mm_storeu_ps(bp.add(2 * r + 4), _mm_unpackhi_ps(even_lo, odd_hi_rev));
        _mm_storeu_ps(bp.add(2 * rb), _mm_unpacklo_ps(even_hi, odd_lo_rev));
        _mm_storeu_ps(bp.add(2 * rb + 4), _mm_unpackhi_ps(even_hi, odd_lo_rev));
        r += 4;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn float_dct4_core_sse2(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    use std::arch::x86_64::*;
    let m = re.len();
    float_dct4_radix4_pass(re, im);

    let mut half = 4usize;
    let mut tw = 3usize;
    while half < m {
        let step = half * 2;
        let cp = fft_cos.as_ptr().add(tw);
        let sp = fft_sin.as_ptr().add(tw);
        for base in (0..m).step_by(step) {
            let r0p = re.as_mut_ptr().add(base);
            let i0p = im.as_mut_ptr().add(base);
            let r1p = r0p.add(half);
            let i1p = i0p.add(half);
            let mut j = 0;
            while j + 4 <= half {
                let vr0 = _mm_loadu_ps(r0p.add(j));
                let vi0 = _mm_loadu_ps(i0p.add(j));
                let vr1 = _mm_loadu_ps(r1p.add(j));
                let vi1 = _mm_loadu_ps(i1p.add(j));
                let vc = _mm_loadu_ps(cp.add(j));
                let vs = _mm_loadu_ps(sp.add(j));
                let tr = _mm_sub_ps(_mm_mul_ps(vr1, vc), _mm_mul_ps(vi1, vs));
                let ti = _mm_add_ps(_mm_mul_ps(vr1, vs), _mm_mul_ps(vi1, vc));
                _mm_storeu_ps(r0p.add(j), _mm_add_ps(vr0, tr));
                _mm_storeu_ps(i0p.add(j), _mm_add_ps(vi0, ti));
                _mm_storeu_ps(r1p.add(j), _mm_sub_ps(vr0, tr));
                _mm_storeu_ps(i1p.add(j), _mm_sub_ps(vi0, ti));
                j += 4;
            }
        }
        tw += half;
        half = step;
    }

    let mut r = 0usize;
    let half_m = m / 2;
    let bp = buf.as_mut_ptr();
    while r < half_m {
        let rb = m - 4 - r;
        let u_lo = _mm_loadu_ps(re.as_ptr().add(r));
        let v_lo = _mm_loadu_ps(im.as_ptr().add(r));
        let c_lo = _mm_loadu_ps(post_cos.as_ptr().add(r));
        let s_lo = _mm_loadu_ps(post_sin.as_ptr().add(r));
        let even_lo = _mm_sub_ps(_mm_mul_ps(u_lo, c_lo), _mm_mul_ps(v_lo, s_lo));
        let odd_lo = _mm_add_ps(_mm_mul_ps(u_lo, s_lo), _mm_mul_ps(v_lo, c_lo));

        let u_hi = _mm_loadu_ps(re.as_ptr().add(rb));
        let v_hi = _mm_loadu_ps(im.as_ptr().add(rb));
        let c_hi = _mm_loadu_ps(post_cos.as_ptr().add(rb));
        let s_hi = _mm_loadu_ps(post_sin.as_ptr().add(rb));
        let even_hi = _mm_sub_ps(_mm_mul_ps(u_hi, c_hi), _mm_mul_ps(v_hi, s_hi));
        let odd_hi = _mm_add_ps(_mm_mul_ps(u_hi, s_hi), _mm_mul_ps(v_hi, c_hi));

        let odd_hi_rev = _mm_shuffle_ps(odd_hi, odd_hi, 0x1B);
        let odd_lo_rev = _mm_shuffle_ps(odd_lo, odd_lo, 0x1B);

        _mm_storeu_ps(bp.add(2 * r), _mm_unpacklo_ps(even_lo, odd_hi_rev));
        _mm_storeu_ps(bp.add(2 * r + 4), _mm_unpackhi_ps(even_lo, odd_hi_rev));
        _mm_storeu_ps(bp.add(2 * rb), _mm_unpacklo_ps(even_hi, odd_lo_rev));
        _mm_storeu_ps(bp.add(2 * rb + 4), _mm_unpackhi_ps(even_hi, odd_lo_rev));
        r += 4;
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
unsafe fn float_dct4_core_wasm128(
    re: &mut [f32],
    im: &mut [f32],
    fft_cos: &[f32],
    fft_sin: &[f32],
    post_cos: &[f32],
    post_sin: &[f32],
    buf: &mut [f32],
) {
    use core::arch::wasm32::*;
    let m = re.len();
    float_dct4_radix4_pass(re, im);

    let mut half = 4usize;
    let mut tw = 3usize;
    while half < m {
        let step = half * 2;
        let cp = fft_cos.as_ptr().add(tw);
        let sp = fft_sin.as_ptr().add(tw);
        for base in (0..m).step_by(step) {
            let r0p = re.as_mut_ptr().add(base);
            let i0p = im.as_mut_ptr().add(base);
            let r1p = r0p.add(half);
            let i1p = i0p.add(half);
            let mut j = 0;
            while j + 4 <= half {
                let vr0 = v128_load(r0p.add(j) as *const v128);
                let vi0 = v128_load(i0p.add(j) as *const v128);
                let vr1 = v128_load(r1p.add(j) as *const v128);
                let vi1 = v128_load(i1p.add(j) as *const v128);
                let vc = v128_load(cp.add(j) as *const v128);
                let vs = v128_load(sp.add(j) as *const v128);
                let tr = f32x4_sub(f32x4_mul(vr1, vc), f32x4_mul(vi1, vs));
                let ti = f32x4_add(f32x4_mul(vr1, vs), f32x4_mul(vi1, vc));
                v128_store(r0p.add(j) as *mut v128, f32x4_add(vr0, tr));
                v128_store(i0p.add(j) as *mut v128, f32x4_add(vi0, ti));
                v128_store(r1p.add(j) as *mut v128, f32x4_sub(vr0, tr));
                v128_store(i1p.add(j) as *mut v128, f32x4_sub(vi0, ti));
                j += 4;
            }
        }
        tw += half;
        half = step;
    }

    let mut r = 0usize;
    let half_m = m / 2;
    let bp = buf.as_mut_ptr();
    while r < half_m {
        let rb = m - 4 - r;
        let u_lo = v128_load(re.as_ptr().add(r) as *const v128);
        let v_lo = v128_load(im.as_ptr().add(r) as *const v128);
        let c_lo = v128_load(post_cos.as_ptr().add(r) as *const v128);
        let s_lo = v128_load(post_sin.as_ptr().add(r) as *const v128);
        let even_lo = f32x4_sub(f32x4_mul(u_lo, c_lo), f32x4_mul(v_lo, s_lo));
        let odd_lo = f32x4_add(f32x4_mul(u_lo, s_lo), f32x4_mul(v_lo, c_lo));

        let u_hi = v128_load(re.as_ptr().add(rb) as *const v128);
        let v_hi = v128_load(im.as_ptr().add(rb) as *const v128);
        let c_hi = v128_load(post_cos.as_ptr().add(rb) as *const v128);
        let s_hi = v128_load(post_sin.as_ptr().add(rb) as *const v128);
        let even_hi = f32x4_sub(f32x4_mul(u_hi, c_hi), f32x4_mul(v_hi, s_hi));
        let odd_hi = f32x4_add(f32x4_mul(u_hi, s_hi), f32x4_mul(v_hi, c_hi));

        let odd_hi_rev = i32x4_shuffle::<3, 2, 1, 0>(odd_hi, odd_hi);
        let odd_lo_rev = i32x4_shuffle::<3, 2, 1, 0>(odd_lo, odd_lo);

        v128_store(
            bp.add(2 * r) as *mut v128,
            i32x4_shuffle::<0, 4, 1, 5>(even_lo, odd_hi_rev),
        );
        v128_store(
            bp.add(2 * r + 4) as *mut v128,
            i32x4_shuffle::<2, 6, 3, 7>(even_lo, odd_hi_rev),
        );
        v128_store(
            bp.add(2 * rb) as *mut v128,
            i32x4_shuffle::<0, 4, 1, 5>(even_hi, odd_lo_rev),
        );
        v128_store(
            bp.add(2 * rb + 4) as *mut v128,
            i32x4_shuffle::<2, 6, 3, 7>(even_hi, odd_lo_rev),
        );
        r += 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32_bit_ref(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn crc32_fast_matches_bit_reference_for_all_lengths() {
        let data: Vec<u8> = (0..4099)
            .map(|i| ((i * 73 + 19) ^ (i >> 3)) as u8)
            .collect();
        for len in [
            0, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 63, 64, 65, 127, 128, 255, 1024, 4099,
        ] {
            let expected = crc32_bit_ref(&data[..len]);
            assert_eq!(
                crc32_fast(&data[..len]),
                expected,
                "crc32_fast mismatch at len {len}"
            );
            assert_eq!(
                !crc32_slicing8_update(0xFFFF_FFFF, &data[..len]),
                expected,
                "slicing8 mismatch at len {len}"
            );
        }
        let samples: Vec<i32> = (0..1027).map(|i| (i * 1234567) ^ -0x1234_5678).collect();
        let mut ref_bytes = Vec::with_capacity(samples.len() * 4);
        for &s in &samples {
            ref_bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(crc32_i32_fast(&samples), crc32_bit_ref(&ref_bytes));
    }

    #[test]
    fn simd_q24_lifting_is_bit_exact_against_scalar_including_negatives_and_ties() {
        let n = 131;
        let mut x_simd = Vec::with_capacity(n);
        let mut y_simd = Vec::with_capacity(n);
        let mut s1 = Vec::with_capacity(n);
        let mut s2 = Vec::with_capacity(n);
        let mut seed = 0xDEADBEEFu32;
        for i in 0..n {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let xv = if i == 5 {
                i32::MAX / 2 // exercise overflow guard fallback too
            } else if i == 6 {
                -(i32::MAX / 2)
            } else {
                (seed as i32) >> 6
            };
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let yv = (seed as i32) >> 6;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let a = (((seed as i32) >> 8).clamp(-(1 << 24), 1 << 24)) as i32;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let b = (((seed as i32) >> 8).clamp(-(1 << 24), 1 << 24)) as i32;
            x_simd.push(xv);
            y_simd.push(yv);
            s1.push(a);
            s2.push(b);
        }
        let mut x_ref = x_simd.clone();
        let mut y_ref = y_simd.clone();

        lift_slice_fwd_noflip(&mut x_simd, &mut y_simd, &s1, &s2);
        for i in 0..n {
            lift_fwd_scalar_noflip(&mut x_ref[i], &mut y_ref[i], s1[i], s2[i]);
        }
        assert_eq!(x_simd, x_ref, "forward lifting X mismatch");
        assert_eq!(y_simd, y_ref, "forward lifting Y mismatch");

        lift_slice_inv_noflip(&mut x_simd, &mut y_simd, &s1, &s2);
        for i in 0..n {
            lift_inv_scalar_noflip(&mut x_ref[i], &mut y_ref[i], s1[i], s2[i]);
        }
        assert_eq!(x_simd, x_ref, "inverse lifting X mismatch");
        assert_eq!(y_simd, y_ref, "inverse lifting Y mismatch");
    }

    #[test]
    fn simd_l1_dist_32_and_ms_and_quantize_match_scalar() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        for i in 0..32 {
            a[i] = (i * 17 + 3) as u8;
            b[i] = 255u8.wrapping_sub((i * 9) as u8);
        }
        let ref_d: u32 = (0..32)
            .map(|i| (a[i] as i32 - b[i] as i32).unsigned_abs())
            .sum();
        assert_eq!(l1_dist_u8_32(&a, &b), ref_d);

        // 1. Extreme i32::MIN/i32::MAX parity with scalar forward & inverse formulas
        let mut l_ext = vec![
            -123456,
            0,
            8_000_000,
            -8_000_000,
            17,
            999,
            -1,
            1,
            55555,
            i32::MAX,
            i32::MIN,
            i32::MAX,
            i32::MIN,
            -1,
            -1,
            0,
            -1,
        ];
        let mut r_ext = vec![
            654321,
            0,
            -8_000_000,
            8_000_000,
            17,
            -999,
            1,
            -1,
            -44444,
            i32::MIN,
            i32::MAX,
            i32::MAX,
            i32::MIN,
            -1,
            0,
            -1,
            1,
        ];
        let mut l_ref = l_ext.clone();
        let mut r_ref = r_ext.clone();
        for i in 0..l_ext.len() {
            let s = (l_ref[i] as i64) - (r_ref[i] as i64);
            let m = (r_ref[i] as i64) + (s >> 1);
            l_ref[i] = m as i32;
            r_ref[i] = s as i32;
        }
        lossless_ms_forward_simd(&mut l_ext, &mut r_ext);
        assert_eq!(l_ext, l_ref, "lossless_ms_forward mid mismatch");
        assert_eq!(r_ext, r_ref, "lossless_ms_forward side mismatch");
        for i in 0..l_ref.len() {
            let sv = r_ref[i] as i64;
            let r = (l_ref[i] as i64) - (sv >> 1);
            let l = r + sv;
            l_ref[i] = l as i32;
            r_ref[i] = r as i32;
        }
        lossless_ms_inverse_simd(&mut l_ext, &mut r_ext);
        assert_eq!(l_ext, l_ref, "lossless_ms_inverse left mismatch vs scalar");
        assert_eq!(r_ext, r_ref, "lossless_ms_inverse right mismatch vs scalar");

        // 2. Full roundtrip exactness on valid 31-bit-difference stereo PCM (covers up to 30-bit audio)
        let mut l = vec![
            -123456,
            0,
            8_388_607,
            -8_388_608,
            17,
            999,
            -1,
            1,
            55555,
            1_073_741_823,
            -1_073_741_824,
            -1,
            0,
            1,
            -500_000_000,
            500_000_000,
            42,
        ];
        let mut r = vec![
            654321,
            0,
            -8_388_608,
            8_388_607,
            17,
            -999,
            1,
            -1,
            -44444,
            -1_073_741_824,
            1_073_741_823,
            0,
            -1,
            -1,
            500_000_000,
            -500_000_000,
            -42,
        ];
        let l0 = l.clone();
        let r0 = r.clone();
        lossless_ms_forward_simd(&mut l, &mut r);
        lossless_ms_inverse_simd(&mut l, &mut r);
        assert_eq!(l, l0, "lossless_ms roundtrip left mismatch");
        assert_eq!(r, r0, "lossless_ms roundtrip right mismatch");

        let spec = [
            -1.5f32, -0.41, -0.43, 0.0, 0.41, 0.43, 1.0, 25.3, -99999.0, 3.7, -0.9, 0.0, 12.1,
        ];
        let mut zz_simd = vec![0u32; spec.len()];
        let nz = quantize_band_zigzag(&spec, 1.0, 0.42, &mut zz_simd);
        assert!(nz);
        for i in 0..spec.len() {
            let v = spec[i];
            let mag = v.abs();
            let qi = if mag <= 0.42 {
                0i32
            } else {
                let mq = (mag - 0.42 + 0.5).floor().min(32767.0) as i32;
                if v < 0.0 {
                    -mq
                } else {
                    mq
                }
            };
            let zz_ref = ((qi << 1) ^ (qi >> 31)) as u32;
            assert_eq!(zz_simd[i], zz_ref, "quantize mismatch at {i}");
        }

        let mut deq_simd = vec![99.0f32; spec.len()];
        dequantize_band_zigzag(&zz_simd, 0.25, 0.42, &mut deq_simd);
        for i in 0..spec.len() {
            let u = zz_simd[i];
            let expected = if u != 0 {
                let abs_qi = (u + 1) >> 1;
                let mag = (abs_qi as f32 + (0.42 - 0.5)) * 0.25;
                if (u & 1) != 0 {
                    -mag
                } else {
                    mag
                }
            } else {
                0.0
            };
            assert!(
                (deq_simd[i] - expected).abs() < 1e-6,
                "dequantize mismatch at {i}: {} vs {expected}",
                deq_simd[i]
            );
        }

        let utq_spec = [
            -1.6f32,
            -0.57,
            -0.59,
            0.0,
            0.57,
            0.59,
            1.0,
            1.59,
            -2.59,
            25.3,
            -99999.0,
            -2_000_000.0,
            3.7,
            0.0,
        ];
        let mut zz_utq = vec![0u32; utq_spec.len()];
        assert!(quantize_band_utq_zigzag(&utq_spec, 1.0, 0.58, &mut zz_utq));
        for (i, &v) in utq_spec.iter().enumerate() {
            let mag = v.abs();
            let qi = if mag < 0.58 {
                0i32
            } else {
                let mq = (mag + 0.42).floor().min(1_048_575.0) as i32;
                if v < 0.0 {
                    -mq
                } else {
                    mq
                }
            };
            let zz_ref = ((qi << 1) ^ (qi >> 31)) as u32;
            assert_eq!(zz_utq[i], zz_ref, "UTQ quantize mismatch at {i}");
        }
        let mut deq_utq = vec![0.0f32; utq_spec.len()];
        dequantize_band_utq_zigzag(&zz_utq, 0.5, 0.58, &mut deq_utq);
        assert_eq!(deq_utq[1], 0.0);
        assert!((deq_utq[2] - (-1.02 * 0.5)).abs() < 1e-6);
        assert!((deq_utq[5] - (1.02 * 0.5)).abs() < 1e-6);
    }

    #[test]
    fn simd_lpc8_sad_stereo_and_match_kernels_are_bit_exact() {
        // LPC-8 block encode & decode exactness
        let mut samples = vec![0i32; 96];
        let mut seed = 0x1357_9BDFu32;
        for s in &mut samples {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *s = (seed as i32) >> 10;
        }
        let q_rev = [-12, 45, -120, 280, -510, 820, -1100, 1450];
        let s_off = 8usize;
        let len = 85usize;
        let mut zz_simd = vec![0u32; len];
        let cost_simd = lpc8_encode_block_simd(&samples, s_off, len, &q_rev, &mut zz_simd);

        let mut zz_ref = vec![0u32; len];
        let mut cost_ref = 0u64;
        for i in 0..len {
            let mut acc = 0i64;
            for m in 0..8 {
                acc += (samples[s_off + i - 8 + m] as i64) * (q_rev[m] as i64);
            }
            let pred = ((acc + 512) >> 10) as i32;
            let v = samples[s_off + i];
            cost_ref += ((v as i64) - (pred as i64)).unsigned_abs();
            let d = v.wrapping_sub(pred);
            zz_ref[i] = ((d << 1) ^ (d >> 31)) as u32;
        }
        assert_eq!(cost_simd, cost_ref, "lpc8_encode_block cost mismatch");
        assert_eq!(zz_simd, zz_ref, "lpc8_encode_block zz mismatch");

        let mut recon = vec![0i32; s_off + len];
        recon[..s_off].copy_from_slice(&samples[..s_off]);
        lpc8_decode_block_simd(&mut recon, s_off, &zz_simd, &q_rev);
        assert_eq!(recon, samples[..s_off + len], "lpc8_decode_block mismatch");

        // SAD diff & sum including extreme i32 values
        let a = [
            100,
            -200,
            i32::MAX,
            i32::MIN,
            7,
            -9,
            12345,
            -54321,
            999,
            -1,
            42,
        ];
        let b = [
            -50,
            300,
            i32::MIN,
            i32::MAX,
            -7,
            9,
            -12345,
            54321,
            999,
            1,
            -42,
        ];
        let ref_diff: u64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| ((x as i64) - (y as i64)).unsigned_abs())
            .sum();
        let ref_sum: u64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| ((x as i64) + (y as i64)).unsigned_abs())
            .sum();
        assert_eq!(sad_i32_diff(&a, &b), ref_diff);
        assert_eq!(sad_i32_sum(&a, &b), ref_sum);

        // Stereo interleave / deinterleave
        let mut left_out = vec![0i32; a.len()];
        let mut right_out = vec![0i32; a.len()];
        let mut inter = vec![0i32; a.len() * 2];
        interleave_stereo_i32(&a, &b, &mut inter);
        let any_nz = deinterleave_stereo_i32(&inter, &mut left_out, &mut right_out);
        assert!(any_nz);
        assert_eq!(left_out, a);
        assert_eq!(right_out, b);
        let zeros = vec![0i32; 18];
        let mut zl = vec![1i32; 9];
        let mut zr = vec![1i32; 9];
        assert!(!deinterleave_stereo_i32(&zeros, &mut zl, &mut zr));

        let fl = [-2.5f32, -0.5, 0.0, 0.5, 2.5, 0.25, -0.25, 1.0, -1.0];
        let fr = [1.5f32, 0.25, -1.5, 0.75, -0.1, 0.9, -0.9, 0.0, 3.0];
        let mut fdst = vec![0.0f32; fl.len() * 2];
        interleave_stereo_clamp_f32(&fl, &fr, &mut fdst);
        for i in 0..fl.len() {
            assert_eq!(fdst[i * 2], fl[i].clamp(-1.0, 1.0));
            assert_eq!(fdst[i * 2 + 1], fr[i].clamp(-1.0, 1.0));
        }

        // Fast lifting parity on in-range values
        let mut xf = vec![12000i32, -34000, 56000, -78000, 91000, -12345, 777];
        let mut yf = vec![-23000i32, 45000, -67000, 89000, -10100, 23456, -888];
        let s1 = vec![
            1000000i32, -2000000, 3000000, -4000000, 500000, -600000, 700000,
        ];
        let s2 = vec![
            -1500000i32,
            2500000,
            -3500000,
            4500000,
            -550000,
            650000,
            -750000,
        ];
        let (x0, y0) = (xf.clone(), yf.clone());
        let (mut xr, mut yr) = (xf.clone(), yf.clone());
        lift_slice_fwd_noflip_fast(&mut xf, &mut yf, &s1, &s2);
        lift_slice_fwd_noflip(&mut xr, &mut yr, &s1, &s2);
        assert_eq!(xf, xr);
        assert_eq!(yf, yr);
        lift_slice_inv_noflip_fast(&mut xf, &mut yf, &s1, &s2);
        assert_eq!(xf, x0);
        assert_eq!(yf, y0);

        // Float sum_sq, scale, autocorr, match_length
        let fv: Vec<f32> = (0..19).map(|i| (i as f32) * 0.25 - 2.0).collect();
        let ref_sq: f32 = fv.iter().map(|&v| v * v).sum();
        assert!((sum_sq_f32(&fv) - ref_sq).abs() < 1e-4);
        let mut fscale = fv.clone();
        scale_f32(&mut fscale, -0.5);
        for (a, b) in fscale.iter().zip(fv.iter()) {
            assert!((a - b * -0.5).abs() < 1e-6);
        }

        let mut buf = vec![0x5Au8; 100];
        buf[50 + 39] = 0xAA;
        assert_eq!(match_length_fast(&buf, 0, 50, 50), 39);
        assert_eq!(match_length_fast(&buf, 0, 50, 35), 35);

        // Fused IntDCT-IV stages 1+2 bit-exact parity & roundtrip
        let m = 64usize;
        let mut re_s: Vec<i32> = (0..m)
            .map(|i| ((i as i32) * 1337 - 40_000) ^ (i as i32 * 91))
            .collect();
        let mut im_s: Vec<i32> = (0..m)
            .map(|i| ((i as i32) * -977 + 25_000) ^ (i as i32 * 53))
            .collect();
        let (re0, im0) = (re_s.clone(), im_s.clone());
        let (bf_s1, bf_s2, tw1_s1, tw1_s2) = (-6_949_282, 11_863_283, -6_949_282, 11_863_283);
        int_dct4_stages_12_fwd_fast(&mut re_s, &mut im_s, bf_s1, bf_s2, tw1_s1, tw1_s2);
        let (mut re_ref, mut im_ref) = (re0.clone(), im0.clone());
        for base in (0..m).step_by(2) {
            let (mut r0, mut r1) = (re_ref[base], re_ref[base + 1]);
            lift_fwd_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
            re_ref[base] = r0;
            re_ref[base + 1] = r1.wrapping_neg();
            let (mut m0, mut m1) = (im_ref[base], im_ref[base + 1]);
            lift_fwd_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
            im_ref[base] = m0;
            im_ref[base + 1] = m1.wrapping_neg();
        }
        for base in (0..m).step_by(4) {
            let (mut u1, mut v1) = (re_ref[base + 3], im_ref[base + 3]);
            lift_fwd_scalar_noflip(&mut u1, &mut v1, tw1_s1, tw1_s2);
            re_ref[base + 3] = u1;
            im_ref[base + 3] = v1;
            for j in 0..2 {
                let (mut r0, mut r1) = (re_ref[base + j], re_ref[base + j + 2]);
                lift_fwd_scalar_noflip(&mut r0, &mut r1, bf_s1, bf_s2);
                re_ref[base + j] = r0;
                re_ref[base + j + 2] = r1.wrapping_neg();
                let (mut m0, mut m1) = (im_ref[base + j], im_ref[base + j + 2]);
                lift_fwd_scalar_noflip(&mut m0, &mut m1, bf_s1, bf_s2);
                im_ref[base + j] = m0;
                im_ref[base + j + 2] = m1.wrapping_neg();
            }
        }
        assert_eq!(re_s, re_ref, "stages_12 fwd re mismatch");
        assert_eq!(im_s, im_ref, "stages_12 fwd im mismatch");
        int_dct4_stages_12_inv_fast(&mut re_s, &mut im_s, bf_s1, bf_s2, tw1_s1, tw1_s2);
        assert_eq!(re_s, re0, "stages_12 inv re mismatch");
        assert_eq!(im_s, im0, "stages_12 inv im mismatch");

        // MDCT fold & IMDCT OLA SIMD parity
        let n = 32usize;
        let half = n / 2;
        let s3h = 3 * half;
        let w_in: Vec<f32> = (0..2 * n).map(|i| (i as f32 * 0.13).sin()).collect();
        let win: Vec<f32> = (0..2 * n)
            .map(|i| 0.5 + 0.4 * (i as f32 * 0.07).cos())
            .collect();
        let mut out_simd = vec![0.0f32; n];
        mdct_window_fold_simd(&w_in, &win, &mut out_simd);
        let mut out_ref = vec![0.0f32; n];
        for p in 0..half {
            out_ref[p] = -(w_in[s3h - 1 - p] * win[s3h - 1 - p]) - w_in[s3h + p] * win[s3h + p];
        }
        for q in 0..half {
            out_ref[half + q] = w_in[q] * win[q] - w_in[n - 1 - q] * win[n - 1 - q];
        }
        for i in 0..n {
            assert!((out_simd[i] - out_ref[i]).abs() < 1e-6);
        }

        let mut ola_simd = vec![0.25f32; 2 * n];
        let mut ola_ref = ola_simd.clone();
        imdct_overlap_add_win_simd(&out_simd, &win, &mut ola_simd);
        for q in 0..half {
            let v = out_simd[half + q];
            ola_ref[q] += v * win[q];
            ola_ref[n - 1 - q] -= v * win[n - 1 - q];
        }
        for p in 0..half {
            let v = -out_simd[p];
            ola_ref[s3h - 1 - p] += v * win[s3h - 1 - p];
            ola_ref[s3h + p] += v * win[s3h + p];
        }
        for i in 0..2 * n {
            assert!((ola_simd[i] - ola_ref[i]).abs() < 1e-5);
        }

        // sum_sq_and_zeros_f32, dot_and_den_i32_simd, scaled_l1_norm_q6_simd, ar2_l1_norm_q7_simd
        let hf_v = [0.0f32, 1e-13, -1e-13, 0.5, -0.25, 0.0, 2.0, -1.0, 0.0, 0.1];
        let (sq_s, z_s) = sum_sq_and_zeros_f32(&hf_v);
        let sq_r: f32 = hf_v.iter().map(|&x| x * x).sum();
        let z_r = hf_v.iter().filter(|&&x| x.abs() < 1e-12).count();
        assert!((sq_s - sq_r).abs() < 1e-5);
        assert_eq!(z_s, z_r);

        let ia = [1000, -2000, 3000, -4000, 5000, -6000, 777];
        let ib = [-1500, 2500, -3500, 4500, -5500, 6500, -888];
        let ic = [300, -400, 500, -600, 700, -800, 999];
        let (d_s, dn_s) = dot_and_den_i32_simd(&ia, &ib);
        let d_r: i128 = ia
            .iter()
            .zip(ib.iter())
            .map(|(&x, &y)| x as i128 * y as i128)
            .sum();
        let dn_r: i128 = ib.iter().map(|&y| y as i128 * y as i128).sum();
        assert_eq!((d_s, dn_s), (d_r, dn_r));
        let n6_s = scaled_l1_norm_q6_simd(&ia, &ib, -37);
        let n6_r: u64 = ia
            .iter()
            .zip(ib.iter())
            .map(|(&x, &y)| ((x as i64) - ((-37i64 * (y as i64) + 32) >> 6)).unsigned_abs())
            .sum();
        assert_eq!(n6_s, n6_r);
        let n7_s = ar2_l1_norm_q7_simd(&ia, &ib, &ic, 95, -42);
        let n7_r: u64 = (0..ia.len())
            .map(|i| {
                ((ia[i] as i64) - ((95i64 * (ib[i] as i64) - 42i64 * (ic[i] as i64) + 64) >> 7))
                    .unsigned_abs()
            })
            .sum();
        assert_eq!(n7_s, n7_r);
    }

    #[test]
    fn fused_float_dct4_narrow_bands_and_ftz_guard_match_scalar() {
        // 1. Verify ScopedFlushDenormals preserves exact caller MXCSR on x86_64
        #[cfg(target_arch = "x86_64")]
        unsafe {
            let mut before = 0u32;
            std::arch::asm!("stmxcsr [{}]", in(reg) &mut before, options(nostack, preserves_flags));
            {
                let _g = ScopedFlushDenormals::enter();
                let mut inside = 0u32;
                std::arch::asm!("stmxcsr [{}]", in(reg) &mut inside, options(nostack, preserves_flags));
                assert_eq!(
                    inside & 0x8040,
                    0x8040,
                    "FTZ|DAZ must be active inside guard"
                );
            }
            let mut after = 0u32;
            std::arch::asm!("stmxcsr [{}]", in(reg) &mut after, options(nostack, preserves_flags));
            assert_eq!(before, after, "MXCSR must be restored identically on drop");
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _g = ScopedFlushDenormals::enter();
        }

        // 2. Verify fused float_dct4_core_simd against scalar for ShortEight (m=64) & Long (m=512)
        for &m in &[64usize, 512] {
            let mut re_s: Vec<f32> = (0..m).map(|i| ((i as f32) * 0.17).sin() * 0.9).collect();
            let mut im_s: Vec<f32> = (0..m).map(|i| ((i as f32) * 0.23).cos() * 0.8).collect();
            let mut re_r = re_s.clone();
            let mut im_r = im_s.clone();
            let mut fft_cos = Vec::with_capacity(m);
            let mut fft_sin = Vec::with_capacity(m);
            let mut half = 1usize;
            while half < m {
                for j in 0..half {
                    let th = std::f64::consts::PI * (j as f64) / (half as f64);
                    fft_cos.push(th.cos() as f32);
                    fft_sin.push(th.sin() as f32);
                }
                half *= 2;
            }
            let post_cos: Vec<f32> = (0..m)
                .map(|r| ((std::f64::consts::PI * (r as f64) / (2.0 * m as f64)).cos()) as f32)
                .collect();
            let post_sin: Vec<f32> = (0..m)
                .map(|r| ((std::f64::consts::PI * (r as f64) / (2.0 * m as f64)).sin()) as f32)
                .collect();
            let mut buf_s = vec![0.0f32; 2 * m];
            let mut buf_r = vec![0.0f32; 2 * m];
            float_dct4_core_simd(
                &mut re_s, &mut im_s, &fft_cos, &fft_sin, &post_cos, &post_sin, &mut buf_s,
            );
            float_dct4_core_scalar(
                &mut re_r, &mut im_r, &fft_cos, &fft_sin, &post_cos, &post_sin, &mut buf_r,
            );
            for i in 0..2 * m {
                assert!(
                    (buf_s[i] - buf_r[i]).abs() < 2e-5,
                    "float_dct4_core_simd mismatch at m={m}, i={i}: {} vs {}",
                    buf_s[i],
                    buf_r[i]
                );
            }
        }

        // 3. Verify narrow-band lengths (n = 2, 4, 5, 7, 12, 19) for dequantize / axpy / dot / sum_sq_zeros
        for &len in &[2usize, 4, 5, 7, 12, 19] {
            let zz: Vec<u32> = (0..len)
                .map(|i| if i % 3 == 0 { 0 } else { (i * 17 + 1) as u32 })
                .collect();
            let mut out_s = vec![0.0f32; len];
            dequantize_band_utq_zigzag(&zz, 0.125, 0.58, &mut out_s);
            for i in 0..len {
                let u = zz[i];
                let exp = if u == 0 {
                    0.0
                } else {
                    let abs_qi = (u + 1) >> 1;
                    let mag = (abs_qi as f32 + 0.02) * 0.125;
                    if (u & 1) != 0 {
                        -mag
                    } else {
                        mag
                    }
                };
                assert!(
                    (out_s[i] - exp).abs() < 1e-6,
                    "narrow dequantize mismatch len={len} i={i}"
                );
            }

            let src: Vec<f32> = (0..len).map(|i| (i as f32) * 0.31 - 1.1).collect();
            let mut dst_s: Vec<f32> = (0..len).map(|i| 0.5 - (i as f32) * 0.13).collect();
            let dst_r: Vec<f32> = dst_s
                .iter()
                .zip(&src)
                .map(|(&d, &s)| d + (-0.375) * s)
                .collect();
            axpy_f32(&mut dst_s, &src, -0.375);
            for i in 0..len {
                assert!(
                    (dst_s[i] - dst_r[i]).abs() < 1e-5,
                    "narrow axpy mismatch len={len} i={i}"
                );
            }

            let (d_s, n_s) = dot_and_norm_f32(&src, &dst_r);
            let d_r: f32 = src.iter().zip(&dst_r).map(|(&a, &b)| a * b).sum();
            let n_r: f32 = src.iter().map(|&a| a * a).sum();
            assert!((d_s - d_r).abs() < 1e-4 && (n_s - n_r).abs() < 1e-4);

            let (sq_s, z_s) = sum_sq_and_zeros_f32(&out_s);
            let sq_r: f32 = out_s.iter().map(|&x| x * x).sum();
            let z_r = out_s.iter().filter(|&&x| x.abs() < 1e-12).count();
            assert!((sq_s - sq_r).abs() <= 1e-5 * sq_r.max(1.0) && z_s == z_r);

            let mut sc = vec![0.0f32; len];
            scale_copy_f32(&mut sc, &src, 0.75);
            for i in 0..len {
                assert!((sc[i] - src[i] * 0.75).abs() < 1e-6);
            }
        }
    }
}
