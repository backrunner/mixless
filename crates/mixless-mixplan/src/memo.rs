//! Completed plans shared only within an immutable planning request.
//! Never wait for an in-flight plan: a Rayon worker waiting on another worker's
//! nested search could starve the pool. Concurrent cold misses may compute twice.
use crate::{
    composition::{FxHashMap, FxHasher},
    PlanContext, PlannerOptions,
};
use mixless_protocol::{MixPlan, TrackAnalysis};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    hash::BuildHasherDefault,
    marker::PhantomData,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

mod blends;
pub(crate) use blends::Blend;
mod key;
mod weight;
use key::Key;
pub use weight::plan as plan_buffer_bytes;

#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    bytes: usize,
}
impl Limits {
    fn for_tracks(n: usize) -> Self {
        Self {
            entries: n.saturating_mul(n.saturating_add(64)).clamp(256, 8192),
            // Matrix cells only retain a cost. Most plan reuse now happens
            // between adjacent forecasts or successive repair rounds.
            bytes: n.saturating_mul(4).clamp(16, 64) * 1024 * 1024,
        }
    }
}

#[derive(Default)]
struct Values {
    entries: FxHashMap<Key, (Arc<Vec<MixPlan>>, usize)>,
    fifo: VecDeque<Key>,
    bytes: usize,
    peak_bytes: usize,
    hits: usize,
    misses: usize,
    evictions: usize,
}

#[derive(Default)]
struct TrackCache {
    grooves: Mutex<FxHashMap<[u32; 2], Option<Groove>>>,
    owed_peak_zero: OnceLock<Option<(f32, f32)>>,
    owed_peaks: Mutex<FxHashMap<u32, Option<(f32, f32)>>>,
    bar_energy: OnceLock<Arc<crate::energy::TrackBarEnergy>>,
    full_avg_rms: OnceLock<Option<f32>>,
    power: OnceLock<Arc<crate::level::evidence::TrackPower>>,
    audible_ref: OnceLock<Option<f32>>,
    peaks: OnceLock<mixless_protocol::TrackPeaks>,
    stems_valid: OnceLock<bool>,
    instruments: OnceLock<mixless_protocol::TrackInstruments>,
    validated: OnceLock<Result<(), &'static str>>,
    bar_floor: OnceLock<f32>,
    energy_ref: OnceLock<Option<f32>>,
    melody_edges: OnceLock<Vec<f32>>,
    melody_cache: OnceLock<Arc<crate::melody::MelodyCache>>,
    grid: OnceLock<Arc<crate::smooth::GridCache>>,
    tonal_frames: OnceLock<Arc<mixless_protocol::TonalCache>>,
    outer_boundaries: OnceLock<crate::phrasing::OuterBoundaries>,
    kit_level: OnceLock<f32>,
    fade_stats: OnceLock<(f32, Option<f32>)>,
    tempo_masking: [OnceLock<Arc<crate::tempo_masking::TrackMasking>>; 8],
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct Shared {
    id: u64,
    blends: blends::Cache,
    tracks: FxHashMap<usize, Arc<TrackCache>>,
    values: Mutex<Values>,
    sources: crate::evidence::Sources,
    limits: Limits,
}
thread_local! {
    static CURRENT: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    // Mirrors `CURRENT.as_ref().map_or(0, |s| s.id)` (0 under `trace`), allowing
    // lock-free TLS cache hits without borrowing `CURRENT` or cloning `Arc<TrackCache>`.
    static CURRENT_SESSION_ID: Cell<u64> = const { Cell::new(0) };
    // Lock-free per-thread tiny ring for non-zero `owed_peak(track, entry)`
    // queries scoped by monotonic `Shared::id` (never aliases across sessions).
    static OWED_TLS: RefCell<([(u64, usize, u32, Option<(f32, f32)>); 4], usize)> =
        const { RefCell::new(([(0, 0, 0, None); 4], 0)) };
    // Lock-free per-thread direct-mapped cache for `tonal_harmonic_summary`,
    // eliminating cross-worker mutex contention during parallel Best Order scans.
    static TONAL_TLS: RefCell<Option<Box<[(u64, usize, u32, u32, Option<&'static str>, f32)]>>> =
        const { RefCell::new(None) };
    // Lock-free per-thread direct-mapped cache for `needed_prep_bars`.
    static PREP_BARS_TLS: RefCell<Option<Box<[(u64, usize, [u32; 3], Option<f32>)]>>> =
        const { RefCell::new(None) };
}

/// Thread-scoped planning session retaining immutable per-track evidence
/// and sub-plan forecasts across consecutive pair evaluations in one set.
pub struct PlanSession<'a>(Session<'a>);

/// Active thread-local guard for [`PlanSession`]. Restores any outer session on drop.
pub struct PlanSessionScope<'a>(#[allow(dead_code)] Scope<'a>);

impl<'a> PlanSession<'a> {
    pub fn new(tracks: &[&'a TrackAnalysis]) -> Self {
        Self(Session::new(tracks))
    }

    pub fn enter(&self) -> PlanSessionScope<'_> {
        PlanSessionScope(self.0.enter())
    }
}

/// The input borrows remain live until all synchronous worker jobs have joined.
/// Pointer identity is never reused across independent planning requests.
pub(crate) struct Session<'a> {
    shared: Arc<Shared>,
    _tracks: Vec<&'a TrackAnalysis>,
    owner: bool,
}

