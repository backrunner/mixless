//! One BS-RoFormer call predicts all four stems for each overlapping chunk.
//!
//! Uses a double-buffered CPU/GPU pipeline: while the MLX worker evaluates chunk
//! `k` on GPU, CPU threads synthesize chunk `k - 1` (4 stems in parallel via
//! Accelerate vDSP + NEON) and compute the forward STFT for chunk `k + 1`.
use crate::{check, spectral, Error, Inference, Progress, Result, Stems};
use ort::value::{DynValue, Tensor};
use std::sync::atomic::{AtomicBool, Ordering};

const FRAMES: usize = spectral::FRAMES;
const STRIDE: usize = FRAMES / 2;
const FADE: usize = FRAMES / 10;
const OUT_NAMES: &[&str] = &["out_spec_real", "out_spec_imag"];

fn build_chunk_block(
    mix: &[f32],
    start: usize,
    total: usize,
    border: usize,
    padded: usize,
) -> Vec<f32> {
    let valid = FRAMES.min(padded - start);
    let mut block = vec![0f32; FRAMES * 2];
    // Fast copy for the interior region where `start + i` falls directly inside `[border, border + total)`.
    let copy_start = border.saturating_sub(start).min(valid);
    let copy_end = (border + total).saturating_sub(start).min(valid);
    if copy_start < copy_end {
        let src_start = start + copy_start - border;
        let count = copy_end - copy_start;
        block[copy_start * 2..copy_end * 2]
            .copy_from_slice(&mix[src_start * 2..(src_start + count) * 2]);
    }
    // Left border reflection (only on first chunk when `start < border`).
    for i in 0..copy_start {
        let at = spectral::reflect((start + i) as isize - border as isize, total);
        block[i * 2] = mix[at * 2];
        block[i * 2 + 1] = mix[at * 2 + 1];
    }
    // Right border reflection and MSST tail reflection (or zero-pad for short tail).
    for i in copy_end..FRAMES {
        if i >= valid && valid <= FRAMES / 2 {
            break;
        }
        let local = if i < valid {
            i
        } else {
            spectral::reflect(i as isize, valid)
        };
        let at = spectral::reflect((start + local) as isize - border as isize, total);
        block[i * 2] = mix[at * 2];
        block[i * 2 + 1] = mix[at * 2 + 1];
    }
    block
}

fn prepare_chunk_inputs(
    mix: &[f32],
    start: usize,
    total: usize,
    border: usize,
    padded: usize,
    active: &impl Fn() -> bool,
) -> Result<Vec<(String, Tensor<f32>)>> {
    check(active)?;
    let block = build_chunk_block(mix, start, total, border, padded);
    let (real, imag) = spectral::analyze(&block, active)?;
    Ok(vec![
        (
            "spec_real".into(),
            Tensor::from_array(([1usize, 2, spectral::BINS, spectral::STEPS], real))?,
        ),
        (
            "spec_imag".into(),
            Tensor::from_array(([1usize, 2, spectral::BINS, spectral::STEPS], imag))?,
        ),
    ])
}

