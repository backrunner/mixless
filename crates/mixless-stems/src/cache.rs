use crate::storage::Manifest;
#[cfg(stems_ort)]
use crate::storage::{Storage, StorageFormat, LANES, NAMES, RATE};
#[cfg(stems_ort)]
use crate::{Error, Stems};
use crate::{Result, StemModel};
use mixless_protocol::StemAnalysis;
use std::{fs, path::Path};

#[derive(Clone, Copy)]
pub(crate) struct Identity(pub StemModel, pub u32);
impl Identity {
    pub(crate) fn current(model: StemModel) -> Self {
        Self(
            model,
            if model.six() {
                crate::six::VERSION
            } else {
                crate::VERSION
            },
        )
    }
    pub(crate) fn family(model: StemModel) -> [Self; 2] {
        match model {
            StemModel::Four => [Self::current(model), Self(model, 1)],
            StemModel::DeFormerM => [Self::current(model), Self::current(StemModel::DeFormerS)],
            StemModel::DeFormerS => [Self::current(model), Self::current(StemModel::DeFormerM)],
        }
    }
    pub(crate) fn detect(a: &StemAnalysis) -> Option<Self> {
        [StemModel::Four, StemModel::DeFormerM, StemModel::DeFormerS]
            .into_iter()
            .find(|m| {
                m.artifact().sha256 == a.separator_sha256
                    && if m.six() {
                        a.version == crate::six::VERSION
                    } else {
                        matches!(a.version, 1 | 2)
                    }
            })
            .map(|m| Self(m, a.version))
    }
    pub(crate) fn key(self, content: &str) -> String {
        blake3::hash(
            format!(
                "{}:{}:{}:{content}",
                self.1,
                self.0.artifact().sha256,
                crate::models::NOTES_HASH
            )
            .as_bytes(),
        )
        .to_hex()
        .to_string()
    }
    pub(crate) fn validated_manifest(self, dir: &Path, duration: f32) -> Result<Option<Manifest>> {
        validated_manifest(dir, duration, self.1)
            .map(|m| m.filter(|m| m.analysis.separator_sha256 == self.0.artifact().sha256))
    }
    pub(crate) fn read(self, dir: &Path, duration: f32) -> Result<Option<StemAnalysis>> {
        Ok(self.validated_manifest(dir, duration)?.map(|m| m.analysis))
    }
}

#[cfg(all(test, stems_ort))]
pub fn key(content: &str) -> String {
    Identity::current(StemModel::Four).key(content)
}
#[cfg(all(test, stems_ort))]
pub fn key_version(content: &str, version: u32) -> String {
    Identity(
        if version == 3 {
            StemModel::DeFormerM
        } else {
            StemModel::Four
        },
        version,
    )
    .key(content)
}
#[cfg(all(test, stems_ort))]
pub fn read(dir: &Path, duration: f32) -> Result<Option<StemAnalysis>> {
    let version = manifest(dir)
        .map(|m| m.analysis.version)
        .unwrap_or(crate::VERSION);
    read_version(dir, duration, version)
}
// A failed deck read can arrive after a new generation was published.
// Ask for a digest check on subsequent cache hits instead of deleting
// any files or unconditionally rejecting whatever now occupies the path.
const RECHECK_AUDIO: &str = ".recheck-audio";

pub(super) fn recheck_audio(dir: &Path) {
    if let Err(error) = fs::File::create_new(dir.join(RECHECK_AUDIO)) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            tracing::warn!(%error, "Cannot request stem cache verification");
        }
    }
}

pub(crate) fn read_version(
    dir: &Path,
    duration: f32,
    version: u32,
) -> Result<Option<StemAnalysis>> {
    Ok(validated_manifest(dir, duration, version)?.map(|m| m.analysis))
}

