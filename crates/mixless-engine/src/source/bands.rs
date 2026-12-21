//! Random access, zero-phase stem EQ. Interpolation, key lock, reverse and
//! the tail of an old seek may read the same source sample repeatedly, in
//! any order. Never advance a causal filter from SampleSource::sample.
//!
//! The two crossovers use four centered box passes (a cubic B-spline FIR).
//! Its response is sinc^4, with the -6 dB crossover at about 0.319 Fs/N.
//! The finite symmetric support makes a page identical in either direction.
//! Each page contains its full halo, so there are no state seams or latency.
//! Only active differences need pages. All storage is reserved before play.
use crate::dsp::SmoothValue;
use std::cell::RefCell;

const PAGE: usize = 256;
const SETS: usize = 32;
const MIXED_PAGES: usize = 64;
const MAX_WIDTH: usize = 1024;
// Keep roughly a third of a second hot at 48, 96 and 192 kHz.
// Longer pages amortize the wider FIR halo on high-rate sources.
const MAX_PAGE: usize = 4 * PAGE;
const SCRATCH: usize = MAX_PAGE + 4 * (MAX_WIDTH - 1);

struct Page {
    index: usize,
    // Complementary split: low, below high, and the
    // original make three bands whose sum is the unmodified source.
    low: [[f32; 2]; PAGE],
    below_high: [[f32; 2]; PAGE],
}

impl Page {
    fn empty() -> Self {
        Self {
            index: usize::MAX,
            low: [[0.; 2]; PAGE],
            below_high: [[0.; 2]; PAGE],
        }
    }
}

// During a single stretcher input fill all EQ gains are fixed. The
// two filters are linear, so we can mix the six inputs into two weighted
// sums before filtering. Single-sample reads still cache each lane to
// keep the cost of per-frame ramps independent of changing gains.
struct MixedPage {
    index: usize,
    gains: [[f32; 2]; 6],
}

struct Cache {
    mixed: Vec<MixedPage>,
    mixed_size: usize,
    corrections: Vec<[f32; 2]>,
    upper: Vec<[f32; 2]>,
    pages: Vec<Page>,
    next: [[usize; SETS]; 6],
    scratch: Vec<[f64; 2]>,
    widths: [usize; 2],
    halo: Vec<[f64; 2]>,
    continuation: Option<(usize, [[f32; 2]; 6])>,
}

impl Cache {
    fn new() -> Self {
        let pages = (0..6 * SETS * 2).map(|_| Page::empty()).collect();
        Self {
            mixed: (0..MIXED_PAGES)
                .map(|_| MixedPage {
                    index: usize::MAX,
                    gains: [[0.; 2]; 6],
                })
                .collect(),
            mixed_size: PAGE,
            corrections: vec![[0.; 2]; MAX_PAGE * MIXED_PAGES],
            upper: vec![[0.; 2]; MAX_PAGE],
            pages,
            next: [[0; SETS]; 6],
            scratch: vec![[0.; 2]; SCRATCH],
            widths: [1; 2],
            halo: vec![[0.; 2]; 4 * (MAX_WIDTH - 1)],
            continuation: None,
        }
    }

    fn reset(&mut self, rate: u32) {
        for p in &mut self.pages {
            p.index = usize::MAX;
        }
        self.continuation = None;
        for p in &mut self.mixed {
            p.index = usize::MAX;
        }
        self.mixed_size = PAGE
            * match rate {
                0..=48000 => 1,
                48001..=96000 => 2,
                _ => 4,
            };
        self.widths = [150., 2000.].map(|hz| {
            (0.319 * rate as f32 / hz)
                .round()
                .clamp(1., MAX_WIDTH as f32) as usize
        });
    }

    fn mixed_page(
        &mut self,
        pcm: &[&[f32]; 6],
        frame: usize,
        gains: &[[f32; 2]; 6],
    ) -> &[[f32; 2]] {
        let n = self.mixed_size;
        let index = frame / n;
        let slot = index % self.mixed.len();
        let p = &mut self.mixed[slot];
        let correction = &mut self.corrections[slot * n..(slot + 1) * n];
        if p.index != index || p.gains != *gains {
            let upper = &mut self.upper[..n];
            for (band, out) in [&mut *correction, &mut *upper].into_iter().enumerate() {
                // No correction at a flat crossover. A high-only EQ
                // change can skip the much wider low-frequency filter.
                if gains.iter().all(|g| g[band] == 0.) {
                    out.fill([0.; 2]);
                    continue;
                }
                let width = self.widths[band];
                let radius = 2 * (width - 1);
                let len = n + 2 * radius;
                let start = index * n;
                let from = start.saturating_sub(radius);
                let to = (start + n + radius).min(pcm[0].len() / 2);
                let left = radius.saturating_sub(start);
                let right = left + to - from;
                // Adjacent low-band pages overlap by four box widths.
                // Reuse the exact unfiltered input, including the left edge.
                // Compute at least one real frame for the right boundary.
                let begin = if band == 0 && self.continuation == Some((index, *gains)) {
                    let prefix = (2 * radius).min(right - 1);
                    self.scratch[..prefix].copy_from_slice(&self.halo[..prefix]);
                    prefix
                } else {
                    left
                };
                weighted_input(
                    &mut self.scratch[begin..right],
                    pcm,
                    from + begin - left,
                    gains.map(|g| f64::from(g[band])),
                );
                let first = self.scratch[left];
                let last = self.scratch[right - 1];
                self.scratch[..left].fill(first);
                self.scratch[right..len].fill(last);
                if band == 0 {
                    self.halo[..2 * radius].copy_from_slice(&self.scratch[n..len]);
                    self.continuation = Some((index + 1, *gains));
                }
                smooth(width, &mut self.scratch[..len], out);
            }
            // The two terms are already weighted. Cache just their
            // sum, rounded in the same order as the scalar read.
            for (lo, hi) in correction.iter_mut().zip(upper) {
                lo[0] += hi[0];
                lo[1] += hi[1];
            }
            p.index = index;
            p.gains = *gains;
        }
        correction
    }

