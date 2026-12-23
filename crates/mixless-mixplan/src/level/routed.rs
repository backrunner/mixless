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
    raw_fg: Vec<[f32; 2]>,
    unmixed_a: Vec<f32>,
    unmixed_pair_rt: Vec<[f32; 2]>,
    powers: [Option<Arc<super::evidence::TrackPower>>; 2],
}

impl SourceGrid {
    /// Upper bound at an undisplaced control knot. Keep the exact part
    /// weights and source summation. Neither filter nor the fitted EQ can
    /// amplify, and A can only be silenced after its fader fully closes.
    pub(crate) fn upper_power(
        &self,
        p: &MixPlan,
        ctx: &crate::PlanContext<'_>,
        k: usize,
        route: crate::part_routing::Routing,
        mask: [f32; 4],
    ) -> Option<[f32; 2]> {
        let src = self.slots.get(k)?;
        let x = (route.crossfader.clamp(-1., 1.) + 1.) * 0.5;
        let controls = std::array::from_fn(|d| {
            let power = if d == 0 { 1. - x } else { x };
            if power <= 0. || (d == 1 && (k as f32 / 16.) + 0.0001 < p.incoming_start_bar) {
                return None;
            }
            let (source, nearby_idx, nearby_count) = src[d];
            Some(Deck {
                source,
                nearby_idx,
                nearby_count,
                selected: route.stems[d].map(|v| v.clamp(0., 1.)),
                multiplier: [(power.sqrt() * super::lin(route.gain_db)).powi(2); 3],
            })
        });
        Some(super::apply_controls_with_powers(
            &controls,
            ctx.outgoing,
            ctx.incoming,
            mask,
            Some(&self.powers),
        ))
    }

    pub(crate) fn new(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> Arc<Self> {
        let len = p
            .summary
            .as_ref()
            .map_or(0, |s| (s.length_bars as usize * 16 + 1).min(GRID_LIMIT));
        let mut out_c = crate::cursor::PolylineCursor::new(&p.outgoing_source);
        let mut in_c = crate::cursor::PolylineCursor::new(&p.incoming_source);
        let has_a = !p.outgoing_source.nodes.is_empty();
        let has_b = !p.incoming_source.nodes.is_empty();
        let fg_mask = Some([1., 0., 1., 0.]);
        let has_stems = a.stems.is_some() && b.stems.is_some();
        let powers = [
            super::evidence::track_power_arc(a),
            super::evidence::track_power_arc(b),
        ];
        let mut slots = Vec::with_capacity(len);
        let mut raw_fg = Vec::with_capacity(if has_stems { len } else { 0 });
        let mut unmixed_a = Vec::with_capacity(len);
        let mut unmixed_pair_rt = Vec::with_capacity(len);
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
            if has_stems {
                let fg0 = powers[0]
                    .as_ref()
                    .filter(|_| d0.2 > 0)
                    .map(|tp| tp.bands_from_indices_raw(&d0.1, d0.2, [1., 0., 1., 0.]))
                    .unwrap_or_else(|| super::bands(a, d0.0, fg_mask));
                let fg1 = powers[1]
                    .as_ref()
                    .filter(|_| d1.2 > 0)
                    .map(|tp| tp.bands_from_indices_raw(&d1.1, d1.2, [1., 0., 1., 0.]))
                    .unwrap_or_else(|| super::bands(b, d1.0, fg_mask));
                raw_fg.push([fg0[0] + fg0[1] + fg0[2], fg1[0] + fg1[1] + fg1[2]]);
            }
            let unmix0 = if has_a {
                let p0 = powers[0]
                    .as_ref()
                    .filter(|_| d0.2 > 0)
                    .map(|tp| tp.bands_from_indices_raw(&d0.1, d0.2, [1.; 4]))
                    .unwrap_or_else(|| super::bands(a, d0.0, None));
                (p0[0] + p0[1] + p0[2]).max(1e-12)
            } else {
                1e-12
            };
            let unmix0_rt = if has_a {
                let p0 = powers[0]
                    .as_ref()
                    .filter(|_| d0.2 > 0)
                    .map(|tp| tp.bands_unmixed_exact(&d0.1, d0.2))
                    .unwrap_or_else(|| super::bands(a, d0.0, None));
                let s = (p0[0] + p0[1] + p0[2]).max(1e-12);
                10f32.powf((10. * s.log10()) / 10.)
            } else {
                10f32.powf((10. * 1e-12f32.log10()) / 10.)
            };
            let unmix1_rt = if has_b {
                let p1 = powers[1]
                    .as_ref()
                    .filter(|_| d1.2 > 0)
                    .map(|tp| tp.bands_unmixed_exact(&d1.1, d1.2))
                    .unwrap_or_else(|| super::bands(b, d1.0, None));
                let s = (p1[0] + p1[1] + p1[2]).max(1e-12);
                10f32.powf((10. * s.log10()) / 10.)
            } else {
                10f32.powf((10. * 1e-12f32.log10()) / 10.)
            };
            unmixed_a.push(unmix0);
            unmixed_pair_rt.push([unmix0_rt, unmix1_rt]);
            slots.push([d0, d1]);
        }
        Arc::new(Self {
            slots,
            raw_fg,
            unmixed_a,
            unmixed_pair_rt,
            powers,
        })
    }
}

