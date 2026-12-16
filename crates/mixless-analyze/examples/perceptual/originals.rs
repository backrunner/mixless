//! Source references for the offline benchmark. Read the actual transport
//! positions, including carried rate, instead of assuming unit-speed playback.
use super::{compute_7band_spectrum, compute_k_power_50ms, profile, window_lufs, RoutingRow};
use mixless_protocol::TrackAnalysis;
use serde_json::{json, Value};
use std::{borrow::Cow, error::Error, path::Path};

pub(super) struct Position {
    stage: usize,
    frames: [u64; 2],
    playing: [bool; 2],
}

impl Position {
    pub(super) fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            stage: v["stage"].as_u64()? as usize,
            frames: serde_json::from_value(v.get("source_frames")?.clone()).ok()?,
            playing: serde_json::from_value(v.get("playing")?.clone()).ok()?,
        })
    }

    fn source(&self, track: usize) -> Option<u64> {
        // render-set alternates decks. The post-roll may already belong to
        // the next stage, but a recycled deck must never match by parity alone.
        let side = track % 2;
        (matches!(track.checked_sub(self.stage), Some(0 | 1)) && self.playing[side])
            .then_some(self.frames[side])
    }
}

pub(super) fn source_time(rows: &[RoutingRow], track: usize, sr: u32, wall: f64) -> Option<f64> {
    let target = wall * 48000.;
    let i = rows.partition_point(|r| (r.frame as f64) < target);
    let a = rows.get(i.checked_sub(1)?)?;
    let b = rows.get(i)?;
    let span = (b.frame - a.frame) as f64;
    // Routing snapshots are 2048 frames apart. Reject holes, seeks and
    // resets rather than crediting a discontinuity in an unrelated passage.
    if span <= 0. || span > 2400. {
        return None;
    }
    let x = a.position.as_ref()?.source(track)?;
    let y = b.position.as_ref()?.source(track)?;
    let advance = y.checked_sub(x)? as f64;
    if advance == 0. || advance > 2. * span * sr as f64 / 48000. + 2. {
        return None;
    }
    Some((x as f64 + advance * (target - a.frame as f64) / span) / sr as f64)
}

type Frame = (f32, Option<[f32; 7]>);

fn measure(buf: &mixless_engine::AudioBuffer) -> Vec<Frame> {
    // Use the same FFT bins, stereo power, K filters and 400 ms window as
    // the master. Resample with the engine's stereo interpolator. No EQ,
    // stem muting, planned gain or dynamics from the render enter this path.
    let samples: Cow<'_, [f32]> = if buf.sample_rate == 48000 {
        Cow::Borrowed(&buf.samples)
    } else {
        let ratio = buf.sample_rate as f64 / 48000.;
        let count = (buf.frames as f64 / ratio).floor() as usize;
        Cow::Owned(
            (0..count)
                .flat_map(|i| {
                    let (l, r) = buf.stereo_at(i as f64 * ratio);
                    [l, r]
                })
                .collect(),
        )
    };
    let k = compute_k_power_50ms(&samples, 48000);
    let bands = compute_7band_spectrum(&samples, 48000, 0, samples.len() / 2);
    (4..=k.len().saturating_sub(4))
        .map(|h| {
            let level = window_lufs(&k, h + 3, 8);
            (level as f32, profile::shares(&bands, h as f64 / 20., level))
        })
        .collect()
}

pub(super) fn attach(
    paths: &Path,
    analyses: &[TrackAnalysis],
    routing: &[RoutingRow],
    audit: &Value,
    report: &mut Value,
) -> Result<Vec<String>, Box<dyn Error>> {
    let files: Vec<String> = serde_json::from_slice(&std::fs::read(paths)?)?;
    let rows = report["transitions"]
        .as_array_mut()
        .ok_or("Missing transitions")?;
    if files.len() != rows.len() + 1 || files.len() != analyses.len() {
        return Err("Expected an ordered path and analysis per track occurrence".into());
    }
    if routing.is_empty()
        || routing.iter().any(|r| r.position.is_none())
        || routing.windows(2).any(|w| w[0].frame >= w[1].frame)
    {
        return Err("Source references require ordered render-set deck positions".into());
    }
    let hashes: Vec<String> = files
        .iter()
        .map(|path| {
            let mut hash = blake3::Hasher::new();
            hash.update_reader(std::fs::File::open(path)?)?;
            Ok::<_, std::io::Error>(format!("blake3-{}", hash.finalize().to_hex()))
        })
        .collect::<Result<_, _>>()?;
    if let Some(expected) = audit.get("source_blake3") {
        if expected != &json!(hashes) {
            return Err("Source content or order differs from the render".into());
        }
    }
    for (i, (path, analysis)) in files.iter().zip(analyses).enumerate() {
        let buf = mixless_engine::decode_file(Path::new(path))?;
        if buf.sample_rate != analysis.sample_rate
            || (buf.frames as f64 / buf.sample_rate as f64 - analysis.duration_sec as f64).abs()
                > 0.05
        {
            return Err(format!("Source rate or duration mismatch at occurrence {i}").into());
        }
        let frames = measure(&buf);
        for side in 0..2 {
            let Some(row) = i.checked_sub(side).and_then(|index| rows.get_mut(index)) else {
                continue;
            };
            if row["pair"][side] != analysis.track_id.0 {
                return Err(format!("Source identity mismatch at occurrence {i}").into());
            }
            let first = row["incoming_start"].as_f64().unwrap()
                + row["profile"]["first_center_sec"].as_f64().unwrap();
            let n = row["profile"]["frames"].as_array().unwrap().len();
            let aligned: Vec<_> = (0..n)
                .map(|j| {
                    let seconds = source_time(routing, i, buf.sample_rate, first + j as f64 / 20.)?;
                    let h = (seconds * 20.).round() as usize;
                    frames.get(h.checked_sub(4)?)
                })
                .collect();
            if side == 0 {
                row["profile"]["originals"] = json!([null, null]);
            }
            row["profile"]["originals"][side] = json!(aligned);
        }
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_carried_clock_but_not_stopped_recycled_or_reset_decks() {
        let row = |frame: u64, src: u64| {
            super::super::parse_routing(&json!({
                "stage":1,"frame":frame,"source_frames":[src,123],"playing":[true,false]
            }))
        };
        let rows = [row(4800, 44100), row(6720, 45423)];
        assert!((source_time(&rows, 2, 44100, 0.12).unwrap() - 1.015).abs() < 1e-8);
        for wrong in [0, 1, 3, 4] {
            assert_eq!(source_time(&rows, wrong, 44100, 0.12), None);
        }
        for end in [1, 44100, 99000] {
            assert_eq!(
                source_time(&[row(4800, 44100), row(6720, end)], 2, 44100, 0.12),
                None
            );
        }
        assert!(source_time(&[row(4800, 44100), row(8896, 47000)], 2, 44100, 0.12).is_none());
    }

    #[test]
    fn references_keep_stereo_and_match_band_at_both_source_rates() {
        for sr in [44100, 48000] {
            let buf = mixless_engine::AudioBuffer {
                samples: (0..sr)
                    .flat_map(|i| {
                        let x = (i as f32 * std::f32::consts::TAU * 500. / sr as f32).sin() * 0.1;
                        [x, -x]
                    })
                    .collect(),
                frames: sr as u64,
                sample_rate: sr,
                loudness: Default::default(),
            };
            let frames = measure(&buf);
            assert_eq!(frames.len(), 13);
            assert!(frames
                .iter()
                .all(|f| f.1.unwrap()[3] > 0.99 && f.0.is_finite()));
        }
    }
}
