//! Loading/resampling only, off the UI and audio callback; never starts inference.
use crate::{cache, Error, Processor, Result};
use std::sync::Arc;

impl Processor {
    pub fn playback(
        &self,
        hash: &str,
        frames: u64,
        sample_rate: u32,
    ) -> Result<Option<Arc<mixless_engine::StemBuffer>>> {
        // Keep memory bounded to two loaded decks, not a whole playlist of PCM.
        const MAX_BYTES: u64 = 512 * 1024 * 1024;
        if sample_rate == 0 || frames.saturating_mul(24) > MAX_BYTES {
            return Err(Error::Model(
                "Track exceeds the 512 MiB stem playback limit per deck".into(),
            ));
        }
        let duration = frames as f32 / sample_rate as f32;
        let mut root = self.cache_path(hash);
        let mut legacy = false;
        let mut manifest = cache::validated_manifest(&root, duration, crate::evidence::VERSION)?;
        if manifest.is_none() && !crate::inference_supported() {
            root = self.cache.join(cache::key_version(hash, 1));
            legacy = true;
            manifest = cache::validated_manifest(&root, duration, 1)?;
        }
        if !root.parent().is_some_and(|p| p.is_dir()) {
            return Ok(None);
        }
        // Immutable cache files are published by rename. Never wait behind the
        // process-wide inference lock: a cache miss must not delay AutoMix.
        let Some(manifest) = manifest else {
            return Ok(None);
        };
        let read = |index: usize| -> Result<Vec<f32>> {
            let samples = cache::audio(&root, &manifest, index, &|| true)?;
            let mut aligned = if sample_rate == 44_100 {
                samples
            } else {
                crate::resample::convert(&samples, 2, 44_100, sample_rate)
            };
            if aligned.len().abs_diff(frames as usize * 2) > 4 {
                return Err(Error::Model("Stem duration alignment mismatch".into()));
            }
            aligned.resize(frames as usize * 2, 0.);
            Ok(aligned)
        };
        // Decode and 64-tap resample all required stems concurrently across worker threads.
        let audio = if legacy {
            let (v, d) = std::thread::scope(|scope| {
                let drums = scope.spawn(|| read(1));
                let vocals = read(0);
                (vocals, drums.join().expect("drums stem decode thread"))
            });
            mixless_engine::StemBuffer::new(sample_rate, v?, d?)
        } else {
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
        }
        .map_err(|e| Error::Model(e.into()))?;
        Ok(Some(Arc::new(audio)))
    }
}
