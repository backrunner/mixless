//! Shared chroma-profile estimator for whole-track and exact overlap evidence.
mod local;
pub use local::{
    local_tonality, tonal_harmonic_summary, tonal_intervals, tonal_profile, tonal_windows,
    TonalCache, TonalProfile, TonalWindow,
};

/// Correlation is a template fit, not a calibrated probability of correctness.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KeyCandidate {
    pub key: String,
    pub camelot: String,
    pub correlation: f32,
}
/// Transpose a Camelot key by an integral number of semitones. A fractional
/// detuning is not a different equal-tempered key.
pub fn transpose_camelot(key: &str, semitones: f32) -> Option<String> {
    if !semitones.is_finite() || (semitones - semitones.round()).abs() > 0.05 {
        return None;
    }
    let (number, mode) = key.split_at_checked(key.len().checked_sub(1)?)?;
    let table = match mode {
        "A" => [8, 3, 10, 5, 0, 7, 2, 9, 4, 11, 6, 1],
        "B" => [11, 6, 1, 8, 3, 10, 5, 0, 7, 2, 9, 4],
        _ => return None,
    };
    let index = number.parse::<usize>().ok()?.checked_sub(1)?;
    let pc = (*table.get(index)? + (semitones.round().rem_euclid(12.)) as i32) % 12;
    Some(format!(
        "{}{}",
        table.iter().position(|v| *v == pc)? + 1,
        mode
    ))
}

pub fn estimate_key(chroma: &[f32; 12]) -> (Option<String>, Option<String>, f32) {
    estimate(chroma, false)
}

/// Relative major/minor use the same pitch classes. Their ambiguity must not
/// make an otherwise clear harmonic match uncertain. Other competing keys
/// still reduce confidence, including adjacent keys on the circle of fifths.
pub fn estimate_harmonic_key(chroma: &[f32; 12]) -> (Option<String>, Option<String>, f32) {
    estimate(chroma, true)
}

fn estimate(chroma: &[f32; 12], harmonic: bool) -> (Option<String>, Option<String>, f32) {
    let scores = correlations(chroma);
    let Some(&(score, mode, root)) = scores.first() else {
        return (None, None, 0.);
    };
    let best = candidate(score, mode, root);
    (
        Some(best.key),
        Some(best.camelot),
        certainty(&scores, harmonic),
    )
}

fn certainty(scores: &[(f32, usize, usize)], harmonic: bool) -> f32 {
    let Some(&(score, mode, root)) = scores.first() else {
        return 0.;
    };
    let family = |mode: usize, root: usize| if mode == 0 { root } else { (root + 3) % 12 };
    let runner = scores
        .iter()
        .skip(1)
        .find(|(_, m, r)| !harmonic || family(*m, *r) != family(mode, root))
        .unwrap()
        .0;
    (score.max(0.) * ((score - runner).max(0.) * 6.).min(1.)).clamp(0., 1.)
}

/// All 24 ranked alternatives, retained so close fits are inspectable.
pub fn key_candidates(chroma: &[f32; 12]) -> Vec<KeyCandidate> {
    correlations(chroma)
        .into_iter()
        .map(|(s, m, r)| candidate(s, m, r))
        .collect()
}

use std::sync::OnceLock;

struct KeyTemplates {
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    centered: [[f32; 12]; 24],
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    bb: [f32; 24],
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    centered_t: [[[f32; 4]; 12]; 6],
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    bb4: [[f32; 4]; 6],
}

fn key_templates() -> &'static KeyTemplates {
    static TEMPLATES: OnceLock<KeyTemplates> = OnceLock::new();
    TEMPLATES.get_or_init(|| {
        let major = [
            6.35f32, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
        ];
        let minor = [
            6.33f32, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
        ];
        let mut centered = [[0f32; 12]; 24];
        let mut bb = [0f32; 24];
        let mut idx = 0usize;
        for template in [major, minor] {
            let tm = template.iter().sum::<f32>() / 12.;
            for root in 0..12 {
                let mut sum_bb = 0f32;
                for i in 0..12 {
                    let b = template[(i + 12 - root) % 12] - tm;
                    centered[idx][i] = b;
                    sum_bb += b * b;
                }
                bb[idx] = sum_bb;
                idx += 1;
            }
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            let mut centered_t = [[[0f32; 4]; 12]; 6];
            let mut bb4 = [[0f32; 4]; 6];
            for g in 0..6 {
                for lane in 0..4 {
                    let t_idx = g * 4 + lane;
                    bb4[g][lane] = bb[t_idx];
                    for i in 0..12 {
                        centered_t[g][i][lane] = centered[t_idx][i];
                    }
                }
            }
            KeyTemplates { centered_t, bb4 }
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        KeyTemplates { centered, bb }
    })
}

