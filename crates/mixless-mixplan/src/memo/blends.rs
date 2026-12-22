//! Reuse the part schedules for identical source windows across carried
//! departures. A new merit floor still evaluates them in the original order.
use super::CURRENT;
use crate::{
    composition::{FxHashMap, FxHashSet, FxHasher, Schedules, SourceWindow},
    PlanContext,
};
use mixless_protocol::MixPlan;
use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};

const WINDOW_SHARDS: usize = 32;
// The address is valid only for the lifetime of this immutable session.
type GridKey = (usize, [u32; 4]);

#[derive(Default)]
struct SourceWindows {
    entries: FxHashMap<GridKey, Entry>,
    fifo: VecDeque<GridKey>,
    bytes: usize,
}

struct Entry {
    window: Arc<SourceWindow>,
    bytes: usize,
    reused: bool,
}

impl SourceWindows {
    fn budget(tracks: usize) -> usize {
        const MIB: usize = 1024 * 1024;
        tracks.saturating_mul(5 * MIB).min(96 * MIB) / WINDOW_SHARDS
    }

    fn get(
        &mut self,
        grid: GridKey,
        budget: usize,
        reserve: impl FnOnce() -> usize,
    ) -> Arc<SourceWindow> {
        if let Some(hit) = self.entries.get_mut(&grid) {
            hit.reused = true;
            return Arc::clone(&hit.window);
        }
        let window = Arc::new(SourceWindow::default());
        let bytes = reserve();
        if bytes > budget {
            return window;
        }
        // Give shared entrances a second chance when scanning one-off exits.
        // Each pass clears a bit or releases an entry. An in-flight reader
        // retains its own Arc even after this table drops its reference.
        while self.bytes > budget - bytes {
            let oldest = self.fifo.pop_front().unwrap();
            if std::mem::take(&mut self.entries.get_mut(&oldest).unwrap().reused) {
                self.fifo.push_back(oldest);
            } else {
                self.bytes -= self.entries.remove(&oldest).unwrap().bytes;
            }
        }
        self.fifo.push_back(grid);
        self.bytes += bytes;
        self.entries.insert(
            grid,
            Entry {
                window: Arc::clone(&window),
                bytes,
                reused: false,
            },
        );
        window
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
    // Split by grid, not by track. Idle songs leave the shared capacity
    // available for the current pair during sequential repair.
    windows: [Mutex<SourceWindows>; WINDOW_SHARDS],
}

#[derive(Default)]
struct Shard {
    entries: FxHashMap<Blend, Schedules>,
    impossible: FxHashSet<Geometry>,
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
        let mut hash = FxHasher::default();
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
        plan: &MixPlan,
    ) -> Option<[Arc<SourceWindow>; 2]> {
        let [start, _, input, n, factor] = self.geometry.grid;
        let meter = crate::grid::Grid(ctx.outgoing).meter().to_bits();
        CURRENT.with(|current| {
            let active = current.borrow();
            let shared = active.as_ref()?;
            let budget = SourceWindows::budget(shared.tracks.len());
            let get = |track: usize, grid: [u32; 4], analysis, source| {
                shared.tracks.get(&track)?;
                let key = (track, grid);
                let mut hash = FxHasher::default();
                key.hash(&mut hash);
                let shard = &shared.blends.windows[hash.finish() as usize % WINDOW_SHARDS];
                Some(shard.lock().unwrap().get(key, budget, || {
                    SourceWindow::reservation(analysis, source, f32::from_bits(n))
                }))
            };
            let [a, b] = self.geometry.tracks;
            Some([
                get(
                    a,
                    [start, n, meter, 1f32.to_bits()],
                    ctx.outgoing,
                    &plan.outgoing_source,
                )?,
                get(
                    b,
                    [input, n, meter, factor],
                    ctx.incoming,
                    &plan.incoming_source,
                )?,
            ])
        })
    }

    /// Fast pre-integration check for geometries already proven to have no
    /// feasible part schedule (independent of playback rate / clock).
    pub(crate) fn is_impossible(
        ctx: &PlanContext<'_>,
        grid: [f32; 5],
        handoff: f32,
        tonality: crate::score::Tonality,
        incoming_varispeed: bool,
        has_loops: bool,
        incoming_start_bar: f32,
    ) -> bool {
        if cfg!(feature = "trace")
            || ctx.cues_out.iter().chain(ctx.cues_in).any(|c| c.user_set)
            || incoming_varispeed
            || has_loops
            || incoming_start_bar != 0.
        {
            return false;
        }
        let geometry = Geometry {
            tracks: [
                ctx.outgoing as *const _ as usize,
                ctx.incoming as *const _ as usize,
            ],
            grid: grid.map(f32::to_bits),
            handoff: handoff.to_bits(),
            tonality: tonality as u8,
        };
        let mut hash = FxHasher::default();
        geometry.hash(&mut hash);
        CURRENT.with(|c| {
            let active = c.borrow();
            let Some(shared) = active.as_ref() else {
                return false;
            };
            let shard = &shared.blends.shards[hash.finish() as usize % shared.blends.shards.len()];
            let found = shard.lock().unwrap().impossible.contains(&geometry);
            found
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
    fn source_budget_scales_to_a_fixed_session_limit() {
        for n in [1, 3, 22, 40, 106, 200, usize::MAX] {
            let bytes = SourceWindows::budget(n) * WINDOW_SHARDS;
            assert_eq!(
                bytes,
                n.saturating_mul(5 * 1024 * 1024).min(96 * 1024 * 1024)
            );
        }
    }

    #[test]
    fn variable_windows_evict_cold_grids_and_keep_borrowers_alive() {
        let mut windows = SourceWindows::default();
        let a = windows.get((1, [0; 4]), 10, || 3);
        let b = windows.get((1, [1; 4]), 10, || 3);
        let c = windows.get((1, [2; 4]), 10, || 4);
        assert!(Arc::ptr_eq(
            &a,
            &windows.get((1, [0; 4]), 10, || panic!("hit"))
        ));
        // Skip the recently reused entrance, then evict two colder grids.
        windows.get((1, [3; 4]), 10, || 6);
        assert_eq!(windows.bytes, 9);
        assert_eq!(windows.fifo.len(), 2);
        assert_eq!(windows.entries.len(), 2);
        assert_eq!(Arc::strong_count(&a), 2);
        assert_eq!(Arc::strong_count(&b), 1);
        assert_eq!(Arc::strong_count(&c), 1);
        // No truncation or displacement when a single window cannot fit.
        let large = windows.get((1, [4; 4]), 10, || 11);
        assert_eq!(Arc::strong_count(&large), 1);
        assert_eq!(windows.bytes, 9);
        assert!(!windows.entries.contains_key(&(1, [4; 4])));
        assert!(Arc::ptr_eq(
            &a,
            &windows.get((1, [0; 4]), 10, || panic!("hit"))
        ));
    }
}