fn synthesize_four_stems(
    outputs: &[DynValue],
    active: &impl Fn() -> bool,
) -> Result<[Vec<f32>; 4]> {
    let (shape, real) = outputs[0].try_extract_tensor::<f32>()?;
    let (ishape, imag) = outputs[1].try_extract_tensor::<f32>()?;
    if shape.as_ref() != [1, 4, 2, spectral::BINS as i64, spectral::STEPS as i64] || shape != ishape
    {
        return Err(Error::Model("Invalid BS-RoFormer output shape".into()));
    }
    let cancelled = AtomicBool::new(false);
    let bg_active = || !cancelled.load(Ordering::Relaxed);
    let fg_active = || {
        if active() {
            true
        } else {
            cancelled.store(true, Ordering::Relaxed);
            false
        }
    };
    let [r0, r1, r2, r3] = std::thread::scope(|scope| {
        let h1 = scope.spawn(|| {
            let off = spectral::SPECTRUM;
            spectral::synthesize(
                &real[off..off + spectral::SPECTRUM],
                &imag[off..off + spectral::SPECTRUM],
                &bg_active,
            )
        });
        let h2 = scope.spawn(|| {
            let off = 2 * spectral::SPECTRUM;
            spectral::synthesize(
                &real[off..off + spectral::SPECTRUM],
                &imag[off..off + spectral::SPECTRUM],
                &bg_active,
            )
        });
        let h3 = scope.spawn(|| {
            let off = 3 * spectral::SPECTRUM;
            spectral::synthesize(
                &real[off..off + spectral::SPECTRUM],
                &imag[off..off + spectral::SPECTRUM],
                &bg_active,
            )
        });
        let r0 = spectral::synthesize(
            &real[..spectral::SPECTRUM],
            &imag[..spectral::SPECTRUM],
            &fg_active,
        );
        [
            r0,
            h1.join().expect("stem 1 synthesis thread"),
            h2.join().expect("stem 2 synthesis thread"),
            h3.join().expect("stem 3 synthesis thread"),
        ]
    });
    check(active)?;
    Ok([r0?, r1?, r2?, r3?])
}

#[inline]
fn add_weighted_stereo(dst: &mut [f32], src: &[f32], w: f32) {
    debug_assert_eq!(dst.len(), src.len());
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let quads = dst.len() / 4;
        // SAFETY: NEON is always available on aarch64 and slices have equal length.
        unsafe {
            let dp = dst.as_mut_ptr();
            let sp = src.as_ptr();
            if w == 1.0 {
                for k in 0..quads {
                    let off = k * 4;
                    let d = vld1q_f32(dp.add(off));
                    let s = vld1q_f32(sp.add(off));
                    vst1q_f32(dp.add(off), vaddq_f32(d, s));
                }
            } else {
                let wv = vdupq_n_f32(w);
                for k in 0..quads {
                    let off = k * 4;
                    let d = vld1q_f32(dp.add(off));
                    let s = vld1q_f32(sp.add(off));
                    vst1q_f32(dp.add(off), vfmaq_f32(d, s, wv));
                }
            }
        }
        for i in quads * 4..dst.len() {
            dst[i] += src[i] * w;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        if w == 1.0 {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d += s;
            }
        } else {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d += s * w;
            }
        }
    }
}

