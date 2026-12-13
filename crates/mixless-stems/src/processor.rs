#[cfg(stems_ort)]
use crate::Inference;
use crate::{cache, check, Error, Progress, Result};
use mixless_protocol::StemAnalysis;
#[cfg(stems_ort)]
use mixless_protocol::{StemKind, StemNote};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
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

/// A bounded pool of independent model sessions; waiting jobs do not decode PCM.
pub struct Processor {
    models: PathBuf,
    bundled_models: Option<PathBuf>,
    pub(crate) cache: PathBuf,
    #[cfg_attr(not(stems_ort), allow(dead_code))]
    download: bool,
    states: Vec<Mutex<State>>,
    storage: Mutex<crate::StorageFormat>,
}
#[derive(Default)]
struct State {
    #[cfg(stems_ort)]
    inference: Option<Inference>,
    failed: Option<(Instant, String)>,
}

impl Processor {
    pub fn new(models: PathBuf, cache: PathBuf, download: bool) -> Self {
        Self {
            models,
            bundled_models: None,
            cache,
            download,
            storage: Mutex::new(crate::StorageFormat::default()),
            states: (0..mixless_protocol::BackgroundWorkers::detected().stems)
                .map(|_| Mutex::new(State::default()))
                .collect(),
        }
    }
    /// Applies to newly generated cache entries; existing audio stays immutable.
    pub fn set_storage_format(&self, format: crate::StorageFormat) {
        *self.storage.lock().expect("stem storage format") = format;
    }
    pub fn storage_format(&self) -> crate::StorageFormat {
        *self.storage.lock().expect("stem storage format")
    }
    pub fn parallelism(&self) -> usize {
        self.states.len()
    }

    /// Prefer immutable app resources; cache cleanup only touches downloads.
    pub fn with_bundled_models(mut self, dir: Option<PathBuf>) -> Self {
        self.bundled_models = dir;
        self
    }

    pub fn has_bundled_models(&self) -> bool {
        self.bundled_models.is_some()
    }

    /// Cheap non-hashing check for UI readiness (bundled or already downloaded).
    pub fn models_ready(&self) -> bool {
        #[cfg(stems_ort)]
        {
            crate::models::all_present(&self.models, self.bundled_models.as_deref())
        }
        #[cfg(not(stems_ort))]
        {
            false
        }
    }

