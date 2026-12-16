//! High-resolution pitch-class evidence, separate from transient analysis.
//! Spectral peaks are interpolated in log magnitude; local whitening and
//! per-frame normalization keep a loud bass note or mastered drop from
//! dominating the whole song. Tuning is measured before semitone folding.
use super::{key, Complex, FftPlanner, SR};

const SIZE: usize = 8192;
const STEP: usize = 4096;

pub(super) struct TonalAnalysis {
    pub key: (Option<String>, Option<String>, f32),
    pub frames: Vec<(f32, [f32; 12])>,
}

impl TonalAnalysis {
    pub fn into_frames(self, duration: f32) -> Vec<mixless_protocol::TonalFrame> {
        self.frames
            .into_iter()
            .map(|(time, chroma)| mixless_protocol::TonalFrame {
                start_sec: (time - STEP as f32 / (2. * SR)).max(0.),
                end_sec: (time + STEP as f32 / (2. * SR)).min(duration),
                chroma,
            })
            .collect()
    }
    pub fn chroma(&self, start: f32, end: f32) -> [f32; 12] {
        let mut chroma = [0.; 12];
        let first = self.frames.partition_point(|f| f.0 < start);
        let last = self.frames.partition_point(|f| f.0 < end);
        for (_, frame) in &self.frames[first..last] {
            for i in 0..12 {
                chroma[i] += frame[i] / (last - first) as f32;
            }
        }
        chroma
    }
}