fn overlap_add_stems(
    stems_pcm: &[Vec<f32>; 4],
    start: usize,
    total: usize,
    border: usize,
    padded: usize,
    audio: &mut [Vec<f32>; 3],
    bass: &mut [f32],
    weights: &mut [f32],
) {
    let valid = FRAMES.min(padded - start);
    let first = start == 0;
    let last = start + STRIDE >= padded;
    let i_start = border.saturating_sub(start).min(valid);
    let i_end = (border + total).saturating_sub(start).min(valid);
    if i_start >= i_end {
        return;
    }

    // Flat interior region where `window(i, first, last) == 1.0` exactly.
    let flat_start = if first { i_start } else { i_start.max(FADE) }.min(i_end);
    let flat_end = if last {
        i_end
    } else {
        i_end.min(FRAMES - FADE)
    }
    .max(flat_start);

    let add_fade_range = |range: std::ops::Range<usize>,
                          audio: &mut [Vec<f32>; 3],
                          bass: &mut [f32],
                          weights: &mut [f32]| {
        for i in range {
            let frame = start + i - border;
            let weight = window(i, first, last);
            weights[frame] += weight;
            let at = frame * 2;
            let si = i * 2;
            let d0 = stems_pcm[0][si] * weight;
            let d1 = stems_pcm[0][si + 1] * weight;
            let b0 = stems_pcm[1][si] * weight;
            let b1 = stems_pcm[1][si + 1] * weight;
            let o0 = stems_pcm[2][si] * weight;
            let o1 = stems_pcm[2][si + 1] * weight;
            let v0 = stems_pcm[3][si] * weight;
            let v1 = stems_pcm[3][si + 1] * weight;
            audio[1][at] += d0;
            audio[1][at + 1] += d1;
            bass[at] += b0;
            bass[at + 1] += b1;
            audio[2][at] += b0 + o0;
            audio[2][at + 1] += b1 + o1;
            audio[0][at] += v0;
            audio[0][at + 1] += v1;
        }
    };

    if i_start < flat_start {
        add_fade_range(i_start..flat_start, audio, bass, weights);
    }
    if flat_start < flat_end {
        let f_start = start + flat_start - border;
        let f_end = start + flat_end - border;
        for w in &mut weights[f_start..f_end] {
            *w += 1.0;
        }
        let d_lo = f_start * 2;
        let d_hi = f_end * 2;
        let s_lo = flat_start * 2;
        let s_hi = flat_end * 2;
        add_weighted_stereo(&mut audio[1][d_lo..d_hi], &stems_pcm[0][s_lo..s_hi], 1.0);
        add_weighted_stereo(&mut bass[d_lo..d_hi], &stems_pcm[1][s_lo..s_hi], 1.0);
        add_weighted_stereo(&mut audio[2][d_lo..d_hi], &stems_pcm[1][s_lo..s_hi], 1.0);
        add_weighted_stereo(&mut audio[2][d_lo..d_hi], &stems_pcm[2][s_lo..s_hi], 1.0);
        add_weighted_stereo(&mut audio[0][d_lo..d_hi], &stems_pcm[3][s_lo..s_hi], 1.0);
    }
    if flat_end < i_end {
        add_fade_range(flat_end..i_end, audio, bass, weights);
    }
}

fn normalize_and_residual(
    mix: &[f32],
    audio: &mut [Vec<f32>; 3],
    bass: &mut [f32],
    weights: &[f32],
) -> Result<f32> {
    let total = weights.len();
    let mut residual = 0f64;
    let [a0, a1, a2] = audio;
    for i in 0..total {
        let w = weights[i];
        if w <= 0. {
            return Err(Error::Model("Uncovered stem sample".into()));
        }
        let inv = 1.0 / w;
        let at = i * 2;
        let b0 = bass[at] * inv;
        let b1 = bass[at + 1] * inv;
        bass[at] = b0;
        bass[at + 1] = b1;
        let s00 = a0[at] * inv;
        let s01 = a0[at + 1] * inv;
        let s10 = a1[at] * inv;
        let s11 = a1[at + 1] * inv;
        let s20 = a2[at] * inv;
        let s21 = a2[at + 1] * inv;
        a0[at] = s00;
        a0[at + 1] = s01;
        a1[at] = s10;
        a1[at + 1] = s11;
        a2[at] = s20;
        a2[at + 1] = s21;
        let r0 = (mix[at] - (s00 + s10 + s20)) as f64;
        let r1 = (mix[at + 1] - (s01 + s11 + s21)) as f64;
        residual += r0 * r0 + r1 * r1;
    }
    Ok((residual / mix.len().max(1) as f64).sqrt() as f32)
}