impl<'a> Session<'a> {
    pub(crate) fn new(tracks: &[&'a TrackAnalysis]) -> Self {
        let existing = CURRENT.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|s| {
                    tracks
                        .iter()
                        .all(|t| s.tracks.contains_key(&(*t as *const _ as usize)))
                })
                .cloned()
        });
        let owner = existing.is_none();
        Self {
            shared: existing.unwrap_or_else(|| {
                let mut map = FxHashMap::with_capacity_and_hasher(
                    tracks.len(),
                    BuildHasherDefault::<FxHasher>::default(),
                );
                for t in tracks {
                    map.entry(*t as *const _ as usize)
                        .or_insert_with(|| Arc::new(TrackCache::default()));
                }
                Arc::new(Shared {
                    id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
                    blends: Default::default(),
                    tracks: map,
                    values: Mutex::new(Values::default()),
                    sources: crate::evidence::Sources::default(),
                    limits: Limits::for_tracks(tracks.len()),
                })
            }),
            _tracks: tracks.to_vec(),
            owner,
        }
    }

    pub(crate) fn enter(&self) -> Scope<'_> {
        install(Some(Arc::clone(&self.shared)))
    }
}

pub(crate) struct Scope<'a> {
    previous: Option<Arc<Shared>>,
    _borrow: PhantomData<(&'a (), Rc<()>)>,
}
fn install<'a>(shared: Option<Arc<Shared>>) -> Scope<'a> {
    let next_id = if cfg!(feature = "trace") {
        0
    } else {
        shared.as_ref().map_or(0, |s| s.id)
    };
    CURRENT_SESSION_ID.set(next_id);
    Scope {
        previous: CURRENT.with(|c| c.replace(shared)),
        _borrow: PhantomData,
    }
}
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        let prev = self.previous.take();
        let prev_id = if cfg!(feature = "trace") {
            0
        } else {
            prev.as_ref().map_or(0, |s| s.id)
        };
        CURRENT_SESSION_ID.set(prev_id);
        CURRENT.with(|c| c.replace(prev));
    }
}

/// Only the synchronous map helper may carry this token to another worker.
/// `with_workers` owns it until every worker has joined; it cannot escape.
pub(crate) struct Workers(Option<Arc<Shared>>);
impl Workers {
    pub(crate) fn enter(&self) -> Scope<'_> {
        install(self.0.clone())
    }
}
pub(crate) fn with_workers<T>(f: impl FnOnce(&Workers) -> T) -> T {
    let workers = Workers(CURRENT.with(|c| c.borrow().clone()));
    f(&workers)
}

pub(crate) fn sources(a: &TrackAnalysis, b: &TrackAnalysis) -> Option<crate::evidence::Sources> {
    if cfg!(feature = "trace") {
        return None;
    }
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|s| {
                [a, b]
                    .iter()
                    .all(|t| s.tracks.contains_key(&(*t as *const _ as usize)))
            })
            .map(|s| s.sources.clone())
    })
}