pub(super) fn analyze(mono: &[f32]) -> TonalAnalysis {
    let mut planner = FftPlanner::new();
    let fft = planner.plan_fft_forward(SIZE);
    let window: Vec<_> = (0..SIZE)
        .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / SIZE as f32).cos())
        .collect();
    let mut bins = vec![Complex::new(0., 0.); SIZE];
    let mut scratch = vec![Complex::new(0., 0.); fft.get_inplace_scratch_len()];
    let mut mag0 = vec![0f32; SIZE / 2];
    let mut mag1 = vec![0f32; SIZE / 2];
    let mut mag_prefix = vec![0f64; SIZE / 2 + 1];
    let mut frames = Vec::new();
    let mut tuning = [0f32; 2];
    // Bins 12..16 cover C1 through E1. Require a matching peak within
    // half a semitone on the previous hop, so a passing kick sweep cannot
    // introduce a sub-bass pitch from just one window.
    let mut previous_sub = [f32::NAN; 4];
    let peak_limit = (3500. * SIZE as f32 / SR) as usize;
    let mut extract = |start: usize, magnitudes: &[f32]| {
        let max = magnitudes.iter().copied().fold(0., f32::max);
        let last_sub = std::mem::replace(&mut previous_sub, [f32::NAN; 4]);
        if max < 1e-5 {
            return;
        }
        let mut acc = 0f64;
        mag_prefix[0] = 0.;
        let prefix_hi = (peak_limit + (peak_limit / 8).max(8)).min(magnitudes.len());
        for (i, &m) in magnitudes[..prefix_hi].iter().enumerate() {
            acc += m as f64;
            mag_prefix[i + 1] = acc;
        }
        let mut peaks = Vec::new();
        for k in 12..peak_limit {
            let mag = magnitudes[k];
            if mag < max * 0.008 || mag <= magnitudes[k - 1] || mag <= magnitudes[k + 1] {
                continue;
            }
            let (a, b, c) = (
                magnitudes[k - 1].max(1e-12).ln(),
                mag.ln(),
                magnitudes[k + 1].max(1e-12).ln(),
            );
            let delta = (0.5 * (a - c) / (a - 2. * b + c).min(-1e-8)).clamp(-0.5, 0.5);
            let hz = (k as f32 + delta) * SR / SIZE as f32;
            let note = 69. + 12. * (hz / 440.).log2();
            // Broad local spectral envelope, excluding the peak's main lobe.
            let radius = (k / 8).max(8);
            let lo = k.saturating_sub(radius);
            let hi = (k + radius).min(magnitudes.len());
            let lobe_lo = k.saturating_sub(2).max(lo);
            let lobe_hi = (k + 3).min(hi);
            let envelope = ((mag_prefix[hi] - mag_prefix[lo])
                - (mag_prefix[lobe_hi] - mag_prefix[lobe_lo])) as f32;
            let count = (hi - lo) - (lobe_hi - lobe_lo);
            let prominence = (mag / (envelope / count.max(1) as f32).max(max * 0.003)).min(12.);
            if prominence < 2. {
                continue;
            }
            if k < 16 {
                previous_sub[k - 12] = note;
                if !last_sub.iter().any(|prev| (prev - note).abs() < 0.5) {
                    continue;
                }
            }
            let weight = (mag / max).sqrt() * prominence.sqrt();
            peaks.push((note, weight));
        }
        peaks.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        peaks.truncate(60);
        let sum = peaks.iter().map(|p| p.1).sum::<f32>();
        if sum < 1e-6 {
            return;
        }
        for (note, weight) in &mut peaks {
            *weight /= sum;
            let angle = note.fract() * std::f32::consts::TAU;
            tuning[0] += angle.cos() * *weight;
            tuning[1] += angle.sin() * *weight;
        }
        frames.push(((start + SIZE / 2) as f32 / SR, peaks));
    };
    let limit = mono.len().saturating_sub(SIZE);
    let mut start = 0usize;
    while start < limit {
        let next = start + STEP;
        if next < limit {
            let s0 = &mono[start..start + SIZE];
            let s1 = &mono[next..next + SIZE];
            for n in 0..SIZE {
                let w = window[n];
                bins[n] = Complex::new(s0[n] * w, s1[n] * w);
            }
            fft.process_with_scratch(&mut bins, &mut scratch);
            mag0[0] = bins[0].re.abs();
            mag1[0] = bins[0].im.abs();
            for k in 1..SIZE / 2 {
                let a = bins[k];
                let b = bins[SIZE - k].conj();
                let x_re = 0.5 * (a.re + b.re);
                let x_im = 0.5 * (a.im + b.im);
                let y_re = 0.5 * (a.im - b.im);
                let y_im = 0.5 * (b.re - a.re);
                mag0[k] = (x_re * x_re + x_im * x_im).sqrt();
                mag1[k] = (y_re * y_re + y_im * y_im).sqrt();
            }
            extract(start, &mag0);
            extract(next, &mag1);
            start += STEP * 2;
        } else {
            let s0 = &mono[start..start + SIZE];
            for n in 0..SIZE {
                bins[n] = Complex::new(s0[n] * window[n], 0.);
            }
            fft.process_with_scratch(&mut bins, &mut scratch);
            for (mag, bin) in mag0.iter_mut().zip(&bins) {
                *mag = bin.norm();
            }
            extract(start, &mag0);
            start += STEP;
        }
    }
    // Gate global detuning on resultant magnitude so percussive/atonal tracks
    // do not receive a random phase offset from noise.
    let resultant = tuning[0].hypot(tuning[1]);
    let detuning = if !frames.is_empty() && resultant > frames.len() as f32 * 0.12 {
        tuning[1].atan2(tuning[0]) / std::f32::consts::TAU
    } else {
        0.0
    };
    let mut global = [0.; 12];
    let mut windows = Vec::new();
    let mut local = [0.; 12];
    let mut window_end = 16.;
    let mut chroma_frames = Vec::with_capacity(frames.len());
    for (time, peaks) in &frames {
        // Skipped silent frames must not make a sixteen-second context span
        // unrelated material on the other side of a long pause.
        if *time >= window_end {
            if local.iter().sum::<f32>() > 0. {
                windows.push(key(&local));
            }
            local = [0.; 12];
            window_end = ((*time / 16.).floor() + 1.) * 16.;
        }
        let mut chroma = [0.; 12];
        for &(note, weight) in peaks {
            let pitch = note - detuning;
            let center = pitch.round();
            let distance = pitch - center;
            let cosine = (std::f32::consts::PI * distance).cos().max(0.);
            chroma[(center as i32).rem_euclid(12) as usize] += weight * cosine * cosine;
        }
        let sum = chroma.iter().sum::<f32>().max(1e-8);
        for pc in 0..12 {
            chroma[pc] /= sum;
            global[pc] += chroma[pc];
            local[pc] += chroma[pc];
        }
        chroma_frames.push((*time, chroma));
    }
    if local.iter().sum::<f32>() > 0. {
        windows.push(key(&local));
    }
    let (key, camelot, confidence) = key(&global);
    // Relative major/minor share the same 7 diatonic pitch classes (identical
    // Camelot number, e.g. 8A <-> 8B). Credit harmonic-family agreement while
    // still lowering confidence on true distant modulations.
    let same_number = |a: &Option<String>, b: &Option<String>| match (a.as_deref(), b.as_deref()) {
        (Some(x), Some(y)) if x == y => 1.0,
        (Some(x), Some(y))
            if x.len() >= 2 && y.len() >= 2 && x[..x.len() - 1] == y[..y.len() - 1] =>
        {
            0.85
        }
        _ => 0.0,
    };
    let agreement = windows
        .iter()
        .map(|w| same_number(&w.1, &camelot))
        .sum::<f32>()
        / windows.len().max(1) as f32;
    TonalAnalysis {
        key: (key, camelot, confidence * (0.4 + 0.6 * agreement)),
        frames: chroma_frames,
    }
}

