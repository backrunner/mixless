//! Loading/resampling only, off the UI and audio callback; never starts inference.
use crate::{cache, Error, Processor, Result};
use std::sync::Arc;

pub(super) fn fits_four(frames: u64) -> bool {
    frames.saturating_mul(24) <= 512 * 1024 * 1024
}

// Separation and playback both round the number of frames up. Above
// 88.2 kHz the return trip can add more than two source frames. Accept
// that tail only when both conversions account for every stereo sample.
fn exact_six_tail(frames: u64, rate: u32, stored: usize, aligned: usize) -> bool {
    let cache_rate = u64::from(crate::storage::RATE);
    let source_rate = u64::from(rate);
    let cached = (frames * cache_rate).div_ceil(source_rate);
    let back = (cached * source_rate).div_ceil(cache_rate);
    stored as u64 == 2 * cached && aligned as u64 == 2 * back
}

impl Processor {
    pub fn playback(
        &self,
        hash: &str,
        frames: u64,
        sample_rate: u32,
    ) -> Result<Option<Arc<mixless_engine::StemBuffer>>> {
        if self.model().six() {
            if sample_rate == 0 || frames == 0 {
                return Err(Error::Model("Invalid stem playback clock".into()));
            }
            crate::six::check_playback_capacity(frames)?;
        } else if sample_rate == 0 || !fits_four(frames) {
            return Err(Error::Model(
                "Track exceeds the 512 MiB stem playback limit per deck".into(),
            ));
        }
        let duration = frames as f32 / sample_rate as f32;
        // No lock or wait on a concurrent separation job. Each generation
        // publishes a new immutable directory.
        let Some((root, manifest)) = self.cached_manifest(hash, duration)? else {
            return Ok(None);
        };
        let version = manifest.analysis.version;
        let origin = cache::Identity::detect(&manifest.analysis);
        let align = |samples: Vec<f32>| -> Result<Vec<f32>> {
            let stored = samples.len();
            let mut aligned = if sample_rate == crate::storage::RATE {
                samples
            } else {
                crate::resample::convert(&samples, 2, crate::storage::RATE, sample_rate)
            };
            if aligned.len().abs_diff(frames as usize * 2) > 4
                && !(version == crate::six::VERSION
                    && exact_six_tail(frames, sample_rate, stored, aligned.len()))
            {
                return Err(Error::Model("Stem duration alignment mismatch".into()));
            }
            // Padding just one stereo frame must not double the retained
            // capacity of every parallel six-stem decode.
            if version == crate::six::VERSION && frames as usize * 2 > aligned.len() {
                aligned.reserve_exact(frames as usize * 2 - aligned.len());
            }
            aligned.resize(frames as usize * 2, 0.);
            Ok(aligned)
        };
        let audio = if manifest.format().is_solid_bank() {
            let indices: &[usize] = match version {
                1 => &[0, 1],
                2 => &[0, 1, 3],
                _ => &[0, 1, 2, 3, 4],
            };
            let decoded = cache::selected_audio(&root, &manifest, indices, &|| true).inspect_err(
                |error| {
                    if matches!(error, Error::DamagedAudio) {
                        cache::recheck_audio(&root);
                    }
                },
            )?;
            let mut lanes = decoded.into_iter();
            if version == 1 {
                mixless_engine::StemBuffer::new(
                    sample_rate,
                    align(lanes.next().unwrap())?,
                    align(lanes.next().unwrap())?,
                )
            } else if version == 2 {
                mixless_engine::StemBuffer::with_bass(
                    sample_rate,
                    align(lanes.next().unwrap())?,
                    align(lanes.next().unwrap())?,
                    align(lanes.next().unwrap())?,
                )
            } else if sample_rate == crate::storage::RATE {
                let v = align(lanes.next().unwrap())?;
                let d = align(lanes.next().unwrap())?;
                let b = align(lanes.next().unwrap())?;
                let k = align(lanes.next().unwrap())?;
                let s = align(lanes.next().unwrap())?;
                mixless_engine::StemBuffer::six(sample_rate, v, d, b, k, s)
            } else {
                let raw: [Vec<f32>; 5] = lanes
                    .collect::<Vec<_>>()
                    .try_into()
                    .map_err(|_| Error::Model("Incomplete six-stem bank".into()))?;
                let [v, d, b, k, s] = read_six(sample_rate, &|i| {
                    let stored = raw[i].len();
                    let mut aligned = crate::resample::convert(&raw[i], 2, 44100, sample_rate);
                    if aligned.len().abs_diff(frames as usize * 2) > 4
                        && !exact_six_tail(frames, sample_rate, stored, aligned.len())
                    {
                        return Err(Error::Model("Stem duration alignment mismatch".into()));
                    }
                    if frames as usize * 2 > aligned.len() {
                        aligned.reserve_exact(frames as usize * 2 - aligned.len());
                    }
                    aligned.resize(frames as usize * 2, 0.);
                    Ok(aligned)
                })?;
                mixless_engine::StemBuffer::six(sample_rate, v, d, b, k, s)
            }
        } else {
            let read = |index: usize| -> Result<Vec<f32>> {
                align(cache::audio(&root, &manifest, index, &|| true)?)
            };
            if version == 1 {
                let (v, d) = std::thread::scope(|scope| {
                    let drums = scope.spawn(|| read(1));
                    let vocals = read(0);
                    (vocals, drums.join().expect("drums stem decode thread"))
                });
                mixless_engine::StemBuffer::new(sample_rate, v?, d?)
            } else if version == 2 {
                let (v, d, b) = std::thread::scope(|scope| {
                    let drums = scope.spawn(|| read(1));
                    let bass = scope.spawn(|| read(3));
                    let vocals = read(0);
                    (
                        vocals,
                        drums.join().expect("drums stem decode thread"),
                        bass.join().expect("bass stem decode thread"),
                    )
                });
                mixless_engine::StemBuffer::with_bass(sample_rate, v?, d?, b?)
            } else {
                let [v, d, b, k, s] = read_six(sample_rate, &read).inspect_err(|error| {
                    if matches!(error, Error::DamagedAudio) {
                        cache::recheck_audio(&root);
                    }
                })?;
                mixless_engine::StemBuffer::six(sample_rate, v, d, b, k, s)
            }
        }
        .map_err(|e| Error::Model(e.into()))?;
        let audio = match origin {
            Some(id) if id.0.six() => audio.with_origin(id.0),
            _ => audio,
        };
        Ok(Some(Arc::new(audio)))
    }
}

