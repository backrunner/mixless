//! Engine-timed performance curves evaluated inside the audio callback at
//! 32-frame (sub-millisecond) precision against deck source seconds.
//! Host publishes immutable schedules; callback performs zero allocations and
//! zero deallocations (replaced schedules stay referenced in `retired` until
//! reclaimed by the host).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use mixless_protocol::{Command, DeckId, EqBand, Polyline, StemKind};

use super::super::{DeckSlot, Engine, Shared};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnginePerformanceLane {
    Filter,
    Stem(StemKind),
    Eq(EqBand),
}

impl EnginePerformanceLane {
    pub(super) fn bit(self) -> u32 {
        match self {
            Self::Filter => 1 << 0,
            Self::Stem(stem) => 1 << (1 + stem.index()),
            Self::Eq(band) => 1 << (7 + band.index()),
        }
    }

    fn neutral(self) -> f32 {
        match self {
            Self::Filter => 0.0,
            Self::Stem(_) => 1.0,
            Self::Eq(_) => 0.0,
        }
    }

    fn from_bit(bit_index: u32) -> Option<Self> {
        match bit_index {
            0 => Some(Self::Filter),
            1 => Some(Self::Stem(StemKind::Vocals)),
            2 => Some(Self::Stem(StemKind::Drums)),
            3 => Some(Self::Stem(StemKind::Instruments)),
            4 => Some(Self::Stem(StemKind::Bass)),
            5 => Some(Self::Stem(StemKind::Keys)),
            6 => Some(Self::Stem(StemKind::Sfx)),
            7 => Some(Self::Eq(EqBand::Low)),
            8 => Some(Self::Eq(EqBand::Mid)),
            9 => Some(Self::Eq(EqBand::High)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnginePerformanceMove {
    pub lane: EnginePerformanceLane,
    pub start_sec: f32,
    pub end_sec: f32,
    pub curve: Polyline,
}

pub(super) struct PerfSchedule {
    moves: Vec<EnginePerformanceMove>,
}

#[derive(Default)]
pub(super) struct PerfShared {
    published: [Mutex<Option<Arc<PerfSchedule>>>; 2],
    retired: Mutex<Vec<Arc<PerfSchedule>>>,
    taken_over: [AtomicU32; 2],
    active: [AtomicU32; 2],
    pub(super) has_any: AtomicBool,
}

impl PerfShared {
    pub(super) fn filter_active(&self, index: usize) -> bool {
        self.active[index].load(Ordering::Acquire) & EnginePerformanceLane::Filter.bit() != 0
    }

    pub(super) fn initialize_callback_lock(&self) {
        for slot in &self.published {
            drop(slot.lock().expect("perf schedule init"));
        }
    }

    pub(super) fn clear_taken_over(&self, deck_idx: usize) {
        self.taken_over[deck_idx].store(0, Ordering::Release);
    }

    pub(super) fn record_user_command(&self, cmd: &Command) {
        let (deck, mask) = match *cmd {
            Command::SetChannelFilter { deck, .. } | Command::SetFilter { deck, .. } => {
                (deck, EnginePerformanceLane::Filter.bit())
            }
            Command::SetStemBacking { deck, .. } => (
                deck,
                [StemKind::Instruments, StemKind::Keys, StemKind::Sfx]
                    .into_iter()
                    .fold(0, |m, s| m | EnginePerformanceLane::Stem(s).bit()),
            ),
            Command::SetStemGain { deck, stem, .. } | Command::SetStemMuted { deck, stem, .. } => {
                (deck, EnginePerformanceLane::Stem(stem).bit())
            }
            Command::SetEq { deck, band, .. } | Command::SetEqKill { deck, band, .. } => {
                (deck, EnginePerformanceLane::Eq(band).bit())
            }
            _ => return,
        };
        let idx = deck.index();
        self.taken_over[idx].fetch_or(mask, Ordering::AcqRel);
        self.active[idx].fetch_and(!mask, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub(super) struct PerfRt {
    schedules: [Option<Arc<PerfSchedule>>; 2],
    active_lanes: [u32; 2],
}

fn write_lane(slot: &DeckSlot, lane: EnginePerformanceLane, value: f32) {
    match lane {
        EnginePerformanceLane::Filter => {
            let v = ((value.clamp(-1.0, 1.0) + 1.0) * 500.0) as u32;
            slot.filter_milli.store(v, Ordering::Relaxed);
        }
        EnginePerformanceLane::Stem(stem) => {
            let v = (value.clamp(0.0, 1.0) * 1000.0).round() as u32;
            slot.stem_gain[stem.index()].store(v, Ordering::Relaxed);
            slot.stem_stretch_gain[stem.index()].store(v, Ordering::Relaxed);
        }
        EnginePerformanceLane::Eq(band) => {
            let v = ((value.clamp(-96.0, 12.0) + 96.0) * 100.0) as u32;
            slot.eq_db[band.index()].store(v, Ordering::Relaxed);
        }
    }
}

fn restore_lanes(slot: &DeckSlot, mask: u32) {
    for bit_index in 0..10 {
        if mask & (1 << bit_index) != 0 {
            if let Some(lane) = EnginePerformanceLane::from_bit(bit_index) {
                write_lane(slot, lane, lane.neutral());
            }
        }
    }
}

impl Engine {
    /// Publish engine-timed performance moves for `deck`. Evaluated inside the
    /// audio callback at 32-frame precision until a transition starts or the
    /// user touches the affected lane.
    pub fn set_performance_moves(&self, deck: DeckId, moves: Vec<EnginePerformanceMove>) {
        let idx = deck.index();
        let perf = &self.shared.automation.perf;
        let valid: Vec<_> = moves
            .into_iter()
            .filter(|m| {
                m.start_sec.is_finite()
                    && m.end_sec.is_finite()
                    && m.end_sec > m.start_sec
                    && !m.curve.nodes.is_empty()
                    && m.curve
                        .nodes
                        .iter()
                        .all(|(x, y)| x.is_finite() && y.is_finite())
            })
            .collect();
        let schedule = (!valid.is_empty()).then(|| Arc::new(PerfSchedule { moves: valid }));
        let previous = {
            let mut slot = perf.published[idx].lock().expect("perf schedule lock");
            let prev = slot.take();
            *slot = schedule;
            prev
        };
        perf.taken_over[idx].store(0, Ordering::Release);
        let any = perf
            .published
            .iter()
            .any(|s| s.lock().expect("perf").is_some());
        perf.has_any.store(any, Ordering::Release);
        if let Some(old) = previous {
            let mut retired = perf.retired.lock().expect("perf retired lock");
            retired.push(old);
            retired.retain(|arc| Arc::strong_count(arc) > 1);
        }
    }

    /// Clear scheduled performance moves for `deck`. When `restore_neutral` is
    /// true, any currently active non-taken-over lane is restored to neutral.
    pub fn clear_performance_moves(&self, deck: DeckId, restore_neutral: bool) {
        let idx = deck.index();
        let perf = &self.shared.automation.perf;
        let previous = {
            let mut slot = perf.published[idx].lock().expect("perf schedule lock");
            slot.take()
        };
        let any = perf
            .published
            .iter()
            .any(|s| s.lock().expect("perf").is_some());
        perf.has_any.store(any, Ordering::Release);
        if restore_neutral {
            let taken = perf.taken_over[idx].load(Ordering::Acquire);
            let active = perf.active[idx].swap(0, Ordering::AcqRel);
            restore_lanes(&self.shared.decks[idx], active & !taken);
        } else {
            perf.active[idx].store(0, Ordering::Release);
        }
        if let Some(old) = previous {
            let mut retired = perf.retired.lock().expect("perf retired lock");
            retired.push(old);
            retired.retain(|arc| Arc::strong_count(arc) > 1);
        }
    }
}

impl Shared {
    /// Transition plan took ownership of deck lanes; drop active performance
    /// tracking silently without overwriting the plan's envelopes.
    pub(super) fn handoff_performance(&self, rt: &mut PerfRt, deck_idx: usize) {
        rt.active_lanes[deck_idx] = 0;
        self.automation.perf.active[deck_idx].store(0, Ordering::Release);
    }

    /// Evaluate engine-timed performance curves on `deck_idx` at the current
    /// source position. Zero allocations, zero deallocations.
    pub(super) fn tick_performance(&self, rt: &mut PerfRt, deck_idx: usize) {
        let perf = &self.automation.perf;
        if let Ok(published) = perf.published[deck_idx].try_lock() {
            match published.as_ref() {
                Some(sched) => {
                    if rt.schedules[deck_idx]
                        .as_ref()
                        .is_none_or(|old| !Arc::ptr_eq(old, sched))
                    {
                        rt.schedules[deck_idx] = Some(Arc::clone(sched));
                    }
                }
                None => {
                    rt.schedules[deck_idx] = None;
                }
            }
        }
        let slot = &self.decks[deck_idx];
        let taken = perf.taken_over[deck_idx].load(Ordering::Acquire);
        let Some(schedule) = rt.schedules[deck_idx].as_ref() else {
            let restore = rt.active_lanes[deck_idx] & !taken;
            if restore != 0 {
                restore_lanes(slot, restore);
                rt.active_lanes[deck_idx] = 0;
                perf.active[deck_idx].store(0, Ordering::Release);
            }
            return;
        };
        if !slot.playing.load(Ordering::Relaxed) {
            return;
        }
        let sr = slot.src_sr.load(Ordering::Relaxed).max(1) as f64;
        let seconds = (slot.playhead_frames() / sr) as f32;
        let mut engaged = 0u32;
        for mv in &schedule.moves {
            if seconds < mv.start_sec || seconds > mv.end_sec {
                continue;
            }
            let mask = mv.lane.bit();
            engaged |= mask;
            if taken & mask != 0 {
                continue;
            }
            let value = mv.curve.sample(seconds);
            write_lane(slot, mv.lane, value);
            rt.active_lanes[deck_idx] |= mask;
        }
        let finished = rt.active_lanes[deck_idx] & !engaged;
        if finished != 0 {
            restore_lanes(slot, finished & !taken);
            rt.active_lanes[deck_idx] &= !finished;
        }
        rt.active_lanes[deck_idx] &= !taken;
        perf.active[deck_idx].store(rt.active_lanes[deck_idx], Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::TrackId;

    #[test]
    fn engine_timed_performance_moves_follow_playhead_and_yield_per_lane_to_user() {
        let engine = super::super::super::tests::test_engine(48_000);
        engine.shared.decks[DeckId::A.index()]
            .track_id
            .store(TrackId(1).0 as u64, Ordering::Relaxed);
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.set_performance_moves(
            DeckId::A,
            vec![
                EnginePerformanceMove {
                    lane: EnginePerformanceLane::Filter,
                    start_sec: 0.5,
                    end_sec: 1.5,
                    curve: Polyline {
                        nodes: vec![(0.5, 0.0), (1.0, 0.4), (1.5, 0.0)],
                    },
                },
                EnginePerformanceMove {
                    lane: EnginePerformanceLane::Eq(EqBand::Low),
                    start_sec: 0.5,
                    end_sec: 1.5,
                    curve: Polyline {
                        nodes: vec![(0.5, 0.0), (1.0, -6.0), (1.5, 0.0)],
                    },
                },
            ],
        );

        // Render to ~1.0s (peak of both curves).
        for _ in 0..188 {
            engine.render_offline(256);
        }
        let snap = engine.snapshot();
        let a = snap.deck(DeckId::A);
        assert!(snap.automix_fx[0].filter);
        assert!(
            a.filter_amount > 0.30,
            "filter riser should track playhead inside engine: {}",
            a.filter_amount
        );
        assert!(
            a.eq_db[0] < -4.5,
            "low EQ cutout should track playhead inside engine: {}",
            a.eq_db[0]
        );

        // User grabs the filter knob: only filter surrenders, EQ continues & restores.
        engine
            .dispatch(Command::SetChannelFilter {
                deck: DeckId::A,
                amount: -0.5,
            })
            .unwrap();
        assert!(!engine.snapshot().automix_fx[0].filter);
        // Render past 1.5s so both windows end.
        for _ in 0..120 {
            engine.render_offline(256);
        }
        let snap2 = engine.snapshot();
        let a2 = snap2.deck(DeckId::A);
        assert!(
            (a2.filter_amount - (-0.5)).abs() < 0.02,
            "user filter must not be overwritten after takeover: {}",
            a2.filter_amount
        );
        assert!(
            a2.eq_db[0].abs() < 0.1,
            "untouched EQ lane must restore to neutral after window ends: {}",
            a2.eq_db[0]
        );
    }
}