/// Exact control values at knots shared by the render and screening grids.
/// The compact polylines remain authoritative outside the covered run.
#[derive(Default)]
pub(crate) struct Projection {
    first: usize,
    n_steps: usize,
    has_neutral_prefix: bool,
    complete: bool,
    suffix_first: usize,
    suffix_knot: Option<Knot>,
    knot_zero: Option<Knot>,
    knot_end: Option<Knot>,
    end_is_interior: bool,
    xf_neg1_end: Option<f32>,
    xf_pos1_start: Option<f32>,
    has_xf_edges: bool,
    rows: Vec<Knot>,
}

pub(crate) const NEUTRAL_PREFIX_KNOT: Knot = Knot {
    route: crate::part_routing::Routing {
        crossfader: -1.,
        gain_db: 0.,
        stems: [[1.; 4], [0.; 4]],
    },
    gain_a: 0.,
    hp: [20., 20.],
    eq: [[0.; 3]; 2],
};

#[derive(Clone, Copy)]
pub(crate) struct Knot {
    pub route: crate::part_routing::Routing,
    pub gain_a: f32,
    pub hp: [f32; 2],
    pub eq: [[f32; 3]; 2],
}

impl Knot {
    #[inline]
    pub fn gain(&self, deck: usize) -> f32 {
        if deck == 0 {
            self.gain_a
        } else {
            self.route.gain_db
        }
    }

    #[inline]
    pub fn cutoff(&self, deck: usize) -> f32 {
        // Even at an interior knot, sample_log does a log/exp round trip.
        let hz = self.hp[deck];
        if hz == 20. {
            crate::cursor::exp_ln_20()
        } else if hz == 250. {
            crate::cursor::exp_ln_250()
        } else {
            hz.max(1.).ln().exp()
        }
    }
}

impl Projection {
    pub fn reset(&mut self, count: usize, n: f32, has_neutral_prefix: bool, end_is_interior: bool) {
        self.rows.clear();
        self.rows.reserve(count);
        self.first = 0;
        self.n_steps = (n * 32.).round() as usize;
        self.has_neutral_prefix = has_neutral_prefix;
        self.complete = true;
        self.suffix_first = usize::MAX;
        self.suffix_knot = None;
        self.knot_zero = None;
        self.knot_end = None;
        self.end_is_interior = end_is_interior;
        self.xf_neg1_end = None;
        self.xf_pos1_start = None;
        self.has_xf_edges = false;
    }

    #[inline]
    pub fn set_incomplete(&mut self) {
        self.complete = false;
    }

