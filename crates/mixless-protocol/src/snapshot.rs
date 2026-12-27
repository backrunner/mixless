use serde::{Deserialize, Serialize};

use crate::{default_fx, CueKind, DeckId, FxSlot, FxState, StemKind, TrackId, XfCurve};

/// Active AutoMix routing, indexed by physical deck. These are control states,
/// not audio meters. The insert index refers to the existing deck FX rack.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomixFx {
    pub send: Option<crate::FxKind>,
    pub insert: Option<usize>,
    pub filter: bool,
    pub drum_build: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckSnapshot {
    #[serde(default)]
    pub stems_ready: bool,
    #[serde(default)]
    pub bass_ready: bool,
    #[serde(
        default = "default_stem_gain",
        deserialize_with = "crate::stems::four_lanes"
    )]
    pub stem_gain: [f32; 4],
    /// Keys and SFX are separate so the original wire format and the
    /// four-stem controls always have the same four gains.
    #[serde(
        default = "default_extra_gain",
        skip_serializing_if = "extra_gain_is_unity"
    )]
    pub extra_stem_gain: [f32; 2],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub six_stems_ready: bool,
    /// The source actually attached to the deck, independent of what the
    /// current machine could separate next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub six_stem_model: Option<crate::StemModel>,
    #[serde(default, skip_serializing_if = "no_stem_mutes")]
    pub stem_muted: [bool; 6],
    /// Per-source low, mid and high, in dB.
    #[serde(default, skip_serializing_if = "flat_stem_eq")]
    pub stem_eq_db: [[f32; 3]; 6],
    pub track_id: Option<TrackId>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub playing: bool,
    pub frame: u64,
    pub frames: u64,
    /// Source file sample rate. Playhead `frame` is in this domain, not the device rate.
    pub src_sample_rate: u32,
    pub beat: f32,
    pub bar: f32,
    pub rate: f32,
    pub pitch_semitones: f32,
    #[serde(default = "default_keylock")]
    pub keylock: bool,
    pub sounding_bpm: f32,
    pub eq_db: [f32; 3],
    pub eq_kill: [bool; 3],
    pub filter_amount: f32,
    #[serde(default = "default_filter_resonance")]
    pub filter_resonance: f32,
    #[serde(default = "default_resonance_enabled")]
    pub filter_resonance_enabled: bool,
    pub lp_hz: f32,
    pub hp_hz: f32,
    pub fader: f32,
    /// Mixer TRIM in dB.
    pub gain_db: f32,
    /// Input gain of the per-deck limiter in dB, independent of mixer TRIM.
    #[serde(default)]
    pub limiter_gain_db: f32,
    /// Temporary AutoMix compensation added before the deck limiter.
    #[serde(default)]
    pub automix_gain_db: f32,
    /// Temporary offsets already included in `eq_db` and `stem_gain` targets.
    #[serde(default)]
    pub automix_eq_db: [f32; 3],
    #[serde(default)]
    pub automix_stem_db: [f32; 4],
    /// Stereo balance, -1.0 ..= 1.0, 0.0 = center.
    #[serde(default)]
    pub balance: f32,
    pub send: f32,
    pub pfl: bool,
    #[serde(default)]
    pub automix_cue_frame: Option<u64>,
    pub loop_on: bool,
    pub loop_bars: u16,
    #[serde(default = "default_loop_beats")]
    pub loop_beats: f32,
    #[serde(default)]
    pub loop_start_frame: u64,
    #[serde(default)]
    pub loop_end_frame: u64,
    pub vinyl: bool,
    pub slip: bool,
    pub synced: bool,
    #[serde(default)]
    pub sync_master: bool,
    #[serde(default)]
    pub sync_locked: bool,
    #[serde(default)]
    pub grid_ready: bool,
    pub reverse: bool,
    #[serde(default)]
    pub roll: bool,
    #[serde(default = "default_roll_division")]
    pub roll_division: u16,
    #[serde(default)]
    pub brake: bool,
    pub insert: [Option<FxSlot>; FxSlot::INSERTS.len()],
    #[serde(default = "default_fx")]
    pub fx: [FxState; FxSlot::INSERTS.len()],
    pub cues: [Option<u64>; 8],
    #[serde(default = "default_cue_kinds")]
    pub cue_kinds: [CueKind; 8],
    #[serde(default)]
    pub temporary_cue_frame: Option<u64>,
    #[serde(default)]
    pub cue_previewing: bool,
    /// Post fader/gain peak level per channel (0..1+), decayed per block.
    pub level: [f32; 2],
}