fn track_cache(t: &TrackAnalysis) -> Option<Arc<TrackCache>> {
    if cfg!(feature = "trace") {
        return None;
    }
    let key = t as *const _ as usize;
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.tracks.get(&key).cloned())
    })
}

/// Borrow an already-initialized field on `TrackCache` without cloning its `Arc`.
#[inline]
fn with_track_cache_ref<T>(
    t: &TrackAnalysis,
    f: impl FnOnce(&TrackCache) -> Option<T>,
) -> Option<T> {
    if cfg!(feature = "trace") {
        return None;
    }
    let key = t as *const _ as usize;
    CURRENT.with(|c| {
        let borrow = c.borrow();
        let tc = borrow.as_ref()?.tracks.get(&key)?;
        f(tc)
    })
}

pub(crate) fn track_power(t: &TrackAnalysis) -> Option<Arc<crate::level::evidence::TrackPower>> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.power.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(Arc::clone(
        cache
            .power
            .get_or_init(|| crate::level::evidence::TrackPower::new(t)),
    ))
}

pub(crate) fn audible_reference(t: &TrackAnalysis) -> Option<Option<f32>> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.audible_ref.get().copied()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(
        *cache
            .audible_ref
            .get_or_init(|| crate::experience::signal::measure_reference(t)),
    )
}

pub(crate) fn track_peaks(t: &TrackAnalysis) -> Option<mixless_protocol::TrackPeaks> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.peaks.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(
        cache
            .peaks
            .get_or_init(|| mixless_protocol::TrackPeaks::new(t))
            .clone(),
    )
}

pub(crate) fn stems_valid(t: &TrackAnalysis) -> bool {
    let Some(s) = t.stems.as_ref() else {
        return true;
    };
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.stems_valid.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.stems_valid.get_or_init(|| s.valid(t.duration_sec));
    }
    s.valid(t.duration_sec)
}

pub(crate) fn track_instruments(t: &TrackAnalysis) -> Option<mixless_protocol::TrackInstruments> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.instruments.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    let valid = stems_valid(t);
    Some(
        cache
            .instruments
            .get_or_init(|| {
                if valid {
                    mixless_protocol::TrackInstruments::new_validated(t)
                } else {
                    mixless_protocol::TrackInstruments::empty()
                }
            })
            .clone(),
    )
}

/// Pre-populate per-track evidence before spawning sibling lookahead branches
/// on the same `(outgoing, incoming)` pair so 3 workers do not race to compute
/// duplicate `TrackPower` and `TrackInstruments` simultaneously.
pub(crate) fn warm_pair(a: &TrackAnalysis, b: &TrackAnalysis, stems: bool) {
    if cfg!(feature = "trace") {
        return;
    }
    let is_warm = |t: &TrackAnalysis| {
        with_track_cache_ref(t, |tc| {
            let ok = tc.power.get().is_some()
                && tc.peaks.get().is_some()
                && tc.validated.get().is_some()
                && (!stems || tc.instruments.get().is_some());
            Some(ok)
        })
        .unwrap_or(true)
    };
    let (wa, wb) = (is_warm(a), is_warm(b));
    if wa && wb {
        return;
    }
    let warm_one = |t: &TrackAnalysis| {
        let _ = validate_track(t, crate::validate_track_analysis);
        let _ = track_power(t);
        let _ = audible_reference(t);
        let _ = track_peaks(t);
        if stems {
            let _ = track_instruments(t);
        }
    };
    if !wa && !wb && !std::ptr::eq(a, b) && !crate::order::parallel::saturated() {
        let pair = [a, b];
        let _ = crate::order::parallel::map(2, |d| warm_one(pair[d]));
    } else {
        if !wa {
            warm_one(a);
        }
        if !wb {
            warm_one(b);
        }
    }
}

pub(crate) fn validate_track(
    t: &TrackAnalysis,
    check: impl FnOnce(&TrackAnalysis) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.validated.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.validated.get_or_init(|| check(t));
    }
    check(t)
}