impl Inference {
    pub fn separate(
        &mut self,
        input: &[f32],
        sr: u32,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Stems> {
        if sr == 0 || input.is_empty() || input.len() % 2 != 0 || !spectral::all_finite(input) {
            return Err(Error::Model("Invalid stereo audio for separation".into()));
        }
        check(active)?;
        let mix = crate::resample::convert(input, 2, sr, 44100);
        let total = mix.len() / 2;
        let border = if total > 2 * (FRAMES - STRIDE) {
            FRAMES - STRIDE
        } else {
            0
        };
        let padded = total + border * 2;
        let mut audio: [Vec<f32>; 3] = std::array::from_fn(|_| vec![0.; mix.len()]);
        let mut bass = vec![0.; mix.len()];
        let mut weights = vec![0.; total];

        let starts: Vec<usize> = (0..padded).step_by(STRIDE).collect();
        if let Some(&first_start) = starts.first() {
            check(active)?;
            progress(Progress::Separating(0));
            let first_inputs =
                prepare_chunk_inputs(&mix, first_start, total, border, padded, active)?;
            let mut in_flight = Some(self.separator.submit_inputs(
                first_inputs,
                OUT_NAMES,
                active,
            )?);
            let mut prev_out: Option<(usize, Vec<DynValue>)> = None;

            for idx in 0..starts.len() {
                let next_start = starts.get(idx + 1).copied();

                // Overlap CPU work (synthesize previous chunk + analyze next chunk)
                // with the in-flight GPU evaluation of chunk `idx`.
                let mut cpu_step = || -> Result<Option<Vec<(String, Tensor<f32>)>>> {
                    if let Some((prev_start, prev_vals)) = prev_out.take() {
                        let stems_pcm = synthesize_four_stems(&prev_vals, active)?;
                        overlap_add_stems(
                            &stems_pcm,
                            prev_start,
                            total,
                            border,
                            padded,
                            &mut audio,
                            &mut bass,
                            &mut weights,
                        );
                    }
                    if let Some(ns) = next_start {
                        Ok(Some(prepare_chunk_inputs(
                            &mix, ns, total, border, padded, active,
                        )?))
                    } else {
                        Ok(None)
                    }
                };

                let next_inputs = match cpu_step() {
                    Ok(v) => v,
                    Err(err) => {
                        if let Some(pending) = in_flight.take() {
                            pending.cancel();
                            let _ = self.separator.finish_run(pending, &|| true);
                        }
                        return Err(err);
                    }
                };

                let pending = in_flight.take().expect("in-flight chunk");
                let cur_vals = self.separator.finish_run(pending, active)?;

                if let Some(inputs) = next_inputs {
                    let ns = next_start.expect("next_start present");
                    progress(Progress::Separating((100 * ns / padded.max(1)) as u8));
                    in_flight = Some(self.separator.submit_inputs(inputs, OUT_NAMES, active)?);
                    prev_out = Some((starts[idx], cur_vals));
                } else {
                    let stems_pcm = synthesize_four_stems(&cur_vals, active)?;
                    overlap_add_stems(
                        &stems_pcm,
                        starts[idx],
                        total,
                        border,
                        padded,
                        &mut audio,
                        &mut bass,
                        &mut weights,
                    );
                }
            }
        }

        let residual_rms = normalize_and_residual(&mix, &mut audio, &mut bass, &weights)?;
        progress(Progress::Separating(100));
        Ok(Stems {
            audio,
            bass,
            residual_rms,
        })
    }
}

fn window(i: usize, first: bool, last: bool) -> f32 {
    if !first && i < FADE {
        i as f32 / (FADE - 1) as f32
    } else if !last && i >= FRAMES - FADE {
        (FRAMES - 1 - i) as f32 / (FADE - 1) as f32
    } else {
        1.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunk_overlap_has_no_uncovered_source_samples() {
        for total in [1, 100, FRAMES / 2, FRAMES, FRAMES + 17, FRAMES * 3] {
            let border = if total > 2 * (FRAMES - STRIDE) {
                FRAMES - STRIDE
            } else {
                0
            };
            let padded = total + border * 2;
            let mut weights = vec![0.; total];
            for start in (0..padded).step_by(STRIDE) {
                for i in 0..FRAMES.min(padded - start) {
                    let at = start + i;
                    if at >= border && at < border + total {
                        weights[at - border] += window(i, start == 0, start + STRIDE >= padded);
                    }
                }
            }
            assert!(weights.iter().all(|w| w.is_finite() && *w > 0.), "{total}");
        }
    }
}
