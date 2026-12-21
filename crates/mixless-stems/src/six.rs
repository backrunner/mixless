//! Six-source inference and evidence. Only the Basic Pitch transcriber,
//! DSP codecs and model verification are shared with the four-stem pipeline.
mod evidence;
pub use evidence::VERSION;
#[cfg(stems_ort)]
pub(crate) use evidence::{extract, should_transcribe};
#[cfg(stems_ort)]
mod separation;
#[cfg(stems_ort)]
mod spectral;
#[cfg(stems_ort)]
use crate::{check, deformer, models, notes::Note, session, worker, Progress, Result, StemModel};
#[cfg(stems_ort)]
use std::path::Path;

/// Both checkpoints play five stereo f32 buffers, aligned to the original
/// sample rate. Other is the residual. Test this before starting inference
/// and when opening a cache made on a different machine.
pub fn check_playback_capacity(frames: u64) -> crate::Result<()> {
    let memory = mixless_protocol::BackgroundWorkers::memory_bytes().unwrap_or(8 << 30);
    check_capacity_on(frames, memory)
}

fn check_capacity_on(frames: u64, memory: u64) -> crate::Result<()> {
    let limit = (memory / 12).clamp(512 << 20, 1024 << 20);
    if frames.saturating_mul(5 * 2 * 4) <= limit {
        Ok(())
    } else if crate::playback::fits_four(frames) {
        Err(crate::Error::Capacity(crate::StemModel::Four))
    } else {
        // No layout can play this source. Keep the original track audible
        // without changing the preference for the rest of a prepared set.
        Err(crate::Error::Model(
            "Track exceeds the playback limit for both stem mixers".into(),
        ))
    }
}

pub fn compatible(a: &mixless_protocol::StemAnalysis) -> bool {
    a.version == VERSION
        && [
            mixless_protocol::DEFORMER_M.sha256,
            mixless_protocol::DEFORMER_S.sha256,
        ]
        .contains(&a.separator_sha256.as_str())
        && a.notes_sha256 == crate::models::NOTES_HASH
        && a.valid(a.duration_sec)
        && a.frames
            .iter()
            .all(|f| f.power.is_some() && f.bass_rms.is_some() && f.bass_band_db.is_some())
}

#[cfg(stems_ort)]
pub struct Inference {
    separator: deformer::Separator,
    pub(crate) notes: worker::ModelSession,
    pub(crate) threads: usize,
    fast_requested: bool,
}

pub struct Stems {
    /// Interleaved 44.1 kHz stereo in StemKind index order. Other is dry
    /// minus all five independent signals, including merged Keys + Piano.
    pub audio: [Vec<f32>; 6],
    pub residual_rms: f32,
}

#[cfg(stems_ort)]
impl Inference {
    pub fn load(
        model: StemModel,
        model_dir: &Path,
        bundled: Option<&Path>,
        download: bool,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        Self::load_with_fast(model, model_dir, bundled, download, false, progress, active)
    }

    pub fn load_with_fast(
        model: StemModel,
        model_dir: &Path,
        bundled: Option<&Path>,
        download: bool,
        fast: bool,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        let paths = models::ensure_deformer(model, model_dir, bundled, download, progress, active)?;
        let precision = if fast {
            deformer::MlxPrecision::FastInt8
        } else {
            deformer::MlxPrecision::Half
        };
        Self::from_paths(paths, precision, fast, progress, active)
    }

    /// Diagnostic graph for comparison with an upstream f32 render. Never
    /// selected by Processor, never downloads weights or publishes a cache.
    pub fn load_mlx_reference(model: StemModel, model_dir: &Path) -> Result<Self> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err(crate::Error::Model("MLX requires Apple Silicon".into()));
        }
        let paths = models::ensure_deformer(model, model_dir, None, false, &mut |_| {}, &|| true)?;
        Self::from_paths(
            paths,
            deformer::MlxPrecision::Float,
            false,
            &mut |_| {},
            &|| true,
        )
    }

    pub(crate) fn fast_requested(&self) -> bool {
        self.fast_requested
    }

    fn from_paths(
        paths: models::Paths,
        precision: deformer::MlxPrecision,
        fast_requested: bool,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        let backend = match precision {
            deformer::MlxPrecision::Half | deformer::MlxPrecision::FastInt8 => {
                session::Backend::environment()?
            }
            deformer::MlxPrecision::Float => session::Backend::Mlx,
        };
        progress(Progress::Loading);
        // Each pooled session gets a share of the same CPU budget as basic
        // analysis; the override remains available for throughput benchmarks.
        let intra = crate::Inference::configured_threads();
        tracing::info!(
            threads = intra,
            fast = fast_requested,
            "Loading stem inference sessions"
        );
        let separator =
            deformer::Separator::load(&paths.separators[0], backend, precision, active)?;
        check(active)?;
        let notes =
            worker::ModelSession::load(&paths.notes, intra, "notes", backend, None, active)?;
        Ok(Self {
            separator,
            notes,
            threads: intra,
            fast_requested,
        })
    }

    pub fn transcribe(
        &mut self,
        stereo: &[f32],
        stem: &'static str,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Vec<Note>> {
        self.notes.transcribe(stereo, stem, progress, active)
    }

    /// Current session backends; accelerated providers also delegate unsupported nodes to CPU.
    pub fn backends(&self) -> (&'static str, &'static str) {
        (self.separator.backend(), self.notes.backend())
    }

    /// Flush optional ORT profiles for provider assignment and timing diagnostics.
    pub fn finish_profiling(&mut self) -> Result<Vec<String>> {
        Ok([self.notes.finish_profiling()?]
            .into_iter()
            .flatten()
            .collect())
    }
}

#[cfg(test)]
mod capacity {
    use super::*;

    #[cfg(not(stems_ort))]
    #[test]
    fn without_native_inference_only_four_stems_are_offered_and_no_model_is_fetched() {
        use crate::{Processor, StemModel};
        assert!(!crate::six_stems_supported());
        let root = tempfile::tempdir().unwrap();
        let models = root.path().join("models");
        let processor = Processor::new(models.clone(), root.path().join("stems"), true);
        for seconds in [1., 240., 1200.] {
            assert_eq!(crate::recommendation(seconds), StemModel::Four);
        }
        for model in [StemModel::DeFormerM, StemModel::DeFormerS] {
            let result = processor
                .select(model)
                .prepare_models(&mut |_| panic!("unexpected download"), &|| true);
            assert!(matches!(result, Err(crate::Error::Model(_))));
            assert!(!models.exists());
        }
    }

    #[test]
    fn both_checkpoints_need_the_same_source_rate_buffers() {
        let small = 8u64 << 30;
        assert!(check_capacity_on(240 * 48_000, small).is_ok());
        let frames = 400 * 48_000;
        assert!(matches!(
            check_capacity_on(frames, small),
            Err(crate::Error::Capacity(crate::StemModel::Four))
        ));
        assert!(check_capacity_on(frames, 16 << 30).is_ok());
        assert!(matches!(
            check_capacity_on(240 * 192_000, 64 << 30),
            Err(crate::Error::Model(_))
        ));
        assert!(check_capacity_on(u64::MAX, small).is_err());
        let max = (1024 << 20) / 40;
        assert!(check_capacity_on(max, 64 << 30).is_ok());
        assert!(check_capacity_on(max + 1, 64 << 30).is_err());
    }
}
