//! The control catalogue is shared by the mapping UI and MIDI dispatch.
use mixless_protocol::{DeckId, EqBand, StemKind};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    Continuous,
    Encoder,
    Button,
    Momentary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiGroup {
    Mixer,
    DeckA,
    DeckB,
    Library,
}
impl MidiGroup {
    pub const ALL: [Self; 4] = [Self::Mixer, Self::DeckA, Self::DeckB, Self::Library];
    pub fn label(self) -> &'static str {
        match self {
            Self::Mixer => "Mixer / AutoMix",
            Self::DeckA => "Deck A",
            Self::DeckB => "Deck B",
            Self::Library => "Library",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MidiTarget {
    Xfader,
    Master,
    MasterGain,
    CueGain,
    CueMix,
    Quantize,
    XfReverse,
    Automix,
    AutomixPause,
    AutomixSkip,
    AutomixShuffle,
    Fader {
        deck: DeckId,
    },
    /// Retains the legacy serialized `gain` mapping to mixer TRIM.
    Gain {
        deck: DeckId,
    },
    DeckGain {
        deck: DeckId,
    },
    Balance {
        deck: DeckId,
    },
    Eq {
        deck: DeckId,
        band: EqBand,
    },
    EqKill {
        deck: DeckId,
        band: EqBand,
    },
    Filter {
        deck: DeckId,
    },
    Resonance {
        deck: DeckId,
    },
    ResonanceEnabled {
        deck: DeckId,
    },
    Tempo {
        deck: DeckId,
    },
    Pitch {
        deck: DeckId,
    },
    Play {
        deck: DeckId,
    },
    TemporaryCue {
        deck: DeckId,
    },
    Cue {
        deck: DeckId,
        index: u8,
    },
    ClearCue {
        deck: DeckId,
        index: u8,
    },
    /// Absolute position represented by the platter progress ring. Hardware
    /// position events seek directly; mouse drags also acquire audible jog touch.
    Position {
        deck: DeckId,
    },
    TimeDisplay {
        deck: DeckId,
    },
    Jog {
        deck: DeckId,
    },
    JogTouch {
        deck: DeckId,
    },
    Sync {
        deck: DeckId,
    },
    KeyLock {
        deck: DeckId,
    },
    Vinyl {
        deck: DeckId,
    },
    Slip {
        deck: DeckId,
    },
    Reverse {
        deck: DeckId,
    },
    Brake {
        deck: DeckId,
    },
    Pfl {
        deck: DeckId,
    },
    Loop {
        deck: DeckId,
    },
    LoopHalve {
        deck: DeckId,
    },
    LoopDouble {
        deck: DeckId,
    },
    BeatBack {
        deck: DeckId,
    },
    BeatForward {
        deck: DeckId,
    },
    /// Performance input is ignored until this stem's playback audio is ready.
    /// The target remains available for MIDI learning on an unloaded deck.
    Stem {
        deck: DeckId,
        stem: StemKind,
    },
    /// The old Stem(Instruments) binding is a group on six-stem tracks.
    /// This target covers the independent residual on the new faceplate.
    StemOther {
        deck: DeckId,
    },
    StemMute {
        deck: DeckId,
        stem: StemKind,
    },
    StemEq {
        deck: DeckId,
        stem: StemKind,
        band: EqBand,
    },
    RackToggle {
        deck: DeckId,
    },
    FxMix {
        deck: DeckId,
        slot: u8,
    },
    FxOn {
        deck: DeckId,
        slot: u8,
    },
    FxPrevious {
        deck: DeckId,
        slot: u8,
    },
    FxNext {
        deck: DeckId,
        slot: u8,
    },
    FxSend {
        deck: DeckId,
    },
    BrowseTracks,
    BrowsePlaylists,
    TrackPrevious,
    TrackNext,
    PlaylistPrevious,
    PlaylistNext,
    LoadSelected {
        deck: DeckId,
    },
    LoadFocused,
    Focus {
        deck: DeckId,
    },
}

impl MidiTarget {
    /// Every cue on a deck ends the same engine preview; ownership follows that control.
    pub(crate) fn holds_same_control(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Cue { deck: a, .. } | Self::TemporaryCue { deck: a },
                Self::Cue { deck: b, .. } | Self::TemporaryCue { deck: b },
            ) => a == b,
            _ => self == other,
        }
    }
    pub fn requires_six_stems(&self) -> bool {
        matches!(
            self,
            Self::RackToggle { .. }
                | Self::StemEq { .. }
                | Self::StemMute { .. }
                | Self::StemOther { .. }
                | Self::Stem {
                    stem: StemKind::Keys | StemKind::Sfx,
                    ..
                }
        )
    }