pub(crate) fn bar_floor(t: &TrackAnalysis, compute: impl FnOnce(&TrackAnalysis) -> f32) -> f32 {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.bar_floor.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.bar_floor.get_or_init(|| compute(t));
    }
    compute(t)
}

fn track_cache_with_session(t: &TrackAnalysis) -> Option<(u64, Arc<TrackCache>)> {
    if cfg!(feature = "trace") {
        return None;
    }
    let key = t as *const _ as usize;
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.tracks.get(&key).map(|tc| (s.id, Arc::clone(tc))))
    })
}

pub(crate) fn owed_peak(
    t: &TrackAnalysis,
    entry: f32,
    compute: impl FnOnce(&TrackAnalysis, f32) -> Option<(f32, f32)>,
) -> Option<(f32, f32)> {
    let key = entry.to_bits();
    if key == 0.0f32.to_bits() {
        if let Some(hit) = with_track_cache_ref(t, |tc| tc.owed_peak_zero.get().copied()) {
            return hit;
        }
        let Some(cache) = track_cache(t) else {
            return compute(t, 0.);
        };
        return *cache.owed_peak_zero.get_or_init(|| compute(t, 0.));
    }
    let session_id = CURRENT_SESSION_ID.get();
    let ptr = t as *const _ as usize;
    if session_id != 0 {
        if let Some(hit) = OWED_TLS.with(|tls| {
            let borrow = tls.borrow();
            borrow
                .0
                .iter()
                .find(|&&(sid, p, k, _)| sid == session_id && p == ptr && k == key)
                .map(|&(_, _, _, v)| v)
        }) {
            return hit;
        }
    }
    let Some((session_id, cache)) = track_cache_with_session(t) else {
        return compute(t, entry);
    };
    let cached = cache.owed_peaks.lock().unwrap().get(&key).copied();
    let value = match cached {
        Some(v) => v,
        None => {
            let v = compute(t, entry);
            let mut entries = cache.owed_peaks.lock().unwrap();
            if entries.len() < 256 {
                entries.insert(key, v);
            }
            v
        }
    };
    OWED_TLS.with(|tls| {
        let mut borrow = tls.borrow_mut();
        let slot = borrow.1 & 3;
        borrow.0[slot] = (session_id, ptr, key, value);
        borrow.1 = borrow.1.wrapping_add(1);
    });
    value
}

pub(crate) fn track_bar_energy(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::energy::TrackBarEnergy,
) -> Option<Arc<crate::energy::TrackBarEnergy>> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.bar_energy.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(Arc::clone(
        cache.bar_energy.get_or_init(|| Arc::new(compute(t))),
    ))
}

pub(crate) fn full_average_rms(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> Option<f32>,
) -> Option<f32> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.full_avg_rms.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.full_avg_rms.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn energy_reference(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> Option<f32>,
) -> Option<f32> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.energy_ref.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.energy_ref.get_or_init(|| compute(t));
    }
    compute(t)
}

type Groove = ([f32; 12], f32);

/// Phase bins depend only on this track and the exact source interval.
/// A different partner or playback offset can reuse the measurement,
/// but the compatibility of the two decks is still computed per pair.
pub(crate) fn groove(
    t: &TrackAnalysis,
    range: (f32, f32),
    compute: impl FnOnce(&TrackAnalysis, f32, f32) -> Option<Groove>,
) -> Option<Groove> {
    let key = [range.0.to_bits(), range.1.to_bits()];
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.grooves.lock().unwrap().get(&key).copied()) {
        return hit;
    }
    let Some(cache) = track_cache(t) else {
        return compute(t, range.0, range.1);
    };
    let value = compute(t, range.0, range.1);
    let mut entries = cache.grooves.lock().unwrap();
    if entries.len() < 4096 {
        entries.insert(key, value);
    }
    value
}

pub(crate) fn melody_edges(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> Vec<f32>,
) -> Vec<f32> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.melody_edges.get().cloned()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return cache.melody_edges.get_or_init(|| compute(t)).clone();
    }
    compute(t)
}

