//! Offline native inference. Never call from the UI or audio callback.
mod cache;
#[cfg(stems_ort)]
mod deformer;
pub mod six;
pub use mixless_protocol::StemModel;
mod codec;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod coreml;
mod evidence;
mod lock;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod mlx_graph;
mod models;
#[cfg(stems_ort)]
mod notes;
#[cfg(stems_ort)]
mod pipeline;
mod playback;
mod portable;
mod priority;
mod processor;
mod resample;
#[cfg(stems_ort)]
mod resources;
#[cfg(stems_ort)]
pub use resources::{recommendation, six_stems_supported};
#[cfg(not(stems_ort))]
pub fn six_stems_supported() -> bool {
    false
}
#[cfg(not(stems_ort))]
pub fn recommendation(_: f32) -> StemModel {
    StemModel::Four
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod runtime;
#[cfg(stems_ort)]
mod separation;
#[cfg(stems_ort)]
mod session;
#[cfg(stems_ort)]
mod spectral;
mod storage;
#[cfg(stems_ort)]
mod worker;
pub use evidence::VERSION;
pub use portable::{FILES as PORTABLE_FILES, SIX_FILES as SIX_PORTABLE_FILES};
pub use processor::Processor;
pub use storage::{StorageFormat, SIX_STORAGE_VERSION, STORAGE_VERSION};

/// Suppress the native ORT uploader before the first environment is created.
/// The runtime API alone acts too late to prevent startup and shutdown work.
/// Launch Services and Cargo set this for the bundle and test harnesses.
/// Directly invoked binaries must do it themselves.
///
/// # Safety
/// Call at process entry, before starting any threads or using ONNX Runtime.
/// Never change the environment from a model worker.
pub unsafe fn disable_inference_telemetry() {
    #[cfg(stems_ort)]
    if std::env::var("ORT_DISABLE_TELEMETRY").as_deref() != Ok("1") {
        // SAFETY: the caller guarantees single-threaded process startup.
        unsafe { std::env::set_var("ORT_DISABLE_TELEMETRY", "1") };
    }
}

/// False on Intel macOS: no ONNX Runtime build exists for
/// x86_64-apple-darwin, so separation jobs fail there — cached stems and
/// cached analyses still load and play.
pub fn inference_supported() -> bool {
    cfg!(stems_ort)
}

/// Load and execute both bundled sessions without network or model cache writes.
/// Used by the packaged-app release check, including from a read-only DMG.
pub fn verify_bundled_models(dir: &std::path::Path) -> Result<()> {
    #[cfg(stems_ort)]
    {
        let mut inference =
            Inference::load_with_cache(dir, Some(dir), false, None, &mut |_| {}, &|| true)?;
        run_verification_smoke(&mut inference)
    }
    #[cfg(not(stems_ort))]
    {
        let _ = dir;
        Err(Error::Model(
            "Stem separation requires Apple Silicon".into(),
        ))
    }
}

/// Download pinned models into `model_dir`, verify their checksums, and load
/// and execute both native inference sessions. Used to verify the standard
/// (non-bundled) distribution end-to-end.
pub fn verify_downloaded_models(
    model_dir: &std::path::Path,
    cache_dir: &std::path::Path,
) -> Result<()> {
    #[cfg(stems_ort)]
    {
        let mut inference = Inference::load_with_cache(
            model_dir,
            None,
            true,
            Some(cache_dir),
            &mut |_| {},
            &|| true,
        )?;
        run_verification_smoke(&mut inference)
    }
    #[cfg(not(stems_ort))]
    {
        let _ = (model_dir, cache_dir);
        Err(Error::Model(
            "Stem separation requires Apple Silicon".into(),
        ))
    }
}

#[cfg(stems_ort)]
fn run_verification_smoke(inference: &mut Inference) -> Result<()> {
    inference.separator.run_inputs(
        vec![
            (
                "spec_real".into(),
                ort::value::Tensor::from_array((
                    [1usize, 2, spectral::BINS, spectral::STEPS],
                    vec![0.; spectral::SPECTRUM],
                ))?,
            ),
            (
                "spec_imag".into(),
                ort::value::Tensor::from_array((
                    [1usize, 2, spectral::BINS, spectral::STEPS],
                    vec![0.; spectral::SPECTRUM],
                ))?,
            ),
        ],
        &["out_spec_real", "out_spec_imag"],
        &|| true,
    )?;
    inference.notes.run(
        "serving_default_input_2:0",
        ort::value::Tensor::from_array(([1usize, 43844, 1], vec![0f32; 43844]))?,
        &[
            "StatefulPartitionedCall:0",
            "StatefulPartitionedCall:1",
            "StatefulPartitionedCall:2",
        ],
        &|| true,
    )?;
    eprintln!(
        "Verified native model execution: {:?}",
        inference.backends()
    );
    Ok(())
}

pub fn is_current(analysis: &mixless_protocol::StemAnalysis) -> bool {
    if analysis.version == six::VERSION {
        return six::compatible(analysis);
    }
    analysis.version == VERSION
        && analysis.separator_sha256 == models::SEPARATOR_HASH
        && analysis.notes_sha256 == models::NOTES_HASH
        && analysis.valid(analysis.duration_sec)
}

/// v2 adds bass PCM, but preserves the v1 combined-instrument measurements.
/// Rebuilding PCM must not apply those measurements to adjusted bars twice.
pub fn compatible_evidence(analysis: &mixless_protocol::StemAnalysis) -> bool {
    if analysis.version == six::VERSION {
        return six::compatible(analysis);
    }
    matches!(analysis.version, 1 | 2)
        && analysis.separator_sha256 == models::SEPARATOR_HASH
        && analysis.notes_sha256 == models::NOTES_HASH
        && analysis.valid(analysis.duration_sec)
}

#[cfg(stems_ort)]
use std::path::Path;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Wav(#[from] hound::Error),
    #[error("{0}")]
    Model(String),
    #[error("Cached stem audio failed verification")]
    DamagedAudio,
    #[error("Metal inference failed: {0}")]
    Accelerator(String),
    #[error("Insufficient resources for the selected stem model")]
    Capacity(StemModel),
    #[error("Analysis cancelled")]
    Cancelled,
}
#[cfg(stems_ort)]
impl<T> From<ort::Error<T>> for Error {
    fn from(error: ort::Error<T>) -> Self {
        Self::Model(format!("Inference: {error}"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    WaitingForResources,
    Downloading { model: String, percent: u8 },
    Loading,
    Separating(u8),
    Notes { stem: &'static str, percent: u8 },
    Saving,
}

pub(crate) fn check(active: &impl Fn() -> bool) -> Result<()> {
    if active() {
        Ok(())
    } else {
        Err(Error::Cancelled)
    }
}

#[cfg(stems_ort)]
pub struct Inference {
    separator: worker::ModelSession,
    notes: worker::ModelSession,
    threads: usize,
}

pub struct Stems {
    /// Interleaved stereo at 44.1 kHz, in vocals / drums / instruments order.
    pub audio: [Vec<f32>; 3],
    /// Independent bass output from the same graph, also included in audio[2] for evidence.
    pub bass: Vec<f32>,
    pub residual_rms: f32,
}

#[cfg(stems_ort)]
impl Inference {
    fn configured_threads() -> usize {
        std::env::var("MIXLESS_ORT_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(mixless_protocol::BackgroundWorkers::detected().inference_threads)
            .clamp(1, 16)
    }
    pub fn load(
        model_dir: &Path,
        bundled: Option<&Path>,
        download: bool,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        Self::load_with_cache(
            model_dir,
            bundled,
            download,
            Some(&model_dir.join(".coreml")),
            progress,
            active,
        )
    }

    pub(crate) fn load_with_cache(
        model_dir: &Path,
        bundled: Option<&Path>,
        download: bool,
        coreml_cache: Option<&Path>,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        let paths = models::ensure(model_dir, bundled, download, progress, active)?;
        Self::from_paths(paths, coreml_cache, progress, active)
    }

    fn from_paths(
        paths: models::Paths,
        coreml_cache: Option<&Path>,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        let backend = session::Backend::environment()?;
        progress(Progress::Loading);
        // Each pooled session gets a share of the same CPU budget as basic
        // analysis; the override remains available for throughput benchmarks.
        let intra = Self::configured_threads();
        tracing::info!(threads = intra, "Loading stem inference sessions");
        let separator = worker::ModelSession::load(
            &paths.separators[0],
            intra,
            "separator-bs-roformer",
            backend,
            coreml_cache,
            active,
        )?;
        check(active)?;
        let notes = worker::ModelSession::load(
            &paths.notes,
            intra,
            "notes",
            backend,
            coreml_cache,
            active,
        )?;
        Ok(Self {
            separator,
            notes,
            threads: intra,
        })
    }

    /// Current session backends; accelerated providers also delegate unsupported nodes to CPU.
    pub fn backends(&self) -> (&'static str, &'static str) {
        (self.separator.backend(), self.notes.backend())
    }

    /// Flush optional ORT profiles for provider assignment and timing diagnostics.
    pub fn finish_profiling(&mut self) -> Result<Vec<String>> {
        Ok([
            self.separator.finish_profiling()?,
            self.notes.finish_profiling()?,
        ]
        .into_iter()
        .flatten()
        .collect())
    }
}