pub(crate) fn validated_manifest(
    dir: &Path,
    duration: f32,
    version: u32,
) -> Result<Option<Manifest>> {
    let data = match fs::read(dir.join("analysis.json")) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let manifest: Manifest = match serde_json::from_slice(&data) {
        Ok(a) => a,
        Err(_) => return Ok(None),
    };
    let analysis = &manifest.analysis;
    if analysis.version != version
        || !crate::compatible_evidence(analysis)
        || !analysis.valid(duration)
    {
        return Ok(None);
    }
    if let Some(storage) = &manifest.storage {
        if !storage.valid(duration, version) {
            return Ok(None);
        }
        let recheck = version == crate::six::VERSION && dir.join(RECHECK_AUDIO).is_file();
        if storage.format.is_solid_bank() {
            let path = dir.join(crate::storage::BANK_FILE);
            if fs::metadata(&path).map(|m| m.len()).ok() != Some(storage.bytes[0])
                || crate::codec::quaaudio::probe_bank(&path, manifest.names(), storage.frames)
                    .is_err()
                || (recheck && digest(&path, &|| true)? != storage.blake3[0])
            {
                return Ok(None);
            }
        } else {
            for (i, name) in manifest.files()[1..].iter().enumerate() {
                let path = dir.join(name);
                if fs::metadata(&path).map(|m| m.len()).ok() != Some(storage.bytes[i])
                    || crate::codec::probe(&path, storage.format).ok() != Some(storage.frames)
                    || (recheck && digest(&path, &|| true)? != storage.blake3[i])
                {
                    return Ok(None);
                }
            }
        }
    } else {
        // Legacy float WAV caches remain readable without being rewritten.
        for name in manifest.names() {
            let path = dir.join(format!("{name}.wav"));
            let Ok(wav) = hound::WavReader::open(&path) else {
                return Ok(None);
            };
            if wav.spec().channels != 2
                || wav.spec().sample_rate != 44100
                || wav.spec().bits_per_sample != 32
                || wav.spec().sample_format != hound::SampleFormat::Float
                || (wav.duration() as f32 / 44100. - duration).abs() > 0.05
                || fs::metadata(path)?.len() < wav.duration() as u64 * 8
            {
                return Ok(None);
            }
        }
    }
    let _ = fs::File::open(dir.join("analysis.json"))
        .and_then(|f| f.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now())));
    Ok(Some(manifest))
}

pub(crate) fn manifest(dir: &Path) -> Result<Manifest> {
    let data = fs::read(dir.join("analysis.json"))?;
    Ok(serde_json::from_slice(&data)?)
}

pub(crate) fn audio(
    dir: &Path,
    manifest: &Manifest,
    index: usize,
    active: &impl Fn() -> bool,
) -> Result<Vec<f32>> {
    if manifest.format().is_solid_bank() {
        let storage = manifest
            .storage
            .as_ref()
            .ok_or_else(|| crate::Error::Model("Missing solid bank storage metadata".into()))?;
        let six = manifest.analysis.version == crate::six::VERSION;
        if !storage.valid(manifest.analysis.duration_sec, manifest.analysis.version) {
            return Err(if six {
                crate::Error::DamagedAudio
            } else {
                crate::Error::Model("Corrupt stem cache".into())
            });
        }
        let name = *manifest
            .names()
            .get(index)
            .ok_or_else(|| crate::Error::Model("Invalid cached stem index".into()))?;
        return crate::codec::quaaudio::read_bank_one(
            &dir.join(crate::storage::BANK_FILE),
            name,
            storage.frames,
            storage.gain[index],
            storage.bytes[0],
            &storage.blake3[0],
            six,
            active,
        );
    }
    let files = manifest.files();
    let path = dir.join(
        files
            .get(index + 1)
            .ok_or_else(|| crate::Error::Model("Invalid cached stem index".into()))?,
    );
    if let Some(storage) = &manifest.storage {
        let corrupt = || {
            if manifest.analysis.version == crate::six::VERSION {
                crate::Error::DamagedAudio
            } else {
                crate::Error::Model("Corrupt stem cache".into())
            }
        };
        if !storage.valid(manifest.analysis.duration_sec, manifest.analysis.version)
            || fs::metadata(&path)?.len() != storage.bytes[index]
        {
            return Err(corrupt());
        }
        // Compressed FLAC/MP3 stems are compact (~3-12 MiB). Read once into a
        // bounded buffer to verify BLAKE3 and decode in memory without a second
        // disk read; large uncompressed WAVs still stream in 64 KiB blocks.
        const MAX_IN_MEMORY_BYTES: u64 = 32 * 1024 * 1024;
        if storage.bytes[index] <= MAX_IN_MEMORY_BYTES {
            crate::check(active)?;
            let bytes = fs::read(&path)?;
            if bytes.len() as u64 != storage.bytes[index]
                || blake3::hash(&bytes).to_hex().as_str() != storage.blake3[index]
            {
                return Err(corrupt());
            }
            return crate::codec::read_bytes(
                bytes,
                manifest.format(),
                storage.frames,
                storage.gain[index],
                active,
            );
        }
        if digest(&path, active)? != storage.blake3[index] {
            return Err(corrupt());
        }
        crate::codec::read(
            &path,
            manifest.format(),
            storage.frames,
            storage.gain[index],
            active,
        )
    } else {
        let frames = hound::WavReader::open(&path)?.duration() as u64;
        crate::codec::read(&path, manifest.format(), frames, 1., active)
    }
}

