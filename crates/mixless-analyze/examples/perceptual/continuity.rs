//! Measure how much level, spectral shape and pulse carry through the
//! transition. Keep the dimensions separate: a drop need not sound like a pad.
use super::{percentile, window_lufs, MixPlan, SpectrumTrack, Value};
use serde_json::json;

pub(super) fn interval(origin: f64, p: &MixPlan) -> (f64, f64) {
    let at = |u| origin + f64::from(p.clock.sample(u));
    (at(p.incoming_start_bar), at(p.overlap_end_bar()))
}

/// Expose the build and the release separately. A transient on the downbeat
/// must not leak backwards into a rolling pre-drop window. These are quarters
/// of the actual master bar, not an assumption about either source's meter.
pub(super) fn landing(samples: &[f32], sr: u32, origin: f64, plan: &MixPlan) -> Value {
    let n = plan.overlap_end_bar();
    if n - 1. < plan.incoming_start_bar {
        return Value::Null;
    }
    let frame = |t: f64| (t * f64::from(sr)).round() as usize;
    let mut edges = [0; 6];
    for (i, time) in edges[..5].iter_mut().enumerate() {
        *time = frame(origin + f64::from(plan.clock.sample(n - 1. + i as f32 / 4.)));
    }
    edges[5] = edges[4] + frame(0.4);
    if edges[5] > samples.len() / 2 || edges.windows(2).any(|w| w[1] <= w[0]) {
        return Value::Null;
    }
    let warm = edges[0].min(sr as usize);
    let lengths = std::iter::once(warm).chain(edges.windows(2).map(|w| w[1] - w[0]));
    let power = super::k_windows(&samples[2 * (edges[0] - warm)..2 * edges[5]], lengths);
    let level: Vec<_> = power[1..]
        .iter()
        .copied()
        .map(super::lufs_from_power)
        .collect();
    json!({"last_bar_quarters_lufs":&level[..4],"first_400ms_lufs":level[4],
        "rise_lu":level[3]-level[0],"impact_lu":level[4]-level[3]})
}

fn shape(bands: &[[f64; 7]]) -> Option<[f64; 7]> {
    let mut v = [0.; 7];
    for row in bands {
        for (x, y) in v.iter_mut().zip(row) {
            *x += y;
        }
    }
    let sum = v.iter().sum::<f64>();
    (sum > 1e-9 * bands.len() as f64).then(|| v.map(|x| x / sum))
}

fn shared(a: [f64; 7], b: [f64; 7]) -> f64 {
    a.into_iter()
        .zip(b)
        .map(|(x, y)| x.min(y))
        .sum::<f64>()
        .clamp(0., 1.)
}

