//! Engine state and public types. Child modules own host operations, command
//! validation, callback rendering, FX parameter transfer and snapshots.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mixless_protocol::{
    Command, CueKind, DeckId, DeckSnapshot, EngineSnapshot, Event, FilterKind, FxParams, FxSlot,
    TrackId, XfCurve,
};
use thiserror::Error;

#[path = "automation.rs"]
mod automation;
#[path = "engine_sync.rs"]
mod sync;

mod commands;
mod fx;
mod host;
mod master;
mod presentation;
mod recording;
mod render;
pub use recording::RecordingStatus;
mod runtime;
mod scrub;
mod state;
mod stems;

#[cfg(test)]
mod tests;

use fx::insert_index;

use crate::decode::{decode_file, AudioBuffer};
use crate::device;
use crate::dsp::{
    db_to_lin, xfader_gains, ChannelFilter, Isolator, MasterLimiter, SeekXf, SmoothValue,
};
use crate::effects::{Effect, EffectKind, EffectParams};
use crate::resample::Resampler;
use crate::stretch::{MusicStretch, StretchParams};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("device: {0}")]
    Device(#[from] device::DeviceError),
    #[error("decode: {0}")]
    Decode(#[from] crate::decode::DecodeError),
    #[error("no buffer for deck")]
    EmptyDeck,
    #[error("protocol: {0}")]
    Protocol(&'static str),
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub sample_rate: u32,
    pub block_frames: u32,
    /// Offline rendering has no device clock. Complete all gain probes even
    /// when host contention would exhaust the live preparation budget.
    pub offline: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            block_frames: 128,
            offline: false,
        }
    }
}

struct DeckRt {
    last_output: [f32; 2],
    last_monitor: [f32; 2],
    eject_tail: EjectTail,
    presentation_step: f64,
    cue_sample: [f32; 2],
    trim: SmoothValue,
    limiter_gain: SmoothValue,
    automix_gain: SmoothValue,
    automix_eq: [SmoothValue; 3],
    limiter: MasterLimiter,
    isolator_l: Isolator,
    isolator_r: Isolator,
    filter_l: ChannelFilter,
    filter_r: ChannelFilter,
    seek: SeekXf,
    old_ph: f64,
    last_l: f32,
    last_r: f32,
    position: f64,
    buffer_id: usize,
    source_revision: u64,
    source: Option<Arc<AudioBuffer>>,
    stems: Option<Arc<stems::PreparedStems>>,
    stem_gain: [SmoothValue; 6],
    stem_values: [f32; 6],
    stem_eq: crate::source::StemEq,
    stem_stretch_gain: [SmoothValue; 6],
    stem_stretch_values: [f32; 6],
    touching: bool,
    /// Retained through the release/insert tail so paused audition never reaches master.
    monitor_scrub: bool,
    scratch_speed: f64,
    slip_position: f64,
    amplitude: SmoothValue,
    fader: SmoothValue,
    post_gain: SmoothValue,
    balance_l: SmoothValue,
    balance_r: SmoothValue,
    eq: [SmoothValue; 3],
    step: SmoothValue,
    step_target: f32,
    brake_elapsed: Option<u64>,
    paused_seek: bool,
    playing: bool,
    loop_range: Option<(f64, f64)>,
    slip: bool,
    inserts: [Effect; FxSlot::INSERTS.len()],
    /// Source-frame anchor, beat at the anchor, and local beats per source frame.
    fx_clock: Option<(f64, f64, f64)>,
    resampler: Resampler,
    music: MusicStretch,
    music_params: StretchParams,
    music_mode: bool,
    music_blend: SmoothValue,
    last_music_blend: f32,
    transition_tail: Vec<[f32; 2]>,
    tail_index: usize,
}

#[derive(Default)]
struct EjectTail {
    output: [f32; 2],
    monitor: [f32; 2],
    remaining: u32,
    length: u32,
}

impl EjectTail {
    fn next(&mut self) -> ([f32; 2], [f32; 2]) {
        if self.remaining == 0 {
            return ([0.; 2], [0.; 2]);
        }
        self.remaining -= 1;
        let t = self.remaining as f32 / self.length as f32;
        let gain = t * t * (3. - 2. * t);
        (
            self.output.map(|s| s * gain),
            self.monitor.map(|s| s * gain),
        )
    }
}

pub(crate) struct AudioRt {
    pub(crate) cue_output: Option<device::CueWriter>,
    cue_limiter: MasterLimiter,
    decks: [DeckRt; 2],
    master: SmoothValue,
    master_gain: SmoothValue,
    cross: [SmoothValue; 2],
    sends: [Effect; 2],
    send_levels: [SmoothValue; 2],
    master_chain: crate::master::MasterChain,
    automation: automation::AutomationRt,
}

struct AtomicFx {
    /// Cleared even on a same-kind manual edit.
    automated: AtomicBool,
    /// Host edits invalidate an AutoMix restore, even if the kind is unchanged.
    revision: AtomicU64,
    kind: AtomicU32,
    mix: AtomicU32,
    bypass: AtomicBool,
    feedback: AtomicU32,
    beats: AtomicU32,
    rate: AtomicU32,
    depth: AtomicU32,
    drive: AtomicU32,
    decay: AtomicU32,
    size: AtomicU32,
    damping: AtomicU32,
}