pub(crate) fn melody_cache(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::melody::MelodyCache,
) -> Arc<crate::melody::MelodyCache> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.melody_cache.get().cloned()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return Arc::clone(cache.melody_cache.get_or_init(|| Arc::new(compute(t))));
    }
    Arc::new(compute(t))
}

pub(crate) fn grid_cache(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::smooth::GridCache,
) -> Option<Arc<crate::smooth::GridCache>> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.grid.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(Arc::clone(cache.grid.get_or_init(|| Arc::new(compute(t)))))
}

#[cfg(test)]
pub(crate) fn tonal_cache(t: &TrackAnalysis) -> Option<Arc<mixless_protocol::TonalCache>> {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.tonal_frames.get().cloned()) {
        return Some(hit);
    }
    let cache = track_cache(t)?;
    Some(Arc::clone(cache.tonal_frames.get_or_init(|| {
        Arc::new(mixless_protocol::TonalCache::new(t))
    })))
}

pub(crate) fn tonal_summary(
    t: &TrackAnalysis,
    start: f32,
    end: f32,
) -> (Option<&'static str>, f32) {
    const SLOTS: usize = 4096;
    let session_id = CURRENT_SESSION_ID.get();
    if session_id == 0 {
        return mixless_protocol::tonal_harmonic_summary(t, None, start, end);
    }
    let ptr = t as *const _ as usize;
    let (s_bits, e_bits) = (start.to_bits(), end.to_bits());
    let key64 = ((s_bits as u64) << 32) | (e_bits as u64);
    let slot = ((ptr as u64).wrapping_mul(0x517c_c1b7_2722_0a95) ^ key64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15) as usize
        & (SLOTS - 1);
    if let Some(hit) = TONAL_TLS.with(|tls| {
        let borrow = tls.borrow();
        let table = borrow.as_deref()?;
        let entry = table[slot];
        (entry.0 == session_id && entry.1 == ptr && entry.2 == s_bits && entry.3 == e_bits)
            .then_some((entry.4, entry.5))
    }) {
        return hit;
    }
    // Borrow `TrackCache` without cloning its `Arc` while computing the pure
    // read-only summary, avoiding cross-core refcount bouncing.
    let computed = CURRENT.with(|c| {
        let borrow = c.borrow();
        let tc = borrow.as_ref()?.tracks.get(&ptr)?;
        let frames = tc
            .tonal_frames
            .get_or_init(|| Arc::new(mixless_protocol::TonalCache::new(t)));
        Some(mixless_protocol::tonal_harmonic_summary(
            t,
            Some(frames),
            start,
            end,
        ))
    });
    let Some(value) = computed else {
        return mixless_protocol::tonal_harmonic_summary(t, None, start, end);
    };
    TONAL_TLS.with(|tls| {
        let mut borrow = tls.borrow_mut();
        let table =
            borrow.get_or_insert_with(|| vec![(0, 0, 0, 0, None, 0.); SLOTS].into_boxed_slice());
        table[slot] = (session_id, ptr, s_bits, e_bits, value.0, value.1);
    });
    value
}

pub(crate) fn outer_boundaries(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::phrasing::OuterBoundaries,
) -> crate::phrasing::OuterBoundaries {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.outer_boundaries.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.outer_boundaries.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn prep_bars(
    t: &TrackAnalysis,
    key: [u32; 3],
    compute: impl FnOnce() -> Option<f32>,
) -> Option<f32> {
    const SLOTS: usize = 1024;
    let session_id = CURRENT_SESSION_ID.get();
    if session_id == 0 {
        return compute();
    }
    let ptr = t as *const _ as usize;
    let h = ((ptr as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
        ^ (((key[0] as u64) << 32) | key[1] as u64))
        .wrapping_mul(0x517c_c1b7_2722_0a95)
        ^ key[2] as u64;
    let slot = (h.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize & (SLOTS - 1);
    if let Some(hit) = PREP_BARS_TLS.with(|tls| {
        let borrow = tls.borrow();
        let table = borrow.as_deref()?;
        let entry = table[slot];
        (entry.0 == session_id && entry.1 == ptr && entry.2 == key).then_some(entry.3)
    }) {
        return hit;
    }
    let in_session = CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|s| s.tracks.contains_key(&ptr))
    });
    if !in_session {
        return compute();
    }
    let value = compute();
    PREP_BARS_TLS.with(|tls| {
        let mut borrow = tls.borrow_mut();
        let table =
            borrow.get_or_insert_with(|| vec![(0, 0, [0; 3], None); SLOTS].into_boxed_slice());
        table[slot] = (session_id, ptr, key, value);
    });
    value
}