fn raw_correlations(chroma: &[f32; 12]) -> Option<[(f32, usize, usize); 24]> {
    let sum = chroma.iter().sum::<f32>();
    // An invalid or flat profile carries no tonal preference. Sorting tied
    // correlations would otherwise manufacture C major from array order.
    if !sum.is_finite()
        || sum < 1e-8
        || chroma.iter().any(|x| !x.is_finite() || *x < 0.)
        || chroma.iter().all(|x| *x == chroma[0])
    {
        return None;
    }
    let mean = sum / 12.;
    let centered: [f32; 12] = std::array::from_fn(|i| chroma[i] - mean);
    let mut aa = 0.;
    for &a in &centered {
        aa += a * a;
    }
    let templates = key_templates();
    let mut scores = [(0f32, 0usize, 0usize); 24];
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is enabled on aarch64; each lane computes exact left-to-right
        // `vmulq_f32` + `vaddq_f32` (no FMA), `vsqrtq_f32`, `vmaxnmq_f32`, `vdivq_f32`.
        unsafe {
            let v_aa = vdupq_n_f32(aa);
            let v_eps = vdupq_n_f32(1e-8);
            let mut out4 = [0f32; 4];
            for g in 0..6 {
                let t_group = &templates.centered_t[g];
                let mut dot = vdupq_n_f32(0.);
                for i in 0..12 {
                    let vc = vdupq_n_f32(centered[i]);
                    let vt = vld1q_f32(t_group[i].as_ptr());
                    dot = vaddq_f32(dot, vmulq_f32(vc, vt));
                }
                let bb = vld1q_f32(templates.bb4[g].as_ptr());
                let denom = vmaxnmq_f32(vsqrtq_f32(vmulq_f32(v_aa, bb)), v_eps);
                let sc = vdivq_f32(dot, denom);
                vst1q_f32(out4.as_mut_ptr(), sc);
                for lane in 0..4 {
                    let idx = g * 4 + lane;
                    scores[idx] = (out4[lane], idx / 12, idx % 12);
                }
            }
        }
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    for idx in 0..24 {
        let tmpl = &templates.centered[idx];
        let mut dot = 0f32;
        for i in 0..12 {
            dot += centered[i] * tmpl[i];
        }
        let mode = idx / 12;
        let root = idx % 12;
        scores[idx] = (dot / (aa * templates.bb[idx]).sqrt().max(1e-8), mode, root);
    }
    Some(scores)
}

fn correlations_array(chroma: &[f32; 12]) -> Option<[(f32, usize, usize); 24]> {
    let mut scores = raw_correlations(chroma)?;
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    Some(scores)
}

/// Top key and harmonic certainty without sorting all 24 correlations.
/// Preserves exact tie-breaking of `correlations_array` + `certainty(..., true)`.
pub(super) fn harmonic_top(chroma: &[f32; 12]) -> Option<(usize, usize, f32)> {
    let scores = raw_correlations(chroma)?;
    let mut best_idx = 0usize;
    let mut best = scores[0];
    for (idx, &entry) in scores.iter().enumerate().skip(1) {
        if entry.0.total_cmp(&best.0) == std::cmp::Ordering::Greater {
            best = entry;
            best_idx = idx;
        }
    }
    let family = |mode: usize, root: usize| if mode == 0 { root } else { (root + 3) % 12 };
    let best_family = family(best.1, best.2);
    let mut runner = f32::NEG_INFINITY;
    for (idx, &(score, mode, root)) in scores.iter().enumerate() {
        if idx != best_idx
            && family(mode, root) != best_family
            && score.total_cmp(&runner) == std::cmp::Ordering::Greater
        {
            runner = score;
        }
    }
    let cert = (best.0.max(0.) * ((best.0 - runner).max(0.) * 6.).min(1.)).clamp(0., 1.);
    Some((best.1, best.2, cert))
}

fn correlations(chroma: &[f32; 12]) -> Vec<(f32, usize, usize)> {
    correlations_array(chroma)
        .map(|s| s.to_vec())
        .unwrap_or_default()
}

pub(super) fn camelot_label(mode: usize, root: usize) -> &'static str {
    const CAMS: [[&str; 12]; 2] = [
        [
            "8B", "3B", "10B", "5B", "12B", "7B", "2B", "9B", "4B", "11B", "6B", "1B",
        ],
        [
            "5A", "12A", "7A", "2A", "9A", "4A", "11A", "6A", "1A", "8A", "3A", "10A",
        ],
    ];
    CAMS[mode][root]
}