pub(crate) fn selected_audio(
    dir: &Path,
    manifest: &Manifest,
    indices: &[usize],
    active: &impl Fn() -> bool,
) -> Result<Vec<Vec<f32>>> {
    if manifest.format().is_solid_bank() {
        let storage = manifest
            .storage
            .as_ref()
            .ok_or_else(|| crate::Error::Model("Missing solid bank storage metadata".into()))?;
        let six = manifest.analysis.version == crate::six::VERSION;
        if !storage.valid(manifest.analysis.duration_sec, manifest.analysis.version) {
            return Err(if six {
                crate::Error::DamagedAudio
            } else {
                crate::Error::Model("Corrupt stem cache".into())
            });
        }
        let all_names = manifest.names();
        let mut names = Vec::with_capacity(indices.len());
        let mut gains = Vec::with_capacity(indices.len());
        for &idx in indices {
            let name = *all_names
                .get(idx)
                .ok_or_else(|| crate::Error::Model("Invalid cached stem index".into()))?;
            names.push(name);
            gains.push(storage.gain[idx]);
        }
        return crate::codec::quaaudio::read_bank(
            &dir.join(crate::storage::BANK_FILE),
            &names,
            storage.frames,
            &gains,
            storage.bytes[0],
            &storage.blake3[0],
            six,
            active,
        );
    }
    indices
        .iter()
        .map(|&idx| audio(dir, manifest, idx, active))
        .collect()
}

fn digest(path: &Path, active: &impl Fn() -> bool) -> Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut hash = blake3::Hasher::new();
    let mut block = [0; 65536];
    loop {
        crate::check(active)?;
        let count = file.read(&mut block)?;
        if count == 0 {
            break;
        }
        hash.update(&block[..count]);
    }
    Ok(hash.finalize().to_hex().to_string())
}

#[cfg(all(test, stems_ort))]
pub fn save(dir: &Path, stems: &impl CacheAudio, analysis: &StemAnalysis) -> Result<()> {
    save_as(dir, stems, analysis, StorageFormat::Wav, &|| true)
}

#[cfg(stems_ort)]
pub(crate) struct StagedAudio {
    temp: tempfile::TempDir,
    storage: Storage,
}

#[cfg(stems_ort)]
fn stage_one_stem(
    temp_dir: &Path,
    name: &str,
    samples: &[f32],
    frames: u64,
    format: StorageFormat,
    active: &impl Fn() -> bool,
) -> Result<(f32, u64, String)> {
    let path = temp_dir.join(format!("{name}.{}", format.extension()));
    let gain = crate::codec::write(&path, samples, format, active)?;
    let bytes = fs::metadata(&path)?.len();
    let hash = digest(&path, active)?;
    // Refuse to publish an encoder output that cannot be decoded with the
    // exact production timing/PCM contract, including the final samples.
    crate::codec::read(&path, format, frames, gain, active).map_err(|e| match e {
        Error::Cancelled => Error::Cancelled,
        _ => Error::Model(format!("{name}: {e}")),
    })?;
    fs::File::open(path)?.sync_all()?;
    Ok((gain, bytes, hash))
}

#[cfg(stems_ort)]
pub(crate) trait CacheAudio {
    fn sources(&self) -> Vec<(&'static str, &[f32])>;
}
#[cfg(stems_ort)]
impl CacheAudio for Stems {
    fn sources(&self) -> Vec<(&'static str, &[f32])> {
        crate::storage::LEGACY_NAMES
            .into_iter()
            .zip(self.audio.iter().chain([&self.bass]).map(Vec::as_slice))
            .collect()
    }
}
#[cfg(stems_ort)]
impl CacheAudio for crate::six::Stems {
    fn sources(&self) -> Vec<(&'static str, &[f32])> {
        NAMES
            .into_iter()
            .zip(LANES.map(|i| self.audio[i].as_slice()))
            .collect()
    }
}
#[cfg(stems_ort)]
pub(crate) fn stage_audio(
    dir: &Path,
    stems: &impl CacheAudio,
    format: StorageFormat,
    active: &impl Fn() -> bool,
) -> Result<StagedAudio> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let sources = stems.sources();
    let frames = sources[0].1.len() as u64 / 2;
    if frames == 0 || sources.iter().any(|(_, s)| s.len() != frames as usize * 2) {
        return Err(Error::Model("Invalid stem cache input".into()));
    }
    let root = dir
        .parent()
        .ok_or_else(|| Error::Model("Cache path has no parent".into()))?;
    fs::create_dir_all(root)?;
    let temp = tempfile::Builder::new()
        .prefix(".stems-")
        .suffix(".partial")
        .tempdir_in(root)?;
    let temp_path = temp.path();

