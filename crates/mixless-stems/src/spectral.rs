//! Native host STFT for the pinned BS-RoFormer graph. No per-stem normalization.
//!
//! Uses Apple Accelerate `vDSP_fft_zrip` (real-to-complex radix-2 FFT) and ARM64
//! NEON SIMD on macOS, with cached `rustfft` fallback on other platforms.
use crate::{check, Error, Result};
#[cfg(not(target_os = "macos"))]
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
#[cfg(not(target_os = "macos"))]
use std::sync::Arc;
use std::sync::OnceLock;

pub(crate) const FRAMES: usize = 352800;
pub(crate) const FFT: usize = 2048;
pub(crate) const HOP: usize = 441;
pub(crate) const BINS: usize = FFT / 2 + 1;
pub(crate) const STEPS: usize = FRAMES / HOP + 1;
pub(crate) const SPECTRUM: usize = 2 * BINS * STEPS;

const HALF_FFT: usize = FFT / 2;

pub(crate) fn reflect(index: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let period = 2 * (len as isize - 1);
    let at = index.rem_euclid(period) as usize;
    if at < len {
        at
    } else {
        period as usize - at
    }
}

#[inline]
fn window(i: usize) -> f32 {
    0.5 - 0.5 * (2. * std::f32::consts::PI * i as f32 / FFT as f32).cos()
}

pub(crate) fn hann_window() -> &'static [f32; FFT] {
    static HANN: OnceLock<[f32; FFT]> = OnceLock::new();
    HANN.get_or_init(|| std::array::from_fn(window))
}

struct CachedTables {
    #[cfg(target_os = "macos")]
    hann_half_even: [f32; HALF_FFT],
    #[cfg(target_os = "macos")]
    hann_half_odd: [f32; HALF_FFT],
    #[cfg(target_os = "macos")]
    hann_inv_even: [f32; HALF_FFT],
    #[cfg(target_os = "macos")]
    hann_inv_odd: [f32; HALF_FFT],
    inv_counter: Vec<f32>,
}

fn tables() -> &'static CachedTables {
    static TABLES: OnceLock<CachedTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let hann = hann_window();
        let padded = (STEPS - 1) * HOP + FFT;
        let mut counter = vec![0f32; padded];
        for frame in 0..STEPS {
            let base = frame * HOP;
            for i in 0..FFT {
                counter[base + i] += hann[i] * hann[i];
            }
        }
        let mut inv_counter = Vec::with_capacity(FRAMES);
        for frame in 0..FRAMES {
            let c = counter[frame + HALF_FFT];
            assert!(c > 1e-8, "Uncovered BS-RoFormer synthesis sample");
            inv_counter.push(1.0 / c);
        }
        CachedTables {
            #[cfg(target_os = "macos")]
            hann_half_even: std::array::from_fn(|k| 0.5 * hann[k * 2]),
            #[cfg(target_os = "macos")]
            hann_half_odd: std::array::from_fn(|k| 0.5 * hann[k * 2 + 1]),
            #[cfg(target_os = "macos")]
            hann_inv_even: std::array::from_fn(|k| hann[k * 2] / FFT as f32),
            #[cfg(target_os = "macos")]
            hann_inv_odd: std::array::from_fn(|k| hann[k * 2 + 1] / FFT as f32),
            inv_counter,
        }
    })
}

