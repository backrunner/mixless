//! Keep cache cleanup and storage accounting scoped to the selected mixer.
use super::Processor;
use crate::{cache, Error, Result};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

/// Clearing waits behind an in-flight analysis, but not for a whole queue.
const LOCK_WAIT: Duration = Duration::from_secs(15);

fn busy(error: Error) -> Error {
    match error {
        Error::Cancelled => {
            Error::Model("Stem analysis is running; retry after it finishes".into())
        }
        error => error,
    }
}

impl Processor {
    /// Byte total of cached stems — every entry, or only the given content
    /// hashes. Hashes may repeat across playlists, so they are deduplicated.
    pub fn cache_usage(&self, content_hashes: Option<&[String]>) -> u64 {
        match content_hashes {
            Some(hashes) => hashes
                .iter()
                .collect::<HashSet<_>>()
                .into_iter()
                .flat_map(|hash| {
                    cache::Identity::family(self.model)
                        .map(|v| cache::dir_bytes(&self.cache.join(v.key(hash))))
                })
                .sum(),
            None => std::fs::read_dir(&self.cache)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name() != "six")
                .map(|e| cache::dir_bytes(&e.path()))
                .sum(),
        }
    }

    /// Delete cached stems — every entry, or only the given content hashes.
    /// A running analysis keeps ownership of the process lock; this waits
    /// briefly rather than interrupting it.
    pub fn clear_cache(&self, content_hashes: Option<&[String]>) -> Result<u64> {
        std::fs::create_dir_all(&self.cache)?;
        let deadline = Instant::now() + LOCK_WAIT;
        let _process = crate::lock::acquire(&self.cache.join(".analysis.lock"), &|| {
            Instant::now() < deadline
        })
        .map_err(busy)?;
        match content_hashes {
            Some(hashes) => {
                let mut freed = 0;
                for hash in hashes.iter().collect::<HashSet<_>>() {
                    for version in cache::Identity::family(self.model) {
                        let path = self.cache.join(version.key(hash));
                        freed += cache::dir_bytes(&path);
                        if path.exists() {
                            std::fs::remove_dir_all(path)?;
                        }
                    }
                }
                Ok(freed)
            }
            None => cache::clear_all(&self.cache),
        }
    }

    /// Delete downloaded inference models; they download again on next use.
    /// An already-loaded session is unaffected until it is released.
    pub fn clear_models(&self) -> Result<u64> {
        std::fs::create_dir_all(&self.models)?;
        let deadline = Instant::now() + LOCK_WAIT;
        let _lock = crate::lock::acquire(&self.models.join(".models.lock"), &|| {
            Instant::now() < deadline
        })
        .map_err(busy)?;
        let mut freed = 0;
        for entry in std::fs::read_dir(&self.models)?.flatten() {
            let path = entry.path();
            if !self.owns_download(&entry) {
                continue;
            }
            freed += entry.metadata().map(|m| m.len()).unwrap_or(0);
            std::fs::remove_file(&path)?;
        }
        self.release_models();
        Ok(freed)
    }

    /// Explicit maintenance only. Retain referenced current-model entries; remove
    /// orphaned/retired entries and abandoned staging while publishers are idle.
    pub fn prune_cache(&self, hashes: &[String]) -> Result<u64> {
        std::fs::create_dir_all(&self.cache)?;
        let until = Instant::now() + LOCK_WAIT;
        let _process = crate::lock::acquire(&self.cache.join(".analysis.lock"), &|| {
            Instant::now() < until
        })
        .map_err(busy)?;
        let keep: HashSet<_> = hashes
            .iter()
            .flat_map(|h| cache::Identity::family(self.model).map(|v| v.key(h)))
            .collect();
        let mut freed = 0;
        for entry in std::fs::read_dir(&self.cache)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let published = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
            let staged = name.starts_with(".stems-")
                || name.starts_with(".import-")
                || name.ends_with(".partial");
            if entry.file_type()?.is_dir() && ((published && !keep.contains(name)) || staged) {
                freed += cache::dir_bytes(&entry.path());
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(freed)
    }

    pub fn invalidate(&self, content_hash: &str) -> Result<()> {
        std::fs::create_dir_all(&self.cache)?;
        let _process = crate::lock::acquire(&self.cache.join(".analysis.lock"), &|| true)?;
        let path = self.cache_path(content_hash);
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        }
        self.retry();
        Ok(())
    }
    // A custom model directory may also hold checkpoints for other
    // applications. Count and remove only our downloads and resumable parts.
    fn owns_download(&self, entry: &std::fs::DirEntry) -> bool {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            return false;
        }
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            return false;
        };
        let artifact = name
            .strip_prefix('.')
            .and_then(|p| p.strip_suffix(".part"))
            .and_then(|p| p.rsplit_once('.'))
            .map_or(name, |(base, _)| base);
        if self.model.six() {
            [
                mixless_protocol::DEFORMER_M,
                mixless_protocol::DEFORMER_S,
                mixless_protocol::STEM_NOTES,
            ]
            .iter()
            .any(|m| m.name == artifact)
        } else {
            artifact == "htdemucs-fp16.onnx"
                || mixless_protocol::STEM_MODELS
                    .iter()
                    .any(|m| m.name == artifact)
        }
    }

    pub fn model_usage(&self) -> u64 {
        std::fs::read_dir(&self.models)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| self.owns_download(e))
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }
}