    pub fn stem_mix(deck: DeckId, stem: StemKind) -> Self {
        if stem == StemKind::Instruments {
            Self::StemOther { deck }
        } else {
            Self::Stem { deck, stem }
        }
    }

    pub fn stem_lane(&self) -> Option<(DeckId, StemKind)> {
        match *self {
            Self::Stem { deck, stem }
            | Self::StemEq { deck, stem, .. }
            | Self::StemMute { deck, stem } => Some((deck, stem)),
            Self::StemOther { deck } => Some((deck, StemKind::Instruments)),
            _ => None,
        }
    }

    pub fn all() -> Vec<Self> {
        let mut targets = vec![
            Self::Xfader,
            Self::Master,
            Self::MasterGain,
            Self::CueGain,
            Self::CueMix,
            Self::Quantize,
            Self::XfReverse,
            Self::Automix,
            Self::AutomixPause,
            Self::AutomixSkip,
            Self::AutomixShuffle,
        ];
        for deck in [DeckId::A, DeckId::B] {
            targets.extend([
                Self::Play { deck },
                Self::TemporaryCue { deck },
                Self::Sync { deck },
                Self::KeyLock { deck },
                Self::Vinyl { deck },
                Self::Slip { deck },
                Self::Reverse { deck },
                Self::Brake { deck },
                Self::TimeDisplay { deck },
                Self::Position { deck },
                Self::Jog { deck },
                Self::JogTouch { deck },
                Self::Tempo { deck },
                Self::Pitch { deck },
                Self::DeckGain { deck },
                Self::Balance { deck },
                Self::Fader { deck },
                Self::Gain { deck },
                Self::Pfl { deck },
                Self::Filter { deck },
                Self::Resonance { deck },
                Self::ResonanceEnabled { deck },
                Self::Loop { deck },
                Self::LoopHalve { deck },
                Self::LoopDouble { deck },
                Self::BeatBack { deck },
                Self::BeatForward { deck },
                Self::FxSend { deck },
            ]);
            for band in [EqBand::High, EqBand::Mid, EqBand::Low] {
                targets.extend([Self::Eq { deck, band }, Self::EqKill { deck, band }]);
            }
            targets.push(Self::RackToggle { deck });
            for stem in StemKind::MIXER {
                targets.push(Self::stem_mix(deck, stem));
                targets.push(Self::StemMute { deck, stem });
                for band in [EqBand::High, EqBand::Mid, EqBand::Low] {
                    targets.push(Self::StemEq { deck, stem, band });
                }
            }
            targets.push(Self::Stem {
                deck,
                stem: StemKind::Instruments,
            });
            for index in 0..8 {
                targets.extend([Self::Cue { deck, index }, Self::ClearCue { deck, index }]);
            }
            for slot in 0..4 {
                targets.extend([
                    Self::FxOn { deck, slot },
                    Self::FxMix { deck, slot },
                    Self::FxPrevious { deck, slot },
                    Self::FxNext { deck, slot },
                ]);
            }
        }
        targets.extend([
            Self::BrowseTracks,
            Self::BrowsePlaylists,
            Self::TrackPrevious,
            Self::TrackNext,
            Self::PlaylistPrevious,
            Self::PlaylistNext,
            Self::LoadFocused,
            Self::LoadSelected { deck: DeckId::A },
            Self::LoadSelected { deck: DeckId::B },
            Self::Focus { deck: DeckId::A },
            Self::Focus { deck: DeckId::B },
        ]);
        targets
    }