/// Fast SIMD check that every value in `data` is finite (neither NaN nor Inf).
#[inline]
pub(crate) fn all_finite(data: &[f32]) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let mut chunks = data.chunks_exact(16);
        // SAFETY: NEON is always available on aarch64 and `chunk` has 16 valid f32s.
        unsafe {
            let exp_mask = vdupq_n_u32(0x7f80_0000);
            let mut bad = vdupq_n_u32(0);
            for chunk in &mut chunks {
                let p = chunk.as_ptr();
                let u0 = vreinterpretq_u32_f32(vld1q_f32(p));
                let u1 = vreinterpretq_u32_f32(vld1q_f32(p.add(4)));
                let u2 = vreinterpretq_u32_f32(vld1q_f32(p.add(8)));
                let u3 = vreinterpretq_u32_f32(vld1q_f32(p.add(12)));
                let b0 = vceqq_u32(vandq_u32(u0, exp_mask), exp_mask);
                let b1 = vceqq_u32(vandq_u32(u1, exp_mask), exp_mask);
                let b2 = vceqq_u32(vandq_u32(u2, exp_mask), exp_mask);
                let b3 = vceqq_u32(vandq_u32(u3, exp_mask), exp_mask);
                bad = vorrq_u32(bad, vorrq_u32(vorrq_u32(b0, b1), vorrq_u32(b2, b3)));
            }
            if vmaxvq_u32(bad) != 0 {
                return false;
            }
        }
        chunks.remainder().iter().all(|v| v.is_finite())
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        data.iter().all(|v| v.is_finite())
    }
}

#[cfg(target_os = "macos")]
mod vdsp {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    #[repr(C)]
    pub(super) struct DspSplitComplex {
        pub(super) realp: *mut f32,
        pub(super) imagp: *mut f32,
    }

    const FFT_RADIX2: i32 = 0;
    pub(super) const FFT_FORWARD: i32 = 1;
    pub(super) const FFT_INVERSE: i32 = -1;

    extern "C" {
        fn vDSP_create_fftsetup(log2n: usize, radix: i32) -> *mut c_void;
        pub(super) fn vDSP_fft_zrip(
            setup: *mut c_void,
            io: *mut DspSplitComplex,
            stride: isize,
            log2n: usize,
            direction: i32,
        );
    }

    struct Setup(*mut c_void);
    // SAFETY: Apple Accelerate documents `FFTSetup` as immutable and thread-safe
    // for concurrent `vDSP_fft_zrip` calls.
    unsafe impl Send for Setup {}
    unsafe impl Sync for Setup {}

    pub(super) fn setup_2048() -> *mut c_void {
        static SETUP: OnceLock<Setup> = OnceLock::new();
        SETUP
            .get_or_init(|| {
                // SAFETY: log2(2048) = 11, radix = kFFTRadix2 (0).
                let ptr = unsafe { vDSP_create_fftsetup(11, FFT_RADIX2) };
                assert!(!ptr.is_null(), "vDSP_create_fftsetup(11) failed");
                Setup(ptr)
            })
            .0
    }
}

