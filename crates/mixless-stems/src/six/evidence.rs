//! Aligned 50 ms evidence for the mixer and the grouping used by musical
//! phrase detection. Power is averaged over both channels, never a mono fold.
pub const VERSION: u32 = mixless_protocol::StemAnalysis::SIX_VERSION;

#[cfg(stems_ort)]
pub(crate) use extraction::{extract, should_transcribe};

#[cfg(stems_ort)]
mod extraction {
    use crate::{models, six::Stems, StemModel};
    use mixless_protocol::{StemAnalysis, StemFrame, StemKind, StemNote, StemPower};
    #[cfg(not(target_os = "macos"))]
    use rustfft::{num_complex::Complex32, Fft, FftPlanner};
    #[cfg(not(target_os = "macos"))]
    use std::sync::Arc;

    const STEP: usize = 2205;
    const FFT: usize = 2048;
    const BINS: [usize; 4] = [1, 10, 186, 1024];
    const BED: [f32; 6] = [0., 0., 1., 1., 1., 1.];

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / x.len() as f64).sqrt() as f32
    }

    /// Skip an entire instrument only when none of its 50 ms frames clears
    /// the planner's tonal RMS floor. A single exposed part keeps the whole
    /// transcription, including pickups and decays. Keep the more sensitive
    /// voice check for phrase protection.
    pub(crate) fn should_transcribe(kind: StemKind, stereo: &[f32]) -> bool {
        match kind {
            StemKind::Vocals => stereo.iter().any(|v| v.abs() > 1e-5),
            StemKind::Bass | StemKind::Instruments | StemKind::Keys => {
                stereo.chunks(2 * STEP).any(|x| rms(x) > 1e-4)
            }
            StemKind::Drums | StemKind::Sfx => false,
        }
    }

    struct Analyzer {
        #[cfg(not(target_os = "macos"))]
        fft: Arc<dyn Fft<f32>>,
        #[cfg(not(target_os = "macos"))]
        work: Vec<Complex32>,
        window: Vec<f32>,
        re: [Vec<f32>; 6],
        im: [Vec<f32>; 6],
    }

    impl Analyzer {
        fn new() -> Self {
            #[cfg(not(target_os = "macos"))]
            let (fft, work) = {
                let f = FftPlanner::new().plan_fft_forward(FFT);
                let w = vec![Complex32::default(); f.get_inplace_scratch_len()];
                (f, w)
            };
            let window = (0..FFT)
                .map(|i| {
                    (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos()) / FFT as f32
                })
                .collect();
            let re = std::array::from_fn(|_| vec![0.0; FFT]);
            let im = std::array::from_fn(|_| vec![0.0; FFT]);
            Self {
                #[cfg(not(target_os = "macos"))]
                fft,
                #[cfg(not(target_os = "macos"))]
                work,
                window,
                re,
                im,
            }
        }

        fn measure(&mut self, pcm: [&[f32]; 6]) -> StemPower {
            let mut p = StemPower::default();
            #[cfg(target_os = "macos")]
            let setup = super::super::spectral::vdsp::setup_2048();

            for (lane, x) in pcm.into_iter().enumerate() {
                p.rms[lane] = rms(x);
                // Treat stereo as one complex signal. Summing each positive and
                // negative bin pair cancels LR cross-terms even in antiphase.
                let re = &mut self.re[lane];
                let im = &mut self.im[lane];
                let pairs = x.as_chunks::<2>().0;
                let n = pairs.len().min(FFT);
                for i in 0..n {
                    let w = self.window[i];
                    re[i] = pairs[i][0] * w;
                    im[i] = pairs[i][1] * w;
                }
                if n < FFT {
                    re[n..].fill(0.0);
                    im[n..].fill(0.0);
                }
                #[cfg(target_os = "macos")]
                {
                    let mut split = super::super::spectral::vdsp::DspSplitComplex {
                        realp: re.as_mut_ptr(),
                        imagp: im.as_mut_ptr(),
                    };
                    // SAFETY: `setup` is valid for log2(2048)=11 and `re`/`im` have 2048 f32s.
                    unsafe {
                        super::super::spectral::vdsp::vDSP_fft_zip(
                            setup,
                            &mut split,
                            1,
                            11,
                            super::super::spectral::vdsp::FFT_FORWARD,
                        );
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let mut z: Vec<Complex32> = re
                        .iter()
                        .zip(im.iter())
                        .map(|(&r, &i)| Complex32::new(r, i))
                        .collect();
                    self.fft.process_with_scratch(&mut z, &mut self.work);
                    for (idx, c) in z.into_iter().enumerate() {
                        re[idx] = c.re;
                        im[idx] = c.im;
                    }
                }
            }
            // Register-tiled single pass over frequency bins per band: loads the 6 complex
            // stem values once into registers and accumulates all 21 upper-triangular Gram
            // entries in the exact same bin summation order as before.
            for (band, m) in p.bands.iter_mut().enumerate() {
                let lo = BINS[band];
                let hi = BINS[band + 1];
                let mut sums = [0.0f64; 21];
                for range in [lo..hi, (FFT + 1 - hi)..(FFT + 1 - lo)] {
                    for bin in range {
                        let r0 = f64::from(self.re[0][bin]);
                        let i0 = f64::from(self.im[0][bin]);
                        let r1 = f64::from(self.re[1][bin]);
                        let i1 = f64::from(self.im[1][bin]);
                        let r2 = f64::from(self.re[2][bin]);
                        let i2 = f64::from(self.im[2][bin]);
                        let r3 = f64::from(self.re[3][bin]);
                        let i3 = f64::from(self.im[3][bin]);
                        let r4 = f64::from(self.re[4][bin]);
                        let i4 = f64::from(self.im[4][bin]);
                        let r5 = f64::from(self.re[5][bin]);
                        let i5 = f64::from(self.im[5][bin]);
                        sums[0] += r0 * r0 + i0 * i0;
                        sums[1] += r1 * r1 + i1 * i1;
                        sums[2] += r2 * r2 + i2 * i2;
                        sums[3] += r3 * r3 + i3 * i3;
                        sums[4] += r4 * r4 + i4 * i4;
                        sums[5] += r5 * r5 + i5 * i5;
                        sums[6] += r0 * r1 + i0 * i1;
                        sums[7] += r0 * r2 + i0 * i2;
                        sums[8] += r0 * r3 + i0 * i3;
                        sums[9] += r0 * r4 + i0 * i4;
                        sums[10] += r0 * r5 + i0 * i5;
                        sums[11] += r1 * r2 + i1 * i2;
                        sums[12] += r1 * r3 + i1 * i3;
                        sums[13] += r1 * r4 + i1 * i4;
                        sums[14] += r1 * r5 + i1 * i5;
                        sums[15] += r2 * r3 + i2 * i3;
                        sums[16] += r2 * r4 + i2 * i4;
                        sums[17] += r2 * r5 + i2 * i5;
                        sums[18] += r3 * r4 + i3 * i4;
                        sums[19] += r3 * r5 + i3 * i5;
                        sums[20] += r4 * r5 + i4 * i5;
                    }
                }
                for (dst, &s) in m.iter_mut().zip(&sums) {
                    *dst = (0.25 * s) as f32;
                }
            }
            p
        }

        fn frame_stateless(&mut self, stems: &Stems, start: usize, end: usize) -> StemFrame {
            let pcm = std::array::from_fn(|i| &stems.audio[i][start * 2..end * 2]);
            let power = Box::new(self.measure(pcm));
            let bed = (0..pcm[0].len())
                .map(|j| f64::from(pcm[2][j] + pcm[3][j] + pcm[4][j] + pcm[5][j]).powi(2))
                .sum::<f64>();
            let rms = [
                power.rms[0],
                power.rms[1],
                (bed / pcm[0].len() as f64).sqrt() as f32,
            ];
            let v = rms[0];
            let vocal_activity = ((20. * v.max(1e-8).log10() + 55.) / 25.).clamp(0., 1.)
                * (v / ((rms[1] + rms[2]) * 0.25 + 0.004)).clamp(0., 1.);
            let db = |p: f32| 10. * p.max(1e-12).log10();
            let lane = |i: usize| std::array::from_fn(|b| db(power.bands[b][i]));
            StemFrame {
                start_sec: start as f32 / 44100.,
                end_sec: end as f32 / 44100.,
                rms,
                onset: [0.; 3],
                drum_low_onset: 0.,
                vocal_activity,
                band_db: [
                    lane(0),
                    lane(1),
                    std::array::from_fn(|b| db(power.projected(b, BED))),
                ],
                note_chroma: [0.; 12],
                bass_rms: Some(power.rms[3]),
                bass_band_db: Some(lane(3)),
                power: Some(power),
            }
        }
    }

    pub(crate) fn extract(
        model: StemModel,
        stems: &Stems,
        mut notes: Vec<StemNote>,
    ) -> StemAnalysis {
        let n = stems.audio[0].len() / 2;
        let starts: Vec<usize> = (0..n).step_by(STEP).collect();
        let mut frames: Vec<StemFrame> = if starts.len() >= 64 {
            let workers = std::thread::available_parallelism()
                .map_or(2, |p| p.get().clamp(1, 4))
                .min(starts.len());
            let chunk_len = starts.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let handles: Vec<_> = starts
                    .chunks(chunk_len)
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut analyzer = Analyzer::new();
                            chunk
                                .iter()
                                .map(|&start| {
                                    analyzer.frame_stateless(stems, start, (start + STEP).min(n))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut all = Vec::with_capacity(starts.len());
                for h in handles {
                    all.extend(h.join().expect("evidence worker panicked"));
                }
                all
            })
        } else {
            let mut analyzer = Analyzer::new();
            starts
                .into_iter()
                .map(|start| analyzer.frame_stateless(stems, start, (start + STEP).min(n)))
                .collect()
        };
        let rise = |v: f32, old: f32| ((v - old) / v.max(0.001)).clamp(0., 1.);
        let mut previous = [0.0f32; 3];
        let mut previous_kick = 0.0f32;
        for frame in &mut frames {
            frame.onset = std::array::from_fn(|i| rise(frame.rms[i], previous[i]));
            previous = frame.rms;
            let kick = frame.power.as_ref().unwrap().bands[0][1].sqrt();
            frame.drum_low_onset = rise(kick, previous_kick);
            previous_kick = kick;
        }
        notes.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
        for note in &notes {
            if note.stem == StemKind::Drums {
                continue;
            }
            let first = frames.partition_point(|f| f.end_sec <= note.start_sec);
            for frame in frames[first..]
                .iter_mut()
                .take_while(|f| f.start_sec < note.end_sec)
            {
                let rms = frame.power.as_ref().unwrap().rms[note.stem.index()];
                frame.note_chroma[note.midi as usize % 12] +=
                    note.confidence * (rms * 10.).clamp(0., 1.);
            }
        }
        for frame in &mut frames {
            let norm = frame.note_chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm > 1e-6 {
                frame.note_chroma.iter_mut().for_each(|v| *v /= norm);
            }
        }
        StemAnalysis {
            version: super::VERSION,
            separator_sha256: model.artifact().sha256.into(),
            notes_sha256: models::NOTES_HASH.into(),
            duration_sec: n as f32 / 44100.,
            residual_rms: stems.residual_rms,
            frames,
            notes,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn missing_instruments_receive_no_notes_but_quiet_entrances_survive() {
            let mut stereo = vec![4e-5; 2 * STEP * 3];
            stereo[0] = 0.001;
            for kind in [StemKind::Keys, StemKind::Instruments, StemKind::Bass] {
                assert!(!should_transcribe(kind, &[]));
                assert!(!should_transcribe(kind, &stereo));
            }
            assert!(should_transcribe(StemKind::Vocals, &stereo));
            assert!(!should_transcribe(StemKind::Vocals, &[0.; 32]));
            for _ in 0..STEP / 2 {
                stereo.extend([0.0002, -0.0002]);
            }
            // Preserve stereo energy and the last partial measurement window.
            assert!(should_transcribe(StemKind::Keys, &stereo));
            assert!(!should_transcribe(StemKind::Drums, &stereo));
            assert!(!should_transcribe(StemKind::Sfx, &stereo));
        }

        #[test]
        fn arbitrary_faders_match_the_render_including_stereo_cancellation() {
            let sources: [Vec<_>; 6] = std::array::from_fn(|i| {
                (0..STEP)
                    .flat_map(|t| {
                        let x = (t as f32 * (0.009 + 0.3 * i as f32)).sin() * 0.1;
                        [x, if i % 2 == 0 { -x } else { x * 0.3 }]
                    })
                    .collect()
            });
            let mut analyzer = Analyzer::new();
            let p = analyzer.measure(sources.each_ref().map(Vec::as_slice));
            assert!(p.bands[0][0] > 1.0e-5);
            for g in [[1.; 6], [0., 0.5, 1., 0.3, 0.7, 0.2], [0.; 6]] {
                let direct: Vec<_> = (0..STEP * 2)
                    .map(|j| sources.iter().zip(g).map(|(s, v)| s[j] * v).sum::<f32>())
                    .collect();
                let reference = analyzer.measure([&direct; 6]);
                for (b, band) in reference.bands.iter().enumerate() {
                    assert!((p.projected(b, g) - band[0]).abs() < 1.0e-8);
                }
            }
        }
    }
}