    pub fn deck(&self) -> Option<DeckId> {
        use MidiTarget::*;
        match *self {
            Fader { deck }
            | Gain { deck }
            | DeckGain { deck }
            | Balance { deck }
            | Eq { deck, .. }
            | EqKill { deck, .. }
            | Filter { deck }
            | Resonance { deck }
            | ResonanceEnabled { deck }
            | Tempo { deck }
            | Pitch { deck }
            | Play { deck }
            | TemporaryCue { deck }
            | Cue { deck, .. }
            | ClearCue { deck, .. }
            | Position { deck }
            | TimeDisplay { deck }
            | Jog { deck }
            | JogTouch { deck }
            | Sync { deck }
            | KeyLock { deck }
            | Vinyl { deck }
            | Slip { deck }
            | Reverse { deck }
            | Brake { deck }
            | Pfl { deck }
            | Loop { deck }
            | LoopHalve { deck }
            | LoopDouble { deck }
            | BeatBack { deck }
            | BeatForward { deck }
            | RackToggle { deck }
            | StemEq { deck, .. }
            | StemOther { deck }
            | StemMute { deck, .. }
            | Stem { deck, .. }
            | FxMix { deck, .. }
            | FxOn { deck, .. }
            | FxPrevious { deck, .. }
            | FxNext { deck, .. }
            | FxSend { deck }
            | LoadSelected { deck }
            | Focus { deck } => Some(deck),
            _ => None,
        }
    }

    pub fn group(&self) -> MidiGroup {
        use MidiTarget::*;
        match self {
            BrowseTracks
            | BrowsePlaylists
            | TrackPrevious
            | TrackNext
            | PlaylistPrevious
            | PlaylistNext
            | LoadSelected { .. }
            | LoadFocused
            | Focus { .. } => MidiGroup::Library,
            _ => match self.deck() {
                Some(DeckId::A) => MidiGroup::DeckA,
                Some(DeckId::B) => MidiGroup::DeckB,
                None => MidiGroup::Mixer,
            },
        }
    }

    pub fn kind(&self) -> ControlKind {
        use MidiTarget::*;
        match self {
            Jog { .. } | BrowseTracks | BrowsePlaylists => ControlKind::Encoder,
            JogTouch { .. } | Brake { .. } => ControlKind::Momentary,
            Xfader
            | Master
            | MasterGain
            | CueMix
            | CueGain
            | Fader { .. }
            | Gain { .. }
            | DeckGain { .. }
            | Balance { .. }
            | Eq { .. }
            | Filter { .. }
            | Resonance { .. }
            | Tempo { .. }
            | Pitch { .. }
            | Position { .. }
            | StemOther { .. }
            | StemEq { .. }
            | Stem { .. }
            | FxMix { .. }
            | FxSend { .. } => ControlKind::Continuous,
            _ => ControlKind::Button,
        }
    }

