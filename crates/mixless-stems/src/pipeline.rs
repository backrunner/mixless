//! A running job is pinned to one selected model from admission to publication.
//! Inference, note sources and evidence extraction are distinct per layout.
use crate::{cache::CacheAudio, six, Inference, Progress, Result, StemModel, Stems};
use mixless_protocol::{StemAnalysis, StemKind, StemNote};

pub(super) enum Pipeline {
    Four(Inference),
    Six(six::Inference),
}

pub(super) enum Output {
    Four(Stems),
    Six(StemModel, six::Stems),
}

impl Pipeline {
    pub fn load(
        processor: &crate::Processor,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        let model = processor.model();
        let bundle = processor.bundle();
        if model.six() {
            six::Inference::load_with_fast(
                model,
                processor.model_dir(),
                bundle,
                processor.download,
                processor.six_stem_fast(),
                progress,
                active,
            )
            .map(Self::Six)
        } else {
            Inference::load_with_cache(
                processor.model_dir(),
                bundle,
                processor.download,
                Some(&processor.cache.join(".coreml")),
                progress,
                active,
            )
            .map(Self::Four)
        }
    }

    pub fn threads(&self) -> usize {
        match self {
            Self::Four(i) => i.threads,
            Self::Six(i) => i.threads,
        }
    }

    pub fn six_fast(&self) -> bool {
        match self {
            Self::Four(_) => false,
            Self::Six(i) => i.fast_requested(),
        }
    }

    pub fn separate(
        &mut self,
        model: StemModel,
        x: &[f32],
        sr: u32,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Output> {
        match self {
            Self::Four(i) => i.separate(x, sr, progress, active).map(Output::Four),
            Self::Six(i) => crate::resources::pressure::separate(model, active, |monitored| {
                i.separate(x, sr, progress, &monitored)
                    .map(|x| Output::Six(model, x))
            }),
        }
    }

    pub fn evidence(
        &mut self,
        audio: &Output,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<StemAnalysis> {
        let session = match self {
            Self::Four(i) => &mut i.notes,
            Self::Six(i) => &mut i.notes,
        };
        let mut notes = Vec::new();
        let mut add = |values: &[f32], name: &'static str, stem: StemKind| -> Result<()> {
            notes.extend(
                session
                    .transcribe(values, name, progress, active)?
                    .into_iter()
                    .map(|n| StemNote {
                        stem,
                        start_sec: n.start_sec,
                        end_sec: n.end_sec,
                        midi: n.midi,
                        confidence: n.confidence,
                    }),
            );
            Ok(())
        };
        match audio {
            Output::Four(stems) => {
                add(&stems.audio[0], "vocals", StemKind::Vocals)?;
                add(&stems.audio[2], "instruments", StemKind::Instruments)?;
                Ok(crate::evidence::extract(stems, notes))
            }
            Output::Six(model, stems) => {
                for (stem, name) in [
                    (StemKind::Vocals, "vocals"),
                    (StemKind::Bass, "bass"),
                    (StemKind::Keys, "keys"),
                    (StemKind::Instruments, "other"),
                ] {
                    let values = &stems.audio[stem.index()];
                    if six::should_transcribe(stem, values) {
                        add(values, name, stem)?;
                    }
                }
                Ok(six::extract(*model, stems, notes))
            }
        }
    }
}

impl CacheAudio for Output {
    fn sources(&self) -> Vec<(&'static str, &[f32])> {
        match self {
            Self::Four(s) => s.sources(),
            Self::Six(_, s) => s.sources(),
        }
    }
}
