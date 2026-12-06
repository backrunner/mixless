//! Reuse routed observations only while the exact plan and analyses are borrowed.
//! Rendering/finishing may edit every lane: nothing survives this immutable scope.
use mixless_protocol::{MixPlan, TrackAnalysis};
use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
    marker::PhantomData,
    rc::Rc,
    sync::Arc,
};

#[derive(Default)]
struct U32Hasher(u64);
impl Hasher for U32Hasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy)]
pub(super) struct Deck {
    pub source: f32,
    pub selected: [f32; 4],
    pub multiplier: [f32; 3],
    // Up to 4 frame indices in `TrackPower::frames`; `nearby_count == 0` falls
    // back to `bands(track, source, weights)` (covers missing stems, empty
    // windows, and unscoped direct calls).
    pub nearby_idx: [u32; 4],
    pub nearby_count: u8,
}
pub(super) type Controls = [Option<Deck>; 2];
type Foreground = ([f32; 2], [f32; 2]);
#[derive(Default, Clone, Copy)]
struct Sample {
    gen: u64,
    controls: Option<Controls>,
    full: Option<[f32; 2]>,
    foreground: Option<Foreground>,
}

const GRID_LIMIT: usize = 2049;

pub(crate) type SourceDeck = (f32, [u32; 4], u8);

/// Immutable 1/16-bar source positions and nearby stem-frame indices shared
/// across all candidate arrangements of one `(plan, a, b)` window.
pub(crate) struct SourceGrid {
    slots: Vec<[SourceDeck; 2]>,
}