    #[inline]
    fn get(&mut self, lane: usize, pcm: &[f32], frame: usize) -> [[f32; 2]; 2] {
        let p = self.page(lane, pcm, frame);
        [p.low[frame % PAGE], p.below_high[frame % PAGE]]
    }

    #[inline]
    fn page(&mut self, lane: usize, pcm: &[f32], frame: usize) -> &Page {
        let index = frame / PAGE;
        let set = index % SETS;
        let start = (lane * SETS + set) * 2;
        let entries = &mut self.pages[start..start + 2];
        let slot = if entries[0].index == index {
            0
        } else if entries[1].index == index {
            1
        } else {
            // Two ways keep both playheads hot during a seek crossfade.
            let slot = self.next[lane][set];
            self.next[lane][set] ^= 1;
            let p = &mut entries[slot];
            filter(
                pcm,
                index * PAGE,
                self.widths[0],
                &mut self.scratch,
                &mut p.low,
            );
            filter(
                pcm,
                index * PAGE,
                self.widths[1],
                &mut self.scratch,
                &mut p.below_high,
            );
            p.index = index;
            slot
        };
        &entries[slot]
    }
}

/// The fixed input may use either one adjusted stem or the whole rack.
// For a dense mix, visit each output sample only once. The lane order
// and f64 products match the sparse path, including the residual.
fn weighted_input(dst: &mut [[f64; 2]], pcm: &[&[f32]; 6], from: usize, gains: [f64; 6]) {
    let dst = dst.as_flattened_mut();
    let start = 2 * from;
    if gains.contains(&0.) {
        dst.fill(0.);
        for (&lane, gain) in pcm.iter().zip(gains) {
            if gain != 0. {
                let src = &lane[start..start + dst.len()];
                for (y, &sample) in dst.iter_mut().zip(src) {
                    *y += f64::from(sample) * gain;
                }
            }
        }
        return;
    }
    let [v, d, mix, b, k, fx] = pcm.map(|lane| &lane[start..start + dst.len()]);
    for i in 0..dst.len() {
        let mut y = 0.;
        y += f64::from(v[i]) * gains[0];
        y += f64::from(d[i]) * gains[1];
        y += f64::from(mix[i]) * gains[2];
        y += f64::from(b[i]) * gains[3];
        y += f64::from(k[i]) * gains[4];
        y += f64::from(fx[i]) * gains[5];
        dst[i] = y;
    }
}

// In-place sliding sums. Accumulate in f64 to limit roundoff
/// at page boundaries, including high-rate source material.
fn filter(
    pcm: &[f32],
    start: usize,
    width: usize,
    work: &mut [[f64; 2]],
    out: &mut [[f32; 2]; PAGE],
) {
    let radius = 2 * (width - 1);
    let length = PAGE + radius * 2;
    let last = pcm.len() / 2 - 1;
    for (i, s) in work[..length].iter_mut().enumerate() {
        let offset = (start + i).saturating_sub(radius).min(last) * 2;
        *s = [pcm[offset] as f64, pcm[offset + 1] as f64];
    }
    smooth(width, &mut work[..length], out);
}

