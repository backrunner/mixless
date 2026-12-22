use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mixless_controllers::MidiConfig;
use mixless_engine::AudioConfig;
use mixless_protocol::{Command, DeckId, LiveMoves, XfCurve};
use serde::{Deserialize, Serialize};

use crate::state::WaveLayout;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControllerAudioRestore {
    pub previous: AudioConfig,
    pub suggested: AudioConfig,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SixStemModel {
    #[default]
    #[serde(rename = "deformer_s")]
    DeFormerS,
    #[serde(rename = "deformer_m")]
    DeFormerM,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub audio: AudioConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller_audio_restore: Option<ControllerAudioRestore>,
    pub midi: MidiConfig,
    pub wave_layout: WaveLayout,
    pub show_fx: bool,
    pub master_chain: mixless_protocol::MasterChainSettings,
    pub last_playlist: Option<i64>,
    pub library_selection_saved: bool,
    pub fx_auto_fade: bool,
    pub deep_analysis: bool,
    pub six_stems: bool,
    pub six_stem_model: SixStemModel,
    pub six_stem_fast: bool,
    pub stem_storage: mixless_stems::StorageFormat,
    pub quantize: bool,
    pub filter_resonance: bool,
    pub xf_curve: XfCurve,
    pub xf_reverse: bool,
    pub cue_mix: f32,
    pub cue_gain: f32,
    pub keylock: bool,
    pub vinyl: bool,
    /// Multiplier for mouse platter gestures; hardware jogs keep per-binding calibration.
    pub jog_sensitivity: f32,
    pub deck_elapsed: [bool; 2],
    pub slip: bool,
    /// Filter/stem gestures on the playing deck before each AutoMix transition.
    pub live_moves: LiveMoves,
    /// Change the running AutoMix source when another playlist is selected.
    pub automix_follow_playlist: bool,
    /// Custom folder for downloaded audio. None uses the managed data dir.
    pub download_dir: Option<PathBuf>,
    pub download_filename: mixless_acquire::DownloadFilename,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            audio: AudioConfig::default(),
            controller_audio_restore: None,
            midi: MidiConfig::default(),
            wave_layout: WaveLayout::Top,
            show_fx: true,
            master_chain: Default::default(),
            last_playlist: None,
            library_selection_saved: false,
            fx_auto_fade: true,
            deep_analysis: true,
            six_stems: false,
            six_stem_model: SixStemModel::DeFormerS,
            six_stem_fast: false,
            stem_storage: mixless_stems::StorageFormat::QuaAudio,
            quantize: true,
            filter_resonance: true,
            xf_curve: XfCurve::EqualPower,
            xf_reverse: false,
            cue_mix: 0.,
            cue_gain: 0.8,
            keylock: true,
            vinyl: false,
            jog_sensitivity: 1.,
            deck_elapsed: [false; 2],
            slip: false,
            live_moves: LiveMoves::Subtle,
            automix_follow_playlist: true,
            download_dir: None,
            download_filename: Default::default(),
        }
    }
}

impl Settings {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.master_chain.is_valid() {
            return Err("Invalid master processor parameters.".into());
        }
        if !self.jog_sensitivity.is_finite() || !(0.25..=4.).contains(&self.jog_sensitivity) {
            return Err("Jog sensitivity must be between 0.25× and 4×.".into());
        }
        if !self.cue_mix.is_finite() || !(0.0..=1.0).contains(&self.cue_mix) {
            return Err("Headphone mix must be between Cue and Master.".into());
        }
        if !self.cue_gain.is_finite() || !(0.0..=1.0).contains(&self.cue_gain) {
            return Err("Headphone volume must be between 0 and 100%.".into());
        }
        if self
            .audio
            .sample_rate
            .is_some_and(|rate| !AudioConfig::supports_sample_rate(rate))
        {
            return Err("Audio sample rate must be between 8000 and 192000 Hz.".into());
        }
        if self
            .audio
            .buffer_frames
            .is_some_and(|frames| frames == 0 || frames > 8192)
        {
            return Err("Invalid audio buffer size.".into());
        }
        if self
            .audio
            .bit_depth
            .is_some_and(|bits| !matches!(bits, 16 | 24 | 32 | 64))
        {
            return Err(
                "Output bit depth must be 16, 24, 32, or 64 bits, as supported by the device."
                    .into(),
            );
        }
        if let Some(dir) = &self.download_dir
            && !dir.is_absolute()
        {
            return Err("Download folder must be an absolute path.".into());
        }
        Ok(())
    }

    pub fn apply_playback(&self, engine: &mixless_engine::Engine) {
        for command in [
            Command::SetMasterChain {
                settings: self.master_chain,
            },
            Command::SetQuantize { on: self.quantize },
            Command::SetFxAutoFade {
                on: self.fx_auto_fade,
            },
            Command::SetXfCurve {
                curve: self.xf_curve,
            },
            Command::SetXfReverse {
                on: self.xf_reverse,
            },
            Command::SetCueMix {
                value: self.cue_mix,
            },
            Command::SetCueGain {
                value: self.cue_gain,
            },
        ] {
            let _ = engine.dispatch(command);
        }
        for deck in [DeckId::A, DeckId::B] {
            let _ = engine.dispatch(Command::SetFilterResonanceEnabled {
                deck,
                on: self.filter_resonance,
            });
            let _ = engine.dispatch(Command::SetKeyLock {
                deck,
                on: self.keylock,
            });
            let _ = engine.dispatch(Command::SetVinylMode {
                deck,
                vinyl: self.vinyl,
                slip: self.slip,
            });
        }
    }
}

