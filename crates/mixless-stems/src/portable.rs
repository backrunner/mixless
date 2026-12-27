//! Cache transfer is available on every platform and never loads a model.
use crate::{cache, Error, Processor, Result};
use std::{fs, path::Path};

pub const FILES: [&str; 5] = [
    "analysis.json",
    "vocals.wav",
    "drums.wav",
    "instruments.wav",
    "bass.wav",
];

pub const SIX_FILES: [&str; 6] = [
    "analysis.json",
    "vocals.wav",
    "drums.wav",
    "bass.wav",
    "keys.wav",
    "sfx.wav",
];

impl Processor {
    /// Canonical names derived only from the validated format enum. The manifest
    /// never supplies paths; legacy caches use the original float WAV names.
    pub fn portable_files(path: &Path) -> Result<Vec<String>> {
        let manifest = cache::manifest(path)?;
        if !crate::is_current(&manifest.analysis)
            || manifest.storage.as_ref().is_some_and(|s| {
                !s.valid(manifest.analysis.duration_sec, manifest.analysis.version)
            })
        {
            return Err(Error::Model("Invalid stem storage metadata".into()));
        }
        Ok(manifest.files())
    }

    pub fn with_portable_cache<T>(
        &self,
        hash: &str,
        duration: f32,
        active: &impl Fn() -> bool,
        read: impl FnOnce(&Path) -> T,
    ) -> Result<Option<T>> {
        fs::create_dir_all(&self.cache)?;
        let _shared = crate::lock::acquire_shared(&self.cache.join(".analysis.lock"), active)?;
        // Lock the entry we actually export. With no evidence yet, a
        // six-stem recording may be cached under the other checkpoint.
        // Export only complete layouts, with independent bass.
        for id in self.readers().filter(|id| id.1 != 1) {
            let key = id.key(hash);
            let _content = crate::lock::acquire(&self.cache.join(format!(".{key}.lock")), active)?;
            let path = self.cache.join(key);
            if id.read(&path, duration)?.is_some() {
                return Ok(Some(read(&path)));
            }
        }
        Ok(None)
    }

    pub fn validate_portable_cache(
        path: &Path,
        duration: f32,
        active: &impl Fn() -> bool,
    ) -> Result<()> {
        crate::check(active)?;
        let version = cache::manifest(path)?.analysis.version;
        if version == 1 || cache::read_version(path, duration, version)?.is_none() {
            return Err(Error::Model(
                "Package contains incompatible or incomplete stems".into(),
            ));
        }
        let manifest = cache::manifest(path)?;
        if manifest.format().is_solid_bank() {
            let indices: Vec<usize> = (0..manifest.names().len()).collect();
            for pcm in cache::selected_audio(path, &manifest, &indices, active)? {
                if (pcm.len() as f64 / 2. - duration as f64 * 44100.).abs() > 4. {
                    return Err(Error::Model(
                        "Package stem duration is not aligned with its track".into(),
                    ));
                }
            }
        } else {
            for index in 0..manifest.names().len() {
                // Use the same strict decoder and integrity checks as playback.
                let pcm = cache::audio(path, &manifest, index, active)?;
                if (pcm.len() as f64 / 2. - duration as f64 * 44100.).abs() > 4. {
                    return Err(Error::Model(
                        "Package stem duration is not aligned with its track".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn install_portable_cache(
        &self,
        hash: &str,
        duration: f32,
        source: &Path,
        active: &impl Fn() -> bool,
    ) -> Result<()> {
        Self::validate_portable_cache(source, duration, active)?;
        let analysis = cache::manifest(source)?.analysis;
        let id = cache::Identity::detect(&analysis)
            .ok_or_else(|| Error::Model("Unknown separation model".into()))?;
        let processor = self.select(id.0);
        fs::create_dir_all(&processor.cache)?;
        let _shared = crate::lock::acquire_shared(&processor.cache.join(".analysis.lock"), active)?;
        let _content = crate::lock::acquire(
            &processor.cache.join(format!(".{}.lock", id.key(hash))),
            active,
        )?;
        let target = processor.cache.join(id.key(hash));
        if id.read(&target, duration)?.is_some() {
            return Ok(());
        }
        let staging = tempfile::Builder::new()
            .prefix(".import-")
            .tempdir_in(&processor.cache)?;
        for name in Self::portable_files(source)? {
            crate::check(active)?;
            fs::copy(source.join(&name), staging.path().join(&name))?;
            fs::File::open(staging.path().join(name))?.sync_all()?;
        }
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        fs::rename(staging.path(), target)?;
        #[cfg(unix)]
        fs::File::open(&processor.cache)?.sync_all()?;
        Ok(())
    }
}
