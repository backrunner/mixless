mod maintenance;
#[cfg(stems_ort)]
use std::time::Duration;

use crate::StemModel;
use crate::{cache, check, Error, Progress, Result};
#[cfg(stems_ort)]
use crate::{pipeline::Pipeline, Inference};
use mixless_protocol::StemAnalysis;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

/// A bounded pool of independent model sessions; waiting jobs do not decode PCM.
#[derive(Clone)]
pub struct Processor {
    model: StemModel,
    exact: bool,
    root: PathBuf,
    models: PathBuf,
    model_root: PathBuf,
    bundled_models: Option<PathBuf>,
    pub(crate) cache: PathBuf,
    #[cfg_attr(not(stems_ort), allow(dead_code))]
    pub(crate) download: bool,
    pools: Arc<[Vec<Mutex<State>>; 3]>,
    storage: Arc<Mutex<crate::StorageFormat>>,
    six_stem_fast: Arc<AtomicBool>,
}
#[derive(Default)]
struct State {
    #[cfg(stems_ort)]
    inference: Option<Pipeline>,
    failed: Option<(Instant, String)>,
}

impl Processor {
    pub fn new(models: PathBuf, cache: PathBuf, download: bool) -> Self {
        let pool = |n: usize| (0..n).map(|_| Mutex::new(State::default())).collect();
        Self {
            model: StemModel::Four,
            exact: false,
            root: cache.clone(),
            model_root: models.clone(),
            models,
            bundled_models: None,
            cache,
            download,
            storage: Arc::new(Mutex::new(crate::StorageFormat::default())),
            six_stem_fast: Arc::new(AtomicBool::new(false)),
            pools: Arc::new([
                pool(mixless_protocol::BackgroundWorkers::detected().stems),
                pool(1),
                pool(1),
            ]),
        }
    }

    /// Capture the choice in a handle. Switching preferences never redirects
    /// an in-flight writer or mutates a session used by another job.
    pub fn select(&self, model: StemModel) -> Self {
        let cache = if model.six() {
            self.root.join("six")
        } else {
            self.root.clone()
        };
        let models = if model.six() {
            self.model_root.join("six")
        } else {
            self.model_root.clone()
        };
        Self {
            model,
            models,
            cache,
            exact: false,
            ..self.clone()
        }
    }
    pub fn model(&self) -> StemModel {
        self.model
    }

    /// Bind a reader to the recording the planner measured. A change in the
    /// preferred model only affects future inference, even if both are cached.
    pub fn for_evidence(&self, evidence: Option<&StemAnalysis>) -> Option<Self> {
        if !self.model.six() {
            return (!evidence.is_some_and(StemAnalysis::six_lanes)).then(|| self.clone());
        }
        let id = cache::Identity::detect(evidence?)?;
        if !id.0.six() {
            return None;
        }
        Some(Self {
            exact: true,
            ..self.select(id.0)
        })
    }
    #[cfg(stems_ort)]
    pub(crate) fn bundle(&self) -> Option<&Path> {
        self.bundled_models.as_deref()
    }
    pub(crate) fn identity(&self) -> cache::Identity {
        cache::Identity::current(self.model)
    }
    fn states(&self) -> &[Mutex<State>] {
        &self.pools[match self.model {
            StemModel::Four => 0,
            StemModel::DeFormerM => 1,
            StemModel::DeFormerS => 2,
        }]
    }

    /// Applies to newly generated cache entries; existing audio stays immutable.
    pub fn set_storage_format(&self, format: crate::StorageFormat) {
        *self.storage.lock().expect("stem storage format") = format;
    }
    pub fn storage_format(&self) -> crate::StorageFormat {
        *self.storage.lock().expect("stem storage format")
    }

    /// Opt-in INT8 acceleration for new six-stem separations on supported Metal 4 GPUs.
    pub fn set_six_stem_fast(&self, fast: bool) {
        let prev = self.six_stem_fast.swap(fast, Ordering::AcqRel);
        if prev != fast {
            self.select(StemModel::DeFormerM).release_models();
            self.select(StemModel::DeFormerS).release_models();
        }
    }

    pub fn six_stem_fast(&self) -> bool {
        self.six_stem_fast.load(Ordering::Acquire)
    }
    pub fn parallelism(&self) -> usize {
        self.states().len()
    }

    /// Prefer immutable app resources; cache cleanup only touches downloads.
    pub fn with_bundled_models(mut self, dir: Option<PathBuf>) -> Self {
        self.bundled_models = dir;
        self
    }

    pub fn has_bundled_models(&self) -> bool {
        !self.model.six() && self.bundled_models.is_some()
    }

