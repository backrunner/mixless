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
pub(super) struct FxHasher(u64);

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

pub(super) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
pub(super) type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

#[inline]
pub(super) fn key(shape: &Shape) -> [u32; 16] {
    [
        shape[0][0].start.to_bits(),
        shape[0][0].end.to_bits(),
        shape[0][1].start.to_bits(),
        shape[0][1].end.to_bits(),
        shape[0][2].start.to_bits(),
        shape[0][2].end.to_bits(),
        shape[0][3].start.to_bits(),
        shape[0][3].end.to_bits(),
        shape[1][0].start.to_bits(),
        shape[1][0].end.to_bits(),
        shape[1][1].start.to_bits(),
        shape[1][1].end.to_bits(),
        shape[1][2].start.to_bits(),
        shape[1][2].end.to_bits(),
        shape[1][3].start.to_bits(),
        shape[1][3].end.to_bits(),
    ]
}

#[inline]
pub(super) fn shared_key(k: &[u32; 16]) -> [u32; 12] {
    [
        k[0], k[1], k[4], k[5], k[6], k[7], k[8], k[9], k[12], k[13], k[14], k[15],
    ]
}

#[inline]
pub(super) fn shape_shared_key(shape: &Shape) -> [u32; 12] {
    [
        shape[0][0].start.to_bits(),
        shape[0][0].end.to_bits(),
        shape[0][2].start.to_bits(),
        shape[0][2].end.to_bits(),
        shape[0][3].start.to_bits(),
        shape[0][3].end.to_bits(),
        shape[1][0].start.to_bits(),
        shape[1][0].end.to_bits(),
        shape[1][2].start.to_bits(),
        shape[1][2].end.to_bits(),
        shape[1][3].start.to_bits(),
        shape[1][3].end.to_bits(),
    ]
}

#[inline]
fn shard_index(shared: &[u32; 12]) -> usize {
    let mut h = FxHasher::default();
    for i in 0..6 {
        let w = (shared[2 * i] as u64) | ((shared[2 * i + 1] as u64) << 32);
        h.mix(w);
    }
    let v = h.finish();
    ((v ^ (v >> 32)) as usize) & 31
}

#[derive(Default)]
struct Cache {
    values: FxHashMap<[u32; 16], Option<f32>>,
    rejected: FxHashSet<[u32; 12]>,
}

#[derive(Default)]
pub(super) struct SerialCache {
    values: FxHashMap<[u32; 16], Option<f32>>,
}

pub(super) struct Costs {
    prepared: super::cost::Prepared,
    values: [Mutex<Cache>; 32],
}

/// A failed gate only constrains the parts it heard over its own interval.
/// The source frames and sample times are immutable for the whole job.
struct Conflict {
    shape: Shape,
    first: f32,
    last: f32,
}

impl Conflict {
    #[inline]
    fn repeats(&self, shape: &Shape, parts: &[usize]) -> bool {
        for &part in parts {
            for deck in 0..2 {
                let a = self.shape[deck][part];
                let b = shape[deck][part];
                // A held vocal is represented by (+inf, +inf). Its width
                // is undefined in the vector path. Leave such schedules to
                // the original scorer even when the other fade starts later.
                if !a.start.is_finite()
                    || !a.end.is_finite()
                    || !b.start.is_finite()
                    || !b.end.is_finite()
                {
                    return false;
                }
                // Equal fades, two unopened fades or two completed fades
                // have identical gains throughout. A step fires at its end,
                // including when start == end == last.
                if a.start == b.start && a.end == b.end
                    || a.start.min(a.end) > self.last && b.start.min(b.end) > self.last
                    || a.end <= self.first && b.end <= self.first
                {
                    continue;
                }
                return false;
            }
        }
        true
    }
}

/// Keep one local example per gate. Missing a match just costs a full score.
#[derive(Default)]
pub(super) struct Failures {
    foreground: Option<Conflict>,
    tonal: Option<Conflict>,
    level: Option<Conflict>,
    pub(super) shared: FxHashSet<[u32; 12]>,
}
impl Failures {
    #[inline]
    pub(super) fn rejects(&self, shape: &Shape) -> bool {
        self.foreground
            .as_ref()
            .is_some_and(|c| c.repeats(shape, &[2, 0]))
            || self
                .tonal
                .as_ref()
                .is_some_and(|c| c.repeats(shape, &[2, 0, 3]))
            || self
                .level
                .as_ref()
                .is_some_and(|c| c.repeats(shape, &[1, 2, 0, 3]))
    }