// Best repeating onset pattern at a plausible pulse period. Centering the
// onset envelope excludes a constant bed. A rest has no measurable period.
fn pulse(flux: &[f64], hop: f64) -> Option<f64> {
    let mean = flux.iter().sum::<f64>() / flux.len() as f64;
    if mean < 1e-6 {
        return None;
    }
    let mut best = None;
    for lag in (0.30 / hop).ceil() as usize..=(0.80 / hop).floor() as usize {
        let (mut xy, mut xx, mut yy) = (0., 0., 0.);
        for (&x, &y) in flux.iter().zip(flux.iter().skip(lag)) {
            let (x, y) = (x - mean, y - mean);
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        if xx * yy > 1e-20 {
            best = Some(
                (xy / (xx * yy).sqrt())
                    .clamp(0., 1.)
                    .max(best.unwrap_or(0.)),
            );
        }
    }
    best
}

#[derive(Default)]
struct Series {
    values: Vec<(f64, f64)>,
    total: usize,
}
impl Series {
    fn add(&mut self, t: f64, value: Option<f64>) {
        self.total += 1;
        if let Some(v) = value {
            self.values.push((t, v));
        }
    }
    // Empirical probability of retaining more than a local context window.
    // Equal values split the vote. Neither side can dominate by duration.
    fn rank_against(&self, context: &Self) -> Option<f64> {
        if self.values.is_empty() || context.values.is_empty() {
            return None;
        }
        let mut wins = 0.;
        for &(_, x) in &self.values {
            for &(_, y) in &context.values {
                wins += if x > y {
                    1.
                } else if x == y {
                    0.5
                } else {
                    0.
                };
            }
        }
        Some(wins / (self.values.len() * context.values.len()) as f64)
    }

    fn stats(&self) -> Value {
        let Some(&(t, v)) = self.values.iter().min_by(|a, b| a.1.total_cmp(&b.1)) else {
            return Value::Null;
        };
        let p = |q| percentile(self.values.iter().map(|p| p.1).collect(), q);
        json!({"median":p(0.5),"p10":p(0.1),"minimum":v,"minimum_offset_sec":t,
            "measured":self.values.len(),"windows":self.total})
    }
}

pub(super) fn report(spec: &SpectrumTrack, origin: f64, k: &[f64], start: f64, end: f64) -> Value {
    let hop = spec.hop_sec;
    let bands = &spec.bands_pow;
    let flux: Vec<_> = bands
        .windows(2)
        .map(|pair| {
            pair[1]
                .iter()
                .zip(pair[0])
                .map(|(b, a)| (b.sqrt() - a.sqrt()).max(0.))
                .sum::<f64>()
        })
        .collect();
    let half = (0.4 / hop).round() as usize;
    let radius = (1. / hop).round() as usize;
    let window = |lo: f64, hi: f64, context: bool| {
        let mut level = Series::default();
        let mut spectrum = Series::default();
        let mut periodicity = Series::default();
        let first = (lo * 20.).ceil() as usize;
        let last = (hi * 20.).floor() as usize;
        for h in first..=last {
            let t = h as f64 / 20.;
            // FFT centers fall two hops after the start of each frame.
            let i = (((t - origin) / hop) - 2.).round().max(0.) as usize;
            // Solo reference windows must stay entirely outside the mix.
            if (!context || (t >= lo + 0.4 && t <= hi - 0.4))
                && h >= 8
                && h + 8 <= k.len()
                && i >= half
                && i + half <= bands.len()
            {
                let a = window_lufs(k, h - 1, 8);
                let b = window_lufs(k, h + 7, 8);
                let offset = t - start;
                level.add(
                    offset,
                    (a.max(b) > -70.).then(|| 10f64.powf(-(a - b).abs() / 20.)),
                );
                let common = shape(&bands[i - half..i])
                    .zip(shape(&bands[i..i + half]))
                    .map(|(a, b)| shared(a, b));
                spectrum.add(offset, common);
            }
            // Compare complete 2 s blocks. Never fill a short cut with solo beats.
            if h % 2 == 0 && t >= lo + 1. && t <= hi - 1. && i >= radius && i + radius <= flux.len()
            {
                periodicity.add(t - start, pulse(&flux[i - radius..i + radius], hop));
            }
        }
        [level, spectrum, periodicity]
    };
    let before = window(origin, start, true);
    let mix = window(start, end, false);
    let after = window(end, end + 4., true);
    let mut result = json!({"before": {}, "transition": {}, "after": {}, "context_rank": {}});
    for (i, key) in ["level_ratio", "shared_spectrum", "pulse_repetition"]
        .iter()
        .enumerate()
    {
        result["before"][key] = before[i].stats();
        result["transition"][key] = mix[i].stats();
        result["after"][key] = after[i].stats();
        let rank = mix[i]
            .rank_against(&before[i])
            .zip(mix[i].rank_against(&after[i]))
            .map(|(a, b)| (a + b) * 0.5);
        result["context_rank"][key] = json!(rank);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, Polyline, StrategyId, TrackId};

    #[test]
    fn swap_measures_release_without_counting_preparation_or_recovery() {
        let p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (TrackId(1), TrackId(2)),
                strategy: StrategyId::FallbackSwapFilter,
                score: 0.,
                length_bars: 1,
                used_fallback: true,
            }),
            clock: Polyline {
                nodes: vec![(0., 0.), (1., 4.), (1.5, 5.5), (2., 7.)],
            },
            incoming_start_bar: 1.,
            outgoing_source: Polyline {
                nodes: vec![(0., 0.), (1.5, 5.5)],
            },
            ..Default::default()
        };
        assert_eq!(interval(10., &p), (14., 15.5));
        assert!(landing(&[], 48000, 10., &p).is_null());
        let mut p = p;
        p.incoming_start_bar = 0.;
        let mut pcm = vec![0.; 48000 * 2 * 5];
        pcm[48000 * 2 * 4] = 1.;
        let measured = landing(&pcm, 48000, 0., &p);
        assert_eq!(
            measured["last_bar_quarters_lufs"],
            json!([-120., -120., -120., -120.])
        );
        assert!(measured["first_400ms_lufs"].as_f64().unwrap() > -70.);
    }

    #[test]
    fn shared_energy_is_level_invariant_and_silence_is_unknown() {
        let a = shape(&[[1., 3., 0., 0., 0., 0., 0.]]).unwrap();
        assert_eq!(
            shared(a, shape(&[[2., 6., 0., 0., 0., 0., 0.]]).unwrap()),
            1.
        );
        assert_eq!(shared(a, [1., 0., 0., 0., 0., 0., 0.]), 0.25);
        assert!(shape(&[[0.; 7]]).is_none());
        assert!(pulse(&[0.; 200], 0.01).is_none());
    }

    #[test]
    fn periodic_onsets_and_an_interruption_are_distinct() {
        let mut flux = [0.; 200];
        for i in (10..200).step_by(40) {
            flux[i] = 1.;
        }
        assert!(pulse(&flux, 0.01).unwrap() > 0.99);
        flux[90] = 0.;
        assert!(pulse(&flux, 0.01).unwrap() < 0.9);
    }

    #[test]
    fn stereo_cancellation_and_interior_change_are_observable() {
        let samples: Vec<_> = (0..480000)
            .flat_map(|i| {
                let f = if i < 240000 { 100. } else { 2000. };
                let a = (std::f32::consts::TAU * f * (i as f32 / 48000.)).sin() * 0.2;
                [a, -a]
            })
            .collect();
        let s = super::super::compute_7band_spectrum(&samples, 48000, 0, 480000);
        let r = report(&s, 0., &[0.1; 200], 4.25, 5.75);
        let t = &r["transition"];
        assert!(t["shared_spectrum"]["minimum"].as_f64().unwrap() < 0.1);
        assert!(t["pulse_repetition"].is_null());
        assert_eq!(t["level_ratio"]["median"], 1.);
        assert_eq!(r["context_rank"]["level_ratio"], 0.5);
        assert!(r["context_rank"]["pulse_repetition"].is_null());
        assert!(r["context_rank"]["shared_spectrum"].as_f64().unwrap() < 0.5);
    }
}