struct DeckSlot {
    stems: Mutex<Option<Arc<stems::PreparedStems>>>,
    // Snapshot metadata for the published deck. The audio callback only
    // reads the actual stem buffer, never this copy.
    stem_status: std::sync::atomic::AtomicU8,
    stem_gain: [AtomicU32; 6],
    stem_muted: [AtomicBool; 6],
    stem_eq_centi: [[AtomicI32; 3]; 6],
    stem_stretch_gain: [AtomicU32; 6],
    stem_stretch_active: AtomicBool,
    beat_grid: Mutex<Option<sync::BeatGrid>>,
    buffer: Mutex<Option<Arc<AudioBuffer>>>,
    labels: Mutex<(Option<String>, Option<String>)>,
    track_id: AtomicU64,
    load_revision: AtomicU64,
    playing: AtomicBool,
    playhead: AtomicU64,   // frames * 65536
    rate_micro: AtomicU32, // rate * 1000000
    // Nominal AutoMix rate/BPM for jitter-free UI readouts (0 = inactive).
    automix_display_rate_micro: AtomicU32,
    automix_display_bpm_milli: AtomicU32,
    pitch_centi: AtomicU32, // (semitones + 24) * 100
    keylock: AtomicBool,
    fader: AtomicU32,                   // 0..1000
    automix_post_milli: AtomicU32,      // post-limiter crossfader loss cancellation, 1000 = unity
    gain_milli: AtomicU32,              // (db + 96) * 100
    limiter_gain_centi: AtomicU32,      // (db + 12) * 100
    automix_gain_centi: AtomicI32,      // temporary signed compensation, db * 100
    automix_tone_centi: [AtomicI32; 7], // EQ then stem compensation, db * 100
    balance_milli: AtomicU32,           // (balance + 1) * 500
    eq_db: [AtomicU32; 3],              // (db + 96) * 100
    eq_kill: [AtomicBool; 3],
    filter_milli: AtomicU32, // (amount + 1) * 500
    resonance_milli: AtomicU32,
    resonance_enabled: AtomicBool,
    jog_touch: AtomicBool,
    jog_absolute: AtomicBool,
    jog_target: AtomicU64,
    inserts: [AtomicFx; FxSlot::INSERTS.len()],
    send_milli: AtomicU32,
    pfl: AtomicBool,
    vinyl: AtomicBool,
    slip: AtomicBool,
    reverse: AtomicBool,
    roll: AtomicBool,
    roll_division: AtomicU32,
    roll_start: AtomicU64,
    brake: AtomicBool,
    automix_cue: AtomicU64,
    loop_on: AtomicBool,
    loop_sixteenths: AtomicU32,
    frames: AtomicU64,
    src_sr: AtomicU32,
    bpm_milli: AtomicU32, // bpm * 100, 0 = unknown
    loop_length_frames: AtomicU64,
    loop_start: AtomicU64, // source frames * 65536
    seek_pending: AtomicBool,
    seek_from: AtomicU64,
    seek_to: AtomicU64,
    cues: [AtomicU64; 8],      // 0 = empty, else frame+1
    cue_kinds: [AtomicU32; 8], // AUTO=0, IN=1, OUT=2
    temporary_cue: AtomicU64,
    // frame + 1 while monitor-only routing is latched; cleared by normal play/load.
    preview_cue: AtomicU64,
    /// Post fader/gain peak level per channel (f32 bits, decayed per block).
    level: [AtomicU32; 2],
    /// Overview waveform computed at load time (host thread only).
    waveform: Mutex<Option<Arc<mixless_protocol::Waveform>>>,
}

pub(crate) struct IoMeta {
    pub device_name: String,
    pub cue_device: Option<String>,
    pub output_formats: [Option<mixless_protocol::AudioOutputSnapshot>; 2],
}

pub struct Shared {
    offline: bool,
    presentation: presentation::PresentationClock,
    pub(crate) audio_failed: AtomicBool,
    pub(crate) cue_failed: AtomicBool,
    io_meta: Mutex<Arc<IoMeta>>,
    sync_follower: AtomicU32, // 0 = off, 1 = A follows B, 2 = B follows A
    sync_factor: AtomicU32,   // f32 bits: half / same / double tempo
    sync_align: AtomicBool,
    sync_locked: AtomicBool,
    pub sample_rate: AtomicU32,
    pub block_frames: AtomicU32,
    decks: [DeckSlot; 2],
    // Zero is an unrestricted standalone engine. The desktop pins one
    // family at a time so late publications cannot cross a settings change.
    stem_layout: AtomicU32,
    xfader: AtomicU32, // (pos + 1) * 500
    xf_curve: AtomicU32,
    xf_reverse: AtomicBool,
    master: AtomicU32,
    master_gain_centi: AtomicU32,
    master_chain: master::MasterShared,
    master_level: [AtomicU32; 2],
    recorder: recording::Recorder,
    cue_mix: AtomicU32,
    cue_gain: AtomicU32,
    quantize: AtomicBool,
    fx_auto_fade: AtomicBool,
    xrun: AtomicU64,
    last_block: Mutex<[f32; 2]>,
    sends: [AtomicFx; 2],
    automation: automation::AutomationShared,
}

pub struct Engine {
    audio_tx: Option<std::sync::mpsc::Sender<AudioRequest>>,
    audio_apply: Arc<Mutex<()>>,
    audio_config: Mutex<device::AudioConfig>,
    shared: Arc<Shared>,
    rt: Mutex<AudioRt>,
    retired_buffers: Mutex<Vec<Arc<AudioBuffer>>>,
    retired_stems: Mutex<Vec<Arc<stems::PreparedStems>>>,
}

type AudioRequest = (
    device::AudioConfig,
    std::sync::mpsc::Sender<Result<(), device::DeviceError>>,
);

pub struct EventRx;

impl EventRx {
    pub fn try_recv(&mut self) -> Option<Event> {
        None
    }
}

pub use automation::{EnginePerformanceLane, EnginePerformanceMove, PreparedMix};