pub(crate) fn kit_level(t: &TrackAnalysis, compute: impl FnOnce(&TrackAnalysis) -> f32) -> f32 {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.kit_level.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.kit_level.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn fade_stats(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> (f32, Option<f32>),
) -> (f32, Option<f32>) {
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.fade_stats.get().copied()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return *cache.fade_stats.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn tempo_masking(
    t: &TrackAnalysis,
    varispeed: bool,
    decelerating: bool,
    allow_elevated: bool,
    compute: impl FnOnce(&TrackAnalysis) -> crate::tempo_masking::TrackMasking,
) -> Arc<crate::tempo_masking::TrackMasking> {
    let slot =
        ((varispeed as usize) << 2) | ((decelerating as usize) << 1) | (allow_elevated as usize);
    if let Some(hit) = with_track_cache_ref(t, |tc| tc.tempo_masking[slot].get().cloned()) {
        return hit;
    }
    if let Some(cache) = track_cache(t) {
        return Arc::clone(cache.tempo_masking[slot].get_or_init(|| Arc::new(compute(t))));
    }
    Arc::new(compute(t))
}

pub(crate) fn plans(
    ctx: &PlanContext<'_>,
    options: &PlannerOptions,
    collect: bool,
    compute: impl FnOnce() -> Vec<MixPlan>,
) -> Vec<MixPlan> {
    // Trace collectors must still observe every rejection from the real search.
    let shared = (!cfg!(feature = "trace"))
        .then(|| CURRENT.with(|c| c.borrow().clone()))
        .flatten();
    let Some(shared) = shared.filter(|s| {
        [ctx.outgoing, ctx.incoming]
            .iter()
            .all(|t| s.tracks.contains_key(&(*t as *const _ as usize)))
    }) else {
        return compute();
    };
    let key = Key::new(ctx, options, collect);
    let hit = {
        let mut values = shared.values.lock().unwrap();
        let hit = values.entries.get(&key).map(|(p, _)| Arc::clone(p));
        if hit.is_some() {
            values.hits += 1;
        } else {
            values.misses += 1;
        }
        hit
    };
    if let Some(plans) = hit {
        return plans.as_ref().clone();
    }
    let plans = compute();
    let bytes = weight::plans(&plans) + key.bytes() * 2 + 128;
    if bytes <= shared.limits.bytes {
        let stored = Arc::new(plans.clone());
        let mut values = shared.values.lock().unwrap();
        if !values.entries.contains_key(&key) {
            while values.entries.len() >= shared.limits.entries
                || values.bytes + bytes > shared.limits.bytes
            {
                let old = values.fifo.pop_front().expect("cache budget has an entry");
                if let Some((_, size)) = values.entries.remove(&old) {
                    values.bytes -= size;
                    values.evictions += 1;
                }
            }
            values.fifo.push_back(key.clone());
            values.entries.insert(key, (stored, bytes));
            values.bytes += bytes;
            values.peak_bytes = values.peak_bytes.max(values.bytes);
        }
    }
    plans
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if !self.owner {
            return;
        }
        #[cfg(feature = "audit")]
        if let Some(path) = std::env::var_os("MIXLESS_PLAN_CACHE_STATS") {
            use std::io::Write;
            let values = self.shared.values.lock().unwrap();
            let stats = serde_json::json!({"hits":values.hits,"misses":values.misses,"entries":values.entries.len(),"evictions":values.evictions,"peak_bytes":values.peak_bytes,"limit_bytes":self.shared.limits.bytes,"limit_entries":self.shared.limits.entries});
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(f, "{stats}");
            }
        }
    }
}

#[cfg(test)]
mod tests;
