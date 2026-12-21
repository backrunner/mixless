//! Aligned 50 ms evidence for the mixer and the grouping used by musical
//! phrase detection. Power is averaged over both channels, never a mono fold.
pub const VERSION: u32 = mixless_protocol::StemAnalysis::SIX_VERSION;

#[cfg(stems_ort)]
pub(crate) use extraction::{extract, should_transcribe};

#[cfg(stems_ort)]
mod extraction {
    use crate::{models, six::Stems, StemModel};
    use mixless_protocol::{StemAnalysis, StemFrame, StemKind, StemNote, StemPower};
    use rustfft::{num_complex::Complex32, Fft, FftPlanner};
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
        fft: Arc<dyn Fft<f32>>,
        window: Vec<f32>,
        data: [Vec<Complex32>; 6],
        work: Vec<Complex32>,
        previous: [f32; 3],
        previous_kick: f32,
    }

    impl Analyzer {
        fn new() -> Self {
            let fft = FftPlanner::new().plan_fft_forward(FFT);
            let window = (0..FFT)
                .map(|i| {
                    (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos()) / FFT as f32
                })
                .collect();
            let data = std::array::from_fn(|_| vec![Complex32::default(); FFT]);
            let work = vec![Complex32::default(); fft.get_inplace_scratch_len()];
            Self {
                fft,
                window,
                data,
                work,
                previous: [0.; 3],
                previous_kick: 0.,
            }
        }

        fn measure(&mut self, pcm: [&[f32]; 6]) -> StemPower {
            let mut p = StemPower::default();
            for (lane, x) in pcm.into_iter().enumerate() {
                let z = &mut self.data[lane];
                p.rms[lane] = rms(x);
                // Treat stereo as one complex signal. Summing each positive and
                // negative bin pair cancels LR cross-terms even in antiphase.
                z.fill(Complex32::default());
                for ((v, w), s) in z.iter_mut().zip(&self.window).zip(x.as_chunks::<2>().0) {
                    *v = Complex32::new(s[0] * w, s[1] * w);
                }
                self.fft.process_with_scratch(z, &mut self.work);
            }
            for (band, m) in p.bands.iter_mut().enumerate() {
                let mut next = 6;
                let lo = BINS[band];
                let hi = BINS[band + 1];
                for i in 0..6 {
                    for j in i..6 {
                        let a = &self.data[i];
                        let b = &self.data[j];
                        let mut sum = 0f64;
                        for bin in (lo..hi).chain(FFT + 1 - hi..FFT + 1 - lo) {
                            sum += f64::from(a[bin].re * b[bin].re + a[bin].im * b[bin].im);
                        }
                        let index = if i == j {
                            i
                        } else {
                            next += 1;
                            next - 1
                        };
                        m[index] = (0.25 * sum) as f32;
                    }
                }
            }
            p
        }

        fn frame(&mut self, stems: &Stems, start: usize, end: usize) -> StemFrame {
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
            let rise = |v: f32, old: f32| ((v - old) / v.max(0.001)).clamp(0., 1.);
            let onset = std::array::from_fn(|i| rise(rms[i], self.previous[i]));
            self.previous = rms;
            let kick = power.bands[0][1].sqrt();
            let drum_low_onset = rise(kick, self.previous_kick);
            self.previous_kick = kick;
            let v = rms[0];
            let vocal_activity = ((20. * v.max(1e-8).log10() + 55.) / 25.).clamp(0., 1.)
                * (v / ((rms[1] + rms[2]) * 0.25 + 0.004)).clamp(0., 1.);
            let db = |p: f32| 10. * p.max(1e-12).log10();
            let lane = |i: usize| std::array::from_fn(|b| db(power.bands[b][i]));
            StemFrame {
                start_sec: start as f32 / 44100.,
                end_sec: end as f32 / 44100.,
                rms,
                onset,
                drum_low_onset,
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
        let mut analyzer = Analyzer::new();
        let mut frames: Vec<_> = (0..n)
            .step_by(STEP)
            .map(|start| analyzer.frame(stems, start, (start + STEP).min(n)))
            .collect();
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
