//! Reuse the part schedules for identical source windows across carried
//! departures. A new merit floor still evaluates them in the original order.
use super::CURRENT;
use crate::{composition::Schedules, PlanContext};
use mixless_protocol::MixPlan;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex},
};

type GridKey = [u32; 4];

#[derive(Default)]
pub(super) struct SourceWindows {
    entries: HashMap<GridKey, Arc<crate::composition::SourceWindow>>,
    fifo: VecDeque<GridKey>,
}

impl SourceWindows {
    fn get(&mut self, grid: GridKey, capacity: usize) -> Arc<crate::composition::SourceWindow> {
        if let Some(hit) = self.entries.get(&grid) {
            return Arc::clone(hit);
        }
        // Evict just one cold window. Clearing the entire track here would
        // discard all of the entrances shared by concurrent pair searches.
        if self.entries.len() >= capacity {
            self.entries.remove(&self.fifo.pop_front().unwrap());
        }
        self.fifo.push_back(grid);
        Arc::clone(self.entries.entry(grid).or_default())
    }
}

// Input geometry determines the source frames and the legal seed shapes.
// The complete blend key below also fixes the playback clock and tuning.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Geometry {
    tracks: [usize; 2],
    grid: [u32; 5],
    handoff: u32,
    tonality: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Blend {
    geometry: Geometry,
    offsets: [u32; 5],
    hold: bool,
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
    impossible: HashSet<Geometry>,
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
        key.geometry.hash(&mut hash);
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
            geometry: Geometry {
                tracks: [
                    ctx.outgoing as *const _ as usize,
                    ctx.incoming as *const _ as usize,
                ],
                grid: grid.map(f32::to_bits),
                handoff: p.handoff_bar?.to_bits(),
                tonality: tonality as u8,
            },
            offsets: [
                ctx.offset_a.rate,
                ctx.offset_a.pitch_semitones,
                ctx.offset_b.rate,
                ctx.offset_b.pitch_semitones,
                p.incoming_offset_end.pitch_semitones,
            ]
            .map(f32::to_bits),
            hold,
            reward_key: reward_key.to_bits(),
        })
    }

    // smooth::timing builds these grids as start + u * meter * factor.
    // Identical grids share source observations even on different decks.
    // The incoming step uses the outgoing meter and the tempo mapping.
    pub(crate) fn sources(
        &self,
        ctx: &PlanContext<'_>,
    ) -> Option<[Arc<crate::composition::SourceWindow>; 2]> {
        let [start, _, input, n, factor] = self.geometry.grid;
        let meter = crate::grid::Grid(ctx.outgoing).meter().to_bits();
        CURRENT.with(|current| {
            let active = current.borrow();
            let shared = active.as_ref()?;
            // Budget by immutable track, not number of directed pairs.
            // A window carries 129 power samples plus the measured breaths.
            // A small request never reserves the entire playlist budget.
            let capacity = (32768 / shared.tracks.len().max(1)).clamp(1, 1024);
            let get = |track: usize, grid: GridKey| {
                let mut windows = shared.tracks.get(&track)?.windows.lock().unwrap();
                Some(windows.get(grid, capacity))
            };
            let [a, b] = self.geometry.tracks;
            Some([
                get(a, [start, n, meter, 1f32.to_bits()])?,
                get(b, [input, n, meter, factor])?,
            ])
        })
    }

    pub(crate) fn lookup(&self) -> Option<Schedules> {
        CURRENT.with(|c| {
            let active = c.borrow();
            let shard = active.as_ref()?.blends.shard(self).lock().unwrap();
            if shard.impossible.contains(&self.geometry) {
                Some(Schedules::default())
            } else {
                shard.entries.get(self).cloned()
            }
        })
    }

    /// Only for empty searches that made no clock-dependent drum choice.
    /// Never promote a failed budget check or an evaluated schedule here.
    pub(crate) fn reject_geometry(self) {
        self.update(|shard| {
            // Independent of the byte budget for scored schedules.
            const MAX_REJECTIONS_PER_SHARD: usize = 4096;
            if shard.impossible.len() >= MAX_REJECTIONS_PER_SHARD {
                shard.impossible.clear();
            }
            shard.impossible.insert(self.geometry);
        });
    }

    pub(crate) fn remember(self, schedules: Schedules) {
        self.update(|shard| {
            if !shard.impossible.contains(&self.geometry) {
                shard.insert(self, schedules);
            }
        });
    }

    fn update(&self, f: impl FnOnce(&mut Shard)) {
        CURRENT.with(|c| {
            let active = c.borrow();
            let Some(s) = active.as_ref().filter(|s| {
                self.geometry
                    .tracks
                    .iter()
                    .all(|t| s.tracks.contains_key(t))
            }) else {
                return;
            };
            f(&mut s.blends.shard(self).lock().unwrap());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_window_only_evicts_the_oldest_grid_and_keeps_borrowers_alive() {
        let mut windows = SourceWindows::default();
        let a = windows.get([0; 4], 2);
        let b = windows.get([1; 4], 2);
        windows.get([2; 4], 2);
        assert!(Arc::ptr_eq(&b, &windows.get([1; 4], 2)));
        assert!(!Arc::ptr_eq(&a, &windows.get([0; 4], 2)));
        assert_eq!(windows.fifo.len(), 2);
        assert_eq!(windows.entries.len(), 2);
    }
}