    let mut storage = Storage {
        version: if sources.len() == 5 {
            crate::storage::SIX_STORAGE_VERSION
        } else {
            crate::storage::STORAGE_VERSION
        },
        format,
        frames,
        gain: Vec::new(),
        bytes: Vec::new(),
        blake3: Vec::new(),
    };
    if format.is_solid_bank() {
        let (gain, bytes, hash) = crate::codec::quaaudio::write_bank(
            &temp_path.join(crate::storage::BANK_FILE),
            &sources,
            frames,
            active,
        )?;
        storage.gain = gain;
        storage.bytes.push(bytes);
        storage.blake3.push(hash);
    } else {
        let cancelled = AtomicBool::new(false);
        let bg_active = || !cancelled.load(Ordering::Relaxed);
        let fg_active = || {
            if active() {
                true
            } else {
                cancelled.store(true, Ordering::Relaxed);
                false
            }
        };

        let encode = |i: usize| {
            stage_one_stem(
                temp_path,
                sources[i].0,
                sources[i].1,
                frames,
                format,
                &bg_active,
            )
        };
        let results = std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            for i in 1..sources.len() {
                let encode = &encode;
                jobs.push(scope.spawn(move || encode(i)));
            }
            let first = stage_one_stem(
                temp_path,
                sources[0].0,
                sources[0].1,
                frames,
                format,
                &fg_active,
            );
            if first.is_err() {
                cancelled.store(true, Ordering::Relaxed);
            }
            let mut results = vec![first];
            results.extend(
                jobs.into_iter()
                    .map(|j| j.join().expect("stem encode thread")),
            );
            results
        });

        for result in results {
            let (gain, bytes, hash) = result?;
            storage.gain.push(gain);
            storage.bytes.push(bytes);
            storage.blake3.push(hash);
        }
    }
    crate::check(active)?;
    Ok(StagedAudio { temp, storage })
}

