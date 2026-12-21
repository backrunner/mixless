#[cfg(stems_ort)]
use crate::{models, Stems};
#[cfg(stems_ort)]
use mixless_protocol::{StemAnalysis, StemFrame, StemKind, StemNote};

pub const VERSION: u32 = 2;

#[cfg(stems_ort)]
#[inline]
fn sum_sq_f64(samples: &[f32]) -> f64 {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let mut chunks = samples.chunks_exact(4);
        // SAFETY: NEON is always available on aarch64 and `chunk` has 4 valid f32s.
        let mut sum = unsafe {
            let mut acc0 = vdupq_n_f64(0.0);
            let mut acc1 = vdupq_n_f64(0.0);
            for chunk in &mut chunks {
                let v = vld1q_f32(chunk.as_ptr());
                let lo = vcvt_f64_f32(vget_low_f32(v));
                let hi = vcvt_high_f64_f32(v);
                acc0 = vfmaq_f64(acc0, lo, lo);
                acc1 = vfmaq_f64(acc1, hi, hi);
            }
            let total = vaddq_f64(acc0, acc1);
            vgetq_lane_f64(total, 0) + vgetq_lane_f64(total, 1)
        };
        for &v in chunks.remainder() {
            sum += (v as f64) * (v as f64);
        }
        sum
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        samples.iter().map(|v| (*v as f64).powi(2)).sum::<f64>()
    }
}

#[cfg(stems_ort)]
struct StemSeries {
    rms: Vec<f32>,
    onset: Vec<f32>,
    band_db: Vec<[f32; 3]>,
    drum_low_onset: Vec<f32>,
}

#[cfg(stems_ort)]
fn extract_stem_series(audio: &[f32], n: usize, step: usize, is_drums: bool) -> StemSeries {
    let count = n.div_ceil(step);
    let mut rms = Vec::with_capacity(count);
    let mut onset = Vec::with_capacity(count);
    let mut band_db = Vec::with_capacity(count);
    let mut drum_low_onset = if is_drums {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut previous = 0f32;
    let mut previous_low = 0f32;
    for start in (0..n).step_by(step) {
        let end = (start + step).min(n);
        let samples = &audio[start * 2..end * 2];
        let r = (sum_sq_f64(samples) / samples.len() as f64).sqrt() as f32;
        let o = ((r - previous) / r.max(0.001)).clamp(0., 1.);
        previous = r;
        let power = crate::spectral::stereo_frame_band_power(samples);
        rms.push(r);
        onset.push(o);
        band_db.push(power.map(|p| 10. * p.max(1e-12).log10()));
        if is_drums {
            let low = power[0].sqrt();
            drum_low_onset.push(((low - previous_low) / low.max(0.001)).clamp(0., 1.));
            previous_low = low;
        }
    }
    StemSeries {
        rms,
        onset,
        band_db,
        drum_low_onset,
    }
}

#[cfg(stems_ort)]
pub fn extract(stems: &Stems, mut notes: Vec<StemNote>) -> StemAnalysis {
    const STEP: usize = 2205;
    let n = stems.audio[0].len() / 2;
    let count = n.div_ceil(STEP);

    let has_bass = stems.bass.len() == stems.audio[0].len() && !stems.bass.is_empty();
    let ([s0, s1, s2], s3) = if count >= 32 {
        std::thread::scope(|scope| {
            let h0 = scope.spawn(|| extract_stem_series(&stems.audio[0], n, STEP, false));
            let h1 = scope.spawn(|| extract_stem_series(&stems.audio[1], n, STEP, true));
            let h3 =
                has_bass.then(|| scope.spawn(|| extract_stem_series(&stems.bass, n, STEP, false)));
            let s2 = extract_stem_series(&stems.audio[2], n, STEP, false);
            (
                [
                    h0.join().expect("vocals evidence thread"),
                    h1.join().expect("drums evidence thread"),
                    s2,
                ],
                h3.map(|h| h.join().expect("bass evidence thread")),
            )
        })
    } else {
        (
            [
                extract_stem_series(&stems.audio[0], n, STEP, false),
                extract_stem_series(&stems.audio[1], n, STEP, true),
                extract_stem_series(&stems.audio[2], n, STEP, false),
            ],
            has_bass.then(|| extract_stem_series(&stems.bass, n, STEP, false)),
        )
    };

    let mut frames = Vec::with_capacity(count);
    for (idx, start) in (0..n).step_by(STEP).enumerate() {
        let end = (start + STEP).min(n);
        let rms = [s0.rms[idx], s1.rms[idx], s2.rms[idx]];
        // Both audibility and relative voice energy gate separation leakage.
        let v = rms[0];
        let rest = rms[1] + rms[2];
        let vocal_activity = ((20. * v.max(1e-8).log10() + 55.) / 25.).clamp(0., 1.)
            * (v / (rest * 0.25 + 0.004)).clamp(0., 1.);
        frames.push(StemFrame {
            power: None,
            start_sec: start as f32 / 44100.,
            end_sec: end as f32 / 44100.,
            rms,
            band_db: [s0.band_db[idx], s1.band_db[idx], s2.band_db[idx]],
            onset: [s0.onset[idx], s1.onset[idx], s2.onset[idx]],
            drum_low_onset: s1.drum_low_onset[idx],
            vocal_activity,
            note_chroma: [0.; 12],
            bass_rms: s3.as_ref().map(|b| b.rms[idx]),
            bass_band_db: s3.as_ref().map(|b| b.band_db[idx]),
        });
    }

    notes.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    for note in &notes {
        let stem = note.stem.index().min(2);
        if note.stem == StemKind::Drums {
            continue;
        }
        let first = frames.partition_point(|f| f.end_sec <= note.start_sec);
        for frame in frames[first..]
            .iter_mut()
            .take_while(|f| f.start_sec < note.end_sec)
        {
            let weight = note.confidence * (frame.rms[stem] * 10.).clamp(0., 1.);
            frame.note_chroma[note.midi as usize % 12] += weight;
        }
    }
    for frame in &mut frames {
        let norm = frame.note_chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 1e-6 {
            frame.note_chroma.iter_mut().for_each(|v| *v /= norm);
        }
    }
    StemAnalysis {
        version: VERSION,
        separator_sha256: models::SEPARATOR_HASH.into(),
        notes_sha256: models::NOTES_HASH.into(),
        duration_sec: n as f32 / 44100.,
        residual_rms: stems.residual_rms,
        frames,
        notes,
    }
}
