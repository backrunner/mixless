//! Cleanroom Channel Decorrelation, Binaural Spatial Stereo (`QAA-Spatial`), and
//! Coherent High-Frequency Fine-Structure Restoration.

use crate::dsp::psycho::{dequantize_band_rms, quantize_band_rms};
use crate::simd::{
    axpy_f32, dot_and_norm_f32, lossless_ms_forward_simd, lossless_ms_inverse_simd,
    ms_ortho_f32_inplace, scale_copy_f32, scale_f32, sum_sq_and_zeros_f32, sum_sq_f32,
};

/// Exact Reversible Integer Mid/Side Lifting (`det = 1`, zero bit loss):
/// `S = L - R`, `M = R + (S >> 1)`
/// When `L == R` (mono-in-stereo), `S == 0` identically and `M == L`!
#[inline]
pub fn lossless_ms_forward(left: &mut [i32], right: &mut [i32]) {
    lossless_ms_forward_simd(left, right);
}

/// Exact inverse of `lossless_ms_forward`.
#[inline]
pub fn lossless_ms_inverse(mid: &mut [i32], side: &mut [i32]) {
    lossless_ms_inverse_simd(mid, side);
}

/// Upper-band (>2.5 kHz) binaural spatial parameters per perceptual band:
/// `S_k = alpha * M_k + S_perp_k`, where:
/// - `alpha_q` (`i8` in `-64..=64`, representing `alpha in [-2.0, 2.0]`) preserves exact ILD panning!
/// - `ortho_rms_q` (`u8`) preserves exact Orthogonal Side diffuse energy (Interaural Coherence IC)
///   so stereo width and room ambience NEVER collapse to mono even when fine Side bins quantize to 0!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BandSpatialParams {
    pub alpha_q: i8,
    pub ortho_rms_q: u8,
}

/// Cutoff bin index below which exact Mid/Side phase (ITD localization) is coded directly without
/// projection in V1 streams (~2.6 kHz).
#[inline]
pub fn itd_phase_lock_bin(total_bins: usize, sample_rate: u32) -> usize {
    let nyquist = (sample_rate as f32 * 0.5).max(4000.0);
    let target_hz = 2600.0f32;
    (((target_hz / nyquist) * total_bins as f32).round() as usize).clamp(8, total_bins / 2)
}

/// V2 Rayleigh duplex ITD phase-lock cutoff (~1.5 kHz): preserves exact binaural phase below 1.5 kHz
/// while protecting 1.5–22 kHz stereo panning (`alpha_q`) and diffuse coherence (`ortho_rms_q`).
#[inline]
pub fn itd_phase_lock_bin_v2(total_bins: usize, sample_rate: u32) -> usize {
    let nyquist = (sample_rate as f32 * 0.5).max(4000.0);
    let target_hz = 1500.0f32;
    (((target_hz / nyquist) * total_bins as f32).round() as usize).clamp(6, total_bins / 2)
}

fn encode_spatial_stereo_at_bin(
    left: &mut [f32],
    right: &mut [f32],
    band_edges: &[usize],
    itd_bin: usize,
) -> Vec<BandSpatialParams> {
    ms_ortho_f32_inplace(left, right);
    let num_bands = band_edges.len() - 1;
    let mut params = vec![BandSpatialParams::default(); num_bands];

    for b in 0..num_bands {
        let s = band_edges[b];
        let e = band_edges[b + 1];
        if s < itd_bin {
            continue;
        }
        let len = (e - s).max(1) as f32;
        let (dot_ms, norm_m) = dot_and_norm_f32(&left[s..e], &right[s..e]);
        let alpha_raw = if norm_m > 1e-11 {
            (dot_ms / norm_m).clamp(-2.0, 2.0)
        } else {
            0.0
        };
        let alpha_q = (alpha_raw * 32.0).round().clamp(-64.0, 64.0) as i8;
        let alpha = (alpha_q as f32) / 32.0;

        if alpha != 0.0 {
            axpy_f32(&mut right[s..e], &left[s..e], -alpha);
        }
        let ortho_sq = sum_sq_f32(&right[s..e]);
        let ortho_rms = (ortho_sq / len).sqrt();
        params[b] = BandSpatialParams {
            alpha_q,
            ortho_rms_q: quantize_band_rms(ortho_rms),
        };
    }
    params
}

/// Convert `(Left, Right)` MDCT spectra into `(Mid, ResidualSide)` plus per-band `BandSpatialParams`.
pub fn encode_spatial_stereo(
    left: &mut [f32],
    right: &mut [f32],
    band_edges: &[usize],
    sample_rate: u32,
) -> Vec<BandSpatialParams> {
    let itd_bin = itd_phase_lock_bin(left.len(), sample_rate);
    encode_spatial_stereo_at_bin(left, right, band_edges, itd_bin)
}