fn candidate(score: f32, mode: usize, root: usize) -> KeyCandidate {
    let names = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let cams = [
        [
            "8B", "3B", "10B", "5B", "12B", "7B", "2B", "9B", "4B", "11B", "6B", "1B",
        ],
        [
            "5A", "12A", "7A", "2A", "9A", "4A", "11A", "6A", "1A", "8A", "3A", "10A",
        ],
    ];
    KeyCandidate {
        key: format!(
            "{} {}",
            names[root],
            if mode == 0 { "major" } else { "minor" }
        ),
        camelot: cams[mode][root].into(),
        correlation: score,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_flat_and_invalid_profiles_have_no_key() {
        for estimate in [estimate_key, estimate_harmonic_key] {
            for chroma in [[0.; 12], [1.; 12], [0.1; 12], [f32::MAX; 12]] {
                assert_eq!(estimate(&chroma), (None, None, 0.));
            }
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1] {
                let mut chroma = [1.; 12];
                chroma[4] = invalid;
                assert_eq!(estimate(&chroma), (None, None, 0.));
            }
            // A flat background must not erase real tonal contrast.
            let chroma = [
                6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
            ];
            let expected = estimate(&chroma);
            assert_eq!(expected.1.as_deref(), Some("8B"));
            for gain in [0.01, 1., 100.] {
                let result = estimate(&chroma.map(|x| (x + 1.) * gain));
                assert_eq!(result.1, expected.1);
                assert!((result.2 - expected.2).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn transposition_wraps_pitch_classes_and_rejects_unsupported_keys() {
        assert_eq!(transpose_camelot("7B", -3.).as_deref(), Some("10B"));
        assert_eq!(transpose_camelot("10A", 12.).as_deref(), Some("10A"));
        for mode in ["A", "B"] {
            for number in 1..=12 {
                let key = format!("{number}{mode}");
                for pitch in -12..=12 {
                    let shifted = transpose_camelot(&key, pitch as f32).unwrap();
                    assert_eq!(
                        transpose_camelot(&shifted, -pitch as f32),
                        Some(key.clone())
                    );
                }
            }
        }
        for key in ["", "0A", "13B", "8C", "音"] {
            assert!(transpose_camelot(key, 0.).is_none());
        }
        assert!(transpose_camelot("8A", f32::NAN).is_none());
        assert!(transpose_camelot("8A", 0.5).is_none());
    }

    #[test]
    fn relative_mode_ambiguity_does_not_hide_clear_tonal_evidence() {
        // C major and A minor share the same diatonic notes.
        let chroma = [1., 0., 0.5, 0., 0.8, 0.4, 0., 0.7, 0., 1., 0., 0.4];
        let (_, key, confidence) = estimate_key(&chroma);
        let (_, harmonic, certainty) = estimate_harmonic_key(&chroma);
        assert_eq!(key, harmonic);
        assert!(certainty >= confidence);
        assert!(certainty > 0.55, "{certainty}");
        assert_eq!(estimate_harmonic_key(&[0.; 12]).2, 0.);
        assert_eq!(estimate_harmonic_key(&[1.; 12]).2, 0.);
    }

    #[test]
    fn cached_tonal_harmonic_summary_matches_tonal_profile_bit_for_bit() {
        let mut t = crate::TrackAnalysis {
            track_id: crate::TrackId(1),
            duration_sec: 16.,
            sample_rate: 44100,
            tempo: Default::default(),
            key: None,
            camelot: None,
            key_confidence: 0.,
            sections: vec![],
            phrase_boundaries: vec![],
            mix_regions: vec![],
            bars: vec![],
            moments: vec![],
            tonal_frames: (0..32)
                .map(|i| crate::TonalFrame {
                    start_sec: i as f32 * 0.5,
                    end_sec: (i + 1) as f32 * 0.5,
                    chroma: if i % 7 == 0 {
                        [0.; 12]
                    } else {
                        std::array::from_fn(|k| ((i + k * 3) % 11) as f32 + 0.25)
                    },
                })
                .collect(),
            stems: None,
            waveform_path: None,
            partial: false,
        };
        let cache = TonalCache::new(&t);
        for (start, end) in [(0., 16.), (0.25, 15.75), (2.1, 8.3), (5., 5.2), (10., 10.)] {
            let full = tonal_profile(&t, start, end);
            let (cam, conf) = tonal_harmonic_summary(&t, Some(&cache), start, end);
            assert_eq!(cam, full.candidates.first().map(|c| c.camelot.as_str()));
            assert_eq!(conf.to_bits(), full.harmonic_confidence.to_bits());
        }
        // Fallback path when `tonal_frames` is empty.
        t.tonal_frames.clear();
        let (cam, conf) = tonal_harmonic_summary(&t, Some(&cache), 0., 8.);
        assert_eq!(cam, None);
        assert_eq!(conf, 0.);
    }
}