/// Five independent files feed the six-lane residual mixer. Borrow up to
/// two utility workers for an ordinary deck load. When resampling upward,
/// finish the first four lanes before allocating the final scratch buffer.
/// Downsampling stays serial because each input is larger than its output.
fn read_six(
    rate: u32,
    read: &(impl Fn(usize) -> Result<Vec<f32>> + Sync),
) -> Result<[Vec<f32>; 5]> {
    use crate::storage::RATE;
    use mixless_protocol::BackgroundWorkers;
    use std::thread::{self, Builder, ScopedJoinHandle};
    type Pair = Result<(Vec<f32>, Vec<f32>)>;
    let serial = || Ok([read(0)?, read(1)?, read(2)?, read(3)?, read(4)?]);
    if rate < RATE {
        return serial();
    }
    thread::scope(|scope| {
        let launch = |a, b| {
            let permit = BackgroundWorkers::try_acquire_helper()?;
            Builder::new()
                .name("stem-decode".into())
                .spawn_scoped(scope, move || -> Pair {
                    let _permit = permit;
                    crate::priority::background();
                    Ok((read(a)?, read(b)?))
                })
                .ok()
        };
        let join = |job: ScopedJoinHandle<'_, Pair>| {
            job.join()
                .map_err(|_| Error::Model("Stem decoder stopped".into()))?
        };
        let Some(left) = launch(0, 3) else {
            return serial();
        };
        if rate == RATE {
            if let Some(right) = launch(1, 4) {
                let bass = read(2);
                let a = join(left);
                let (drums, sfx) = join(right)?;
                let (vocals, keys) = a?;
                return Ok([vocals, drums, bass?, keys, sfx]);
            }
        }
        let rhythm = read(1).and_then(|d| Ok((d, read(2)?)));
        let (vocals, keys) = join(left)?;
        let (drums, bass) = rhythm?;
        Ok([vocals, drums, bass, keys, read(4)?])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loading_preserves_lane_order_and_rejects_a_failed_lane_at_every_rate() {
        for rate in [32000, 44100, 48000] {
            let lanes = read_six(rate, &|lane| Ok(vec![lane as f32])).unwrap();
            assert_eq!(lanes.map(|v| v[0]), [0., 1., 2., 3., 4.]);
            for failed in 0..5 {
                let result = read_six(rate, &|lane| {
                    if lane == failed {
                        Err(Error::Cancelled)
                    } else {
                        Ok(vec![lane as f32])
                    }
                });
                assert!(matches!(result, Err(Error::Cancelled)));
            }
        }
    }
}
