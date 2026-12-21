//! The DeFormer-M waveform boundary is stereo, orthonormal, rectangular,
//! with a centered FFT. The overlap-add between network windows lives in
//! separation.rs. Evidence uses a distinct, shorter Hann transform.
use crate::{check, Error, Result};
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::sync::Arc;

pub(super) const FRAMES: usize = 4 * 44100;
const FFT: usize = 4096;
const HALF: usize = FFT / 2;
const HOP: usize = 1024;
const BINS: usize = HALF + 1;
const STEPS: usize = 174;
const PADDED: usize = (STEPS - 1) * HOP;
const SCALE: f32 = 1. / 64.;
pub(super) const SPECTRUM: usize = BINS * STEPS * 4;

pub(crate) fn all_finite(data: &[f32]) -> bool {
    data.iter().all(|s| s.is_finite())
}

pub(super) struct Framer {
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex32>,
    work: Vec<Complex32>,
    synth_bufs: Vec<(Vec<Complex32>, Vec<Complex32>)>,
    normalization: Vec<f32>,
}

impl Framer {
    pub(super) fn new() -> Self {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        let work = vec![Complex32::default(); FFT];
        let scratch = vec![Complex32::default(); scratch_len];
        let synth_bufs = (0..6)
            .map(|_| {
                (
                    vec![Complex32::default(); FFT],
                    vec![Complex32::default(); scratch_len],
                )
            })
            .collect();
        let mut normalization = vec![0.; FRAMES];
        for j in 0..STEPS {
            for weight in
                &mut normalization[(j * HOP).saturating_sub(HALF)..(j * HOP + HALF).min(FRAMES)]
            {
                *weight += 1.;
            }
        }
        for w in &mut normalization {
            *w = SCALE / *w;
        }
        Self {
            forward,
            inverse,
            scratch,
            work,
            synth_bufs,
            normalization,
        }
    }

    pub(super) fn analyze(
        &mut self,
        audio: &[f32],
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        if audio.len() > FRAMES * 2 || !audio.len().is_multiple_of(2) {
            return Err(Error::Model("Invalid stereo window".into()));
        }
        let mut spec = vec![0.; SPECTRUM];
        let half_scale = 0.5 * SCALE;
        let frames = audio.len() / 2;
        for j in 0..STEPS {
            check(active)?;
            // Pack both real stereo channels into one complex FFT: z[n] = L[n] + i*R[n].
            for (i, z) in self.work.iter_mut().enumerate() {
                // Pad short audio and the 752-sample tail with zeros before
                // reflect-padding the FFT on both sides (excluding endpoints).
                let mut frame = (j * HOP + i).abs_diff(HALF);
                if frame >= PADDED {
                    frame = 2 * PADDED - 2 - frame;
                }
                if frame < frames {
                    *z = Complex32::new(audio[frame * 2], audio[frame * 2 + 1]);
                } else {
                    *z = Complex32::default();
                }
            }
            self.forward
                .process_with_scratch(&mut self.work, &mut self.scratch);

            // DC (k = 0) and Nyquist (k = HALF) bins are purely real for both channels.
            let z0 = self.work[0];
            let pos0 = j * 4;
            spec[pos0] = z0.re * SCALE;
            spec[pos0 + 1] = 0.0;
            spec[pos0 + 2] = z0.im * SCALE;
            spec[pos0 + 3] = 0.0;

            let zh = self.work[HALF];
            let posh = (HALF * STEPS + j) * 4;
            spec[posh] = zh.re * SCALE;
            spec[posh + 1] = 0.0;
            spec[posh + 2] = zh.im * SCALE;
            spec[posh + 3] = 0.0;

            // Unpack Hermitian-symmetric L and R spectra from Z[k] and Z[N - k]:
            // L[k] = 0.5 * (Z[k] + conj(Z[N-k])), R[k] = -0.5i * (Z[k] - conj(Z[N-k])).
            for k in 1..HALF {
                let a = self.work[k];
                let b = self.work[FFT - k];
                let pos = (k * STEPS + j) * 4;
                spec[pos] = (a.re + b.re) * half_scale;
                spec[pos + 1] = (a.im - b.im) * half_scale;
                spec[pos + 2] = (a.im + b.im) * half_scale;
                spec[pos + 3] = (b.re - a.re) * half_scale;
            }
        }
        Ok(spec)
    }

