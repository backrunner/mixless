//! Reuse the part schedules for identical source windows across carried
//! departures. A new merit floor still evaluates them in the original order.
use super::CURRENT;
use crate::{composition::Schedules, PlanContext};
use mixless_protocol::MixPlan;
use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Mutex,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Blend {
    tracks: [usize; 2],
    grid: [u32; 5],
    offsets: [u32; 5],
    handoff: u32,
    hold: bool,
    tonality: u8,
    reward_key: u32,
}

// Cap the variable-length candidate lists as well as the keys. Only an
// immutable request can hold a reference after eviction. No locks are held
// while generating a schedule or resolving a candidate.
#[derive(Default)]
pub(super) struct Cache {
    shards: [Mutex<Shard>; 32],
}

#[derive(Default)]
struct Shard {
    entries: HashMap<Blend, Schedules>,
    fifo: VecDeque<Blend>,
    bytes: usize,
}

impl Shard {
    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_ENTRIES: usize = 512;

    fn insert(&mut self, key: Blend, schedules: Schedules) {
        let bytes = std::mem::size_of_val(&*schedules);
        if bytes > Self::MAX_BYTES || self.entries.contains_key(&key) {
            return;
        }
        while self.fifo.len() >= Self::MAX_ENTRIES || self.bytes + bytes > Self::MAX_BYTES {
            let old = self.fifo.pop_front().unwrap();
            self.bytes -= std::mem::size_of_val(&*self.entries.remove(&old).unwrap());
        }
        self.bytes += bytes;
        self.fifo.push_back(key);
        self.entries.insert(key, schedules);
    }
}

impl Cache {
    fn shard(&self, key: &Blend) -> &Mutex<Shard> {
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        &self.shards[hash.finish() as usize % self.shards.len()]
    }
}

impl Blend {
    // Only smooth::candidate's plain BeatBlend generator supplies this
    // key. The two source grids and clock are deterministic functions of
    // those exact beat coordinates, offsets and the hold decision.
    pub(crate) fn new(
        ctx: &PlanContext<'_>,
        p: &MixPlan,
        grid: [f32; 5],
        hold: bool,
        tonality: crate::score::Tonality,
        reward_key: f32,
    ) -> Option<Self> {
        if cfg!(feature = "trace")
            || ctx.cues_out.iter().chain(ctx.cues_in).any(|c| c.user_set)
            || p.incoming_varispeed
            || p.lanes.loop_a.is_some()
            || p.lanes.loop_b.is_some()
            || p.incoming_start_bar != 0.
        {
            return None;
        }
        Some(Self {
            tracks: [
                ctx.outgoing as *const _ as usize,
                ctx.incoming as *const _ as usize,
            ],
            grid: grid.map(f32::to_bits),
            offsets: [
                ctx.offset_a.rate,
                ctx.offset_a.pitch_semitones,
                ctx.offset_b.rate,
                ctx.offset_b.pitch_semitones,
                p.incoming_offset_end.pitch_semitones,
            ]
            .map(f32::to_bits),
            handoff: p.handoff_bar?.to_bits(),
            hold,
            tonality: tonality as u8,
            reward_key: reward_key.to_bits(),
        })
    }
    pub(crate) fn lookup(&self) -> Option<Schedules> {
        CURRENT.with(|c| {
            let active = c.borrow();
            let shard = active.as_ref()?.blends.shard(self).lock().unwrap();
            shard.entries.get(self).cloned()
        })
    }
    pub(crate) fn remember(self, schedules: Schedules) {
        CURRENT.with(|c| {
            let active = c.borrow();
            let Some(s) = active
                .as_ref()
                .filter(|s| self.tracks.iter().all(|t| s.tracks.contains_key(t)))
            else {
                return;
            };
            s.blends
                .shard(&self)
                .lock()
                .unwrap()
                .insert(self, schedules);
        });
    }
}