/// Deinterleave stereo PCM `[FRAMES * 2]` into two reflection-padded planar
/// buffers of length `FRAMES + FFT` (`FFT/2` reflected samples on each side).
fn deinterleave_reflect(audio: &[f32]) -> [Vec<f32>; 2] {
    let mut left = vec![0f32; FRAMES + FFT];
    let mut right = vec![0f32; FRAMES + FFT];
    {
        let l_mid = &mut left[HALF_FFT..HALF_FFT + FRAMES];
        let r_mid = &mut right[HALF_FFT..HALF_FFT + FRAMES];
        #[cfg(target_arch = "aarch64")]
        {
            use std::arch::aarch64::*;
            let pairs = FRAMES / 4;
            // SAFETY: `audio` has `FRAMES * 2` elements and `l_mid`/`r_mid` have `FRAMES`.
            unsafe {
                let src = audio.as_ptr();
                let lp = l_mid.as_mut_ptr();
                let rp = r_mid.as_mut_ptr();
                for k in 0..pairs {
                    let v = vld2q_f32(src.add(k * 8));
                    vst1q_f32(lp.add(k * 4), v.0);
                    vst1q_f32(rp.add(k * 4), v.1);
                }
            }
            for i in pairs * 4..FRAMES {
                l_mid[i] = audio[i * 2];
                r_mid[i] = audio[i * 2 + 1];
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            for i in 0..FRAMES {
                l_mid[i] = audio[i * 2];
                r_mid[i] = audio[i * 2 + 1];
            }
        }
    }
    for k in 0..HALF_FFT {
        let at_l = reflect(k as isize - HALF_FFT as isize, FRAMES);
        left[k] = left[HALF_FFT + at_l];
        right[k] = right[HALF_FFT + at_l];
        let at_r = reflect((FRAMES + k) as isize, FRAMES);
        left[HALF_FFT + FRAMES + k] = left[HALF_FFT + at_r];
        right[HALF_FFT + FRAMES + k] = right[HALF_FFT + at_r];
    }
    [left, right]
}

#[cfg(target_os = "macos")]
pub(crate) fn analyze(audio: &[f32], active: &impl Fn() -> bool) -> Result<(Vec<f32>, Vec<f32>)> {
    if audio.len() != FRAMES * 2 || !all_finite(audio) {
        return Err(Error::Model("Invalid BS-RoFormer input PCM".into()));
    }
    let tbl = tables();
    let setup = vdsp::setup_2048();
    let channels = deinterleave_reflect(audio);
    let mut real = vec![0f32; SPECTRUM];
    let mut imag = vec![0f32; SPECTRUM];
    let mut split_re = [0f32; HALF_FFT];
    let mut split_im = [0f32; HALF_FFT];

    for (channel, padded) in channels.iter().enumerate() {
        let ch_base = channel * BINS * STEPS;
        for frame in 0..STEPS {
            check(active)?;
            let src = &padded[frame * HOP..frame * HOP + FFT];
            #[cfg(target_arch = "aarch64")]
            // SAFETY: `src` has 2048 floats; split/window arrays have 1024 floats.
            unsafe {
                use std::arch::aarch64::*;
                let sp = src.as_ptr();
                let we = tbl.hann_half_even.as_ptr();
                let wo = tbl.hann_half_odd.as_ptr();
                let re_p = split_re.as_mut_ptr();
                let im_p = split_im.as_mut_ptr();
                for k in (0..HALF_FFT).step_by(4) {
                    let pair = vld2q_f32(sp.add(k * 2));
                    let w_even = vld1q_f32(we.add(k));
                    let w_odd = vld1q_f32(wo.add(k));
                    vst1q_f32(re_p.add(k), vmulq_f32(pair.0, w_even));
                    vst1q_f32(im_p.add(k), vmulq_f32(pair.1, w_odd));
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            for k in 0..HALF_FFT {
                split_re[k] = src[k * 2] * tbl.hann_half_even[k];
                split_im[k] = src[k * 2 + 1] * tbl.hann_half_odd[k];
            }

            let mut split = vdsp::DspSplitComplex {
                realp: split_re.as_mut_ptr(),
                imagp: split_im.as_mut_ptr(),
            };
            // SAFETY: `setup` is valid for log2(2048)=11 and buffers have 1024 floats each.
            unsafe {
                vdsp::vDSP_fft_zrip(setup, &mut split, 1, 11, vdsp::FFT_FORWARD);
            }

            // DC (bin 0) and Nyquist (bin 1024) are packed into split_re[0] / split_im[0].
            let mut at = ch_base + frame;
            real[at] = split_re[0];
            imag[at] = 0.0;
            for bin in 1..HALF_FFT {
                at += STEPS;
                real[at] = split_re[bin];
                imag[at] = split_im[bin];
            }
            at += STEPS;
            real[at] = split_im[0];
            imag[at] = 0.0;
        }
    }
    Ok((real, imag))
}

#[cfg(target_os = "macos")]
pub(crate) fn synthesize(
    real: &[f32],
    imag: &[f32],
    active: &impl Fn() -> bool,
) -> Result<Vec<f32>> {
    if real.len() != SPECTRUM || imag.len() != SPECTRUM || !all_finite(real) || !all_finite(imag) {
        return Err(Error::Model("Invalid BS-RoFormer spectrum".into()));
    }
    let tbl = tables();
    let setup = vdsp::setup_2048();
    let padded = (STEPS - 1) * HOP + FFT;
    let mut left = vec![0f32; padded];
    let mut right = vec![0f32; padded];
    let mut split_re = [0f32; HALF_FFT];
    let mut split_im = [0f32; HALF_FFT];

    for (channel, out_ch) in [&mut left, &mut right].into_iter().enumerate() {
        let ch_base = channel * BINS * STEPS;
        for frame in 0..STEPS {
            check(active)?;
            let mut at = ch_base + frame;
            split_re[0] = real[at];
            for bin in 1..HALF_FFT {
                at += STEPS;
                split_re[bin] = real[at];
                split_im[bin] = imag[at];
            }
            at += STEPS;
            split_im[0] = real[at];

            let mut split = vdsp::DspSplitComplex {
                realp: split_re.as_mut_ptr(),
                imagp: split_im.as_mut_ptr(),
            };
            // SAFETY: `setup` is valid for log2(2048)=11 and buffers have 1024 floats each.
            unsafe {
                vdsp::vDSP_fft_zrip(setup, &mut split, 1, 11, vdsp::FFT_INVERSE);
            }

            let dst = &mut out_ch[frame * HOP..frame * HOP + FFT];
            #[cfg(target_arch = "aarch64")]
            // SAFETY: `dst` has 2048 floats; split/window arrays have 1024 floats.
            unsafe {
                use std::arch::aarch64::*;
                let dp = dst.as_mut_ptr();
                let we = tbl.hann_inv_even.as_ptr();
                let wo = tbl.hann_inv_odd.as_ptr();
                let re_p = split_re.as_ptr();
                let im_p = split_im.as_ptr();
                for k in (0..HALF_FFT).step_by(4) {
                    let ev = vmulq_f32(vld1q_f32(re_p.add(k)), vld1q_f32(we.add(k)));
                    let od = vmulq_f32(vld1q_f32(im_p.add(k)), vld1q_f32(wo.add(k)));
                    let lo = vzip1q_f32(ev, od);
                    let hi = vzip2q_f32(ev, od);
                    let p0 = dp.add(k * 2);
                    let p1 = p0.add(4);
                    vst1q_f32(p0, vaddq_f32(vld1q_f32(p0), lo));
                    vst1q_f32(p1, vaddq_f32(vld1q_f32(p1), hi));
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            for k in 0..HALF_FFT {
                dst[k * 2] += split_re[k] * tbl.hann_inv_even[k];
                dst[k * 2 + 1] += split_im[k] * tbl.hann_inv_odd[k];
            }
        }
    }

    let mut result = vec![0f32; FRAMES * 2];
    let l_slice = &left[HALF_FFT..HALF_FFT + FRAMES];
    let r_slice = &right[HALF_FFT..HALF_FFT + FRAMES];
    let inv = &tbl.inv_counter;
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let quads = FRAMES / 4;
        // SAFETY: slices have `FRAMES` elements and `result` has `FRAMES * 2`.
        unsafe {
            let lp = l_slice.as_ptr();
            let rp = r_slice.as_ptr();
            let ip = inv.as_ptr();
            let dp = result.as_mut_ptr();
            for k in 0..quads {
                let off = k * 4;
                let w = vld1q_f32(ip.add(off));
                let lv = vmulq_f32(vld1q_f32(lp.add(off)), w);
                let rv = vmulq_f32(vld1q_f32(rp.add(off)), w);
                vst2q_f32(dp.add(off * 2), float32x4x2_t(lv, rv));
            }
        }
        for frame in quads * 4..FRAMES {
            let w = inv[frame];
            result[frame * 2] = l_slice[frame] * w;
            result[frame * 2 + 1] = r_slice[frame] * w;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for frame in 0..FRAMES {
            let w = inv[frame];
            result[frame * 2] = l_slice[frame] * w;
            result[frame * 2 + 1] = r_slice[frame] * w;
        }
    }
    Ok(result)
}

/// Compute 3-band spectral power (`<200 Hz`, `200..4000 Hz`, `>=4000 Hz`, bins `1..1024`)
/// for a stereo frame window using cached Hann window and vDSP/rustfft.
#[cfg(target_os = "macos")]
pub(crate) fn stereo_frame_band_power(samples: &[f32]) -> [f32; 3] {
    let tbl = tables();
    let setup = vdsp::setup_2048();
    let mut split_re = [0f32; HALF_FFT];
    let mut split_im = [0f32; HALF_FFT];
    let n_frames = (samples.len() / 2).min(FFT);
    let pairs = n_frames / 2;
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let q = pairs / 4;
        // SAFETY: `q * 16 <= n_frames * 2 <= samples.len()`.
        unsafe {
            let sp = samples.as_ptr();
            let we = tbl.hann_half_even.as_ptr();
            let wo = tbl.hann_half_odd.as_ptr();
            let re_p = split_re.as_mut_ptr();
            let im_p = split_im.as_mut_ptr();
            let half = vdupq_n_f32(0.5);
            for k in 0..q {
                let off = k * 4;
                // Load 8 stereo frames = 16 floats: (L0, R0, L1, R1, L2, R2, L3, R3) + next 4
                let a = vld2q_f32(sp.add(off * 4));
                let b = vld2q_f32(sp.add(off * 4 + 8));
                let m0 = vmulq_f32(vaddq_f32(a.0, a.1), half);
                let m1 = vmulq_f32(vaddq_f32(b.0, b.1), half);
                let ev = vuzp1q_f32(m0, m1);
                let od = vuzp2q_f32(m0, m1);
                vst1q_f32(re_p.add(off), vmulq_f32(ev, vld1q_f32(we.add(off))));
                vst1q_f32(im_p.add(off), vmulq_f32(od, vld1q_f32(wo.add(off))));
            }
        }
        for k in q * 4..pairs {
            let i0 = k * 2;
            let i1 = i0 + 1;
            split_re[k] = (samples[i0 * 2] + samples[i0 * 2 + 1]) * 0.5 * tbl.hann_half_even[k];
            split_im[k] = (samples[i1 * 2] + samples[i1 * 2 + 1]) * 0.5 * tbl.hann_half_odd[k];
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    for k in 0..pairs {
        let i0 = k * 2;
        let i1 = i0 + 1;
        split_re[k] = (samples[i0 * 2] + samples[i0 * 2 + 1]) * 0.5 * tbl.hann_half_even[k];
        split_im[k] = (samples[i1 * 2] + samples[i1 * 2 + 1]) * 0.5 * tbl.hann_half_odd[k];
    }
    if n_frames % 2 == 1 {
        let i0 = pairs * 2;
        split_re[pairs] = (samples[i0 * 2] + samples[i0 * 2 + 1]) * 0.5 * tbl.hann_half_even[pairs];
    }

    let mut split = vdsp::DspSplitComplex {
        realp: split_re.as_mut_ptr(),
        imagp: split_im.as_mut_ptr(),
    };
    // SAFETY: `setup` is valid for log2(2048)=11 and buffers have 1024 floats each.
    unsafe {
        vdsp::vDSP_fft_zrip(setup, &mut split, 1, 11, vdsp::FFT_FORWARD);
    }

    // Exact bin boundaries for 44100 Hz / 2048 FFT:
    // bin 1..=9   (< 200 Hz: 9 * 44100 / 2048 = 193.80 Hz, 10 = 215.33 Hz)
    // bin 10..=185 (< 4000 Hz: 185 * 44100 / 2048 = 3983.64 Hz, 186 = 4005.18 Hz)
    // bin 186..1024 (>= 4000 Hz)
    const INV_N2: f32 = 1.0 / (FFT * FFT) as f32;
    let sum_range = |start: usize, end: usize| -> f32 {
        let mut sum = 0f32;
        for bin in start..end {
            sum += (split_re[bin] * split_re[bin] + split_im[bin] * split_im[bin]) * INV_N2;
        }
        sum
    };
    [
        sum_range(1, 10),
        sum_range(10, 186),
        sum_range(186, HALF_FFT),
    ]
}

#[cfg(not(target_os = "macos"))]
fn cached_fft_forward() -> &'static Arc<dyn Fft<f32>> {
    static PLAN: OnceLock<Arc<dyn Fft<f32>>> = OnceLock::new();
    PLAN.get_or_init(|| FftPlanner::new().plan_fft_forward(FFT))
}

#[cfg(not(target_os = "macos"))]
fn cached_fft_inverse() -> &'static Arc<dyn Fft<f32>> {
    static PLAN: OnceLock<Arc<dyn Fft<f32>>> = OnceLock::new();
    PLAN.get_or_init(|| FftPlanner::new().plan_fft_inverse(FFT))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn analyze(audio: &[f32], active: &impl Fn() -> bool) -> Result<(Vec<f32>, Vec<f32>)> {
    if audio.len() != FRAMES * 2 || !all_finite(audio) {
        return Err(Error::Model("Invalid BS-RoFormer input PCM".into()));
    }
    let fft = cached_fft_forward();
    let hann = hann_window();
    let channels = deinterleave_reflect(audio);
    let mut block = vec![Complex32::default(); FFT];
    let mut scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
    let mut real = vec![0.; SPECTRUM];
    let mut imag = vec![0.; SPECTRUM];
    for (channel, padded) in channels.iter().enumerate() {
        for frame in 0..STEPS {
            check(active)?;
            let src = &padded[frame * HOP..frame * HOP + FFT];
            for i in 0..FFT {
                block[i] = Complex32::new(src[i] * hann[i], 0.);
            }
            fft.process_with_scratch(&mut block, &mut scratch);
            for bin in 0..BINS {
                let at = (channel * BINS + bin) * STEPS + frame;
                real[at] = block[bin].re;
                imag[at] = block[bin].im;
            }
        }
    }
    Ok((real, imag))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn synthesize(
    real: &[f32],
    imag: &[f32],
    active: &impl Fn() -> bool,
) -> Result<Vec<f32>> {
    if real.len() != SPECTRUM || imag.len() != SPECTRUM || !all_finite(real) || !all_finite(imag) {
        return Err(Error::Model("Invalid BS-RoFormer spectrum".into()));
    }
    let fft = cached_fft_inverse();
    let hann = hann_window();
    let tbl = tables();
    let mut block = vec![Complex32::default(); FFT];
    let mut scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
    let padded = (STEPS - 1) * HOP + FFT;
    let mut output = vec![0.; padded * 2];
    for frame in 0..STEPS {
        check(active)?;
        for channel in 0..2 {
            for bin in 0..BINS {
                let at = (channel * BINS + bin) * STEPS + frame;
                block[bin] = Complex32::new(real[at], imag[at]);
            }
            for bin in 1..FFT / 2 {
                block[FFT - bin] = block[bin].conj();
            }
            fft.process_with_scratch(&mut block, &mut scratch);
            for i in 0..FFT {
                output[(frame * HOP + i) * 2 + channel] += block[i].re / FFT as f32 * hann[i];
            }
        }
    }
    let mut result = vec![0.; FRAMES * 2];
    for frame in 0..FRAMES {
        let at = frame + HALF_FFT;
        let w = tbl.inv_counter[frame];
        for channel in 0..2 {
            result[frame * 2 + channel] = output[at * 2 + channel] * w;
        }
    }
    Ok(result)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn stereo_frame_band_power(samples: &[f32]) -> [f32; 3] {
    let fft = cached_fft_forward();
    let hann = hann_window();
    let mut scratch = vec![Complex32::default(); fft.get_inplace_scratch_len()];
    let mut spectrum = vec![Complex32::default(); FFT];
    let n_frames = (samples.len() / 2).min(FFT);
    for i in 0..n_frames {
        spectrum[i] = Complex32::new((samples[i * 2] + samples[i * 2 + 1]) * 0.5 * hann[i], 0.);
    }
    fft.process_with_scratch(&mut spectrum, &mut scratch);
    const INV_N2: f32 = 1.0 / (FFT * FFT) as f32;
    let mut power = [0f32; 3];
    for (bin, value) in spectrum.iter().enumerate().take(HALF_FFT).skip(1) {
        let band = if bin < 10 {
            0
        } else if bin < 186 {
            1
        } else {
            2
        };
        power[band] += value.norm_sqr() * INV_N2;
    }
    power
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Requires torch STFT fixtures at MIXLESS_SPECTRAL_REFERENCE_DIR"]
    fn native_stft_matches_torch_centered_hann_reference() {
        let root = std::path::PathBuf::from(
            std::env::var_os("MIXLESS_SPECTRAL_REFERENCE_DIR").expect("reference directory"),
        );
        let read = |name: &str| {
            std::fs::read(root.join(name))
                .unwrap()
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                .collect::<Vec<_>>()
        };
        let pcm = read("input.f32");
        let expected_real = read("real.f32");
        let expected_imag = read("imag.f32");
        let (real, imag) = analyze(&pcm, &|| true).unwrap();
        let max = real
            .iter()
            .chain(&imag)
            .zip(expected_real.iter().chain(&expected_imag))
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert_eq!(real.len(), expected_real.len());
        assert_eq!(imag.len(), expected_imag.len());
        eprintln!("Rust / torch STFT max absolute difference: {max}");
        assert!(max < 1e-3);
        let synthesized = synthesize(&expected_real, &expected_imag, &|| true).unwrap();
        let max = synthesized
            .iter()
            .zip(&pcm)
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        eprintln!("Rust iSTFT / source PCM max absolute difference: {max}");
        assert!(max < 1e-6);
    }

    #[test]
    fn stereo_roundtrip_preserves_gain_phase_endpoints_and_center_padding() {
        let mut pcm = vec![0.; FRAMES * 2];
        for i in 0..FRAMES {
            pcm[i * 2] = (i as f32 * 0.071).sin() * 0.3;
            pcm[i * 2 + 1] = (i as f32 * 0.043).cos() * 0.2;
        }
        pcm[0] = 0.8;
        pcm[FRAMES * 2 - 1] = -0.7;
        let (real, imag) = analyze(&pcm, &|| true).unwrap();
        let out = synthesize(&real, &imag, &|| true).unwrap();
        assert_eq!(out.len(), pcm.len());
        let max = out
            .iter()
            .zip(&pcm)
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(max < 1e-6, "{max}");
        // DC and periodic Hann match torch.stft(center=True, pad_mode=reflect).
        let constant = vec![0.25; FRAMES * 2];
        let (re, im) = analyze(&constant, &|| true).unwrap();
        assert!((re[0] - 256.).abs() < 1e-3);
        assert!(im[0].abs() < 1e-5);
        assert!((re[STEPS] + 128.).abs() < 1e-3);
        assert!(analyze(&pcm, &|| false).is_err());
    }

    #[test]
    fn all_finite_detects_nan_and_inf_at_any_lane() {
        let mut data = vec![0.5f32; 37];
        assert!(all_finite(&data));
        for pos in [0, 3, 4, 15, 16, 31, 32, 36] {
            data[pos] = f32::NAN;
            assert!(!all_finite(&data), "missed NaN at {pos}");
            data[pos] = f32::INFINITY;
            assert!(!all_finite(&data), "missed +Inf at {pos}");
            data[pos] = f32::NEG_INFINITY;
            assert!(!all_finite(&data), "missed -Inf at {pos}");
            data[pos] = 0.5;
        }
        assert!(all_finite(&data));
    }
}