    pub fn short_label(&self) -> String {
        use MidiTarget::*;
        match self {
            Xfader => "Crossfader".into(),
            Master => "Master volume".into(),
            MasterGain => "Master gain".into(),
            CueMix => "Headphone mix".into(),
            CueGain => "Headphone volume".into(),
            Quantize => "Quantize".into(),
            XfReverse => "Crossfader reverse".into(),
            Automix => "AutoMix on / off".into(),
            AutomixPause => "AutoMix pause / resume".into(),
            AutomixSkip => "AutoMix skip".into(),
            AutomixShuffle => "AutoMix shuffle".into(),
            Fader { .. } => "Channel fader".into(),
            Gain { .. } => "Trim".into(),
            DeckGain { .. } => "Gain".into(),
            Balance { .. } => "Balance".into(),
            Eq { band, .. } => format!("EQ {band:?}"),
            EqKill { band, .. } => format!("EQ {band:?} kill"),
            Filter { .. } => "Filter".into(),
            Resonance { .. } => "Resonance".into(),
            ResonanceEnabled { .. } => "Resonance on / off".into(),
            Tempo { .. } => "Tempo".into(),
            Pitch { .. } => "Key".into(),
            Play { .. } => "Play / pause".into(),
            TemporaryCue { .. } => "Temporary cue".into(),
            Cue { index, .. } => format!("Hot cue {}", index + 1),
            ClearCue { index, .. } => format!("Clear hot cue {}", index + 1),
            Position { .. } => "Track position".into(),
            TimeDisplay { .. } => "Elapsed / remaining time".into(),
            Jog { .. } => "Jog rotation".into(),
            JogTouch { .. } => "Jog touch (hold)".into(),
            Sync { .. } => "Sync".into(),
            KeyLock { .. } => "Key lock".into(),
            Vinyl { .. } => "Vinyl mode".into(),
            Slip { .. } => "Slip mode".into(),
            Reverse { .. } => "Reverse".into(),
            Brake { .. } => "Brake (hold)".into(),
            Pfl { .. } => "Headphone cue / PFL".into(),
            Loop { .. } => "Loop on / off".into(),
            LoopHalve { .. } => "Loop size ÷ 2".into(),
            LoopDouble { .. } => "Loop size × 2".into(),
            BeatBack { .. } => "Beat jump −1 bar".into(),
            BeatForward { .. } => "Beat jump +1 bar".into(),
            RackToggle { .. } => "Switch FX / Stems".into(),
            Stem {
                stem: StemKind::Instruments,
                ..
            } => "Backing / Other + Keys + SFX".into(),
            StemOther { .. } => "Other / Mix".into(),
            Stem { stem, .. } => format!("{} / Mix", stem_label(*stem)),
            StemMute { stem, .. } => format!("{} / Mute", stem_label(*stem)),
            StemEq { stem, band, .. } => format!("{} / EQ {band:?}", stem_label(*stem)),
            FxMix { slot, .. } => format!("FX {} / Mix", slot + 1),
            FxOn { slot, .. } => format!("FX {} / On", slot + 1),
            FxPrevious { slot, .. } => format!("FX {} / Previous effect", slot + 1),
            FxNext { slot, .. } => format!("FX {} / Next effect", slot + 1),
            FxSend { .. } => "Echo send".into(),
            BrowseTracks => "Browse tracks (encoder)".into(),
            BrowsePlaylists => "Browse playlists (encoder)".into(),
            TrackPrevious => "Previous track".into(),
            TrackNext => "Next track".into(),
            PlaylistPrevious => "Previous playlist".into(),
            PlaylistNext => "Next playlist".into(),
            LoadSelected { deck } => format!("Load selected track → {deck:?}"),
            LoadFocused => "Load selected track → focused deck".into(),
            Focus { deck } => format!("Focus deck {deck:?}"),
        }
    }
    pub fn availability_hint(&self) -> Option<&'static str> {
        self.availability_hint_for(false)
    }

    pub fn availability_hint_for(&self, six: bool) -> Option<&'static str> {
        if !six {
            match self {
                Self::Stem {
                    stem: StemKind::Bass,
                    ..
                } => return Some("Available when this deck's bass stem is ready."),
                Self::Stem { .. } => return Some("Available when this deck's stems are ready."),
                _ => {}
            }
        }
        match self {
            Self::Stem {
                stem: StemKind::Instruments,
                ..
            } => Some("Controls Other, Keys and SFX together on six-stem tracks."),
            t if t.stem_lane().is_some() => Some("Available when this stem is ready on the deck."),
            _ => None,
        }
    }
    pub fn label_for(&self, six: bool) -> String {
        if let (false, Self::Stem { stem, .. }) = (six, self) {
            return format!("{} / Stem / {}", self.group().label(), stem_label(*stem));
        }
        self.label()
    }

    pub fn label(&self) -> String {
        match self.group() {
            MidiGroup::DeckA | MidiGroup::DeckB => {
                format!("{} / {}", self.group().label(), self.short_label())
            }
            _ => self.short_label(),
        }
    }
}

fn stem_label(stem: StemKind) -> &'static str {
    match stem {
        StemKind::Vocals => "Vocal",
        StemKind::Drums => "Drums",
        StemKind::Bass => "Bass",
        StemKind::Instruments => "Other",
        StemKind::Keys => "Keys",
        StemKind::Sfx => "SFX",
    }
}