impl DeckSnapshot {
    pub fn stem_levels(&self) -> [f32; 6] {
        let [v, d, o, b] = self.stem_gain;
        let [k, s] = self.extra_stem_gain;
        [v, d, o, b, k, s]
    }

    pub fn all_stems_closed(&self) -> bool {
        if !self.six_stems_ready {
            return self.stems_ready && self.stem_gain.iter().all(|gain| *gain <= 0.001);
        }
        self.stem_levels()
            .iter()
            .zip(self.stem_muted)
            .all(|(&gain, muted)| muted || gain <= 0.001)
    }

    /// A stem gain is usable only after its playback audio has been attached.
    /// Legacy three-lane caches do not provide an independent bass stem.
    pub fn stem_available(&self, stem: StemKind) -> bool {
        self.stems_ready
            && match stem {
                StemKind::Bass => self.bass_ready,
                StemKind::Keys | StemKind::Sfx => self.six_stems_ready,
                _ => true,
            }
    }

    /// Current deck GAIN target, including temporary AutoMix compensation.
    /// Use this for both the knob position and the starting value of a manual
    /// gesture, which replaces that compensation with a manual setting.
    pub fn effective_limiter_gain_db(&self) -> f32 {
        (self.limiter_gain_db + self.automix_gain_db).clamp(-12., 12.)
    }

    /// Semitones the deck sounds away from its recording: the KEY offset,
    /// plus the pitch its tempo carries while key lock is off.
    pub fn sounding_pitch_semitones(&self) -> f32 {
        self.pitch_semitones
            + if self.keylock {
                0.
            } else {
                crate::varispeed_semitones(self.rate)
            }
    }
}

impl Default for DeckSnapshot {
    fn default() -> Self {
        Self {
            stems_ready: false,
            bass_ready: false,
            stem_gain: [1.; 4],
            extra_stem_gain: default_extra_gain(),
            six_stems_ready: false,
            six_stem_model: None,
            stem_muted: [false; 6],
            stem_eq_db: [[0.; 3]; 6],
            track_id: None,
            title: None,
            artist: None,
            playing: false,
            frame: 0,
            frames: 0,
            src_sample_rate: 44_100,
            beat: 0.0,
            bar: 0.0,
            rate: 1.0,
            pitch_semitones: 0.0,
            keylock: default_keylock(),
            sounding_bpm: 0.0,
            eq_db: [0.0; 3],
            eq_kill: [false; 3],
            filter_amount: 0.0,
            filter_resonance: default_filter_resonance(),
            filter_resonance_enabled: true,
            lp_hz: 20_000.0,
            hp_hz: 20.0,
            fader: 1.0,
            gain_db: 0.0,
            limiter_gain_db: 0.0,
            automix_gain_db: 0.0,
            automix_eq_db: [0.; 3],
            automix_stem_db: [0.; 4],
            balance: 0.0,
            send: 0.0,
            pfl: false,
            automix_cue_frame: None,
            loop_on: false,
            loop_bars: 1,
            loop_beats: 4.,
            loop_start_frame: 0,
            loop_end_frame: 0,
            vinyl: false,
            slip: false,
            synced: false,
            sync_master: false,
            sync_locked: false,
            grid_ready: false,
            reverse: false,
            roll: false,
            roll_division: default_roll_division(),
            brake: false,
            insert: [None; FxSlot::INSERTS.len()],
            fx: default_fx(),
            cues: [None; 8],
            cue_kinds: default_cue_kinds(),
            temporary_cue_frame: None,
            cue_previewing: false,
            level: [0.0; 2],
        }
    }
}

fn default_stem_gain() -> [f32; 4] {
    [1.; 4]
}

fn default_extra_gain() -> [f32; 2] {
    [1.; 2]
}

fn extra_gain_is_unity(gains: &[f32; 2]) -> bool {
    *gains == default_extra_gain()
}

fn no_stem_mutes(mutes: &[bool; 6]) -> bool {
    !mutes.iter().any(|v| *v)
}

fn flat_stem_eq(eq: &[[f32; 3]; 6]) -> bool {
    *eq == [[0.; 3]; 6]
}

fn default_cue_kinds() -> [CueKind; 8] {
    [CueKind::Hot; 8]
}

fn default_roll_division() -> u16 {
    4
}

fn default_filter_resonance() -> f32 {
    0.35
}