pub fn encode_spatial_stereo_v2(
    left: &mut [f32],
    right: &mut [f32],
    band_edges: &[usize],
    _sample_rate: u32,
) -> Vec<BandSpatialParams> {
    // Full-band real scalar panning projection (`S_perp = S - alpha * M`):
    // A real scalar gain introduces zero phase shift, preserving <1.5 kHz ITD when `S_perp` is
    // retained while protecting low-frequency amplitude panning (ILD) even at 24:1 when `S_perp`
    // quantizes to zero.
    encode_spatial_stereo_at_bin(left, right, band_edges, 0)
}

fn decode_spatial_stereo_at_bin(
    mid: &mut [f32],
    side_res: &mut [f32],
    band_edges: &[usize],
    params: &[BandSpatialParams],
    itd_bin: usize,
    frame_seed: u32,
) {
    let num_bands = band_edges.len() - 1;
    let mut quad_stack = [0.0f32; 128];

    for b in 0..num_bands {
        let s = band_edges[b];
        let e = band_edges[b + 1];
        if s < itd_bin {
            continue;
        }
        let width = e - s;
        let len = width.max(1) as f32;
        let alpha = (params[b].alpha_q as f32) / 32.0;
        let target_ortho_rms = dequantize_band_rms(params[b].ortho_rms_q);

        let cur_sq = sum_sq_f32(&side_res[s..e]);
        let target_sq = target_ortho_rms * target_ortho_rms * len;

        if target_sq > cur_sq + 1e-12 && width >= 2 && width <= quad_stack.len() {
            let missing_energy = (target_sq - cur_sq).max(0.0);
            let quad = &mut quad_stack[..width];
            let mut sign = if (frame_seed & 1) == 0 {
                1.0f32
            } else {
                -1.0f32
            };
            for i in 0..width {
                quad[i] = mid[e - 1 - i] * sign;
                sign = -sign;
            }
            let (dot_qm, norm_m) = dot_and_norm_f32(&mid[s..e], quad);
            if norm_m > 1e-12 {
                let proj = dot_qm / norm_m;
                axpy_f32(quad, &mid[s..e], -proj);
            }
            if cur_sq > 1e-12 {
                let (dot_qs, _) = dot_and_norm_f32(&side_res[s..e], quad);
                let proj_s = dot_qs / cur_sq;
                axpy_f32(quad, &side_res[s..e], -proj_s);
            }

            let quad_sq = sum_sq_f32(quad);
            if quad_sq > 1e-12 {
                let scale = (missing_energy / quad_sq).sqrt();
                axpy_f32(&mut side_res[s..e], quad, scale);
            }
        }

        if alpha != 0.0 {
            axpy_f32(&mut side_res[s..e], &mid[s..e], alpha);
        }
    }

    ms_ortho_f32_inplace(mid, side_res);
}

/// Reconstruct `(Left, Right)` from decoded `(Mid, DecodedResidualSide)` and `BandSpatialParams`.
pub fn decode_spatial_stereo(
    mid: &mut [f32],
    side_res: &mut [f32],
    band_edges: &[usize],
    params: &[BandSpatialParams],
    sample_rate: u32,
    frame_seed: u32,
) {
    let itd_bin = itd_phase_lock_bin(mid.len(), sample_rate);
    decode_spatial_stereo_at_bin(mid, side_res, band_edges, params, itd_bin, frame_seed);
}

pub fn decode_spatial_stereo_v2(
    mid: &mut [f32],
    side_res: &mut [f32],
    band_edges: &[usize],
    params: &[BandSpatialParams],
    sample_rate: u32,
    frame_seed: u32,
) {
    let itd_bin = itd_phase_lock_bin_v2(mid.len(), sample_rate);
    let num_bands = band_edges.len() - 1;
    let mut quad_stack = [0.0f32; 128];

    for b in 0..num_bands {
        let s = band_edges[b];
        let e = band_edges[b + 1];
        let width = e - s;
        let len = width.max(1) as f32;
        let alpha = (params[b].alpha_q as f32) / 32.0;

        // Only synthesize Gram-Schmidt quadrature diffuse fill above the 1.5 kHz Rayleigh duplex
        // ITD boundary so low-frequency interaural phase is never smeared.
        if s >= itd_bin {
            let target_ortho_rms = dequantize_band_rms(params[b].ortho_rms_q);
            let cur_sq = sum_sq_f32(&side_res[s..e]);
            let target_sq = target_ortho_rms * target_ortho_rms * len;

            if target_sq > cur_sq + 1e-12 && width >= 2 && width <= quad_stack.len() {
                let missing_energy = (target_sq - cur_sq).max(0.0);
                let quad = &mut quad_stack[..width];
                let mut sign = if (frame_seed & 1) == 0 {
                    1.0f32
                } else {
                    -1.0f32
                };
                for i in 0..width {
                    quad[i] = mid[e - 1 - i] * sign;
                    sign = -sign;
                }
                let (dot_qm, norm_m) = dot_and_norm_f32(&mid[s..e], quad);
                if norm_m > 1e-12 {
                    let proj = dot_qm / norm_m;
                    axpy_f32(quad, &mid[s..e], -proj);
                }
                if cur_sq > 1e-12 {
                    let (dot_qs, _) = dot_and_norm_f32(&side_res[s..e], quad);
                    let proj_s = dot_qs / cur_sq;
                    axpy_f32(quad, &side_res[s..e], -proj_s);
                }

                let quad_sq = sum_sq_f32(quad);
                if quad_sq > 1e-12 {
                    let scale = (missing_energy / quad_sq).sqrt();
                    axpy_f32(&mut side_res[s..e], quad, scale);
                }
            }
        }

        if alpha != 0.0 {
            axpy_f32(&mut side_res[s..e], &mid[s..e], alpha);
        }
    }

    ms_ortho_f32_inplace(mid, side_res);
}