    /// True when every `1/32`-bar grid point in `0..=n` (plus `launch`) is
    /// covered without any displaced-knot hole, so projection-only screening
    /// gates cannot fall back to reading the 19 control polylines.
    #[inline]
    pub fn is_complete(&self, launch: f32) -> bool {
        if !self.complete || self.knot_zero.is_none() || self.knot_end.is_none() {
            return false;
        }
        if !self.has_neutral_prefix && self.first != 1 && self.n_steps > 1 {
            return false;
        }
        let tail_ok = if self.rows.is_empty() {
            self.n_steps <= 1 || (self.has_neutral_prefix && self.suffix_first <= self.n_steps)
        } else {
            let covered_end = self.first + self.rows.len();
            covered_end >= self.n_steps || covered_end >= self.suffix_first
        };
        tail_ok && self.get_any(launch).is_some()
    }

    #[inline]
    pub fn set_zero(&mut self, knot: Knot) {
        self.knot_zero = Some(knot);
    }

    #[inline]
    pub fn set_end(&mut self, knot: Knot) {
        self.knot_end = Some(knot);
    }

    #[inline]
    pub fn set_suffix(&mut self, suffix_first: usize, knot: Knot) {
        self.suffix_first = suffix_first;
        self.suffix_knot = Some(knot);
    }

    #[inline]
    pub fn finish(&mut self, xf_neg1_end: Option<f32>, xf_pos1_start: Option<f32>) {
        self.xf_neg1_end = xf_neg1_end;
        self.xf_pos1_start = xf_pos1_start;
        self.has_xf_edges = true;
    }

    #[inline]
    pub fn endpoint_zero(&self) -> Option<&Knot> {
        self.knot_zero.as_ref()
    }

    #[inline]
    pub fn endpoint_end(&self) -> Option<&Knot> {
        self.knot_end.as_ref()
    }

    #[inline]
    pub fn xf_flat_edges(&self) -> Option<(Option<f32>, Option<f32>)> {
        self.has_xf_edges
            .then_some((self.xf_neg1_end, self.xf_pos1_start))
    }

    #[inline]
    pub fn record(&mut self, u: f32, n: f32, knot: Knot) {
        if u <= 0. || u >= n {
            return;
        }
        let step = u * 32.;
        let i = step as usize;
        if i as f32 != step {
            return;
        }
        if self.rows.is_empty() {
            self.first = i;
        }
        // A near-coincident endpoint can displace a grid knot. Never
        // substitute a neighbouring control or extrapolate over that hole.
        if i == self.first + self.rows.len() {
            self.rows.push(knot);
        } else {
            self.complete = false;
        }
    }

    #[inline(always)]
    pub fn get_step32(&self, i: usize) -> Option<(&Knot, bool)> {
        if i == 0 {
            return self.knot_zero.as_ref().map(|k| (k, false));
        }
        if i == self.n_steps {
            return self.knot_end.as_ref().map(|k| (k, self.end_is_interior));
        }
        if i >= self.n_steps {
            return None;
        }
        if !self.rows.is_empty() {
            if let Some(k) = self.rows.get(i.wrapping_sub(self.first)) {
                return Some((k, true));
            }
        }
        if self.has_neutral_prefix
            && (self.rows.is_empty() || i < self.first)
            && i < self.suffix_first
        {
            return Some((&NEUTRAL_PREFIX_KNOT, true));
        }
        if i >= self.suffix_first {
            return self.suffix_knot.as_ref().map(|k| (k, true));
        }
        None
    }

    #[inline]
    pub fn get(&self, u: f32) -> Option<&Knot> {
        let step = u * 32.;
        let i = step as usize;
        if i as f32 != step || i == 0 || i >= self.n_steps {
            return None;
        }
        self.get_step32(i).map(|(k, _)| k)
    }

