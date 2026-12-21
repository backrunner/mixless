//! Optional comparison of the six *mixer signals* with a reference render.
use serde::Serialize;
use std::{collections::BTreeMap, error::Error, path::Path};

pub(super) const NAMES: [&str; 6] = ["vocals", "drums", "other", "bass", "keys", "sfx"];
pub(super) const PEAK_LIMIT: f64 = 1e-3;

pub(super) fn load(root: &Path) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
    NAMES
        .iter()
        .map(|name| {
            let reader = hound::WavReader::open(root.join(format!("{name}.wav")))?;
            let spec = reader.spec();
            if spec.sample_rate != 44100 || spec.channels != 2 {
                return Err(format!("Expected stereo 44.1 kHz for {name}").into());
            }
            Ok(reader.into_samples::<f32>().collect::<Result<_, _>>()?)
        })
        .collect()
}

#[derive(Serialize, Debug)]
pub(super) struct Comparison {
    pub max_abs: f64,
    relative_rms: Option<f64>,
    lanes: BTreeMap<&'static str, Lane>,
}

#[derive(Serialize, Debug)]
struct Lane {
    max_abs: f64,
    relative_rms: Option<f64>,
    correlation: Option<f64>,
}

fn relative(error: f64, power: f64) -> Option<f64> {
    (power > 0.).then(|| (error / power).sqrt())
}

pub(super) fn compare(
    reference: &[Vec<f32>],
    actual: &[Vec<f32>; 6],
) -> Result<Comparison, String> {
    if reference.len() != NAMES.len() {
        return Err("Expected six reference lanes".into());
    }
    let (mut power, mut error, mut max_abs) = (0., 0., 0f64);
    let mut lanes = BTreeMap::new();
    for ((x, y), name) in reference.iter().zip(actual).zip(NAMES) {
        if x.len() != y.len() || x.is_empty() || x.len() != actual[0].len() {
            return Err(format!("Reference length mismatch for {name}"));
        }
        let (mut xx, mut yy, mut xy, mut sx, mut sy, mut ee, mut peak) =
            (0., 0., 0., 0., 0., 0., 0f64);
        for (&a, &b) in x.iter().zip(y) {
            if !a.is_finite() || !b.is_finite() {
                return Err(format!("Non-finite sample in {name}"));
            }
            let (a, b) = (f64::from(a), f64::from(b));
            xx += a * a;
            yy += b * b;
            xy += a * b;
            sx += a;
            sy += b;
            ee += (a - b) * (a - b);
            peak = peak.max((a - b).abs());
        }
        let n = x.len() as f64;
        let var_x = xx - sx * sx / n;
        let var_y = yy - sy * sy / n;
        let correlation = (var_x > 0. && var_y > 0.)
            .then(|| ((xy - sx * sy / n) / (var_x * var_y).sqrt()).clamp(-1., 1.));
        lanes.insert(
            name,
            Lane {
                max_abs: peak,
                relative_rms: relative(ee, xx),
                correlation,
            },
        );
        power += xx;
        error += ee;
        max_abs = max_abs.max(peak);
    }
    Ok(Comparison {
        max_abs,
        relative_rms: relative(error, power),
        lanes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_include_silent_lanes_and_use_the_total_reference_power() {
        let mut dry: [Vec<f32>; 6] = std::array::from_fn(|_| vec![0.; 4]);
        dry[4] = vec![1., -1., 1., -1.];
        let mut altered = dry.clone();
        altered[4] = vec![-0.5, 0.5, -0.5, 0.5];
        altered[2].fill(0.5);
        let result = compare(&dry, &altered).unwrap();
        assert_eq!(result.max_abs, 1.5);
        assert_eq!(result.relative_rms, Some(2.5f64.sqrt()));
        assert_eq!(result.lanes["keys"].correlation, Some(-1.));
        assert_eq!(result.lanes["other"].max_abs, 0.5);
        assert!(result.lanes["other"].relative_rms.is_none());
        assert!(result.lanes["sfx"].correlation.is_none());
        assert_eq!(compare(&dry, &dry).unwrap().relative_rms, Some(0.));
    }

    #[test]
    fn missing_invalid_or_short_reference_cannot_pass_a_peak_check() {
        let y: [Vec<f32>; 6] = std::array::from_fn(|_| vec![0.; 4]);
        let mut x = y.clone();
        assert!(compare(&x[..5], &y).is_err());
        x[3][0] = f32::NAN;
        assert!(compare(&x, &y).unwrap_err().contains("bass"));
        x[3].clear();
        assert!(compare(&x, &y).unwrap_err().contains("bass"));
    }
}