#[cfg(stems_ort)]
pub(crate) fn commit_staged(
    dir: &Path,
    staged: StagedAudio,
    analysis: &StemAnalysis,
    active: &impl Fn() -> bool,
) -> Result<()> {
    let frames = staged.storage.frames;
    if !crate::is_current(analysis)
        || !staged
            .storage
            .valid(analysis.duration_sec, analysis.version)
        || (frames as f64 / RATE as f64 - analysis.duration_sec as f64).abs() > 0.05
    {
        return Err(Error::Model("Invalid stem cache input".into()));
    }
    let root = dir
        .parent()
        .ok_or_else(|| Error::Model("Cache path has no parent".into()))?;
    let manifest = Manifest {
        analysis: analysis.clone(),
        storage: Some(staged.storage),
    };
    fs::write(
        staged.temp.path().join("analysis.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    fs::File::open(staged.temp.path().join("analysis.json"))?.sync_all()?;
    crate::check(active)?;
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::rename(staged.temp.path(), dir)?;
    #[cfg(unix)]
    fs::File::open(root)?.sync_all()?;
    Ok(())
}

#[cfg(all(test, stems_ort))]
pub(crate) fn save_as(
    dir: &Path,
    stems: &impl CacheAudio,
    analysis: &StemAnalysis,
    format: StorageFormat,
    active: &impl Fn() -> bool,
) -> Result<()> {
    let sources = stems.sources();
    let frames = sources[0].1.len() as u64 / 2;
    if !crate::is_current(analysis)
        || frames == 0
        || (frames as f64 / RATE as f64 - analysis.duration_sec as f64).abs() > 0.05
    {
        return Err(Error::Model("Invalid stem cache input".into()));
    }
    let staged = stage_audio(dir, stems, format, active)?;
    commit_staged(dir, staged, analysis, active)
}

/// Published entries are content-keyed 64-hex directories; `.partial`
/// siblings are interrupted saves, and other files are process locks.
fn is_published(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Recursive byte total; missing or unreadable entries count as zero.
pub fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Remove published entries, stale partials and compiled CoreML models, returning freed
/// bytes. The caller holds the analysis lock, so no save can be in flight.
pub fn clear_all(root: &Path) -> Result<u64> {
    let mut freed = 0;
    for entry in fs::read_dir(root)?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_published(name) && !name.ends_with(".partial") && name != ".coreml" {
            continue;
        }
        freed += dir_bytes(&path);
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(freed)
}

/// Fail when the disk cannot hold another entry plus headroom. Cache entries
/// are never evicted automatically — cleanup is explicit, from Preferences.
#[cfg(stems_ort)]
pub fn reserve(root: &Path, bytes: u64) -> Result<()> {
    const HEADROOM: u64 = 512 * 1024 * 1024;
    if fs2::available_space(root)? > bytes + HEADROOM {
        return Ok(());
    }
    Err(Error::Model(
        "Not enough free space for the stem cache; clear space or free some in Settings > Storage"
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(stems_ort)]
    #[test]
    fn partial_corrupt_and_different_content_caches_do_not_count_as_ready() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(key("a"));
        let stems = Stems {
            audio: std::array::from_fn(|_| vec![0.; 4410]),
            bass: vec![0.; 4410],
            residual_rms: 0.,
        };
        let analysis = crate::evidence::extract(&stems, vec![]);
        save(&path, &stems, &analysis).unwrap();
        assert!(read(&path, 0.05).unwrap().is_some());
        assert!(read(&root.path().join(key("b")), 0.05).unwrap().is_none());
        assert!(read(&path, 0.1).unwrap().is_none());
        fs::OpenOptions::new()
            .write(true)
            .open(path.join("vocals.wav"))
            .unwrap()
            .set_len(100)
            .unwrap();
        assert!(read(&path, 0.05).unwrap().is_none());
    }

    #[test]
    fn usage_and_scoped_clearing_deduplicate_hashes_and_keep_locks() {
        let root = tempfile::tempdir().unwrap();
        let processor =
            crate::Processor::new(root.path().join("models"), root.path().join("cache"), false);
        for (hash, bytes) in [("aaa", 3usize), ("bbb", 5)] {
            let entry = processor.cache_path(hash);
            fs::create_dir_all(&entry).unwrap();
            fs::write(entry.join("vocals.wav"), vec![0; bytes]).unwrap();
        }
        let stale = processor.cache_path("ccc").with_extension("1.partial");
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("vocals.wav"), [0; 2]).unwrap();
        fs::write(root.path().join("cache/.analysis.lock"), b"").unwrap();
        fs::create_dir(root.path().join("cache/.coreml")).unwrap();
        fs::write(root.path().join("cache/.coreml/compiled"), [0; 11]).unwrap();

        assert_eq!(processor.cache_usage(None), 21);
        assert_eq!(
            processor.cache_usage(Some(&["aaa".into(), "aaa".into(), "none".into()])),
            3
        );
        assert_eq!(processor.clear_cache(Some(&["aaa".into()])).unwrap(), 3);
        assert!(!processor.cache_path("aaa").exists());
        assert!(root.path().join("cache/.coreml/compiled").exists());
        assert_eq!(processor.cache_usage(None), 18);
        assert_eq!(processor.clear_cache(None).unwrap(), 18);
        assert!(!root.path().join("cache/.coreml").exists());
        assert!(processor.cache_path("bbb").read_dir().is_err());
        // The process lock and a foreign file survive a full clear.
        assert!(root.path().join("cache/.analysis.lock").exists());
        assert_eq!(processor.cache_usage(None), 0);
    }

    #[test]
    fn pruning_keeps_referenced_current_cache_and_foreign_data() {
        let root = tempfile::tempdir().unwrap();
        let processor =
            crate::Processor::new(root.path().join("models"), root.path().join("cache"), false);
        for hash in ["keep", "orphan"] {
            let dir = processor.cache_path(hash);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("vocals.wav"), [0; 7]).unwrap();
        }
        let foreign = root.path().join("cache/user-folder");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("keep"), [0; 3]).unwrap();
        assert_eq!(processor.prune_cache(&["keep".into()]).unwrap(), 7);
        assert!(processor.cache_path("keep").exists());
        assert!(!processor.cache_path("orphan").exists());
        assert!(foreign.join("keep").exists());
    }

    #[test]
    fn clearing_models_removes_artifacts_and_stale_partials() {
        let root = tempfile::tempdir().unwrap();
        let models = root.path().join("models");
        fs::create_dir(&models).unwrap();
        fs::write(models.join("htdemucs-fp16.onnx"), [0; 7]).unwrap();
        fs::write(models.join(".basic-pitch.onnx.1.part"), b"xx").unwrap();
        fs::write(models.join(".models.lock"), b"").unwrap();
        let processor = crate::Processor::new(models, root.path().join("cache"), false);
        assert_eq!(processor.clear_models().unwrap(), 9);
        let remaining: Vec<_> = processor
            .model_dir()
            .read_dir()
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].file_name().to_str(), Some(".models.lock"));
    }
}