    /// Look up any `1/32`-bar grid point including `u == 0.` and `u == n`,
    /// returning `(knot, is_interior)` where `is_interior` indicates whether
    /// `sample_log` applies a `ln().exp()` round-trip to the highpass cutoff.
    #[inline]
    pub fn get_any(&self, u: f32) -> Option<(&Knot, bool)> {
        let step = u * 32.;
        let i = step as usize;
        if i as f32 != step {
            return None;
        }
        self.get_step32(i)
    }
}

struct Cache {
    projection: Option<Arc<Projection>>,
    identity: [usize; 3],
    gen: u64,
    grid_len: usize,
    sources: Option<Arc<SourceGrid>>,
    six_powers: Option<[Option<Arc<super::evidence::TrackPower>>; 2]>,
    // Direct-indexed fast path for exact 1/16-bar multiples (`0..=128` bars).
    // Reused across `with_plan` scopes via generation stamps to avoid
    // allocating and zeroing hundreds of KB per candidate.
    grid: Vec<Sample>,
    extra: HashMap<u32, Sample, BuildHasherDefault<U32Hasher>>,
    hints: [usize; 29],
}
impl Cache {
    fn new() -> Self {
        Self {
            projection: None,
            identity: [0; 3],
            gen: 0,
            grid_len: 0,
            sources: None,
            six_powers: None,
            grid: Vec::new(),
            extra: HashMap::default(),
            hints: [0; 29],
        }
    }
    fn reset(&mut self, id: [usize; 3], grid_len: usize, sources: Option<Arc<SourceGrid>>) {
        self.identity = id;
        self.grid_len = grid_len;
        self.sources = sources;
        self.six_powers = None;
        self.hints = [0; 29];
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
            cache.projection = None;
            cache.six_powers = None;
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
    with_projection(p, a, b, sources, None, f)
}

pub(crate) fn with_projection<T>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    sources: Option<Arc<SourceGrid>>,
    projection: Option<Arc<Projection>>,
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
    cache.projection = projection;
    let _scope = Scope(CURRENT.with(|c| c.replace(Some(cache))), PhantomData);
    f()
}

/// Only the active plan owns these controls. A nested or foreign plan
/// must continue sampling its own polylines.
pub(crate) fn projection(p: &MixPlan) -> Option<Arc<Projection>> {
    CURRENT.with(|c| {
        let borrow = c.borrow();
        let cache = borrow.as_ref()?;
        (cache.identity[0] == p as *const _ as usize)
            .then(|| cache.projection.clone())
            .flatten()
    })
}

pub(crate) fn source_unmixed_a_power(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
) -> Option<f32> {
    let id = identity(p, a, b);
    CURRENT.with(|c| {
        let c = c.borrow();
        let cache = c.as_ref().filter(|c| c.identity == id)?;
        let sources = cache.sources.as_ref()?;
        let slot = grid_slot(u, sources.unmixed_a.len())?;
        Some(sources.unmixed_a[slot])
    })
}
pub(crate) fn source_unmixed_pair_rt(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
) -> Option<[f32; 2]> {
    let id = identity(p, a, b);
    CURRENT.with(|c| {
        let c = c.borrow();
        let cache = c.as_ref().filter(|c| c.identity == id)?;
        let sources = cache.sources.as_ref()?;
        let slot = grid_slot(u, sources.unmixed_pair_rt.len())?;
        Some(sources.unmixed_pair_rt[slot])
    })
}

pub(super) struct Session<'a> {
    cache: &'a mut Cache,
}

