//! Offline gated BS.1770 loudness. A constant source trim preserves dynamics;
//! it never rides a quiet intro or rewrites the user's audio file.
use ebur128::{EbuR128, Mode};

pub const TARGET_LUFS: f64 = -18.;
const PEAK_CEILING_DB: f64 = -1.;

#[derive(Debug, Clone, Copy)]
pub struct Loudness {
    pub integrated_lufs: Option<f32>,
    pub true_peak_db: Option<f32>,
    pub gain_db: f32,
    pub gain: f32,
}

impl Default for Loudness {
    fn default() -> Self {
        Self {
            integrated_lufs: None,
            true_peak_db: None,
            gain_db: 0.,
            gain: 1.,
        }
    }
}

impl Loudness {
    /// Reconstruct deterministic gain from cached BS.1770 readings without rescanning PCM.
    pub fn from_cached(integrated_lufs: Option<f32>, true_peak_db: Option<f32>) -> Self {
        let integrated = integrated_lufs
            .map(f64::from)
            .filter(|v| v.is_finite())
            .unwrap_or(f64::NAN);
        let peak_db = true_peak_db
            .map(f64::from)
            .filter(|v| v.is_finite())
            .unwrap_or(f64::NAN);
        Self::from_readings(integrated, peak_db)
    }

    fn from_readings(integrated: f64, peak_db: f64) -> Self {
        // Below the absolute loudness gate and sub-400 ms clips have no usable
        // integrated reading. Never amplify silence/noise to a target.
        let requested = if integrated.is_finite() {
            (TARGET_LUFS - integrated).clamp(-36., 12.)
        } else {
            0.
        };
        let gain_db = if peak_db.is_finite() {
            requested.min(PEAK_CEILING_DB - peak_db)
        } else {
            0.
        } as f32;
        Self {
            integrated_lufs: integrated.is_finite().then_some(integrated as f32),
            true_peak_db: peak_db.is_finite().then_some(peak_db as f32),
            gain_db,
            gain: 10f32.powf(gain_db / 20.),
        }
    }

    pub fn measure(samples: &[f32], sample_rate: u32) -> Self {
        Self::try_measure(samples, sample_rate).unwrap_or_else(|error| {
            tracing::warn!(?error, "Loudness unavailable; retaining source level");
            Self::default()
        })
    }

    fn try_measure(samples: &[f32], sample_rate: u32) -> Result<Self, ebur128::Error> {
        let total_frames = samples.len() / 2;
        // 4x oversampled polyphase FIR true-peak dominates measurement cost (~90%).
        // For multi-second tracks, split true-peak across up to 4 overlapped chunks
        // in parallel with integrated loudness; 64 frames of overlap fully warms the
        // 12-frame FIR history so chunk boundaries remain mathematically identical.
        let min_parallel_frames = (sample_rate as usize).saturating_mul(8).max(65_536);
        if total_frames < min_parallel_frames {
            return Self::try_measure_single(samples, sample_rate);
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2);
        let chunk_frames = total_frames.div_ceil(workers);
        const OVERLAP_FRAMES: usize = 64;

        let (integrated_res, peak_results) = std::thread::scope(|scope| {
            let peak_handles: Vec<_> = (0..workers)
                .filter_map(|idx| {
                    let start = idx * chunk_frames;
                    if start >= total_frames {
                        return None;
                    }
                    let end = ((idx + 1) * chunk_frames).min(total_frames);
                    let warm_start = start.saturating_sub(OVERLAP_FRAMES);
                    let slice = &samples[warm_start * 2..end * 2];
                    Some(scope.spawn(move || -> Result<f64, ebur128::Error> {
                        let mut meter = EbuR128::new(2, sample_rate, Mode::TRUE_PEAK)?;
                        meter.add_frames_f32(slice)?;
                        Ok(meter.true_peak(0)?.max(meter.true_peak(1)?))
                    }))
                })
                .collect();

            let integrated_res = (|| -> Result<f64, ebur128::Error> {
                let mut meter = EbuR128::new(2, sample_rate, Mode::I)?;
                meter.add_frames_f32(samples)?;
                meter.loudness_global()
            })();

            let peaks: Vec<_> = peak_handles
                .into_iter()
                .map(|h| h.join().expect("true peak thread"))
                .collect();
            (integrated_res, peaks)
        });

        let integrated = integrated_res?;
        let mut peak = 0.0f64;
        for res in peak_results {
            peak = peak.max(res?);
        }
        let peak_db = 20. * peak.log10();
        Ok(Self::from_readings(integrated, peak_db))
    }