    fn synthesize_with_bufs(
        inverse: &dyn Fft<f32>,
        normalization: &[f32],
        spec: &[f32],
        work: &mut [Complex32],
        scratch: &mut [Complex32],
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        if spec.len() != SPECTRUM || !all_finite(spec) {
            return Err(Error::Model("Invalid DeFormer-M spectrum".into()));
        }
        let mut audio = vec![0.; FRAMES * 2];
        for j in 0..STEPS {
            check(active)?;
            let begin = (j * HOP).saturating_sub(HALF);
            let end = (j * HOP + HALF).min(FRAMES);

            // Pack Hermitian-symmetric L and R spectra into one complex IFFT:
            // Z[k] = L[k] + i*R[k], Z[N-k] = conj(L[k]) + i*conj(R[k]).
            let pos0 = j * 4;
            work[0] = Complex32::new(spec[pos0], spec[pos0 + 2]);
            let posh = (HALF * STEPS + j) * 4;
            work[HALF] = Complex32::new(spec[posh], spec[posh + 2]);
            for k in 1..HALF {
                let pos = (k * STEPS + j) * 4;
                let lr = spec[pos];
                let li = spec[pos + 1];
                let rr = spec[pos + 2];
                let ri = spec[pos + 3];
                work[k] = Complex32::new(lr - ri, li + rr);
                work[FFT - k] = Complex32::new(lr + ri, rr - li);
            }
            inverse.process_with_scratch(work, scratch);
            let offset = HALF as isize - (j * HOP) as isize;
            for i in begin..end {
                let z = work[(i as isize + offset) as usize];
                audio[i * 2] += z.re;
                audio[i * 2 + 1] += z.im;
            }
        }
        for (sample, &scale) in audio.as_chunks_mut::<2>().0.iter_mut().zip(normalization) {
            sample[0] *= scale;
            sample[1] *= scale;
        }
        Ok(audio)
    }

    #[cfg(test)]
    pub(super) fn synthesize(
        &mut self,
        spec: &[f32],
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        Self::synthesize_with_bufs(
            self.inverse.as_ref(),
            &self.normalization,
            spec,
            &mut self.work,
            &mut self.scratch,
            active,
        )
    }

    /// Synthesize all six stems of a window in parallel using preallocated buffers.
    pub(super) fn synthesize_six(&mut self, spectra: &[[f32; SPECTRUM]]) -> Result<Vec<Vec<f32>>> {
        let inverse = self.inverse.as_ref();
        let normalization = self.normalization.as_slice();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(spectra.len());
            for (spec, (work, scratch)) in spectra.iter().zip(self.synth_bufs.iter_mut()) {
                handles.push(scope.spawn(move || {
                    Self::synthesize_with_bufs(inverse, normalization, spec, work, scratch, &|| {
                        true
                    })
                }));
            }
            let mut waves = Vec::with_capacity(handles.len());
            for handle in handles {
                waves.push(
                    handle
                        .join()
                        .map_err(|_| Error::Model("Spectral synthesis worker panicked".into()))??,
                );
            }
            Ok(waves)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn orthonormal_rectangular_centered_stft_has_exact_layout_and_reflection() {
        let mut f = Framer::new();
        let mut input = vec![0.; FRAMES * 2];
        input[0] = 0.5;
        input[2] = 0.25;
        input[3] = 0.75;
        input[FRAMES * 2 - 1] = -0.8;
        let bins = f.analyze(&input, &|| true).unwrap();
        // At frame zero, sample one appears twice due to reflect padding.
        assert_eq!(bins[0], SCALE);
        assert_eq!(bins[2], SCALE * 1.5);
        assert_eq!(bins[(BINS - 1) * STEPS * 4], 0.);
        assert_eq!(bins[(BINS - 1) * STEPS * 4 + 2], -1.5 * SCALE);
        let y = f.synthesize(&bins, &|| true).unwrap();
        assert!(y.iter().zip(input).all(|(a, b)| (a - b).abs() < 1e-6));
    }
    #[test]
    fn stereo_roundtrip_preserves_gain_phase_and_both_ends() {
        let mut f = Framer::new();
        let speech: Vec<_> = (0..FRAMES * 2)
            .map(|i| (i as f32 * 0.123).sin() * 0.65)
            .collect();
        let x = f.analyze(&speech, &|| true).unwrap();
        let y = f.synthesize(&x, &|| true).unwrap();
        let peak = y
            .iter()
            .zip(speech)
            .map(|(x, y)| (x - y).abs())
            .fold(0., f32::max);
        assert!(peak < 1e-6, "{peak}");
        assert!(matches!(f.analyze(&[], &|| false), Err(Error::Cancelled)));
        for n in [0, 3, 109, FRAMES * 2 - 1] {
            let mut data = y.clone();
            data[n] = f32::NAN;
            assert!(!all_finite(&data));
        }
    }
}