impl Session<'_> {
    #[inline]
    pub(super) fn unmixed_a_at_slot(&self, slot: usize) -> Option<f32> {
        self.cache.sources.as_ref()?.unmixed_a.get(slot).copied()
    }

    #[inline]
    pub(super) fn eval_foreground_slot(
        &mut self,
        p: &MixPlan,
        slot: usize,
        u: f32,
        compute_controls: impl FnOnce(&mut [usize; 23], Option<[SourceDeck; 2]>) -> Controls,
        apply: impl FnOnce(
            &Controls,
            Option<[f32; 2]>,
            Option<&[Option<Arc<super::evidence::TrackPower>>; 2]>,
        ) -> Foreground,
    ) -> Foreground {
        let cache = &mut *self.cache;
        if slot < cache.grid_len {
            let entry = &cache.grid[slot];
            if entry.gen == cache.gen {
                if let Some(v) = entry.foreground {
                    return v;
                }
            }
            let controls = if entry.gen == cache.gen {
                entry.controls
            } else {
                None
            };
            let controls = match controls {
                Some(c) => c,
                None => {
                    let pre = cache
                        .sources
                        .as_ref()
                        .and_then(|s| s.slots.get(slot).copied());
                    let c = match (
                        pre,
                        cache
                            .projection
                            .as_ref()
                            .and_then(|grid| grid.get_step32(slot * 2)),
                    ) {
                        (Some(src), Some((row, interior))) => {
                            super::projected_controls(p, u, row, interior, src)
                        }
                        _ => compute_controls((&mut cache.hints[..23]).try_into().unwrap(), pre),
                    };
                    cache.slot(slot).controls = Some(c);
                    c
                }
            };
            let (pre_raw, powers) = match cache.sources.as_ref() {
                Some(s) => (s.raw_fg.get(slot).copied(), Some(&s.powers)),
                None => (None, None),
            };
            let value = apply(&controls, pre_raw, powers);
            cache.slot(slot).foreground = Some(value);
            value
        } else {
            let controls = compute_controls((&mut cache.hints[..23]).try_into().unwrap(), None);
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            apply(&controls, None, powers)
        }
    }

    #[inline]
    pub(super) fn eval_full_slot(
        &mut self,
        p: &MixPlan,
        slot: usize,
        u: f32,
        compute_controls: impl FnOnce(&mut [usize; 23], Option<[SourceDeck; 2]>) -> Controls,
        apply: impl FnOnce(
            &Controls,
            Option<&[Option<Arc<super::evidence::TrackPower>>; 2]>,
        ) -> [f32; 2],
    ) -> [f32; 2] {
        let cache = &mut *self.cache;
        if slot < cache.grid_len {
            let entry = &cache.grid[slot];
            if entry.gen == cache.gen {
                if let Some(v) = entry.full {
                    return v;
                }
            }
            let controls = if entry.gen == cache.gen {
                entry.controls
            } else {
                None
            };
            let controls = match controls {
                Some(c) => c,
                None => {
                    let pre = cache
                        .sources
                        .as_ref()
                        .and_then(|s| s.slots.get(slot).copied());
                    let c = match (
                        pre,
                        cache
                            .projection
                            .as_ref()
                            .and_then(|grid| grid.get_step32(slot * 2)),
                    ) {
                        (Some(src), Some((row, interior))) => {
                            super::projected_controls(p, u, row, interior, src)
                        }
                        _ => compute_controls((&mut cache.hints[..23]).try_into().unwrap(), pre),
                    };
                    cache.slot(slot).controls = Some(c);
                    c
                }
            };
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            let value = apply(&controls, powers);
            cache.slot(slot).full = Some(value);
            value
        } else {
            let controls = compute_controls((&mut cache.hints[..23]).try_into().unwrap(), None);
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            apply(&controls, powers)
        }
    }

    #[inline]
    pub(super) fn eval_six_foreground_slot(
        &mut self,
        p: &MixPlan,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        slot: usize,
        u: f32,
    ) -> Foreground {
        let cache = &mut *self.cache;
        if slot < cache.grid_len {
            let entry = &cache.grid[slot];
            if entry.gen == cache.gen {
                if let Some(v) = entry.foreground {
                    return v;
                }
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            let dst = cache.slot(slot);
            dst.full = Some(full);
            dst.foreground = Some(fg);
            fg
        } else {
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers).1
        }
    }

    #[inline]
    pub(super) fn eval_six_full_slot(
        &mut self,
        p: &MixPlan,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        slot: usize,
        u: f32,
    ) -> [f32; 2] {
        let cache = &mut *self.cache;
        if slot < cache.grid_len {
            let entry = &cache.grid[slot];
            if entry.gen == cache.gen {
                if let Some(v) = entry.full {
                    return v;
                }
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            let dst = cache.slot(slot);
            dst.full = Some(full);
            dst.foreground = Some(fg);
            full
        } else {
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers).0
        }
    }
}