    fn try_measure_single(samples: &[f32], sample_rate: u32) -> Result<Self, ebur128::Error> {
        let mut meter = EbuR128::new(2, sample_rate, Mode::I | Mode::TRUE_PEAK)?;
        meter.add_frames_f32(samples)?;
        let integrated = meter.loudness_global()?;
        let peak = meter.true_peak(0)?.max(meter.true_peak(1)?);
        let peak_db = 20. * peak.log10();
        Ok(Self::from_readings(integrated, peak_db))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tone(amplitude: f32) -> Vec<f32> {
        (0..96_000)
            .flat_map(|i| {
                let x = amplitude * (std::f32::consts::TAU * 1000. * i as f32 / 48_000.).sin();
                [x, -x] // Anti-phase stereo still has full loudness.
            })
            .collect()
    }
    #[test]
    fn different_masters_reach_the_same_loudness_without_changing_dynamics() {
        for amplitude in [0.08, 0.8] {
            let samples = tone(amplitude);
            let m = Loudness::measure(&samples, 48_000);
            let output: Vec<_> = samples.iter().map(|x| x * m.gain).collect();
            let measured = Loudness::measure(&output, 48_000);
            assert!((measured.integrated_lufs.unwrap() + 18.).abs() < 0.1);
            assert!(measured.true_peak_db.unwrap() <= -0.99);
        }
    }
    #[test]
    fn silence_short_clips_and_large_transients_are_safe() {
        let silence = Loudness::measure(&vec![0.; 96_000], 48_000);
        assert_eq!(silence.gain, 1.);
        let short = Loudness::measure(&vec![0.001; 400], 48_000);
        assert!(short.gain <= 1.);
        let mut transient = tone(0.02);
        transient[48_000] = 1.5;
        let m = Loudness::measure(&transient, 48_000);
        assert!(m.true_peak_db.unwrap() + m.gain_db <= -0.99);
    }

    #[test]
    fn parallel_measurement_and_cached_roundtrip_match_single_pass() {
        // 12 seconds @ 48 kHz exercises the multi-chunk parallel true-peak path.
        let frames = 48_000 * 12;
        let mut samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let l = 0.22 * (std::f32::consts::TAU * 440. * i as f32 / 48_000.).sin();
                let r = 0.18 * (std::f32::consts::TAU * 1760. * i as f32 / 48_000.).cos();
                [l, r]
            })
            .collect();
        // Place sharp inter-sample transients right on 2-, 3-, and 4-way chunk boundaries.
        for boundary in [frames / 4, frames / 3, frames / 2, frames * 3 / 4] {
            samples[boundary * 2] = 0.92;
            samples[boundary * 2 + 2] = -0.91;
        }
        let parallel = Loudness::try_measure(&samples, 48_000).unwrap();
        let single = Loudness::try_measure_single(&samples, 48_000).unwrap();
        assert!((parallel.integrated_lufs.unwrap() - single.integrated_lufs.unwrap()).abs() < 1e-5);
        assert!((parallel.true_peak_db.unwrap() - single.true_peak_db.unwrap()).abs() < 1e-5);
        assert!((parallel.gain_db - single.gain_db).abs() < 1e-5);

        let restored = Loudness::from_cached(parallel.integrated_lufs, parallel.true_peak_db);
        assert_eq!(restored.integrated_lufs, parallel.integrated_lufs);
        assert_eq!(restored.true_peak_db, parallel.true_peak_db);
        assert!((restored.gain_db - parallel.gain_db).abs() < 1e-6);
        assert!((restored.gain - parallel.gain).abs() < 1e-6);
    }
}
