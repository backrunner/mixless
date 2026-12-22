//! Completed plans shared only within an immutable planning request.
//! Never wait for an in-flight plan: a Rayon worker waiting on another worker's
//! nested search could starve the pool. Concurrent cold misses may compute twice.
use crate::{PlanContext, PlannerOptions};
use mixless_protocol::{MixPlan, TrackAnalysis};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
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
    entries: HashMap<Key, (Arc<Vec<MixPlan>>, usize)>,
    fifo: VecDeque<Key>,
    bytes: usize,
    peak_bytes: usize,
    hits: usize,
    misses: usize,
    evictions: usize,
}

#[derive(Default)]
struct TrackCache {
    grooves: Mutex<HashMap<[u32; 2], Option<Groove>>>,
    owed_peak_zero: OnceLock<Option<(f32, f32)>>,
    owed_peaks: Mutex<HashMap<u32, Option<(f32, f32)>>>,
    bar_energy: OnceLock<Arc<crate::energy::TrackBarEnergy>>,
    full_avg_rms: OnceLock<Option<f32>>,
    power: OnceLock<Arc<crate::level::evidence::TrackPower>>,
    audible_ref: OnceLock<Option<f32>>,
    peaks: OnceLock<mixless_protocol::TrackPeaks>,
    instruments: OnceLock<mixless_protocol::TrackInstruments>,
    validated: OnceLock<Result<(), &'static str>>,
    bar_floor: OnceLock<f32>,
    energy_ref: OnceLock<Option<f32>>,
    melody_edges: OnceLock<Vec<f32>>,
    melody_cache: OnceLock<Arc<crate::melody::MelodyCache>>,
    grid: OnceLock<Arc<crate::smooth::GridCache>>,
    tonal_frames: OnceLock<Arc<mixless_protocol::TonalCache>>,
    kit_level: OnceLock<f32>,
    fade_stats: OnceLock<(f32, Option<f32>)>,
    tempo_masking: [OnceLock<Arc<crate::tempo_masking::TrackMasking>>; 8],
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct Shared {
    id: u64,
    blends: blends::Cache,
    tracks: HashMap<usize, Arc<TrackCache>>,
    values: Mutex<Values>,
    sources: crate::evidence::Sources,
    limits: Limits,
}
thread_local! {
    static CURRENT: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    // Lock-free per-thread tiny ring for non-zero `owed_peak(track, entry)`
    // queries scoped by monotonic `Shared::id` (never aliases across sessions).
    static OWED_TLS: RefCell<([(u64, usize, u32, Option<(f32, f32)>); 4], usize)> =
        const { RefCell::new(([(0, 0, 0, None); 4], 0)) };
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
                let mut map = HashMap::with_capacity(tracks.len());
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
    Scope {
        previous: CURRENT.with(|c| c.replace(shared)),
        _borrow: PhantomData,
    }
}
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        CURRENT.with(|c| c.replace(self.previous.take()));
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

pub(crate) fn track_power(t: &TrackAnalysis) -> Option<Arc<crate::level::evidence::TrackPower>> {
    let cache = track_cache(t)?;
    Some(Arc::clone(
        cache
            .power
            .get_or_init(|| crate::level::evidence::TrackPower::new(t)),
    ))
}

pub(crate) fn audible_reference(t: &TrackAnalysis) -> Option<Option<f32>> {
    let cache = track_cache(t)?;
    Some(
        *cache
            .audible_ref
            .get_or_init(|| crate::experience::signal::measure_reference(t)),
    )
}

pub(crate) fn track_peaks(t: &TrackAnalysis) -> Option<mixless_protocol::TrackPeaks> {
    let cache = track_cache(t)?;
    Some(
        cache
            .peaks
            .get_or_init(|| mixless_protocol::TrackPeaks::new(t))
            .clone(),
    )
}

pub(crate) fn track_instruments(t: &TrackAnalysis) -> Option<mixless_protocol::TrackInstruments> {
    let cache = track_cache(t)?;
    Some(
        cache
            .instruments
            .get_or_init(|| mixless_protocol::TrackInstruments::new(t))
            .clone(),
    )
}

pub(crate) fn validate_track(
    t: &TrackAnalysis,
    check: impl FnOnce(&TrackAnalysis) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if let Some(cache) = track_cache(t) {
        return *cache.validated.get_or_init(|| check(t));
    }
    check(t)
}

pub(crate) fn bar_floor(t: &TrackAnalysis, compute: impl FnOnce(&TrackAnalysis) -> f32) -> f32 {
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
    let Some((session_id, cache)) = track_cache_with_session(t) else {
        return compute(t, entry);
    };
    let key = entry.to_bits();
    if key == 0.0f32.to_bits() {
        return *cache.owed_peak_zero.get_or_init(|| compute(t, 0.));
    }
    let ptr = t as *const _ as usize;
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
    let cache = track_cache(t)?;
    Some(Arc::clone(
        cache.bar_energy.get_or_init(|| Arc::new(compute(t))),
    ))
}

pub(crate) fn full_average_rms(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> Option<f32>,
) -> Option<f32> {
    if let Some(cache) = track_cache(t) {
        return *cache.full_avg_rms.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn energy_reference(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> Option<f32>,
) -> Option<f32> {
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
    let Some(cache) = track_cache(t) else {
        return compute(t, range.0, range.1);
    };
    let key = [range.0.to_bits(), range.1.to_bits()];
    if let Some(value) = cache.grooves.lock().unwrap().get(&key) {
        return *value;
    }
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
    if let Some(cache) = track_cache(t) {
        return cache.melody_edges.get_or_init(|| compute(t)).clone();
    }
    compute(t)
}

pub(crate) fn melody_cache(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::melody::MelodyCache,
) -> Arc<crate::melody::MelodyCache> {
    if let Some(cache) = track_cache(t) {
        return Arc::clone(cache.melody_cache.get_or_init(|| Arc::new(compute(t))));
    }
    Arc::new(compute(t))
}

pub(crate) fn grid_cache(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> crate::smooth::GridCache,
) -> Option<Arc<crate::smooth::GridCache>> {
    let cache = track_cache(t)?;
    Some(Arc::clone(cache.grid.get_or_init(|| Arc::new(compute(t)))))
}

pub(crate) fn tonal_cache(t: &TrackAnalysis) -> Option<Arc<mixless_protocol::TonalCache>> {
    let cache = track_cache(t)?;
    Some(Arc::clone(cache.tonal_frames.get_or_init(|| {
        Arc::new(mixless_protocol::TonalCache::new(t))
    })))
}

pub(crate) fn kit_level(t: &TrackAnalysis, compute: impl FnOnce(&TrackAnalysis) -> f32) -> f32 {
    if let Some(cache) = track_cache(t) {
        return *cache.kit_level.get_or_init(|| compute(t));
    }
    compute(t)
}

pub(crate) fn fade_stats(
    t: &TrackAnalysis,
    compute: impl FnOnce(&TrackAnalysis) -> (f32, Option<f32>),
) -> (f32, Option<f32>) {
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
    if let Some(cache) = track_cache(t) {
        let slot = ((varispeed as usize) << 2)
            | ((decelerating as usize) << 1)
            | (allow_elevated as usize);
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