/// Borrow the active thread-local `Cache` once across a full grid sweep,
/// avoiding hundreds of per-sample TLS lookups and `RefCell` borrows.
pub(super) fn with_session<T>(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    f: impl FnOnce(Option<Session<'_>>) -> T,
) -> T {
    let id = identity(p, a, b);
    CURRENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some(cache) = borrow.as_mut().filter(|c| c.identity == id) {
            f(Some(Session { cache }))
        } else {
            drop(borrow);
            f(None)
        }
    })
}

pub(super) fn eval_full(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    compute_controls: impl FnOnce(&mut [usize; 23], Option<[SourceDeck; 2]>) -> Controls,
    apply: impl FnOnce(&Controls, Option<&[Option<Arc<super::evidence::TrackPower>>; 2]>) -> [f32; 2],
) -> [f32; 2] {
    let id = identity(p, a, b);
    CURRENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(cache) = borrow.as_mut().filter(|c| c.identity == id) else {
            drop(borrow);
            let mut hints = [0; 23];
            let controls = compute_controls(&mut hints, None);
            return apply(&controls, None);
        };
        let slot = grid_slot(u, cache.grid_len);
        if let Some(k) = slot {
            let entry = &cache.grid[k];
            if entry.gen == cache.gen {
                if let Some(v) = entry.full {
                    return v;
                }
            }
            let controls = if entry.gen == cache.gen {
                entry.controls
            } else {
                None
            };
            let controls = match controls {
                Some(c) => c,
                None => {
                    let pre = cache.sources.as_ref().and_then(|s| s.slots.get(k).copied());
                    let c = match (
                        pre,
                        cache.projection.as_ref().and_then(|grid| grid.get_any(u)),
                    ) {
                        (Some(src), Some((row, interior))) => {
                            super::projected_controls(p, u, row, interior, src)
                        }
                        _ => compute_controls((&mut cache.hints[..23]).try_into().unwrap(), pre),
                    };
                    cache.slot(k).controls = Some(c);
                    c
                }
            };
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            let value = apply(&controls, powers);
            cache.slot(k).full = Some(value);
            value
        } else {
            let bits = u.to_bits();
            if let Some(v) = cache.extra.get(&bits).and_then(|s| s.full) {
                return v;
            }
            let controls = match cache.extra.get(&bits).and_then(|s| s.controls) {
                Some(c) => c,
                None => {
                    let c = match cache.projection.as_ref().and_then(|grid| grid.get_any(u)) {
                        Some((row, interior)) => {
                            let x = (row.route.crossfader.clamp(-1., 1.) + 1.) * 0.5;
                            let d0 = if !p.outgoing_source.nodes.is_empty() && (1. - x) > 0. {
                                let s = crate::cursor::sample_with_hint(
                                    &p.outgoing_source,
                                    &mut cache.hints[1],
                                    u,
                                );
                                let (idx, cnt) =
                                    super::evidence::nearby_indices(a, s).unwrap_or(([0; 4], 0));
                                (s, idx, cnt)
                            } else {
                                (0., [0; 4], 0)
                            };
                            let d1 = if !p.incoming_source.nodes.is_empty()
                                && u + 0.0001 >= p.incoming_start_bar
                                && x > 0.
                            {
                                let s = crate::cursor::sample_with_hint(
                                    &p.incoming_source,
                                    &mut cache.hints[12],
                                    u,
                                );
                                let (idx, cnt) =
                                    super::evidence::nearby_indices(b, s).unwrap_or(([0; 4], 0));
                                (s, idx, cnt)
                            } else {
                                (0., [0; 4], 0)
                            };
                            super::projected_controls(p, u, row, interior, [d0, d1])
                        }
                        None => {
                            compute_controls((&mut cache.hints[..23]).try_into().unwrap(), None)
                        }
                    };
                    if cache.extra.len() >= 8192 && !cache.extra.contains_key(&bits) {
                        cache.extra.clear();
                    }
                    cache.extra.entry(bits).or_default().controls = Some(c);
                    c
                }
            };
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            let value = apply(&controls, powers);
            cache.extra.entry(bits).or_default().full = Some(value);
            value
        }
    })
}