    fn record(&mut self, shape: Shape, reason: &Rejection) {
        let (slot, first, last) = match *reason {
            Rejection::Foreground { first, last } => (&mut self.foreground, first, last),
            Rejection::Tonal { first, last } => (&mut self.tonal, first, last),
            Rejection::Level(at) => (&mut self.level, at, at),
        };
        *slot = Some(Conflict { shape, first, last });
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

    /// Evaluate drum-only variants sharing the exact same six non-drum fades.
    /// Releases the shard lock during scoring. A shared rejection immediately
    /// short-circuits all remaining variants in the batch.
    pub(super) fn batch_drums<const N: usize>(
        &self,
        shapes: &[Shape; N],
        local_rejected: &mut FxHashSet<[u32; 12]>,
        shared_buf: &mut super::cost::PreparedShared,
    ) -> [Option<f32>; N] {
        let mut out = [None; N];
        if N == 0 {
            return out;
        }
        let shared = shape_shared_key(&shapes[0]);
        if local_rejected.contains(&shared) {
            return out;
        }
        let index = shard_index(&shared);
        let mut uncached = [false; N];
        let mut keys = [[0u32; 16]; N];
        let mut missing = 0usize;
        {
            let cache = self.values[index].lock().unwrap();
            if cache.rejected.contains(&shared) {
                drop(cache);
                if local_rejected.len() >= 1024 {
                    local_rejected.clear();
                }
                local_rejected.insert(shared);
                return out;
            }
            for i in 0..N {
                let k = key(&shapes[i]);
                keys[i] = k;
                if let Some(&value) = cache.values.get(&k) {
                    out[i] = value;
                } else {
                    uncached[i] = true;
                    missing += 1;
                }
            }
        }
        if missing == 0 {
            return out;
        }
        if missing == 1 {
            for i in 0..N {
                if !uncached[i] {
                    continue;
                }
                let value = self.prepared.score(&shapes[i]);
                let shared_rej = value.as_ref().is_err_and(Rejection::independent_of_drums);
                let value = value.ok();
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
                    if local_rejected.len() >= 1024 {
                        local_rejected.clear();
                    }
                    local_rejected.insert(shared);
                    return out;
                }
                out[i] = value;
                break;
            }
            return out;
        }
        if self
            .prepared
            .prepare_shared(&shapes[0], shared_buf)
            .is_err()
        {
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
            return out;
        }
        for i in 0..N {
            if !uncached[i] {
                continue;
            }
            out[i] = self.prepared.score_with_shared(&shapes[i], shared_buf).ok();
        }
        {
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
        if failures.shared.contains(&shared) {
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
            if failures.shared.len() >= 4096 {
                failures.shared.clear();
            }
            failures.shared.insert(shared);
        } else {
            if local.values.len() >= 4096 {
                local.values.clear();
            }
            local.values.insert(k, value);
        }
        value
    }

    pub(super) fn batch_drums_serial<const N: usize>(
        &self,
        shapes: &[Shape; N],
        local: &mut SerialCache,
        local_rejected: &mut FxHashSet<[u32; 12]>,
        shared_buf: &mut super::cost::PreparedShared,
    ) -> [Option<f32>; N] {
        let mut out = [None; N];
        if N == 0 {
            return out;
        }
        let shared = shape_shared_key(&shapes[0]);
        if local_rejected.contains(&shared) {
            return out;
        }
        let mut uncached = [false; N];
        let mut keys = [[0u32; 16]; N];
        let mut missing = 0usize;
        for i in 0..N {
            let k = key(&shapes[i]);
            keys[i] = k;
            if let Some(&value) = local.values.get(&k) {
                out[i] = value;
            } else {
                uncached[i] = true;
                missing += 1;
            }
        }
        if missing == 0 {
            return out;
        }
        if missing == 1 {
            for i in 0..N {
                if !uncached[i] {
                    continue;
                }
                let value = self.prepared.score(&shapes[i]);
                if value.as_ref().is_err_and(Rejection::independent_of_drums) {
                    if local_rejected.len() >= 4096 {
                        local_rejected.clear();
                    }
                    local_rejected.insert(shared);
                    return out;
                }
                let value = value.ok();
                if local.values.len() >= 4096 {
                    local.values.clear();
                }
                local.values.insert(keys[i], value);
                out[i] = value;
                break;
            }
            return out;
        }
        if self
            .prepared
            .prepare_shared(&shapes[0], shared_buf)
            .is_err()
        {
            if local_rejected.len() >= 4096 {
                local_rejected.clear();
            }
            local_rejected.insert(shared);
            return out;
        }
        for i in 0..N {
            if !uncached[i] {
                continue;
            }
            let value = self.prepared.score_with_shared(&shapes[i], shared_buf).ok();
            if local.values.len() >= 4096 {
                local.values.clear();
            }
            local.values.insert(keys[i], value);
            out[i] = value;
        }
        out
    }

    /// Evaluate a 3-shape rhythm group sharing the exact same 6 non-drum fades,
    /// preserving exact `seen` and `Failures` conflict recording order.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn batch_drums_group(
        &self,
        group: &[Shape; 3],
        failures: &mut Failures,
        seen: &mut FxHashSet<[u32; 16]>,
        mut serial: Option<&mut SerialCache>,
        shared_buf: &mut super::cost::PreparedShared,
        mut on_score: impl FnMut(Shape, f32),
    ) {
        let shared = shape_shared_key(&group[0]);
        if failures.shared.contains(&shared) {
            return;
        }
        let mut keys = [[0u32; 16]; 3];
        let mut eligible = [false; 3];
        for i in 0..3 {
            if failures.rejects(&group[i]) {
                continue;
            }
            let k = key(&group[i]);
            if seen.contains(&k) || (0..i).any(|j| eligible[j] && keys[j] == k) {
                continue;
            }
            keys[i] = k;
            eligible[i] = true;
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
            if serial.is_some() {
                if failures.shared.len() >= 4096 {
                    failures.shared.clear();
                }
                failures.shared.insert(shared);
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
        let mut to_store = [(false, [0u32; 16], None::<f32>); 3];
        for i in 0..3 {
            if !eligible[i] || failures.rejects(&group[i]) || !seen.insert(keys[i]) {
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
