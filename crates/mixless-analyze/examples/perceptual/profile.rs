//! Local master measurements for the independent scorer. Keep both the
//! transition and its reference on one 50 ms clock, including zero-bar cuts.
use super::{window_lufs, MixPlan, SpectrumTrack, Value};
use serde_json::json;

pub(super) fn shares(spec: &SpectrumTrack, offset: f64, level: f64) -> Option<[f32; 7]> {
    // Only FFTs contained in this 400 ms window. N = 4 hops. Sum
    // stereo power *before* normalizing, so silence has no colour.
    let lo = ((offset - 0.2) / spec.hop_sec).ceil() as usize;
    let hi = (((offset + 0.2) / spec.hop_sec).floor() as usize)
        .saturating_sub(3)
        .min(spec.bands_pow.len());
    let mut bands = [0.; 7];
    if hi > lo {
        for row in &spec.bands_pow[lo..hi] {
            for (b, x) in bands.iter_mut().zip(row) {
                *b += x;
            }
        }
    }
    let sum = bands.iter().sum::<f64>();
    (sum > 0. && level > -70.).then(|| bands.map(|x| (x / sum) as f32))
}

pub(super) fn measure(
    spec: &SpectrumTrack,
    origin: f64,
    k: &[f64],
    intervals: &[(f64, f64)],
    index: usize,
    plan: &MixPlan,
) -> Value {
    let (start, end) = intervals[index];
    // A neighbouring exchange must not become a solo reference.
    let left = index
        .checked_sub(1)
        .map_or(origin, |i| intervals[i].1.max(origin));
    let right = intervals
        .get(index + 1)
        .map_or(end + 4., |i| i.0.min(end + 4.));
    let mut frames = Vec::new();
    let first = (left * 20.).ceil() as usize + 4;
    let last = ((right * 20.).floor() as usize)
        .min(k.len())
        .saturating_sub(4);
    for h in first..=last {
        let center = h as f64 / 20.;
        let level = window_lufs(k, h + 3, 8);
        let shares = shares(spec, center - origin, level);
        frames.push((level as f32, shares));
    }
    let source = plan.mix_windows().map(|w| {
        json!({
            "exit": w.outgoing.1,
            "entry": w.incoming.0,
            "landing": plan.source_seconds_at(true, plan.overlap_end_bar()),
        })
    });
    json!({
        "first_center_sec": first as f64 / 20. - start,
        "frames": frames,
        "source": source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_7band_spectrum, compute_k_power_50ms};
    use std::f32::consts::TAU;

    #[test]
    fn adjacent_transitions_bound_context_and_stereo_gain_preserves_colour() {
        let samples: Vec<_> = (0..48000 * 10)
            .flat_map(|i| {
                let a = (TAU * 100. * (i as f32 / 48000.)).sin()
                    * if i < 48000 * 5 { 0.1 } else { 0.2 };
                [a, -a]
            })
            .collect();
        let spec = compute_7band_spectrum(&samples, 48000, 0, samples.len() / 2);
        let k = compute_k_power_50ms(&samples, 48000);
        let p = measure(
            &spec,
            0.,
            &k,
            &[(1., 2.), (5., 5.), (8., 9.)],
            1,
            &MixPlan::default(),
        );
        assert!((p["first_center_sec"].as_f64().unwrap() + 2.8).abs() < 1e-6);
        let frames = p["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 113);
        let delta = frames[110][0].as_f64().unwrap() - frames[2][0].as_f64().unwrap();
        assert!((delta - 6.02).abs() < 0.02);
        for i in [2, 110] {
            assert!(frames[i][1][1].as_f64().unwrap() > 0.9);
        }
        let silent = measure(&spec, 0., &[0.; 200], &[(5., 5.)], 0, &MixPlan::default());
        assert!(silent["frames"][0][1].is_null());
    }
}
