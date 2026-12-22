//! On-disk representation, independent of inference/evidence version.
use serde::{Deserialize, Serialize};
/// Serialized stem cache layout, separate from model/evidence generation.
pub const STORAGE_VERSION: u32 = 1;
pub const SIX_STORAGE_VERSION: u32 = 2;
#[cfg(all(test, stems_ort))]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageFormat {
    #[default]
    QuaAudio,
    Flac,
    Wav,
    Mp3,
}

impl StorageFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::QuaAudio => "qaab",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
        }
    }

    pub(crate) fn is_solid_bank(self) -> bool {
        self == Self::QuaAudio
    }
}

pub(crate) const BANK_FILE: &str = "stems.qaab";

// V3 reconstructs Other from the actual deck audio. Do not encode it a
// second time and reintroduce lossy cancellation error.
pub(crate) const NAMES: [&str; 5] = ["vocals", "drums", "bass", "keys", "sfx"];
#[cfg(stems_ort)]
pub(crate) const LANES: [usize; 5] = [0, 1, 3, 4, 5];
pub(crate) const LEGACY_NAMES: [&str; 4] = ["vocals", "drums", "instruments", "bass"];
pub(crate) const RATE: u32 = 44_100;
pub(crate) const MAX_FRAMES: u64 = RATE as u64 * 20 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Storage {
    pub version: u32,
    pub format: StorageFormat,
    pub frames: u64,
    /// Restore headroom after encoding integer QuaAudio/FLAC or normalized MP3 input.
    pub gain: Vec<f32>,
    pub bytes: Vec<u64>,
    pub blake3: Vec<String>,
}

impl Storage {
    pub fn valid(&self, duration: f32, evidence: u32) -> bool {
        let (version, n) = match evidence {
            crate::VERSION => (STORAGE_VERSION, 4),
            crate::six::VERSION => (SIX_STORAGE_VERSION, NAMES.len()),
            _ => return false,
        };
        let (file_count, max_bytes) = if self.format.is_solid_bank() {
            (1, MAX_FRAMES * 8 * n as u64 + 65536)
        } else {
            (n, MAX_FRAMES * 8 + 65536)
        };
        self.version == version
            && self.gain.len() == n
            && self.bytes.len() == file_count
            && self.blake3.len() == file_count
            && self.frames > 0
            && self.frames <= MAX_FRAMES
            && (self.frames as f64 / RATE as f64 - duration as f64).abs() <= 0.05
            && self
                .gain
                .iter()
                .all(|g| g.is_finite() && (1.0..=128.).contains(g))
            && self.bytes.iter().all(|&b| b > 0 && b <= max_bytes)
            && self
                .blake3
                .iter()
                .all(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    #[serde(flatten)]
    pub analysis: mixless_protocol::StemAnalysis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
}

impl Manifest {
    pub fn format(&self) -> StorageFormat {
        self.storage
            .as_ref()
            .map_or(StorageFormat::Wav, |s| s.format)
    }
    pub fn names(&self) -> &'static [&'static str] {
        match self.analysis.version {
            1 => &LEGACY_NAMES[..3],
            2 => &LEGACY_NAMES,
            _ => &NAMES,
        }
    }
    pub fn files(&self) -> Vec<String> {
        if self.format().is_solid_bank() {
            vec!["analysis.json".into(), BANK_FILE.into()]
        } else {
            std::iter::once("analysis.json".into())
                .chain(
                    self.names()
                        .iter()
                        .map(|name| format!("{name}.{}", self.format().extension())),
                )
                .collect()
        }
    }
}
