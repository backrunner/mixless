use serde::{Deserialize, Serialize};

use crate::{DeckId, FxKind, TrackId};
mod windows;
pub use windows::MixWindows;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyId {
    DryCut,
    PhraseBlend,
    BassSwap,
    DropCut,
    EchoOut,
    FilterSweep,
    LoopConstruct,
    ScratchCut,
    Spinback,
    LoopOut,
    BreakToIntro,
    EnergyHold,
    FallbackSwapFilter,
    TapeStop,
    BuildRoll,
    StemSwap,
    VocalRide,
}

impl StrategyId {
    pub fn default_bars(self) -> u16 {
        match self {
            Self::PhraseBlend | Self::BreakToIntro => 32,
            Self::DryCut
            | Self::DropCut
            | Self::ScratchCut
            | Self::Spinback
            | Self::TapeStop
            | Self::BuildRoll => 4,
            Self::EchoOut | Self::LoopOut => 8,
            _ => 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PerformanceOffset {
    pub rate: f32,
    pub pitch_semitones: f32,
}

impl Default for PerformanceOffset {
    fn default() -> Self {
        Self::identity()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BarMap {
    #[default]
    OneToOne,
    TwoToOne {
        outgoing_is_double: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum WhoStretches {
    A,
    #[default]
    B,
    Both,
}

/// How much between-transition live motion AutoMix applies to the playing deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LiveMoves {
    Off,
    #[default]
    Subtle,
    Active,
}

/// Directional set-level energy progression for playlist ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SetArc {
    /// Mild upward bias: gentle builds feel natural while abrupt energy drops cost more.
    #[default]
    Flow,
    /// Stronger progression from warm-up opener toward peak tracks.
    WarmupToPeak,
    /// Controlled energy waves with soft peaks and resets.
    Wave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionMode {
    /// Reliable grids, bounded shared tempo migration, downbeat bass handoff.
    BeatBlend,
    /// Separate rhythmic/tonal foregrounds; tracks keep their own tempo/key.
    PhraseBridge,
    /// Quantized incoming loop roll; selected only with reliable grids.
    LoopRoll,
}

/// Coordinates are outgoing master bars; filter lanes interpolate in log Hz.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Polyline {
    pub nodes: Vec<(f32, f32)>,
}

impl Polyline {
    pub fn constant(value: f32) -> Self {
        Self {
            nodes: vec![(0.0, value)],
        }
    }

    #[inline]
    pub fn sample(&self, bar: f32) -> f32 {
        self.interpolate(bar, false)
    }
    pub fn sample_log(&self, bar: f32) -> f32 {
        self.interpolate(bar, true)
    }

    #[inline]
    fn interpolate(&self, bar: f32, logarithmic: bool) -> f32 {
        let Some(&(first, value)) = self.nodes.first() else {
            return 0.0;
        };
        if self.nodes.len() == 1 || bar <= first {
            return value;
        }
        let next = self.nodes.partition_point(|(u, _)| *u <= bar);
        if next > 0 && next < self.nodes.len() {
            let (a, x) = self.nodes[next - 1];
            let (b, y) = self.nodes[next];
            let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
            return if logarithmic {
                (x.max(1.0).ln() + t * (y.max(1.0).ln() - x.max(1.0).ln())).exp()
            } else {
                x + t * (y - x)
            };
        }
        self.nodes.last().unwrap().1
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EqLane {
    pub low: Polyline,
    pub mid: Polyline,
    pub high: Polyline,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FilterLane {
    pub lp_hz: Polyline,
    pub hp_hz: Polyline,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopOp {
    pub start_src_frame: u64,
    pub length_bars: u16,
    pub on_bar: f32,
    pub off_bar: f32,
    /// Exact source-domain length, also valid for non-4/4 and local tempo maps.
    pub length_src_frames: u64,
}

/// A short, quantized vinyl-style cut. The deck is touched at `on_bar`,
/// jogged back by `peak_delta_frames` at `peak_bar`, then released at
/// `off_bar`; slip mode returns the playhead to the original timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchOp {
    pub start_src_frame: u64,
    pub peak_delta_frames: i64,
    pub on_bar: f32,
    pub peak_bar: f32,
    pub off_bar: f32,
    /// Accelerating pull (a spinback eases in, then whips back fastest just
    /// before release); a steady jog stays linear.
    #[serde(default)]
    pub accelerate: bool,
    /// Tape stop: the platter decelerates evenly from normal speed to a
    /// standstill at `peak_bar` and holds there; `peak_delta_frames` is the
    /// distance travelled, half the distance at constant speed.
    #[serde(default)]
    pub brake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AutomationLanes {
    pub xfader: Polyline,
    pub gain_a: Polyline,
    pub gain_b: Polyline,
    pub eq_a: EqLane,
    pub eq_b: EqLane,
    pub filter_a: FilterLane,
    pub filter_b: FilterLane,
    pub fx_send_a: Polyline,
    pub fx_send_b: Polyline,
    pub rate_a: Polyline,
    pub rate_b: Polyline,
    pub pitch_a: Polyline,
    pub pitch_b: Polyline,
    pub loop_a: Option<LoopOp>,
    pub loop_b: Option<LoopOp>,
    #[serde(default)]
    pub scratch_a: Option<ScratchOp>,
    #[serde(default)]
    pub scratch_b: Option<ScratchOp>,
}

impl PerformanceOffset {
    pub fn identity() -> Self {
        Self {
            rate: 1.0,
            pitch_semitones: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MixPlanSummary {
    pub pair: (TrackId, TrackId),
    pub strategy: StrategyId,
    pub score: f32,
    pub used_fallback: bool,
    pub length_bars: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MixStage {
    pub start_bar: f32,
    pub end_bar: f32,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MixPlan {
    /// Optional voice/drum/instrument envelopes; host uses these only with aligned PCM.
    #[serde(default)]
    pub stem_mix: Option<StemMix>,
    /// Exclusive six-lane automation. Each envelope is an absolute mix
    /// amount. Older plans keep their original four lanes and wire format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub six_stem_mix: Option<Box<SixStemMix>>,
    /// Human-readable stages corresponding to the actual control envelopes.
    #[serde(default)]
    pub stages: Vec<MixStage>,
    pub summary: Option<MixPlanSummary>,
    pub incoming_offset_end: PerformanceOffset,
    #[serde(default)]
    pub outgoing_offset: PerformanceOffset,
    #[serde(default)]
    pub bar_map: BarMap,
    /// Source seconds, never analysis-resampling frames.
    #[serde(default)]
    pub t_in_a: f32,
    #[serde(default)]
    pub t_out_a: f32,
    #[serde(default)]
    pub t_in_b: f32,
    #[serde(default)]
    pub t_end_b: f32,
    /// Original audio rates, used to map loop frames into source-time windows.
    #[serde(default)]
    pub source_sample_rates: [u32; 2],
    /// (master bar, wall seconds), integrated through the local tempo map.
    #[serde(default)]
    pub clock: Polyline,
    /// Incoming unwrapped source seconds at each master-grid node. Used to
    /// integrate the warp without accumulating tempo-boundary interpolation drift.
    #[serde(default)]
    pub incoming_source: Polyline,
    /// Outgoing source seconds on the same wall clock (for smooth tempo migration).
    #[serde(default)]
    pub outgoing_source: Polyline,
    #[serde(default)]
    pub incoming_start_bar: f32,
    #[serde(default)]
    pub transition_mode: Option<TransitionMode>,
    /// Sounding master tempo used by the mixer's tempo-synced effects.
    #[serde(default)]
    pub master_bpm: Polyline,
    #[serde(default)]
    pub lanes: AutomationLanes,
    /// Energy hold hands master ownership to incoming here; clock stays outgoing.
    #[serde(default)]
    pub handoff_bar: Option<f32>,
    #[serde(default)]
    pub literal_half_double: bool,
    /// An impossible user range yields an explicit failure, never an unsafe fallback.
    #[serde(default)]
    pub failure_reason: Option<String>,
    /// Stem-layered plans are tonal only because stem envelopes suppress the
    /// clash; without aligned stem PCM on both decks the engine must refuse them.
    #[serde(default)]
    pub requires_stems: bool,
    /// Effect on the echo send for this transition. The engine applies it as
    /// the transition starts and restores the user's sends once its tail has
    /// rung out; without it the send keeps the user's effect.
    #[serde(default)]
    pub send_fx: Option<SendFx>,
    /// A beat-repeat effect on the outgoing deck from `on_bar` until the end
    /// of the plan, e.g. a roll that tightens into the incoming drop.
    #[serde(default)]
    pub insert_a: Option<InsertFx>,
    /// A loop of a single incoming drum hit during the final master bar.
    /// Only the drum stem is sampled. Neither transport is looped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drum_build: Option<DrumBuild>,
    /// The incoming deck plays with key lock off, so its speed change is its
    /// transposition and nothing is time-stretched. `lanes.pitch_b` then holds
    /// only an explicit tuning; `incoming_pitch_at` gives the sounding pitch
    /// and `incoming_offset_end` already includes it.
    #[serde(default)]
    pub incoming_varispeed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrumBuild {
    /// Start of the detected attack frame in incoming source seconds.
    pub hit_sec: f32,
    /// Add two quarter-note pickups in an empty middle half of the preceding bar.
    #[serde(default)]
    pub pickup: bool,
}

impl DrumBuild {
    pub fn lead_bars(self) -> f32 {
        if self.pickup {
            1.75
        } else {
            1.
        }
    }

    /// Include the onset search interval and a short drum decay.
    pub const CAPTURE_SEC: f32 = 0.18;
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InsertFx {
    pub kind: FxKind,
    /// Captured length; a roll then repeats it in ever shorter divisions.
    pub beats: f32,
    pub on_bar: f32,
}

impl InsertFx {
    pub fn valid(&self) -> bool {
        matches!(self.kind, FxKind::LoopRoll | FxKind::Roll)
            && (0.0625..=4.0).contains(&self.beats)
            && self.on_bar.is_finite()
            && self.on_bar >= 0.0
    }
}

/// A tail effect for the transition's FX send lanes. Only delay and reverb
/// kinds are valid: the send is wet only, so an effect that replaces the dry
/// signal cannot be expressed here.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SendFx {
    pub kind: FxKind,
    pub beats: f32,
    pub feedback: f32,
    pub decay_seconds: f32,
    /// Seconds the tail keeps ringing after the plan ends.
    pub tail_seconds: f32,
}

impl SendFx {
    pub fn valid(&self) -> bool {
        let tail = (self.kind.is_delay()
            && !matches!(self.kind, FxKind::EchoOut | FxKind::ReverseDelay))
            || matches!(
                self.kind,
                FxKind::Reverb | FxKind::Space | FxKind::FreezeVerb
            );
        tail && (0.0625..=4.0).contains(&self.beats)
            && (0.0..=0.88).contains(&self.feedback)
            && (0.1..=20.0).contains(&self.decay_seconds)
            && (0.0..=30.0).contains(&self.tail_seconds)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StemMix {
    #[serde(deserialize_with = "crate::stems::four_lanes")]
    pub outgoing: [Polyline; 4],
    #[serde(deserialize_with = "crate::stems::four_lanes")]
    pub incoming: [Polyline; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SixStemMix {
    pub outgoing: [Polyline; 6],
    pub incoming: [Polyline; 6],
}

impl MixPlan {
    pub fn stem_lines(&self, incoming: bool) -> Option<&[Polyline]> {
        if let Some(mix) = &self.six_stem_mix {
            return Some(if incoming {
                &mix.incoming
            } else {
                &mix.outgoing
            });
        }
        self.stem_mix.as_ref().map(|s| {
            if incoming {
                s.incoming.as_slice()
            } else {
                s.outgoing.as_slice()
            }
        })
    }
}

/// Semitones a deck sounds away from its recording when it plays at `rate`
/// with key lock off.
pub fn varispeed_semitones(rate: f32) -> f32 {
    12. * rate.max(0.001).log2()
}

impl MixPlan {
    pub fn duration_sec(&self) -> f32 {
        self.clock.nodes.last().map_or(0.0, |n| n.1)
    }
    /// Sounding transposition of the incoming deck at master bar `u`.
    pub fn incoming_pitch_at(&self, u: f32) -> f32 {
        self.lanes.pitch_b.sample(u)
            + if self.incoming_varispeed {
                varispeed_semitones(self.lanes.rate_b.sample(u))
            } else {
                0.
            }
    }
    pub fn stage_at_elapsed(&self, seconds: f32) -> Option<&MixStage> {
        self.stages.iter().find(|stage| {
            seconds >= self.clock.sample(stage.start_bar)
                && seconds < self.clock.sample(stage.end_bar)
        })
    }
    pub fn master_at(&self, bar: f32) -> DeckId {
        if self.handoff_bar.is_some_and(|at| bar >= at) {
            DeckId::B
        } else {
            DeckId::A
        }
    }
}
