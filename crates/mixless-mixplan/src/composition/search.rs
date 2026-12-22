//! Exact memoization within one immutable arrangement search. Different seeds
//! often descend through the same shapes; neither failures nor successes need
//! to be scored again. The iteration order and strict tie rules stay unchanged.
//! Drum variants may share a failed vocal/tonal/foreground gate; level failures
//! and successful scores always retain the complete shape key in the table.
use super::{cost::Rejection, Frame, Shape, Tonality};
use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    sync::Mutex,
};

#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl FxHasher {
    #[inline]
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let w = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.mix(w);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let w = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            self.mix(w);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.mix(b as u64);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix(i as u64);
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.mix(i as u64);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.mix(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

pub(super) type ShapeKey = [u64; 8];
pub(super) type SharedKey = [u64; 6];

#[inline(always)]
fn pack_fade(f: super::Fade) -> u64 {
    (f.start.to_bits() as u64) | ((f.end.to_bits() as u64) << 32)
}

#[inline]
pub(super) fn key(shape: &Shape) -> ShapeKey {
    [
        pack_fade(shape[0][0]),
        pack_fade(shape[0][1]),
        pack_fade(shape[0][2]),
        pack_fade(shape[0][3]),
        pack_fade(shape[1][0]),
        pack_fade(shape[1][1]),
        pack_fade(shape[1][2]),
        pack_fade(shape[1][3]),
    ]
}

#[inline]
pub(super) fn shared_key(k: &ShapeKey) -> SharedKey {
    [k[0], k[2], k[3], k[4], k[6], k[7]]
}

#[inline]
pub(super) fn shape_shared_key(shape: &Shape) -> SharedKey {
    [
        pack_fade(shape[0][0]),
        pack_fade(shape[0][2]),
        pack_fade(shape[0][3]),
        pack_fade(shape[1][0]),
        pack_fade(shape[1][2]),
        pack_fade(shape[1][3]),
    ]
}

#[inline]
fn shard_index(shared: &SharedKey) -> usize {
    let mut h = FxHasher::default();
    for &w in shared {
        h.mix(w);
    }
    let v = h.finish();
    ((v ^ (v >> 32)) as usize) & 31
}

#[derive(Default)]
struct Cache {
    values: FxHashMap<ShapeKey, Option<f32>>,
    rejected: FxHashSet<SharedKey>,
}

#[derive(Default)]
pub(super) struct SerialCache {
    values: FxHashMap<ShapeKey, Option<f32>>,
    pub(super) rejected: FxHashSet<SharedKey>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SharedState {
    Unprepared,
    Prepared,
    Rejected,
}

pub(super) struct Costs {
    prepared: super::cost::Prepared,
    values: [Mutex<Cache>; 32],
}

/// A failed gate only constrains the parts it heard over its own interval.
/// The source frames and sample times are immutable for the whole job.
/// Pre-classify each recorded fade once so hot rejection checks skip redundant
/// `is_finite` and interval comparisons.
struct Conflict<const K: usize> {
    fades: [[super::Fade; 2]; K],
    // Bit 0: `a.start.min(a.end) > last`; Bit 1: `a.end <= first`.
    flags: [[u8; 2]; K],
    first: f32,
    last: f32,
}

impl<const K: usize> Conflict<K> {
    fn new(shape: &Shape, first: f32, last: f32, parts: [usize; K]) -> Option<Self> {
        let mut fades = [[super::Fade { start: 0., end: 0. }; 2]; K];
        let mut flags = [[0u8; 2]; K];
        for i in 0..K {
            let part = parts[i];
            for deck in 0..2 {
                let a = shape[deck][part];
                if !a.start.is_finite() || !a.end.is_finite() {
                    return None;
                }
                fades[i][deck] = a;
                let mut flag = 0u8;
                if a.start.min(a.end) > last {
                    flag |= 1;
                }
                if a.end <= first {
                    flag |= 2;
                }
                flags[i][deck] = flag;
            }
        }
        Some(Self {
            fades,
            flags,
            first,
            last,
        })
    }

    #[inline(always)]
    fn repeats(&self, shape: &Shape, parts: [usize; K]) -> bool {
        for i in 0..K {
            let part = parts[i];
            for deck in 0..2 {
                let a = self.fades[i][deck];
                let b = shape[deck][part];
                // Recorded fades are guaranteed finite, so exact equality
                // proves `b` is finite without separate finiteness checks.
                if a.start == b.start && a.end == b.end {
                    continue;
                }
                let flag = self.flags[i][deck];
                if flag == 0 {
                    return false;
                }
                if !b.start.is_finite() || !b.end.is_finite() {
                    return false;
                }
                if ((flag & 1) != 0 && b.start.min(b.end) > self.last)
                    || ((flag & 2) != 0 && b.end <= self.first)
                {
                    continue;
                }
                return false;
            }
        }
        true
    }
}

/// Fixed-capacity ring of exact conflict certificates per gate. Keeping several
/// recent examples prevents thrashing when an inner loop cycles over 4-5 voice
/// alternatives while outer melody/bass fades advance.
struct ConflictRing<const K: usize, const CAP: usize> {
    items: [Option<Conflict<K>>; CAP],
    len: usize,
    next: usize,
}

impl<const K: usize, const CAP: usize> Default for ConflictRing<K, CAP> {
    fn default() -> Self {
        Self {
            items: [const { None }; CAP],
            len: 0,
            next: 0,
        }
    }
}

impl<const K: usize, const CAP: usize> ConflictRing<K, CAP> {
    #[inline(always)]
    fn matches(&self, shape: &Shape, parts: [usize; K]) -> bool {
        for slot in &self.items[..self.len] {
            if let Some(c) = slot {
                if c.repeats(shape, parts) {
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    fn push(&mut self, conflict: Option<Conflict<K>>) {
        let Some(c) = conflict else {
            return;
        };
        self.items[self.next] = Some(c);
        self.next = (self.next + 1) % CAP;
        if self.len < CAP {
            self.len += 1;
        }
    }
}

/// Keep a small local ring per gate. Missing a match just costs a full score.
#[derive(Default)]
pub(super) struct Failures {
    voice: ConflictRing<1, 8>,
    foreground: ConflictRing<2, 4>,
    tonal: ConflictRing<3, 4>,
    level: ConflictRing<4, 2>,
    pub(super) shared: FxHashSet<SharedKey>,
}
impl Failures {
    #[inline]
    pub(super) fn rejects_shared(&self, shape: &Shape) -> bool {
        self.voice.matches(shape, [0])
            || self.foreground.matches(shape, [2, 0])
            || self.tonal.matches(shape, [2, 0, 3])
    }

    #[inline]
    pub(super) fn rejects_level(&self, shape: &Shape) -> bool {
        self.level.matches(shape, [1, 2, 0, 3])
    }

    #[inline]
    pub(super) fn rejects(&self, shape: &Shape) -> bool {
        self.rejects_shared(shape) || self.rejects_level(shape)
    }

    fn record(&mut self, shape: Shape, reason: &Rejection) {
        match *reason {
            Rejection::Voice(at) => {
                self.voice.push(Conflict::new(&shape, at, at, [0]));
            }
            Rejection::Foreground { first, last } => {
                self.foreground
                    .push(Conflict::new(&shape, first, last, [2, 0]));
            }
            Rejection::Tonal { first, last } => {
                self.tonal
                    .push(Conflict::new(&shape, first, last, [2, 0, 3]));
            }
            Rejection::Level(at) => {
                self.level.push(Conflict::new(&shape, at, at, [1, 2, 0, 3]));
            }
        }
    }
}

impl Costs {
    pub(super) fn new(frames: &[Frame], tonality: Tonality) -> Self {
        let prepared = super::cost::Prepared::new(frames, tonality);
        Self {
            prepared,
            values: std::array::from_fn(|_| Mutex::new(Cache::default())),
        }
    }

    #[cfg(test)]
    pub(super) fn get(&self, shape: &Shape) -> Option<f32> {
        self.lookup(shape)
    }

    /// Check a worker-local set of proven shared rejections before touching
    /// any shard lock; newly observed shared rejections are recorded locally.
    /// Release the shard lock while scoring so concurrent jobs on the same
    /// shard do not serialize behind `Prepared::score`.
    pub(super) fn get_with_local(&self, shape: &Shape, failures: &mut Failures) -> Option<f32> {
        let k = key(shape);
        let shared = shared_key(&k);
        if failures.shared.contains(&shared) {
            return None;
        }
        let index = shard_index(&shared);
        {
            let cache = self.values[index].lock().unwrap();
            if cache.rejected.contains(&shared) {
                drop(cache);
                if failures.shared.len() >= 1024 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
                return None;
            }
            if let Some(&value) = cache.values.get(&k) {
                return value;
            }
        }
        let value = self.prepared.score(shape);
        if let Err(reason) = &value {
            failures.record(*shape, reason);
        }
        let shared_rejection = value.as_ref().is_err_and(Rejection::independent_of_drums);
        let value = value.ok();
        {
            let mut cache = self.values[index].lock().unwrap();
            if shared_rejection {
                if cache.rejected.len() >= 128 {
                    cache.rejected.clear();
                }
                cache.rejected.insert(shared);
            } else {
                if cache.values.len() >= 128 {
                    cache.values.clear();
                }
                cache.values.insert(k, value);
            }
        }
        if shared_rejection {
            if failures.shared.len() >= 1024 {
                failures.shared.clear();
            }
            failures.shared.insert(shared);
        }
        value
    }

    /// Evaluate drum-only variants sharing the exact same six non-drum fades,
    /// deduplicating identical trials within the batch and reusing one
    /// `PreparedShared` across decks and drum anchors of the same seed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn batch_drums_with_prepared<const N: usize>(
        &self,
        shapes: &[Shape; N],
        shared: SharedKey,
        mut serial: Option<&mut SerialCache>,
        local_rejected: &mut FxHashSet<SharedKey>,
        shared_buf: &mut super::cost::PreparedShared,
        state: &mut SharedState,
    ) -> [Option<f32>; N] {
        let mut out = [None; N];
        if N == 0 || *state == SharedState::Rejected {
            return out;
        }
        if let Some(local) = serial.as_deref() {
            if local.rejected.contains(&shared) {
                *state = SharedState::Rejected;
                return out;
            }
        } else if local_rejected.contains(&shared) {
            *state = SharedState::Rejected;
            return out;
        }
        let mut keys = [[0u64; 8]; N];
        let mut dup_of = [usize::MAX; N];
        for i in 0..N {
            let k = key(&shapes[i]);
            keys[i] = k;
            if let Some(j) = (0..i).find(|&j| keys[j] == k) {
                dup_of[i] = j;
            }
        }
        let mut uncached = [false; N];
        let mut missing = 0usize;
        let mut first_missing = 0usize;
        if let Some(local) = serial.as_deref() {
            for i in 0..N {
                if dup_of[i] != usize::MAX {
                    continue;
                }
                if let Some(&value) = local.values.get(&keys[i]) {
                    out[i] = value;
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    uncached[i] = true;
                    missing += 1;
                }
            }
        } else {
            let index = shard_index(&shared);
            let cache = self.values[index].lock().unwrap();
            if cache.rejected.contains(&shared) {
                drop(cache);
                if local_rejected.len() >= 1024 {
                    local_rejected.clear();
                }
                local_rejected.insert(shared);
                *state = SharedState::Rejected;
                return out;
            }
            for i in 0..N {
                if dup_of[i] != usize::MAX {
                    continue;
                }
                if let Some(&value) = cache.values.get(&keys[i]) {
                    out[i] = value;
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    uncached[i] = true;
                    missing += 1;
                }
            }
        }
        if missing == 0 {
            for i in 0..N {
                if dup_of[i] != usize::MAX {
                    out[i] = out[dup_of[i]];
                }
            }
            return out;
        }
        if *state == SharedState::Unprepared {
            if self
                .prepared
                .prepare_shared(&shapes[first_missing], shared_buf)
                .is_err()
            {
                *state = SharedState::Rejected;
                if let Some(local) = serial.as_deref_mut() {
                    if local.rejected.len() >= 4096 {
                        local.rejected.clear();
                    }
                    local.rejected.insert(shared);
                } else {
                    let index = shard_index(&shared);
                    {
                        let mut cache = self.values[index].lock().unwrap();
                        if cache.rejected.len() >= 128 {
                            cache.rejected.clear();
                        }
                        cache.rejected.insert(shared);
                    }
                    if local_rejected.len() >= 1024 {
                        local_rejected.clear();
                    }
                    local_rejected.insert(shared);
                }
                return out;
            }
            *state = SharedState::Prepared;
        }
        for i in 0..N {
            if !uncached[i] {
                continue;
            }
            out[i] = self.prepared.score_with_shared(&shapes[i], shared_buf).ok();
        }
        if let Some(local) = serial.as_deref_mut() {
            for i in 0..N {
                if !uncached[i] {
                    continue;
                }
                if local.values.len() >= 4096 {
                    local.values.clear();
                }
                local.values.insert(keys[i], out[i]);
            }
        } else {
            let index = shard_index(&shared);
            let mut cache = self.values[index].lock().unwrap();
            for i in 0..N {
                if !uncached[i] {
                    continue;
                }
                if cache.values.len() >= 128 {
                    cache.values.clear();
                }
                cache.values.insert(keys[i], out[i]);
            }
        }
        for i in 0..N {
            if dup_of[i] != usize::MAX {
                out[i] = out[dup_of[i]];
            }
        }
        out
    }

    /// Check whether `shape` is already cached (either `Some` or `Level` failure)
    /// without mutating caches. Used to avoid redundant `prepare_shared` calls.
    pub(super) fn is_cached(
        &self,
        shape: &Shape,
        shared: SharedKey,
        serial: Option<&SerialCache>,
    ) -> bool {
        let k = key(shape);
        if let Some(local) = serial {
            local.values.contains_key(&k)
        } else {
            let index = shard_index(&shared);
            let cache = self.values[index].lock().unwrap();
            cache.values.contains_key(&k)
        }
    }

    /// Run drum-independent checks (`prepare_shared`) for `template`, caching
    /// and recording any shared rejection into `failures` and caches.
    pub(super) fn prepare_template_shared(
        &self,
        template: &Shape,
        shared: SharedKey,
        failures: &mut Failures,
        mut serial: Option<&mut SerialCache>,
        shared_buf: &mut super::cost::PreparedShared,
    ) -> bool {
        if let Some(local) = serial.as_deref() {
            if local.rejected.contains(&shared) {
                return false;
            }
        } else {
            if failures.shared.contains(&shared) {
                return false;
            }
            let index = shard_index(&shared);
            let cache = self.values[index].lock().unwrap();
            if cache.rejected.contains(&shared) {
                drop(cache);
                if failures.shared.len() >= 1024 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
                return false;
            }
        }
        match self.prepared.prepare_shared(template, shared_buf) {
            Ok(()) => true,
            Err(reason) => {
                failures.record(*template, &reason);
                if let Some(local) = serial.as_deref_mut() {
                    if local.rejected.len() >= 4096 {
                        local.rejected.clear();
                    }
                    local.rejected.insert(shared);
                } else {
                    let index = shard_index(&shared);
                    {
                        let mut cache = self.values[index].lock().unwrap();
                        if cache.rejected.len() >= 128 {
                            cache.rejected.clear();
                        }
                        cache.rejected.insert(shared);
                    }
                    if failures.shared.len() >= 1024 {
                        failures.shared.clear();
                    }
                    failures.shared.insert(shared);
                }
                false
            }
        }
    }

    /// Score one `template` across up to 5 drum-fade pairs sharing the exact same
    /// six non-drum fades, running `prepare_shared` at most once.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn score_template_drums(
        &self,
        template: Shape,
        shared: SharedKey,
        drum_pairs: &[[super::Fade; 2]],
        already_prepared: bool,
        failures: &mut Failures,
        mut serial: Option<&mut SerialCache>,
        shared_buf: &mut super::cost::PreparedShared,
    ) -> [Option<f32>; 5] {
        let mut out = [None; 5];
        let count = drum_pairs.len();
        debug_assert!(count <= 5);
        if count == 0 {
            return out;
        }
        if !already_prepared {
            if let Some(local) = serial.as_deref() {
                if local.rejected.contains(&shared) {
                    return out;
                }
            } else if failures.shared.contains(&shared) {
                return out;
            }
            if failures.rejects_shared(&template) {
                return out;
            }
        }
        let mut variants = [template; 5];
        let mut keys = [[0u64; 8]; 5];
        let mut dup_of = [usize::MAX; 5];
        let mut skipped = [false; 5];
        let mut any_active = false;
        for i in 0..count {
            variants[i][0][1] = drum_pairs[i][0];
            variants[i][1][1] = drum_pairs[i][1];
            let k = key(&variants[i]);
            keys[i] = k;
            if let Some(j) = (0..i).find(|&j| keys[j] == k) {
                dup_of[i] = j;
                continue;
            }
            if failures.rejects_level(&variants[i]) {
                skipped[i] = true;
                continue;
            }
            any_active = true;
        }
        if !any_active {
            return out;
        }
        let mut uncached = [false; 5];
        let mut missing = 0usize;
        let mut first_missing = 0usize;
        if let Some(local) = serial.as_deref() {
            for i in 0..count {
                if dup_of[i] != usize::MAX || skipped[i] {
                    continue;
                }
                if let Some(&v) = local.values.get(&keys[i]) {
                    out[i] = v;
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    uncached[i] = true;
                    missing += 1;
                }
            }
        } else {
            let index = shard_index(&shared);
            let cache = self.values[index].lock().unwrap();
            if !already_prepared && cache.rejected.contains(&shared) {
                drop(cache);
                if failures.shared.len() >= 1024 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
                return out;
            }
            for i in 0..count {
                if dup_of[i] != usize::MAX || skipped[i] {
                    continue;
                }
                if let Some(&v) = cache.values.get(&keys[i]) {
                    out[i] = v;
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    uncached[i] = true;
                    missing += 1;
                }
            }
        }
        if missing == 0 {
            for i in 0..count {
                if dup_of[i] != usize::MAX {
                    out[i] = out[dup_of[i]];
                }
            }
            return out;
        }
        if !already_prepared {
            if missing == 1 {
                let i = first_missing;
                let value = self.prepared.score(&variants[i]);
                if let Err(reason) = &value {
                    failures.record(variants[i], reason);
                }
                let shared_rej = value.as_ref().is_err_and(Rejection::independent_of_drums);
                let value = value.ok();
                if let Some(local) = serial.as_deref_mut() {
                    if shared_rej {
                        if local.rejected.len() >= 4096 {
                            local.rejected.clear();
                        }
                        local.rejected.insert(shared);
                    } else {
                        if local.values.len() >= 4096 {
                            local.values.clear();
                        }
                        local.values.insert(keys[i], value);
                    }
                } else {
                    let index = shard_index(&shared);
                    {
                        let mut cache = self.values[index].lock().unwrap();
                        if shared_rej {
                            if cache.rejected.len() >= 128 {
                                cache.rejected.clear();
                            }
                            cache.rejected.insert(shared);
                        } else {
                            if cache.values.len() >= 128 {
                                cache.values.clear();
                            }
                            cache.values.insert(keys[i], value);
                        }
                    }
                    if shared_rej {
                        if failures.shared.len() >= 1024 {
                            failures.shared.clear();
                        }
                        failures.shared.insert(shared);
                    }
                }
                out[i] = value;
                for j in 0..count {
                    if dup_of[j] != usize::MAX {
                        out[j] = out[dup_of[j]];
                    }
                }
                return out;
            }
            if let Err(reason) = self
                .prepared
                .prepare_shared(&variants[first_missing], shared_buf)
            {
                failures.record(variants[first_missing], &reason);
                if let Some(local) = serial.as_deref_mut() {
                    if local.rejected.len() >= 4096 {
                        local.rejected.clear();
                    }
                    local.rejected.insert(shared);
                } else {
                    let index = shard_index(&shared);
                    {
                        let mut cache = self.values[index].lock().unwrap();
                        if cache.rejected.len() >= 128 {
                            cache.rejected.clear();
                        }
                        cache.rejected.insert(shared);
                    }
                    if failures.shared.len() >= 1024 {
                        failures.shared.clear();
                    }
                    failures.shared.insert(shared);
                }
                return out;
            }
        }
        let mut to_store = [(false, [0u64; 8], None::<f32>); 5];
        for i in 0..count {
            if !uncached[i] || failures.rejects_level(&variants[i]) {
                continue;
            }
            let value = match self.prepared.score_with_shared(&variants[i], shared_buf) {
                Ok(v) => Some(v),
                Err(at) => {
                    failures.record(variants[i], &Rejection::Level(at));
                    None
                }
            };
            out[i] = value;
            if let Some(local) = serial.as_deref_mut() {
                if local.values.len() >= 4096 {
                    local.values.clear();
                }
                local.values.insert(keys[i], value);
            } else {
                to_store[i] = (true, keys[i], value);
            }
        }
        if serial.is_none() && to_store.iter().any(|x| x.0) {
            let index = shard_index(&shared);
            let mut cache = self.values[index].lock().unwrap();
            for &(store, k, value) in &to_store {
                if store {
                    if cache.values.len() >= 128 {
                        cache.values.clear();
                    }
                    cache.values.insert(k, value);
                }
            }
        }
        for i in 0..count {
            if dup_of[i] != usize::MAX {
                out[i] = out[dup_of[i]];
            }
        }
        out
    }

    /// Single-threaded fast path (no mutex locking) used when outer pair search
    /// already saturates the worker pool.
    pub(super) fn get_serial(
        &self,
        shape: &Shape,
        local: &mut SerialCache,
        failures: &mut Failures,
    ) -> Option<f32> {
        let k = key(shape);
        let shared = shared_key(&k);
        if local.rejected.contains(&shared) {
            return None;
        }
        if let Some(&value) = local.values.get(&k) {
            return value;
        }
        let value = self.prepared.score(shape);
        if let Err(reason) = &value {
            failures.record(*shape, reason);
        }
        let shared_rejection = value.as_ref().is_err_and(Rejection::independent_of_drums);
        let value = value.ok();
        if shared_rejection {
            if local.rejected.len() >= 4096 {
                local.rejected.clear();
            }
            local.rejected.insert(shared);
        } else {
            if local.values.len() >= 4096 {
                local.values.clear();
            }
            local.values.insert(k, value);
        }
        value
    }

    /// Evaluate a 3-shape rhythm group sharing the exact same 6 non-drum fades,
    /// preserving exact `seen` and `Failures` conflict recording order.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn batch_drums_group(
        &self,
        group: &[Shape; 3],
        failures: &mut Failures,
        seen: &mut FxHashSet<ShapeKey>,
        mut serial: Option<&mut SerialCache>,
        shared_buf: &mut super::cost::PreparedShared,
        mut on_score: impl FnMut(Shape, f32),
    ) {
        let shared = shape_shared_key(&group[0]);
        if let Some(local) = serial.as_deref() {
            if local.rejected.contains(&shared) {
                return;
            }
        } else if failures.shared.contains(&shared) {
            return;
        }
        // All 3 shapes share the exact same 6 non-drum fades; check drum-independent
        // conflicts once instead of 3 times.
        if failures.rejects_shared(&group[0]) {
            return;
        }
        let mut keys = [[0u64; 8]; 3];
        let mut eligible = [false; 3];
        for i in 0..3 {
            if failures.rejects_level(&group[i]) {
                continue;
            }
            let k = key(&group[i]);
            if seen.contains(&k) || (0..i).any(|j| eligible[j] && keys[j] == k) {
                continue;
            }
            keys[i] = k;
            eligible[i] = true;
        }
        if !eligible[0] && !eligible[1] && !eligible[2] {
            return;
        }
        let mut cached = [None::<Option<f32>>; 3];
        let mut missing = 0usize;
        let mut first_missing = 0usize;
        if let Some(local) = serial.as_deref() {
            for i in 0..3 {
                if !eligible[i] {
                    continue;
                }
                if let Some(&v) = local.values.get(&keys[i]) {
                    cached[i] = Some(v);
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    missing += 1;
                }
            }
        } else {
            let index = shard_index(&shared);
            let cache = self.values[index].lock().unwrap();
            if cache.rejected.contains(&shared) {
                drop(cache);
                if failures.shared.len() >= 1024 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
                for i in 0..3 {
                    if eligible[i] {
                        seen.insert(keys[i]);
                    }
                }
                return;
            }
            for i in 0..3 {
                if !eligible[i] {
                    continue;
                }
                if let Some(&v) = cache.values.get(&keys[i]) {
                    cached[i] = Some(v);
                } else {
                    if missing == 0 {
                        first_missing = i;
                    }
                    missing += 1;
                }
            }
        }
        if missing == 0 {
            for i in 0..3 {
                if !eligible[i] {
                    continue;
                }
                seen.insert(keys[i]);
                if let Some(Some(score)) = cached[i] {
                    on_score(group[i], score);
                }
            }
            return;
        }
        if missing == 1 {
            for i in 0..3 {
                if !eligible[i] || failures.rejects(&group[i]) || !seen.insert(keys[i]) {
                    continue;
                }
                let score = if let Some(v) = cached[i] {
                    v
                } else {
                    match serial.as_deref_mut() {
                        Some(local) => self.get_serial(&group[i], local, failures),
                        None => self.get_with_local(&group[i], failures),
                    }
                };
                if let Some(c) = score {
                    on_score(group[i], c);
                }
            }
            return;
        }
        if let Err(reason) = self
            .prepared
            .prepare_shared(&group[first_missing], shared_buf)
        {
            failures.record(group[first_missing], &reason);
            if let Some(local) = serial.as_deref_mut() {
                if local.rejected.len() >= 4096 {
                    local.rejected.clear();
                }
                local.rejected.insert(shared);
            } else {
                let index = shard_index(&shared);
                {
                    let mut cache = self.values[index].lock().unwrap();
                    if cache.rejected.len() >= 128 {
                        cache.rejected.clear();
                    }
                    cache.rejected.insert(shared);
                }
                if failures.shared.len() >= 1024 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
            }
            for i in 0..=first_missing {
                if eligible[i] {
                    seen.insert(keys[i]);
                    if let Some(Some(score)) = cached[i] {
                        on_score(group[i], score);
                    }
                }
            }
            return;
        }
        let mut to_store = [(false, [0u64; 8], None::<f32>); 3];
        for i in 0..3 {
            if !eligible[i] || failures.rejects_level(&group[i]) || !seen.insert(keys[i]) {
                continue;
            }
            let score = if let Some(v) = cached[i] {
                v
            } else {
                let value = match self.prepared.score_with_shared(&group[i], shared_buf) {
                    Ok(v) => Some(v),
                    Err(at) => {
                        failures.record(group[i], &Rejection::Level(at));
                        None
                    }
                };
                if let Some(local) = serial.as_deref_mut() {
                    if local.values.len() >= 4096 {
                        local.values.clear();
                    }
                    local.values.insert(keys[i], value);
                } else {
                    to_store[i] = (true, keys[i], value);
                }
                value
            };
            if let Some(c) = score {
                on_score(group[i], c);
            }
        }
        if serial.is_none() && to_store.iter().any(|x| x.0) {
            let index = shard_index(&shared);
            let mut cache = self.values[index].lock().unwrap();
            for &(store, k, value) in &to_store {
                if store {
                    if cache.values.len() >= 128 {
                        cache.values.clear();
                    }
                    cache.values.insert(k, value);
                }
            }
        }
    }

    /// Independent trials share one immutable frame set. CPU cache lookups
    /// and scoring retain their original order.
    #[cfg(test)]
    pub(super) fn batch<const N: usize>(&self, shapes: &[Shape; N]) -> [Option<f32>; N] {
        std::array::from_fn(|i| self.lookup(&shapes[i]))
    }

    #[cfg(test)]
    fn lookup(&self, shape: &Shape) -> Option<f32> {
        let k = key(shape);
        let shared = shared_key(&k);
        let index = shard_index(&shared);
        let mut cache = self.values[index].lock().unwrap();
        if let Some(value) = if cache.rejected.contains(&shared) {
            Some(None)
        } else {
            cache.values.get(&k).copied()
        } {
            return value;
        }
        let value = self.prepared.score(shape);
        let shared_rejection = value.as_ref().is_err_and(Rejection::independent_of_drums);
        let value = value.ok();
        if shared_rejection {
            if cache.rejected.len() >= 128 {
                cache.rejected.clear();
            }
            cache.rejected.insert(shared);
        } else {
            if cache.values.len() >= 128 {
                cache.values.clear();
            }
            cache.values.insert(k, value);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::Fade;
    #[test]
    fn batches_preserve_ordered_scores_cache_eviction_and_ties() {
        let frames: Vec<_> = (0..129)
            .map(|i| Frame {
                u: i as f32 / 8.,
                sec: i as f32 / 4.,
                bands: [[[0.01; 3]; 4]; 2],
                voice: [0., 0.],
            })
            .collect();
        for tonality in [Tonality::Compatible, Tonality::Unknown, Tonality::Conflict] {
            let serial = super::super::cost::Prepared::new(&frames, tonality);
            let batched = Costs::new(&frames, tonality);
            for group in 0..1100 {
                let shapes: [Shape; 5] = std::array::from_fn(|i| {
                    [[Fade {
                        start: 4. + group as f32 / 10000.,
                        end: 6. + i as f32 / 4.,
                    }; 4]; 2]
                });
                let expected = shapes.map(|s| serial.score(&s).ok().map(f32::to_bits));
                assert_eq!(
                    batched.batch(&shapes).map(|s| s.map(f32::to_bits)),
                    expected
                );
                assert_eq!(batched.get(&shapes[0]).map(f32::to_bits), expected[0]);
            }
            assert_eq!(batched.batch::<0>(&[]), []);
            for shard in &batched.values {
                let cache = shard.lock().unwrap();
                assert!(cache.values.len() <= 128 && cache.rejected.len() <= 128);
            }
        }
    }

    #[test]
    fn a_power_loss_cannot_poison_other_drum_widths() {
        let frames: Vec<_> = (0..129)
            .map(|i| Frame {
                u: i as f32 / 8.,
                sec: i as f32 / 4.,
                bands: [[[0.001; 3], [1.; 3], [0.001; 3], [0.001; 3]]; 2],
                voice: [0., 0.],
            })
            .collect();
        let prepared = super::super::cost::Prepared::new(&frames, Tonality::Compatible);
        let costs = Costs::new(&frames, Tonality::Compatible);
        let good = [[Fade {
            start: 20.,
            end: 21.,
        }; 4]; 2];
        let mut bad = good;
        bad[0][1] = Fade {
            start: -2.,
            end: -1.,
        };
        assert!(matches!(
            prepared.score(&bad),
            Err(super::super::cost::Rejection::Level(_))
        ));
        assert!(prepared.score(&good).is_ok());
        assert_eq!(costs.get(&bad), None);
        assert_eq!(
            costs.get(&good).map(f32::to_bits),
            prepared.score(&good).ok().map(f32::to_bits)
        );
        assert_eq!(costs.get(&bad), None);
    }

    #[test]
    fn shared_rejections_keep_the_other_six_fades_in_the_key() {
        let frames: Vec<_> = (0..129)
            .map(|i| Frame {
                u: i as f32 / 8.,
                sec: i as f32 / 4.,
                bands: [[[0.01; 3]; 4]; 2],
                voice: [0.9, 0.9],
            })
            .collect();
        let costs = Costs::new(&frames, Tonality::Compatible);
        let good = [[Fade {
            start: 20.,
            end: 21.,
        }; 4]; 2];
        let mut bad = good;
        bad[1][0] = Fade {
            start: -2.,
            end: -1.,
        };
        for width in [0.5, 1., 2., 4.] {
            bad[0][1].end = bad[0][1].start + width;
            assert_eq!(costs.get(&bad), None);
        }
        assert_eq!(
            costs
                .values
                .iter()
                .map(|s| s.lock().unwrap().rejected.len())
                .sum::<usize>(),
            1
        );
        // Restoring only the voice fade makes the arrangement valid, even
        // though the previous rejected drum variants remain cached.
        assert!(costs.get(&good).is_some());
    }
}

#[cfg(test)]
mod conflict_tests {
    use super::*;
    use crate::composition::Fade;

    #[test]
    fn conflicts_only_apply_to_the_parts_and_samples_that_failed() {
        let late = Fade { start: 6., end: 7. };
        let mut shape = [[late; 4]; 2];
        shape[0][0] = Fade { start: 0., end: 2. };
        let mut failures = Failures::default();
        failures.record(
            shape,
            &Rejection::Foreground {
                first: 2.,
                last: 4.,
            },
        );
        let mut held = shape;
        held[1][0] = Fade {
            start: f32::INFINITY,
            end: f32::INFINITY,
        };
        assert!(!failures.rejects(&held));
        let mut held_failure = Failures::default();
        held_failure.record(held, &Rejection::Level(1.));
        assert!(!held_failure.rejects(&shape));
        let mut other = shape;
        other[0][0] = Fade { start: 1., end: 1. };
        other[0][3] = Fade { start: 3., end: 4. };
        other[1][1] = Fade { start: 2., end: 3. };
        other[1][2] = Fade {
            start: 4.01,
            end: 5.,
        };
        assert!(failures.rejects(&other));
        other[1][2] = Fade { start: 4., end: 4. };
        assert!(!failures.rejects(&other));
        other[1][2] = Fade { start: 7., end: 3. };
        assert!(!failures.rejects(&other));
        other[1][2] = late;
        let mut failures = Failures::default();
        failures.record(
            shape,
            &Rejection::Tonal {
                first: 2.,
                last: 4.,
            },
        );
        assert!(!failures.rejects(&other));
        other[0][3] = late;
        assert!(failures.rejects(&other));
        let mut failures = Failures::default();
        failures.record(shape, &Rejection::Level(3.));
        assert!(!failures.rejects(&other));
        other[1][1] = late;
        assert!(failures.rejects(&other));
    }
}