    /// Ensure verified models are available on disk without running audio
    /// separation. Standard builds download into `model_dir`; bundled builds
    /// verify the read-only app weights offline.
    pub fn prepare_models(
        &self,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<()> {
        #[cfg(stems_ort)]
        {
            crate::models::ensure(
                &self.models,
                self.bundled_models.as_deref(),
                self.download,
                progress,
                active,
            )?;
            self.retry();
            Ok(())
        }
        #[cfg(not(stems_ort))]
        {
            let _ = (progress, active);
            Err(Error::Model(
                "Stem separation requires Apple Silicon".into(),
            ))
        }
    }

    pub fn cache_path(&self, content_hash: &str) -> PathBuf {
        self.cache.join(cache::key(content_hash))
    }
    pub fn cached(&self, content_hash: &str, duration: f32) -> Result<Option<StemAnalysis>> {
        let current = cache::read(&self.cache_path(content_hash), duration)?;
        if current.is_none() && !crate::inference_supported() {
            cache::read_legacy(
                &self.cache.join(cache::key_version(content_hash, 1)),
                duration,
            )
        } else {
            Ok(current)
        }
    }
    pub fn analyze(
        &self,
        content_hash: &str,
        duration: f32,
        load: impl FnOnce() -> Result<Arc<mixless_engine::AudioBuffer>>,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<StemAnalysis> {
        crate::priority::background();
        check(active)?;
        if let Some(a) = self.cached(content_hash, duration)? {
            return Ok(a);
        }
        self.run(content_hash, duration, load, progress, active)
    }

    #[cfg(stems_ort)]
    fn run(
        &self,
        content_hash: &str,
        duration: f32,
        load: impl FnOnce() -> Result<Arc<mixless_engine::AudioBuffer>>,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<StemAnalysis> {
        std::fs::create_dir_all(&self.cache)?;
        // Different content can run concurrently. Same-content jobs coalesce
        // across workers/processes, and cache cleanup waits for all publishers.
        let _process = crate::lock::acquire_shared(&self.cache.join(".analysis.lock"), active)?;
        let _content = crate::lock::acquire(
            &self
                .cache
                .join(format!(".{}.lock", cache::key(content_hash))),
            active,
        )?;
        if let Some(a) = self.cached(content_hash, duration)? {
            return Ok(a);
        }
        if !duration.is_finite() || duration > 20. * 60. || duration <= 0. {
            return Err(Error::Model(
                "Deep analysis supports tracks up to 20 minutes".into(),
            ));
        }
        // A loaded session can keep serving its recording even if model files
        // were removed. Busy slots are resolved by the normal cancellable wait.
        let has_session = self.states.iter().any(|slot| match slot.try_lock() {
            Ok(state) => state.inference.is_some(),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(_) => false,
        });
        if !has_session {
            crate::models::check_presence(
                &self.models,
                self.bundled_models.as_deref(),
                self.download,
            )?;
            // Download and verify weights before reserving RAM, CPU or session
            // slots so network transfers never starve basic track analysis or
            // stack memory reservations across queued stem workers.
            if self.bundled_models.is_none() && self.download {
                crate::models::ensure(&self.models, None, true, progress, active)?;
            }
        }
        let mut waiting = false;
        let _memory = crate::resources::acquire(duration, active, || {
            if !waiting {
                progress(Progress::WaitingForResources);
                waiting = true;
            }
            self.release_models();
        })?;
        let mut state = loop {
            check(active)?;
            let mut available = None;
            for slot in &self.states {
                match slot.try_lock() {
                    Ok(state) => {
                        available = Some(state);
                        break;
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {}
                    Err(_) => return Err(Error::Model("Model worker lock poisoned".into())),
                }
            }
            if let Some(state) = available {
                break state;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        if let Some((at, error)) = &state.failed {
            if at.elapsed().as_secs() < 60 {
                return Err(Error::Model(error.clone()));
            }
        }
        // Model initialization also consumes CPU and memory. Reserve its CPU
        // share before loading, not only before the first prediction.
        let threads = state
            .inference
            .as_ref()
            .map_or_else(Inference::configured_threads, |i| i.threads);
        let _cpu = mixless_protocol::BackgroundWorkers::acquire_cpu(threads, active)
            .ok_or(Error::Cancelled)?;
        cache::reserve(&self.cache, (duration as f64 * 44100. * 32.).ceil() as u64)?;
        if state.inference.is_none() {
            match Inference::load_with_cache(
                &self.models,
                self.bundled_models.as_deref(),
                self.download,
                Some(&self.cache.join(".coreml")),
                progress,
                active,
            ) {
                Ok(i) => {
                    state.inference = Some(i);
                    state.failed = None;
                }
                Err(e) => {
                    if !matches!(e, Error::Cancelled) {
                        state.failed = Some((Instant::now(), e.to_string()));
                    }
                    return Err(e);
                }
            }
        }
        check(active)?;
        let inference = state.inference.as_mut().unwrap();
        let audio = load()?;
        if (audio.frames as f64 / audio.sample_rate.max(1) as f64 - duration as f64).abs() > 0.05 {
            return Err(Error::Model(
                "Audio duration changed before separation".into(),
            ));
        }
        let format = self.storage_format();
        let stems = inference.separate(&audio.samples, audio.sample_rate, progress, active)?;
        drop(audio);
        let path = self.cache_path(content_hash);
        // Overlap 4-stem parallel audio staging (into a private `.partial` tempdir)
        // with Basic Pitch GPU transcription and spectral evidence extraction.
        // Nothing is published until `analysis.valid(duration)` passes.
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let bg_active = || !cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let fg_active = || {
            if active() {
                true
            } else {
                cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                false
            }
        };
        let (analysis_res, staged_res) = std::thread::scope(|scope| {
            let stage = scope.spawn(|| cache::stage_audio(&path, &stems, format, &bg_active));
            let res = (|| -> Result<StemAnalysis> {
                let mut notes = Vec::new();
                for (index, name, stem) in [
                    (0, "vocals", StemKind::Vocals),
                    (2, "instruments", StemKind::Instruments),
                ] {
                    notes.extend(
                        inference
                            .transcribe(&stems.audio[index], name, progress, &fg_active)?
                            .into_iter()
                            .map(|n| StemNote {
                                stem,
                                start_sec: n.start_sec,
                                end_sec: n.end_sec,
                                midi: n.midi,
                                confidence: n.confidence,
                            }),
                    );
                }
                let analysis = crate::evidence::extract(&stems, notes);
                if !analysis.valid(duration) {
                    return Err(Error::Model("Incomplete or invalid stem analysis".into()));
                }
                Ok(analysis)
            })();
            if res.is_err() {
                cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            (res, stage.join().expect("stem audio staging thread"))
        });
        let analysis = analysis_res?;
        check(active)?;
        progress(Progress::Saving);
        cache::commit_staged(&path, staged_res?, &analysis, active)?;
        Ok(analysis)
    }

    #[cfg(not(stems_ort))]
    fn run(
        &self,
        content_hash: &str,
        duration: f32,
        load: impl FnOnce() -> Result<Arc<mixless_engine::AudioBuffer>>,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<StemAnalysis> {
        let _ = (content_hash, duration, load, progress, active);
        Err(Error::Model(
            "Stem separation requires Apple Silicon".into(),
        ))
    }

    /// Byte total of cached stems — every entry, or only the given content
    /// hashes. Hashes may repeat across playlists, so they are deduplicated.
    pub fn cache_usage(&self, content_hashes: Option<&[String]>) -> u64 {
        match content_hashes {
            Some(hashes) => hashes
                .iter()
                .collect::<HashSet<_>>()
                .into_iter()
                .map(|hash| cache::dir_bytes(&self.cache_path(hash)))
                .sum(),
            None => cache::dir_bytes(&self.cache),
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
                    let path = self.cache_path(hash);
                    freed += cache::dir_bytes(&path);
                    if path.exists() {
                        std::fs::remove_dir_all(path)?;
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
            if entry.file_name().to_str() == Some(".models.lock") || !path.is_file() {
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
        let keep: HashSet<_> = hashes.iter().map(|h| cache::key(h)).collect();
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
    pub fn model_dir(&self) -> &Path {
        &self.models
    }
    pub fn retry(&self) {
        for slot in &self.states {
            if let Ok(mut state) = slot.try_lock() {
                state.failed = None;
            }
        }
    }
    pub fn release_models(&self) {
        #[cfg(stems_ort)]
        for slot in &self.states {
            if let Ok(mut state) = slot.try_lock() {
                state.inference = None;
            }
        }
    }
}

#[cfg(all(test, stems_ort))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Requires MIXLESS_TEST_BUNDLED_MODELS with real pinned weights; runs native inference offline"]
    fn bundled_models_analyze_new_audio_offline_after_download_cache_cleanup() {
        let bundled = PathBuf::from(
            std::env::var_os("MIXLESS_TEST_BUNDLED_MODELS").expect("model directory"),
        );
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("models");
        let processor = Processor::new(downloads.clone(), dir.path().join("stems"), false)
            .with_bundled_models(Some(bundled.clone()));
        let frames = 44100 * 8;
        let samples = (0..frames)
            .flat_map(|i| {
                let value = (i as f32 * 440. * std::f32::consts::TAU / 44100.).sin() * 0.1;
                [value, value]
            })
            .collect();
        let audio = Arc::new(mixless_engine::AudioBuffer {
            samples,
            frames: frames as u64,
            sample_rate: 44100,
            loudness: Default::default(),
        });
        let mut progress = Vec::new();
        let result = processor
            .analyze(
                "bundled-offline-smoke",
                8.,
                || Ok(audio),
                &mut |p| progress.push(p),
                &|| true,
            )
            .unwrap();
        assert!(crate::is_current(&result));
        assert!(progress.contains(&Progress::Saving));
        assert!(!progress
            .iter()
            .any(|p| matches!(p, Progress::Downloading { .. })));
        assert!(
            !downloads.exists(),
            "bundled inference must not populate downloaded models"
        );
        assert_eq!(processor.clear_models().unwrap(), 0);
        assert!(bundled
            .join(mixless_protocol::STEM_SEPARATORS[0].name)
            .is_file());
        crate::verify_bundled_models(&bundled).unwrap();
    }

    #[test]
    #[ignore = "Requires MIXLESS_TEST_BUNDLED_MODELS with real pinned weights; verifies standard HTTP download, inference and offline reuse"]
    fn standard_models_download_over_http_and_analyze_new_audio() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let source = PathBuf::from(
            std::env::var_os("MIXLESS_TEST_BUNDLED_MODELS").expect("model directory"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_dir = source.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        sock.set_nonblocking(false).unwrap();
                        sock.set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let mut req = Vec::new();
                        let mut buf = [0u8; 2048];
                        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(n) = sock.read(&mut buf) else { break };
                            if n == 0 {
                                break;
                            }
                            req.extend_from_slice(&buf[..n]);
                        }
                        let line = String::from_utf8_lossy(&req)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let target = line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .trim_start_matches('/');
                        let file_path = serve_dir.join(target);
                        if let Ok(mut file) = std::fs::File::open(&file_path) {
                            let len = file.metadata().unwrap().len();
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                            );
                            if sock.write_all(header.as_bytes()).is_ok() {
                                let _ = std::io::copy(&mut file, &mut sock);
                            }
                        } else {
                            let _ = sock.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("models");
        let cache = dir.path().join("stems");
        let prev_base = std::env::var_os("MIXLESS_MODEL_BASE_URL");
        // SAFETY: This ignored test runs with --test-threads=1 against isolated paths.
        unsafe {
            std::env::set_var("MIXLESS_MODEL_BASE_URL", format!("http://{addr}"));
        }
        let result = (|| -> Result<()> {
            let processor = Processor::new(downloads.clone(), cache.clone(), true);
            assert!(!processor.has_bundled_models());
            assert!(!processor.models_ready());

            let frames = 44100 * 8;
            let samples: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    let value = (i as f32 * 440. * std::f32::consts::TAU / 44100.).sin() * 0.1;
                    [value, value]
                })
                .collect();
            let audio = Arc::new(mixless_engine::AudioBuffer {
                samples,
                frames: frames as u64,
                sample_rate: 44100,
                loudness: Default::default(),
            });
            let mut progress = Vec::new();
            let analysis = processor.analyze(
                "standard-download-smoke",
                8.,
                || Ok(audio.clone()),
                &mut |p| progress.push(p),
                &|| true,
            )?;
            assert!(crate::is_current(&analysis));
            assert!(progress
                .iter()
                .any(|p| matches!(p, Progress::Downloading { .. })));
            assert!(processor.models_ready());

            // Verify downloaded models execute through the standard verification helper
            // and remain usable offline after the server stops.
            stop.store(true, std::sync::atomic::Ordering::Release);
            let offline =
                Processor::new(downloads.clone(), dir.path().join("stems-offline"), false);
            assert!(offline.models_ready());
            let mut offline_progress = Vec::new();
            let analysis2 = offline.analyze(
                "standard-offline-reuse",
                8.,
                || Ok(audio),
                &mut |p| offline_progress.push(p),
                &|| true,
            )?;
            assert!(crate::is_current(&analysis2));
            assert!(!offline_progress
                .iter()
                .any(|p| matches!(p, Progress::Downloading { .. })));

            assert!(offline.clear_models()? > 269_000_000);
            assert!(!offline.models_ready());
            Ok(())
        })();
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
        unsafe {
            match prev_base {
                Some(val) => std::env::set_var("MIXLESS_MODEL_BASE_URL", val),
                None => std::env::remove_var("MIXLESS_MODEL_BASE_URL"),
            }
        }
        result.unwrap();
    }
}