    /// Cheap non-hashing check for UI readiness (bundled or already downloaded).
    pub fn models_ready(&self) -> bool {
        #[cfg(stems_ort)]
        {
            if self.model.six() {
                let model = self.model.artifact();
                return std::fs::metadata(self.models.join(model.name))
                    .is_ok_and(|m| m.is_file() && m.len() == model.max_size)
                    && self
                        .bundle()
                        .unwrap_or(&self.models)
                        .join(mixless_protocol::STEM_NOTES.name)
                        .is_file();
            }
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
            if self.model.six() {
                crate::resources::check_model(self.model, 240.)?;
                crate::models::ensure_deformer(
                    self.model,
                    &self.models,
                    self.bundle(),
                    self.download,
                    progress,
                    active,
                )?;
            } else {
                crate::models::ensure(
                    &self.models,
                    self.bundled_models.as_deref(),
                    self.download,
                    progress,
                    active,
                )?;
            }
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
        self.cache.join(self.identity().key(content_hash))
    }
    pub fn cached(&self, content_hash: &str, duration: f32) -> Result<Option<StemAnalysis>> {
        Ok(self.cached_entry(content_hash, duration)?.map(|(_, a)| a))
    }

    pub(crate) fn readers(&self) -> impl Iterator<Item = cache::Identity> + '_ {
        cache::Identity::family(self.model)
            .into_iter()
            .filter(|v| !self.exact || v.0 == self.model)
    }
    pub(crate) fn cached_manifest(
        &self,
        hash: &str,
        duration: f32,
    ) -> Result<Option<(PathBuf, crate::storage::Manifest)>> {
        for v in self.readers() {
            if v.1 == 1 && crate::inference_supported() {
                continue;
            }
            let path = self.cache.join(v.key(hash));
            if let Some(m) = v.validated_manifest(&path, duration)? {
                return Ok(Some((path, m)));
            }
        }
        Ok(None)
    }
    pub(crate) fn cached_entry(
        &self,
        hash: &str,
        duration: f32,
    ) -> Result<Option<(PathBuf, StemAnalysis)>> {
        Ok(self
            .cached_manifest(hash, duration)?
            .map(|(path, m)| (path, m.analysis)))
    }

    /// Analysis explicitly requests the current separator. Cached playback
    /// and package import can still use a compatible older generation.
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
        if let Some(a) = self
            .identity()
            .read(&self.cache_path(content_hash), duration)?
        {
            return Ok(a);
        }
        let result = self.run(content_hash, duration, load, progress, active);
        // A layout switch can request release while the model slot is busy.
        // Retry after run has dropped the slot, including cancelled inference.
        if !active() || matches!(result, Err(Error::Capacity(_))) {
            self.release_models();
        }
        result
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
                .join(format!(".{}.lock", self.identity().key(content_hash))),
            active,
        )?;
        if let Some(a) = self
            .identity()
            .read(&self.cache_path(content_hash), duration)?
        {
            return Ok(a);
        }
        if !duration.is_finite() || duration > 20. * 60. || duration <= 0. {
            return Err(Error::Model(
                "Deep analysis supports tracks up to 20 minutes".into(),
            ));
        }
        // A loaded session can keep serving its recording even if model files
        // were removed. Busy slots are resolved by the normal cancellable wait.
        let mut has_session = self.states().iter().any(|slot| match slot.try_lock() {
            Ok(state) => state.inference.is_some(),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(_) => false,
        });
        if self.model.six() {
            if has_session && crate::resources::check_model(self.model, duration).is_err() {
                // An idle MLX pool may itself be occupying the missing
                // headroom. Return it to macOS before choosing a smaller model.
                self.release_models();
                has_session = false;
            }
            crate::resources::check_model(self.model, duration)?;
        }
        if !has_session && self.model.six() {
            crate::models::ensure_deformer(
                self.model,
                &self.models,
                self.bundle(),
                self.download,
                progress,
                active,
            )?;
        } else if !has_session {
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
        let _memory = crate::resources::acquire(self.model, duration, active, || {
            if !waiting {
                progress(Progress::WaitingForResources);
                waiting = true;
            }
            self.release_models();
        })?;
        let mut state = loop {
            check(active)?;
            let mut available = None;
            for slot in self.states() {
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
            .map_or_else(Inference::configured_threads, Pipeline::threads);
        let _cpu = mixless_protocol::BackgroundWorkers::acquire_cpu(threads, active)
            .ok_or(Error::Cancelled)?;
        cache::reserve(
            &self.cache,
            (duration as f64 * 44100. * if self.model.six() { 40. } else { 32. }).ceil() as u64,
        )?;
        if self.model.six()
            && state
                .inference
                .as_ref()
                .is_some_and(|p| p.six_fast() != self.six_stem_fast())
        {
            state.inference = None;
        }
        if state.inference.is_none() {
            match Pipeline::load(self, progress, active) {
                Ok(i) => {
                    state.inference = Some(i);
                    state.failed = None;
                }
                Err(e) => {
                    if !matches!(e, Error::Cancelled | Error::Capacity(_)) {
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
        let stems = inference.separate(
            self.model,
            &audio.samples,
            audio.sample_rate,
            progress,
            active,
        )?;
        drop(audio);
        let path = self.cache_path(content_hash);
        // Overlap parallel audio staging (into a private `.partial` tempdir)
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
                let analysis = inference.evidence(&stems, progress, &fg_active)?;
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

    pub fn model_dir(&self) -> &Path {
        &self.models
    }
    pub fn retry(&self) {
        for slot in self.states() {
            if let Ok(mut state) = slot.try_lock() {
                state.failed = None;
            }
        }
    }
    pub fn release_models(&self) {
        #[cfg(stems_ort)]
        for slot in self.states() {
            if let Ok(mut state) = slot.try_lock() {
                state.inference = None;
            }
        }
    }
}

#[cfg(all(test, stems_ort))]
mod tests;