fn default_keylock() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioOutputSnapshot {
    pub sample_rate: u32,
    /// Physical device format; distinct from CoreAudio's float client format.
    pub hardware_format: Option<String>,
    pub stream_format: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub sample_rate: u32,
    pub block_frames: u32,
    #[serde(default)]
    pub master_output: Option<AudioOutputSnapshot>,
    #[serde(default)]
    pub cue_output: Option<AudioOutputSnapshot>,
    pub decks: [DeckSnapshot; 2],
    pub xfader: f32,
    pub xf_curve: XfCurve,
    pub xf_reverse: bool,
    pub master: f32,
    #[serde(default)]
    pub master_gain_db: f32,
    #[serde(default)]
    pub master_chain: crate::MasterChainSettings,
    #[serde(default)]
    pub master_meters: crate::MasterChainMeters,
    /// Stereo peak hold after master gain, limiting and output level.
    #[serde(default)]
    pub master_level: [f32; 2],
    #[serde(default)]
    pub cue_mix: f32,
    pub cue_gain: f32,
    pub cue_device: Option<String>,
    pub pfl_available: bool,
    pub quantize: bool,
    pub automix_on: bool,
    pub automix_paused: bool,
    #[serde(default)]
    pub automix_progress: f32,
    /// Identity of the engine's committed plan, including replacements of the
    /// same track pair. Zero means no plan has been published.
    #[serde(default)]
    pub automix_plan_id: u64,
    /// A user gesture has taken control of one or more planned lanes.
    #[serde(default)]
    pub automix_modified: bool,
    #[serde(default)]
    pub automix_fx: [AutomixFx; 2],
    /// A shared return still held after its last automated send closed.
    #[serde(default)]
    pub automix_fx_tail: Option<crate::FxKind>,
    pub xrun_count: u64,
    pub device_name: String,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            block_frames: 256,
            master_output: None,
            cue_output: None,
            decks: [DeckSnapshot::default(), DeckSnapshot::default()],
            xfader: 0.0,
            xf_curve: XfCurve::EqualPower,
            xf_reverse: false,
            master: 0.8,
            master_gain_db: 0.0,
            master_chain: Default::default(),
            master_meters: Default::default(),
            master_level: [0.; 2],
            cue_mix: 0.,
            cue_gain: 0.8,
            cue_device: None,
            pfl_available: false,
            quantize: true,
            automix_on: false,
            automix_paused: false,
            automix_progress: 0.0,
            automix_plan_id: 0,
            automix_modified: false,
            automix_fx: Default::default(),
            automix_fx_tail: None,
            xrun_count: 0,
            device_name: "System Default".into(),
        }
    }
}

impl EngineSnapshot {
    pub fn deck(&self, id: DeckId) -> &DeckSnapshot {
        &self.decks[id.index()]
    }
}

fn default_loop_beats() -> f32 {
    4.
}

fn default_resonance_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_stem_wire_and_mute_detection_do_not_depend_on_extra_controls() {
        let mut deck = DeckSnapshot {
            stems_ready: true,
            bass_ready: true,
            stem_gain: [0.; 4],
            ..DeckSnapshot::default()
        };
        assert!(deck.all_stems_closed());
        let mut wire = serde_json::to_value(&deck).unwrap();
        assert_eq!(wire["stem_gain"], serde_json::json!([0.0, 0.0, 0.0, 0.0]));
        for key in [
            "extra_stem_gain",
            "six_stems_ready",
            "six_stem_model",
            "stem_eq_db",
            "stem_muted",
        ] {
            assert!(wire.get(key).is_none(), "{key}");
        }
        wire["stem_gain"] = serde_json::json!([0.5, 0., 0.25]);
        let legacy: DeckSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(legacy.stem_gain, [0.5, 0., 0.25, 0.25]);
        deck.six_stems_ready = true;
        assert!(!deck.all_stems_closed());
        deck.extra_stem_gain = [0., 0.5];
        deck.stem_muted[5] = true;
        deck.stem_eq_db[4][2] = -2.;
        assert!(deck.all_stems_closed());
        let decoded: DeckSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&deck).unwrap()).unwrap();
        assert!(decoded.all_stems_closed());
        assert_eq!(decoded.stem_levels(), [0., 0., 0., 0., 0., 0.5]);
        assert_eq!(decoded.stem_eq_db[4][2], -2.);
    }

    #[test]
    fn effective_deck_gain_combines_manual_and_auto_with_the_audio_limit() {
        for (manual, auto, expected) in [
            (-12., 0., -12.),
            (-3., 4., 1.),
            (2., 0., 2.),
            (10., 6., 12.),
            (2., -3., -1.),
            (-11., -3., -12.),
        ] {
            let deck = DeckSnapshot {
                gain_db: -20., // Mixer TRIM is independent of the deck GAIN.
                limiter_gain_db: manual,
                automix_gain_db: auto,
                ..Default::default()
            };
            assert_eq!(deck.effective_limiter_gain_db(), expected);
        }
    }
}