pub(super) fn eval_foreground(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    compute_controls: impl FnOnce(&mut [usize; 23], Option<[SourceDeck; 2]>) -> Controls,
    apply: impl FnOnce(
        &Controls,
        Option<[f32; 2]>,
        Option<&[Option<Arc<super::evidence::TrackPower>>; 2]>,
    ) -> Foreground,
) -> Foreground {
    let id = identity(p, a, b);
    CURRENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(cache) = borrow.as_mut().filter(|c| c.identity == id) else {
            drop(borrow);
            let mut hints = [0; 23];
            let controls = compute_controls(&mut hints, None);
            return apply(&controls, None, None);
        };
        let slot = grid_slot(u, cache.grid_len);
        if let Some(k) = slot {
            let entry = &cache.grid[k];
            if entry.gen == cache.gen {
                if let Some(v) = entry.foreground {
                    return v;
                }
            }
            let controls = if entry.gen == cache.gen {
                entry.controls
            } else {
                None
            };
            let controls = match controls {
                Some(c) => c,
                None => {
                    let pre = cache.sources.as_ref().and_then(|s| s.slots.get(k).copied());
                    let c = match (
                        pre,
                        cache.projection.as_ref().and_then(|grid| grid.get_any(u)),
                    ) {
                        (Some(src), Some((row, interior))) => {
                            super::projected_controls(p, u, row, interior, src)
                        }
                        _ => compute_controls((&mut cache.hints[..23]).try_into().unwrap(), pre),
                    };
                    cache.slot(k).controls = Some(c);
                    c
                }
            };
            let (pre_raw, powers) = match cache.sources.as_ref() {
                Some(s) => (s.raw_fg.get(k).copied(), Some(&s.powers)),
                None => (None, None),
            };
            let value = apply(&controls, pre_raw, powers);
            cache.slot(k).foreground = Some(value);
            value
        } else {
            let bits = u.to_bits();
            if let Some(v) = cache.extra.get(&bits).and_then(|s| s.foreground) {
                return v;
            }
            let controls = match cache.extra.get(&bits).and_then(|s| s.controls) {
                Some(c) => c,
                None => {
                    let c = match cache.projection.as_ref().and_then(|grid| grid.get_any(u)) {
                        Some((row, interior)) => {
                            let x = (row.route.crossfader.clamp(-1., 1.) + 1.) * 0.5;
                            let d0 = if !p.outgoing_source.nodes.is_empty() && (1. - x) > 0. {
                                let s = crate::cursor::sample_with_hint(
                                    &p.outgoing_source,
                                    &mut cache.hints[1],
                                    u,
                                );
                                let (idx, cnt) =
                                    super::evidence::nearby_indices(a, s).unwrap_or(([0; 4], 0));
                                (s, idx, cnt)
                            } else {
                                (0., [0; 4], 0)
                            };
                            let d1 = if !p.incoming_source.nodes.is_empty()
                                && u + 0.0001 >= p.incoming_start_bar
                                && x > 0.
                            {
                                let s = crate::cursor::sample_with_hint(
                                    &p.incoming_source,
                                    &mut cache.hints[12],
                                    u,
                                );
                                let (idx, cnt) =
                                    super::evidence::nearby_indices(b, s).unwrap_or(([0; 4], 0));
                                (s, idx, cnt)
                            } else {
                                (0., [0; 4], 0)
                            };
                            super::projected_controls(p, u, row, interior, [d0, d1])
                        }
                        None => {
                            compute_controls((&mut cache.hints[..23]).try_into().unwrap(), None)
                        }
                    };
                    if cache.extra.len() >= 8192 && !cache.extra.contains_key(&bits) {
                        cache.extra.clear();
                    }
                    cache.extra.entry(bits).or_default().controls = Some(c);
                    c
                }
            };
            let powers = cache.sources.as_ref().map(|s| &s.powers);
            let value = apply(&controls, None, powers);
            cache.extra.entry(bits).or_default().foreground = Some(value);
            value
        }
    })
}

