//! Pinned model identities shared by runtime inference and release packaging.
#[derive(Clone, Copy)]
pub struct ModelArtifact {
    pub name: &'static str,
    pub url: &'static str,
    pub mirrors: &'static [&'static str],
    pub sha256: &'static str,
    pub max_size: u64,
}

impl ModelArtifact {
    /// Primary pinned source followed by verified fallback mirrors.
    /// Every candidate is validated against `sha256` and `max_size` before use.
    pub fn candidate_urls(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.url).chain(self.mirrors.iter().copied())
    }

    /// Resolve candidate download URLs. When `base_override` (e.g.
    /// `MIXLESS_MODEL_BASE_URL`) is non-empty, treat its comma-separated base
    /// URLs as the exclusive mirror list (`<base>/<name>`) so self-hosted
    /// mirrors and hermetic checks do not fall back to public hosts.
    pub fn resolve_urls(&self, base_override: Option<&str>) -> Vec<String> {
        if let Some(raw) = base_override {
            let bases: Vec<String> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|base| format!("{}/{}", base.trim_end_matches('/'), self.name))
                .collect();
            if !bases.is_empty() {
                return bases;
            }
        }
        self.candidate_urls().map(str::to_owned).collect()
    }
}

/// Single BS-RoFormer graph, four jointly predicted stems in drums/bass/other/vocals order.
pub const STEM_SEPARATOR: ModelArtifact = ModelArtifact {
    name: "bs_roformer_4stem_rhythm_fp16.onnx",
    url: "https://huggingface.co/silverdaw/bs-roformer-rhythm-onnx/resolve/9fa8c3acdbd488b97309e4b78c9c605389cec777/bs_roformer_4stem_rhythm_fp16.onnx",
    mirrors: &[
        "https://hf-mirror.com/silverdaw/bs-roformer-rhythm-onnx/resolve/9fa8c3acdbd488b97309e4b78c9c605389cec777/bs_roformer_4stem_rhythm_fp16.onnx",
    ],
    sha256: "4bac38e42c085b5d69964e2b7ff161318a1315122c10b025c718b20e94d85d6b",
    max_size: 269_457_840,
};
pub const STEM_SEPARATOR_HASH: &str = STEM_SEPARATOR.sha256;
pub const STEM_SEPARATORS: [ModelArtifact; 1] = [STEM_SEPARATOR];
pub const STEM_NOTES: ModelArtifact = ModelArtifact {
    name: "basic-pitch.onnx",
    url: "https://raw.githubusercontent.com/spotify/basic-pitch/v0.4.0/basic_pitch/saved_models/icassp_2022/nmp.onnx",
    mirrors: &[
        "https://cdn.jsdelivr.net/gh/spotify/basic-pitch@v0.4.0/basic_pitch/saved_models/icassp_2022/nmp.onnx",
    ],
    sha256: "2c3c1d144bfa61ad236e92e169c13535c880469a12a047d4e73451f2c059a0ec",
    max_size: 20_000_000,
};
pub const STEM_MODELS: [ModelArtifact; 2] = [STEM_SEPARATOR, STEM_NOTES];

/// Opt-in downloads only. The distributable STEM_MODELS set remains
/// unchanged. The fixed tensor readers are tied to these exact revisions.
pub const DEFORMER_M: ModelArtifact = ModelArtifact {
    name: "deformer_m.pt",
    url: "https://huggingface.co/facebook/DeFormer/resolve/5e8783ca563f997dc697bc10c0241a1e42d63ee7/deformer_m.pt",
    mirrors: &[
        "https://hf-mirror.com/facebook/DeFormer/resolve/5e8783ca563f997dc697bc10c0241a1e42d63ee7/deformer_m.pt",
    ],
    sha256: "71e7349625f591af13ecfb2a6dee3411f80609be7066bb278826ef0952d6f7ae",
    max_size: 610_106_807,
};
pub const DEFORMER_S: ModelArtifact = ModelArtifact {
    name: "deformer_s.pt",
    url: "https://huggingface.co/facebook/DeFormer/resolve/5e8783ca563f997dc697bc10c0241a1e42d63ee7/deformer_s.pt",
    mirrors: &[
        "https://hf-mirror.com/facebook/DeFormer/resolve/5e8783ca563f997dc697bc10c0241a1e42d63ee7/deformer_s.pt",
    ],
    sha256: "b29e871046261030f0d8a589d7d5f6db57b5779897cd9c0c4ede0c9f18dd2718",
    max_size: 184_163_829,
};

/// Identity of a complete inference pipeline. Both DeFormer checkpoints
/// produce the same six controls, with distinct disk and evidence keys.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum StemModel {
    #[default]
    Four,
    DeFormerM,
    DeFormerS,
}

impl StemModel {
    pub const fn artifact(self) -> ModelArtifact {
        match self {
            Self::Four => STEM_SEPARATOR,
            Self::DeFormerM => DEFORMER_M,
            Self::DeFormerS => DEFORMER_S,
        }
    }
    pub const fn six(self) -> bool {
        !matches!(self, Self::Four)
    }
    pub const fn name(self) -> &'static str {
        match self {
            Self::Four => "BS-RoFormer",
            Self::DeFormerM => "DeFormer-M",
            Self::DeFormerS => "DeFormer-S",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_candidates_include_verified_mirrors_and_honor_base_override() {
        for model in STEM_MODELS.iter().chain([&DEFORMER_M, &DEFORMER_S]) {
            let defaults = model.resolve_urls(None);
            assert!(
                defaults.len() >= 2,
                "{} needs a fallback mirror",
                model.name
            );
            assert_eq!(defaults[0], model.url);
            assert!(defaults.iter().all(|u| u.starts_with("https://")));
            assert_eq!(model.resolve_urls(Some("  ,  ")), defaults);
            assert_eq!(
                model.resolve_urls(Some("https://mirror.a/models/, http://127.0.0.1:9000")),
                vec![
                    format!("https://mirror.a/models/{}", model.name),
                    format!("http://127.0.0.1:9000/{}", model.name),
                ]
            );
        }
    }
}