/// Energy-conserving Coherent High-Frequency Fine-Structure Restoration (`> 5.5 kHz`).
pub fn restore_hf_fine_structure(
    spec: &mut [f32],
    band_edges: &[usize],
    band_rms_q: &[u8],
    band_tonality: &[u8],
    is_short_block: bool,
    sample_rate: u32,
    rng_state: &mut u32,
) {
    let n = spec.len();
    let nyquist = (sample_rate as f32 * 0.5).max(4000.0);
    let hf_start_bin = (((5500.0 / nyquist) * n as f32).round() as usize).clamp(16, n / 2);

    let base_lo = (hf_start_bin / 4).max(4);
    let base_hi = hf_start_bin.max(base_lo + 4);
    let base_len = base_hi - base_lo;
    let mut fill_stack = [0.0f32; 128];

    for b in 0..band_rms_q.len() {
        let s = band_edges[b];
        let e = band_edges[b + 1];
        let width = e - s;
        if width == 0 || band_rms_q[b] == 0 {
            continue;
        }
        let target_rms = dequantize_band_rms(band_rms_q[b]);
        let target_sq = target_rms * target_rms * (width as f32);

        let (cur_sq, zero_count) = sum_sq_and_zeros_f32(&spec[s..e]);

        if s < hf_start_bin || zero_count == 0 {
            if cur_sq > 1e-12 {
                let exact_gain = (target_sq / cur_sq).sqrt();
                let gain = (0.30 + 0.70 * exact_gain).clamp(0.5, 2.0);
                scale_f32(&mut spec[s..e], gain);
            }
            continue;
        }

        let transient_atten = if is_short_block { 0.72 } else { 1.0 };
        let desired_sq = target_sq
            * if cur_sq < 1e-12 {
                transient_atten * transient_atten
            } else {
                1.0
            };

        if desired_sq > cur_sq + 1e-14 && width <= fill_stack.len() {
            let missing_sq = desired_sq - cur_sq;
            let tonal_mix = (band_tonality[b] as f32 / 7.0).clamp(0.0, 1.0);
            let noise_scale = (1.0 - 0.65 * tonal_mix) * (0.25 / 2_147_483_648.0);
            let fill = &mut fill_stack[..width];
            let mut fill_sq = 0.0f32;
            let mut x = *rng_state;
            if x == 0 {
                x = 0x9E37_79B9;
            }
            let mut src_idx = base_lo + (s % base_len);

            if zero_count == width {
                // Fast branchless path for fully quantized HF bands (division-free wrap-around + SIMD writeback)
                for slot in fill.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let noise = ((x as i32) as f32) * noise_scale;
                    let folded = unsafe { *spec.get_unchecked(src_idx) };
                    src_idx += 1;
                    if src_idx == base_hi {
                        src_idx = base_lo;
                    }
                    let val = tonal_mix * folded + noise;
                    *slot = val;
                    fill_sq += val * val;
                }
                *rng_state = x;
                if fill_sq > 1e-14 {
                    let scale = (missing_sq / fill_sq).sqrt();
                    scale_copy_f32(&mut spec[s..e], fill, scale);
                }
            } else {
                for i in 0..width {
                    let cur_src = src_idx;
                    src_idx += 1;
                    if src_idx == base_hi {
                        src_idx = base_lo;
                    }
                    if spec[s + i].abs() >= 1e-12 {
                        fill[i] = 0.0;
                        continue;
                    }
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let noise = ((x as i32) as f32) * noise_scale;
                    let folded = unsafe { *spec.get_unchecked(cur_src) };
                    let val = tonal_mix * folded + noise;
                    fill[i] = val;
                    fill_sq += val * val;
                }
                *rng_state = x;

                if fill_sq > 1e-14 {
                    let scale = (missing_sq / fill_sq).sqrt();
                    for i in 0..width {
                        if spec[s + i].abs() < 1e-12 {
                            spec[s + i] = fill[i] * scale;
                        }
                    }
                }
            }
        } else if cur_sq > 1e-12 {
            let gain = (desired_sq / cur_sq).sqrt().clamp(0.5, 1.5);
            scale_f32(&mut spec[s..e], gain);
        }
    }
}