// Pair the box passes so that both rolling sums can advance at once.
// The leading sum uses original samples and leaves one box of its
// results behind it. The trailing sum consumes those results in order,
// overwriting only samples it will never need again.
fn two_boxes(work: &mut [[f64; 2]], width: usize) -> &mut [[f64; 2]] {
    let delay = width - 1;
    let n = work.len() - 2 * delay;
    let mut a = [0.; 2];
    let mut b = [0.; 2];
    for v in &work[..width] {
        a[0] += v[0];
        a[1] += v[1];
    }
    for i in 0..delay {
        let old = work[i];
        work[i] = a;
        b[0] += a[0];
        b[1] += a[1];
        let next = work[i + width];
        a[0] += next[0] - old[0];
        a[1] += next[1] - old[1];
    }
    b[0] += a[0];
    b[1] += a[1];
    for i in 0..n - 1 {
        let old = work[i + delay];
        let next = work[i + delay + width];
        work[i + delay] = a;
        a[0] += next[0] - old[0];
        a[1] += next[1] - old[1];
        let previous = work[i];
        work[i] = b;
        b[0] += a[0] - previous[0];
        b[1] += a[1] - previous[1];
    }
    work[n - 1] = b;
    &mut work[..n]
}

fn smooth(width: usize, work: &mut [[f64; 2]], out: &mut [[f32; 2]]) {
    let work = two_boxes(two_boxes(work, width), width);
    let scale = 1. / (width as f64).powi(4);
    for (dst, s) in out.iter_mut().zip(work) {
        *dst = [(s[0] * scale) as f32, (s[1] * scale) as f32];
    }
}

pub(crate) struct StemEq {
    cache: RefCell<Cache>,
    ramps: [[SmoothValue; 3]; 6],
    pub(super) values: [[f32; 3]; 6],
    pub(super) flat: bool,
    moving: bool,
}

impl StemEq {
    pub(crate) fn new(sr: f32) -> Self {
        Self {
            cache: RefCell::new(Cache::new()),
            ramps: std::array::from_fn(|_| {
                std::array::from_fn(|_| SmoothValue::new(1., sr, 0.020))
            }),
            values: [[1.; 3]; 6],
            flat: true,
            moving: false,
        }
    }
    pub(crate) fn reset(&mut self, sr: f32) {
        self.ramps =
            std::array::from_fn(|_| std::array::from_fn(|_| SmoothValue::new(1., sr, 0.020)));
        self.values = [[1.; 3]; 6];
        self.flat = true;
        self.moving = false;
    }
    pub(crate) fn invalidate(&mut self, rate: u32) {
        self.cache.get_mut().reset(rate);
    }
    pub(crate) fn set(&mut self, lane: usize, values: [f32; 3]) {
        for (ramp, value) in self.ramps[lane].iter_mut().zip(values) {
            if ramp.target() != value {
                ramp.set(value);
                self.moving = true;
            }
        }
    }
    #[inline]
    pub(crate) fn advance(&mut self) {
        if !self.moving {
            return;
        }
        self.flat = true;
        self.moving = false;
        for (dst, ramps) in self.values.iter_mut().zip(&mut self.ramps) {
            for (v, ramp) in dst.iter_mut().zip(ramps) {
                *v = ramp.next();
                self.moving |= *v != ramp.target();
                self.flat &= *v == 1.;
            }
        }
    }
    pub(super) fn correct_span(
        &self,
        pcm: &[&[f32]; 6],
        mut frame: usize,
        gains: &[[f32; 2]; 6],
        dst: &mut [f32],
    ) {
        let mut dst = dst.as_chunks_mut::<2>().0;
        let mut cache = self.cache.borrow_mut();
        while !dst.is_empty() {
            let page = cache.mixed_page(pcm, frame, gains);
            let offset = frame % page.len();
            let n = (page.len() - offset).min(dst.len());
            let (head, tail) = dst.split_at_mut(n);
            for (y, add) in head.iter_mut().zip(&page[offset..offset + n]) {
                y[0] += add[0];
                y[1] += add[1];
            }
            dst = tail;
            frame += n;
        }
    }

    pub(super) fn correct_lane(
        &self,
        lane: usize,
        pcm: &[f32],
        mut frame: usize,
        gain: [f32; 2],
        mut dst: &mut [[f32; 2]],
    ) {
        let mut cache = self.cache.borrow_mut();
        while !dst.is_empty() {
            let page = cache.page(lane, pcm, frame);
            let offset = frame % PAGE;
            let n = (PAGE - offset).min(dst.len());
            let (head, tail) = dst.split_at_mut(n);
            let low = &page.low[offset..offset + n];
            let high = &page.below_high[offset..offset + n];
            for ((y, lo), hi) in head.iter_mut().zip(low).zip(high) {
                y[0] += lo[0] * gain[0] + hi[0] * gain[1];
                y[1] += lo[1] * gain[0] + hi[1] * gain[1];
            }
            dst = tail;
            frame += n;
        }
    }

    #[inline]
    pub(super) fn correction(
        &self,
        lane: usize,
        pcm: &[f32],
        frame: usize,
        gain: [f32; 2],
        y: &mut [f32; 2],
    ) {
        let [low, below_high] = self.cache.borrow_mut().get(lane, pcm, frame);
        y[0] += low[0] * gain[0] + below_high[0] * gain[1];
        y[1] += low[1] * gain[0] + below_high[1] * gain[1];
    }
}

#[cfg(test)]
mod tests;