/// Lightweight 24-triad (major/minor) chord estimator for a single bar chroma.
/// Requires genuine 3-note triad support (root, third, and fifth all present
/// above diffuse noise) so tuned kick harmonics never masquerade as chords.
pub(crate) fn bar_chord(chroma: &[f32; 12]) -> Option<String> {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B",
    ];
    let sum: f32 = chroma.iter().sum();
    let max = chroma.iter().copied().fold(0.0f32, f32::max);
    let norm = chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
    if sum <= 1e-4 || norm <= 1e-4 || max / sum <= 0.16 {
        return None;
    }
    let mut best = (0.0f32, 0usize, false);
    let mut second = 0.0f32;
    for root in 0..12 {
        for (minor, third) in [(false, 4usize), (true, 3usize)] {
            let fifth = 7usize;
            let c_root = chroma[root];
            let c_third = chroma[(root + third) % 12];
            let c_fifth = chroma[(root + fifth) % 12];
            let triad = c_root + 0.85 * c_third + 0.9 * c_fifth;
            let outside: f32 = (0..12)
                .filter(|&pc| pc != root && pc != (root + third) % 12 && pc != (root + fifth) % 12)
                .map(|pc| chroma[pc])
                .sum();
            let score = (triad - 0.35 * outside) / norm;
            if score > best.0 {
                second = best.0;
                best = (score, root, minor);
            } else if score > second {
                second = score;
            }
        }
    }
    let third = if best.2 { 3 } else { 4 };
    let c_root = chroma[best.1];
    let c_third = chroma[(best.1 + third) % 12];
    let c_fifth = chroma[(best.1 + 7) % 12];
    if best.0 < 0.80
        || best.0 - second < 0.08
        || c_root < 0.14 * sum
        || c_third < 0.09 * sum
        || c_fifth < 0.09 * sum
        || (c_root + c_third + c_fifth) < 0.55 * sum
    {
        return None;
    }
    Some(if best.2 {
        format!("{}m", NAMES[best.1])
    } else {
        NAMES[best.1].into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_spectra_preserve_two_keys_across_silence_time_shift_and_gain() {
        let tone = |root: f32| {
            (0..(SR * 4.) as usize)
                .map(|i| {
                    let t = i as f32 / SR;
                    [0., 4., 7.]
                        .iter()
                        .map(|n| {
                            let hz = 440. * 2f32.powf((48. + root + n - 69.) / 12.);
                            (std::f32::consts::TAU * hz * t).sin()
                        })
                        .sum::<f32>()
                        * 0.2
                })
                .collect::<Vec<_>>()
        };
        for gain in [0.01, 1., 2.] {
            for offset in [0., 2.] {
                let mut samples = vec![0.; (offset * SR) as usize];
                samples.extend(tone(0.).into_iter().map(|v| v * gain));
                samples.extend(vec![0.; (20. * SR) as usize]);
                samples.extend(tone(6.).into_iter().map(|v| v * gain));
                let result = analyze(&samples);
                assert_eq!(
                    key(&result.chroma(offset + 0.5, offset + 3.5)).1.as_deref(),
                    Some("8B")
                );
                assert_eq!(
                    key(&result.chroma(offset + 24.5, offset + 27.5))
                        .1
                        .as_deref(),
                    Some("2B")
                );
                assert_eq!(
                    key(&result.chroma(offset + 5., offset + 23.)),
                    (None, None, 0.)
                );
            }
        }
    }
    #[test]
    fn sustained_low_fundamentals_remain_visible_without_overtones() {
        for (hz, pc) in [(32.70, 0), (36.71, 2), (41.20, 4), (55., 9)] {
            for gain in [0.02, 0.8] {
                let mono: Vec<_> = (0..SR as usize * 2)
                    .map(|i| gain * (std::f32::consts::TAU * hz * i as f32 / SR).sin())
                    .collect();
                let c = analyze(&mono).chroma(0.5, 1.5);
                assert!(c[pc] > 0.9, "{hz} Hz at gain {gain}: {c:?}");
            }
        }
    }

    #[test]
    fn a_single_window_of_sub_bass_does_not_establish_a_pitch() {
        let mono: Vec<_> = (0..=SIZE)
            .map(|i| (std::f32::consts::TAU * 36.71 * i as f32 / SR).sin())
            .collect();
        assert!(analyze(&mono).frames.is_empty());
    }

    #[test]
    fn all_major_and_minor_triads_survive_detuning_and_unequal_harmonics() {
        for root in 0..12 {
            for (mode, third) in [("major", 4), ("minor", 3)] {
                let mut samples = vec![0.; (SR * 3.) as usize];
                for (i, sample) in samples.iter_mut().enumerate() {
                    let t = i as f32 / SR;
                    for (interval, level) in [(0, 1.), (third, 0.7), (7, 0.65)] {
                        let hz =
                            440. * 2f32.powf((48. + (root + interval) as f32 + 0.28 - 69.) / 12.);
                        *sample += level
                            * ((std::f32::consts::TAU * hz * t).sin()
                                + 0.25 * (std::f32::consts::TAU * hz * 2. * t).sin());
                    }
                }
                let result = analyze(&samples);
                let names = [
                    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
                ];
                assert_eq!(
                    result.key.0,
                    Some(format!("{} {mode}", names[root])),
                    "root {root}, {mode}"
                );
            }
        }
    }

    #[test]
    fn bar_chord_requires_three_triad_notes_and_rejects_tuned_kick_fifth_harmonics() {
        let mut am = [0.01f32; 12];
        am[9] = 0.36; // A
        am[0] = 0.28; // C
        am[4] = 0.30; // E
        assert_eq!(bar_chord(&am).as_deref(), Some("Am"));

        // Counterexample 1: tuned kick root + 3rd harmonic fifth, without a third.
        let mut kick_fifth = [0.01f32; 12];
        kick_fifth[9] = 0.78;
        kick_fifth[4] = 0.20;
        kick_fifth[1] = 0.04;
        assert_eq!(bar_chord(&kick_fifth), None);

        // Counterexample 2: diffuse untuned percussion chroma.
        let diffuse = [0.085f32; 12];
        assert_eq!(bar_chord(&diffuse), None);
    }
}