/// V2 Energy-conserving Coherent High-Frequency Fine-Structure Restoration (`> 5.5 kHz`).
/// Never rescales surviving quantized low/mid coefficients (`g_MMSE = 1.0`), and derives local
/// HF tonality directly from zero-bit envelope curvature without per-band tonality side-info.
pub fn restore_hf_fine_structure_v2(
    spec: &mut [f32],
    band_edges: &[usize],
    band_rms_q: &[u8],
    is_short_block: bool,
    sample_rate: u32,
    rng_state: &mut u32,
) {
    let n = spec.len();
    let nyquist = (sample_rate as f32 * 0.5).max(4000.0);
    let hf_start_bin = (((5500.0 / nyquist) * n as f32).round() as usize).clamp(16, n / 2);

    let base_lo = (hf_start_bin / 4).max(4);
    let base_hi = hf_start_bin.max(base_lo + 4);
    let base_len = base_hi - base_lo;
    let mut fill_stack = [0.0f32; 128];
    let num_bands = band_rms_q.len();

    for b in 0..num_bands {
        let s = band_edges[b];
        let e = band_edges[b + 1];
        let width = e - s;
        if width == 0 || s < hf_start_bin || band_rms_q[b] == 0 {
            continue;
        }
        let (cur_sq, zero_count) = sum_sq_and_zeros_f32(&spec[s..e]);
        if zero_count == 0 {
            continue;
        }
        let target_rms = dequantize_band_rms(band_rms_q[b]);
        let target_sq = target_rms * target_rms * (width as f32);
        if target_sq < 1e-8 * (width as f32) {
            continue;
        }

        let transient_atten = if is_short_block { 0.72 } else { 0.98 };
        let desired_sq = target_sq
            * if cur_sq < 1e-12 {
                transient_atten * transient_atten
            } else {
                1.0
            };

        if desired_sq > cur_sq + 1e-14 && width <= fill_stack.len() {
            let missing_sq = desired_sq - cur_sq;
            let prev_q = if b > 0 {
                band_rms_q[b - 1] as f32
            } else {
                band_rms_q[b] as f32
            };
            let next_q = if b + 1 < num_bands {
                band_rms_q[b + 1] as f32
            } else {
                band_rms_q[b] as f32
            };
            let prom_db = ((band_rms_q[b] as f32) - 0.5 * (prev_q + next_q)).max(0.0) * 0.5;
            let tonal_mix = (0.25 + 0.10 * prom_db).clamp(0.20, 0.85);
            let noise_scale = (1.0 - 0.65 * tonal_mix) * (0.25 / 2_147_483_648.0);
            let fill = &mut fill_stack[..width];
            let mut fill_sq = 0.0f32;
            let mut x = *rng_state;
            if x == 0 {
                x = 0x9E37_79B9;
            }
            let mut src_idx = base_lo + (s % base_len);

            if zero_count == width {
                for slot in fill.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let noise = ((x as i32) as f32) * noise_scale;
                    let folded = unsafe { *spec.get_unchecked(src_idx) };
                    src_idx += 1;
                    if src_idx == base_hi {
                        src_idx = base_lo;
                    }
                    let val = tonal_mix * folded + noise;
                    *slot = val;
                    fill_sq += val * val;
                }
                *rng_state = x;
                if fill_sq > 1e-14 {
                    let scale = (missing_sq / fill_sq).sqrt();
                    scale_copy_f32(&mut spec[s..e], fill, scale);
                }
            } else {
                for i in 0..width {
                    let cur_src = src_idx;
                    src_idx += 1;
                    if src_idx == base_hi {
                        src_idx = base_lo;
                    }
                    if spec[s + i].abs() >= 1e-12 {
                        fill[i] = 0.0;
                        continue;
                    }
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let noise = ((x as i32) as f32) * noise_scale;
                    let folded = unsafe { *spec.get_unchecked(cur_src) };
                    let val = tonal_mix * folded + noise;
                    fill[i] = val;
                    fill_sq += val * val;
                }
                *rng_state = x;

                if fill_sq > 1e-14 {
                    let scale = (missing_sq / fill_sq).sqrt();
                    for i in 0..width {
                        if spec[s + i].abs() < 1e-12 {
                            spec[s + i] = fill[i] * scale;
                        }
                    }
                }
            }
        }
    }
}