impl SourceGrid {
    pub(crate) fn new(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> Arc<Self> {
        let len = p
            .summary
            .as_ref()
            .map_or(0, |s| (s.length_bars as usize * 16 + 1).min(GRID_LIMIT));
        let mut out_c = crate::cursor::PolylineCursor::new(&p.outgoing_source);
        let mut in_c = crate::cursor::PolylineCursor::new(&p.incoming_source);
        let has_a = !p.outgoing_source.nodes.is_empty();
        let has_b = !p.incoming_source.nodes.is_empty();
        let mut slots = Vec::with_capacity(len);
        for k in 0..len {
            let u = k as f32 * 0.0625;
            let d0 = if has_a {
                let src = out_c.sample(u);
                let (idx, cnt) = super::evidence::nearby_indices(a, src).unwrap_or(([0; 4], 0));
                (src, idx, cnt)
            } else {
                (0., [0; 4], 0)
            };
            let d1 = if has_b {
                let src = in_c.sample(u);
                let (idx, cnt) = super::evidence::nearby_indices(b, src).unwrap_or(([0; 4], 0));
                (src, idx, cnt)
            } else {
                (0., [0; 4], 0)
            };
            slots.push([d0, d1]);
        }
        Arc::new(Self { slots })
    }
}

struct Cache {
    identity: [usize; 3],
    gen: u64,
    grid_len: usize,
    sources: Option<Arc<SourceGrid>>,
    // Direct-indexed fast path for exact 1/16-bar multiples (`0..=128` bars).
    // Reused across `with_plan` scopes via generation stamps to avoid
    // allocating and zeroing hundreds of KB per candidate.
    grid: Vec<Sample>,
    extra: HashMap<u32, Sample, BuildHasherDefault<U32Hasher>>,
    hints: [usize; 23],
}
impl Cache {
    fn new() -> Self {
        Self {
            identity: [0; 3],
            gen: 0,
            grid_len: 0,
            sources: None,
            grid: Vec::new(),
            extra: HashMap::default(),
            hints: [0; 23],
        }
    }
    fn reset(&mut self, id: [usize; 3], grid_len: usize, sources: Option<Arc<SourceGrid>>) {
        self.identity = id;
        self.grid_len = grid_len;
        self.sources = sources;
        self.hints = [0; 23];
        if !self.extra.is_empty() {
            self.extra.clear();
        }
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            self.gen = 1;
            for s in &mut self.grid {
                s.gen = 0;
            }
        }
        if self.grid.len() < grid_len {
            self.grid.resize(grid_len, Sample::default());
        }
    }
    #[inline]
    fn slot(&mut self, slot: usize) -> &mut Sample {
        let entry = &mut self.grid[slot];
        if entry.gen != self.gen {
            *entry = Sample {
                gen: self.gen,
                controls: None,
                full: None,
                foreground: None,
            };
        }
        entry
    }
}
thread_local! {
    static CURRENT: RefCell<Option<Cache>> = const { RefCell::new(None) };
    static SPARE: RefCell<Option<Cache>> = const { RefCell::new(None) };
}
struct Scope<'a>(
    Option<Cache>,
    PhantomData<(&'a MixPlan, &'a TrackAnalysis, Rc<()>)>,
);
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        let finished = CURRENT.with(|c| c.replace(self.0.take()));
        if let Some(mut cache) = finished {
            cache.sources = None;
            SPARE.with(|s| {
                let mut spare = s.borrow_mut();
                if spare
                    .as_ref()
                    .is_none_or(|old| cache.grid.capacity() >= old.grid.capacity())
                {
                    *spare = Some(cache);
                }
            });
        }
    }
}
#[inline]
fn identity(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> [usize; 3] {
    [
        p as *const _ as usize,
        a as *const _ as usize,
        b as *const _ as usize,
    ]
}

#[inline]
fn grid_slot(u: f32, len: usize) -> Option<usize> {
    if u >= 0. {
        let scaled = u * 16.;
        let k = scaled as usize;
        if k < len && (k as f32) * 0.0625 == u {
            return Some(k);
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn with_plan<T>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    f: impl FnOnce() -> T,
) -> T {
    with_plan_sources(p, a, b, None, f)
}

pub(crate) fn with_plan_sources<T>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    sources: Option<Arc<SourceGrid>>,
    f: impl FnOnce() -> T,
) -> T {
    let grid_len = p
        .summary
        .as_ref()
        .map_or(0, |s| (s.length_bars as usize * 16 + 1).min(GRID_LIMIT));
    let mut cache = SPARE
        .with(|s| s.borrow_mut().take())
        .unwrap_or_else(Cache::new);
    cache.reset(identity(p, a, b), grid_len, sources);
    let _scope = Scope(CURRENT.with(|c| c.replace(Some(cache))), PhantomData);
    f()
}

fn cached<T: Copy>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    field: impl Fn(&mut Sample) -> &mut Option<T>,
    compute: impl FnOnce() -> T,
) -> T {
    let id = identity(p, a, b);
    let hit = CURRENT.with(|c| {
        let mut c = c.borrow_mut();
        let cache = c.as_mut().filter(|c| c.identity == id)?;
        if let Some(slot) = grid_slot(u, cache.grid_len) {
            let entry = &mut cache.grid[slot];
            if entry.gen == cache.gen {
                *field(entry)
            } else {
                None
            }
        } else {
            cache.extra.get_mut(&u.to_bits()).and_then(|s| *field(s))
        }
    });
    if let Some(value) = hit {
        return value;
    }
    let value = compute();
    CURRENT.with(|c| {
        if let Some(cache) = c.borrow_mut().as_mut().filter(|c| c.identity == id) {
            if let Some(slot) = grid_slot(u, cache.grid_len) {
                *field(cache.slot(slot)) = Some(value);
            } else {
                // This is an eviction limit, never a sample or candidate budget.
                if cache.extra.len() >= 8192 && !cache.extra.contains_key(&u.to_bits()) {
                    cache.extra.clear();
                }
                *field(cache.extra.entry(u.to_bits()).or_default()) = Some(value);
            }
        }
    });
    value
}

pub(super) fn full(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    f: impl FnOnce() -> [f32; 2],
) -> [f32; 2] {
    cached(p, a, b, u, |s| &mut s.full, f)
}
pub(super) fn foreground(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    f: impl FnOnce() -> Foreground,
) -> Foreground {
    cached(p, a, b, u, |s| &mut s.foreground, f)
}
pub(super) fn with_controls<T>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    compute: impl FnOnce(&mut [usize; 23], Option<[SourceDeck; 2]>) -> Controls,
    use_controls: impl FnOnce(&Controls) -> T,
) -> T {
    let id = identity(p, a, b);
    let mut use_controls = Some(use_controls);
    let hit = CURRENT.with(|c| {
        let c = c.borrow();
        let cache = c.as_ref().filter(|c| c.identity == id)?;
        let controls = if let Some(slot) = grid_slot(u, cache.grid_len) {
            let entry = &cache.grid[slot];
            if entry.gen == cache.gen {
                entry.controls.as_ref()
            } else {
                None
            }
        } else {
            cache
                .extra
                .get(&u.to_bits())
                .and_then(|s| s.controls.as_ref())
        }?;
        Some((use_controls.take().unwrap())(controls))
    });
    if let Some(result) = hit {
        return result;
    }
    let (mut hints, pre_sources) = CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|c| c.identity == id)
            .map_or(([0; 23], None), |c| {
                let src = c.sources.as_ref().and_then(|s| {
                    let slot = grid_slot(u, s.slots.len())?;
                    Some(s.slots[slot])
                });
                (c.hints, src)
            })
    });
    let value = compute(&mut hints, pre_sources);
    let result = (use_controls.take().unwrap())(&value);
    CURRENT.with(|c| {
        if let Some(cache) = c.borrow_mut().as_mut().filter(|c| c.identity == id) {
            cache.hints = hints;
            if let Some(slot) = grid_slot(u, cache.grid_len) {
                cache.slot(slot).controls = Some(value);
            } else {
                if cache.extra.len() >= 8192 && !cache.extra.contains_key(&u.to_bits()) {
                    cache.extra.clear();
                }
                cache.extra.entry(u.to_bits()).or_default().controls = Some(value);
            }
        }
    });
    result
}

#[cfg(test)]
mod tests;