pub struct SettingsStore {
    pub path: PathBuf,
    value: Mutex<Settings>,
    revision: AtomicU64,
    pub load_error: Option<String>,
}

impl SettingsStore {
    pub fn load(path: PathBuf) -> Self {
        let result = if path.exists() {
            std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|data| {
                    let settings: Settings =
                        serde_json::from_slice(&data).map_err(|e| e.to_string())?;
                    settings.validate()?;
                    Ok(settings)
                })
        } else {
            Ok(Settings::default())
        };
        let (settings, load_error) = match result {
            Ok(value) => (value, None),
            Err(error) => (
                Settings::default(),
                Some(format!("Could not load preferences: {error}")),
            ),
        };
        Self {
            path,
            value: Mutex::new(settings),
            revision: AtomicU64::new(1),
            load_error,
        }
    }

    pub fn get(&self) -> Settings {
        self.value.lock().expect("preferences").clone()
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn update(&self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let mut value = self.value.lock().expect("preferences");
        let mut next = value.clone();
        change(&mut next);
        next.validate()?;
        let data = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, data).map_err(|e| format!("Could not save preferences: {e}"))?;
        std::fs::rename(&temp, &self.path)
            .map_err(|e| format!("Could not save preferences: {e}"))?;
        *value = next;
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_preserve_defaults_and_reject_invalid_audio() {
        let settings: Settings =
            serde_json::from_str(r#"{"show_fx":false,"audio":{"master_device":"USB"}}"#).unwrap();
        assert!(!settings.show_fx);
        assert!(settings.quantize);
        assert_eq!(settings.jog_sensitivity, 1.);
        assert_eq!(settings.deck_elapsed, [false; 2]);
        assert_eq!(
            settings.stem_storage,
            mixless_stems::StorageFormat::QuaAudio
        );
        assert_eq!(settings.six_stem_model, SixStemModel::DeFormerS);
        assert!(!settings.six_stem_fast);
        assert_eq!(settings.cue_mix, 0.);
        assert!(settings.fx_auto_fade);
        assert!(settings.automix_follow_playlist);
        assert!(settings.midi.enabled);
        assert_eq!(settings.audio.master_device.as_deref(), Some("USB"));
        assert_eq!(settings.audio.buffer_frames, None);
        assert_eq!(settings.audio.bit_depth, None);
        let legacy: Settings =
            serde_json::from_str(r#"{"audio":{"buffer_frames":null},"stem_storage":"mp3"}"#)
                .unwrap();
        assert_eq!(legacy.audio.buffer_frames, None);
        assert_eq!(legacy.stem_storage, mixless_stems::StorageFormat::Mp3);
        assert!(
            Settings {
                cue_gain: f32::NAN,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn preferences_round_trip_and_failed_save_preserves_memory() {
        let dir = std::env::temp_dir().join(format!("mixless-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let store = SettingsStore::load(path.clone());
        store
            .update(|s| {
                s.master_chain.eq_enabled = true;
                s.master_chain.eq[1].gain_db = -3.;
                s.master_chain.compressor.enabled = true;
                s.master_chain.dynamics.gate = true;
                s.master_chain.limiter.ceiling_db = -1.;
                s.cue_mix = 0.5;
                s.jog_sensitivity = 2.;
                s.deck_elapsed = [true, false];
                s.show_fx = false;
                s.fx_auto_fade = false;
                s.automix_follow_playlist = false;
                s.stem_storage = mixless_stems::StorageFormat::Flac;
                s.midi.enabled = false;
                s.audio.buffer_frames = Some(128);
                s.audio.sample_rate = Some(48_000);
                s.audio.bit_depth = Some(24);
            })
            .unwrap();
        let saved = SettingsStore::load(path).get();
        assert!(saved.master_chain.eq_enabled && saved.master_chain.compressor.enabled);
        assert_eq!(saved.master_chain.eq[1].gain_db, -3.);
        assert!(saved.master_chain.dynamics.gate);
        assert_eq!(saved.master_chain.limiter.ceiling_db, -1.);
        assert_eq!(saved.cue_mix, 0.5);
        assert_eq!(saved.jog_sensitivity, 2.);
        assert_eq!(saved.deck_elapsed, [true, false]);
        for invalid in [0., 4.1, f32::NAN, f32::INFINITY] {
            assert!(
                Settings {
                    jog_sensitivity: invalid,
                    ..Settings::default()
                }
                .validate()
                .is_err()
            );
        }
        assert!(!saved.midi.enabled);
        assert!(!saved.fx_auto_fade);
        assert!(!saved.automix_follow_playlist);
        assert_eq!(saved.stem_storage, mixless_stems::StorageFormat::Flac);
        assert_eq!(saved.audio.buffer_frames, Some(128));
        assert_eq!(saved.audio.sample_rate, Some(48_000));
        assert_eq!(saved.audio.bit_depth, Some(24));
        let invalid = SettingsStore::load(dir.join("missing/settings.json"));
        assert!(invalid.update(|s| s.show_fx = false).is_err());
        assert!(invalid.get().show_fx);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn choosing_six_is_separate_from_existing_analysis_preferences() {
    for enabled in [true, false] {
        let old: Settings =
            serde_json::from_value(serde_json::json!({"deep_analysis":enabled})).unwrap();
        assert_eq!(old.deep_analysis, enabled);
        assert!(!old.six_stems);
        let updated = Settings {
            six_stems: true,
            ..old
        };
        assert_eq!(
            serde_json::from_slice::<Settings>(&serde_json::to_vec(&updated).unwrap()).unwrap(),
            updated
        );
    }
}