pub(super) fn eval_six_full(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis, u: f32) -> [f32; 2] {
    let id = identity(p, a, b);
    CURRENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(cache) = borrow.as_mut().filter(|c| c.identity == id) else {
            drop(borrow);
            let mut hints = [0; 29];
            let powers = [
                super::evidence::track_power_arc(a),
                super::evidence::track_power_arc(b),
            ];
            return crate::six::signal::measure_pair_hinted(p, a, b, u, &mut hints, &powers).0;
        };
        if let Some(k) = grid_slot(u, cache.grid_len) {
            let entry = &cache.grid[k];
            if entry.gen == cache.gen {
                if let Some(v) = entry.full {
                    return v;
                }
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            let dst = cache.slot(k);
            dst.full = Some(full);
            dst.foreground = Some(fg);
            full
        } else {
            let bits = u.to_bits();
            if let Some(v) = cache.extra.get(&bits).and_then(|s| s.full) {
                return v;
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            if cache.extra.len() >= 8192 && !cache.extra.contains_key(&bits) {
                cache.extra.clear();
            }
            let dst = cache.extra.entry(bits).or_default();
            dst.full = Some(full);
            dst.foreground = Some(fg);
            full
        }
    })
}

pub(super) fn eval_six_foreground(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
) -> Foreground {
    let id = identity(p, a, b);
    CURRENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(cache) = borrow.as_mut().filter(|c| c.identity == id) else {
            drop(borrow);
            let mut hints = [0; 29];
            let powers = [
                super::evidence::track_power_arc(a),
                super::evidence::track_power_arc(b),
            ];
            return crate::six::signal::measure_pair_hinted(p, a, b, u, &mut hints, &powers).1;
        };
        if let Some(k) = grid_slot(u, cache.grid_len) {
            let entry = &cache.grid[k];
            if entry.gen == cache.gen {
                if let Some(v) = entry.foreground {
                    return v;
                }
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            let dst = cache.slot(k);
            dst.full = Some(full);
            dst.foreground = Some(fg);
            fg
        } else {
            let bits = u.to_bits();
            if let Some(v) = cache.extra.get(&bits).and_then(|s| s.foreground) {
                return v;
            }
            let powers = match cache.sources.as_ref() {
                Some(s) => &s.powers,
                None => cache.six_powers.get_or_insert_with(|| {
                    [
                        super::evidence::track_power_arc(a),
                        super::evidence::track_power_arc(b),
                    ]
                }),
            };
            let (full, fg) =
                crate::six::signal::measure_pair_hinted(p, a, b, u, &mut cache.hints, powers);
            if cache.extra.len() >= 8192 && !cache.extra.contains_key(&bits) {
                cache.extra.clear();
            }
            let dst = cache.extra.entry(bits).or_default();
            dst.full = Some(full);
            dst.foreground = Some(fg);
            fg
        }
    })
}
#[cfg(test)]
fn full(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    f: impl FnOnce() -> [f32; 2],
) -> [f32; 2] {
    eval_full(p, a, b, u, |_, _| [None, None], |_, _| f())
}

#[cfg(test)]
mod tests;
