use super::{camelot_label, candidate, certainty, correlations, harmonic_top, KeyCandidate};
use crate::TrackAnalysis;

/// Pre-normalized per-frame chroma weighted by full frame duration, preserving
/// exact bit-for-bit accumulation for interior `tonal_frames` without division.
#[derive(Clone)]
pub struct TonalCache {
    // `(weighted_chroma, valid_seconds)` for each frame in `t.tonal_frames`.
    // `valid_seconds == 0.` marks an invalid/silent frame.
    frames: Vec<([f32; 12], f32)>,
    // Pre-normalized `chroma[i] / sum` so partial boundary frames multiply by
    // clipped seconds without recomputing `sum` or dividing 12 times.
    unit: Vec<[f32; 12]>,
    monotonic: bool,
}

impl TonalCache {
    pub fn new(t: &TrackAnalysis) -> Self {
        let monotonic = t
            .tonal_frames
            .windows(2)
            .all(|w| w[0].start_sec <= w[1].start_sec && w[0].end_sec <= w[1].end_sec);
        let mut frames = Vec::with_capacity(t.tonal_frames.len());
        let mut unit = Vec::with_capacity(t.tonal_frames.len());
        for f in &t.tonal_frames {
            let seconds = (f.end_sec - f.start_sec).max(0.);
            let sum = f.chroma.iter().sum::<f32>();
            if seconds <= 0.
                || !sum.is_finite()
                || sum <= 1e-8
                || f.chroma.iter().any(|v| !v.is_finite() || *v < 0.)
            {
                frames.push(([0.; 12], 0.));
                unit.push([0.; 12]);
            } else {
                let mut u = [0.; 12];
                let mut weighted = [0.; 12];
                for i in 0..12 {
                    let ui = f.chroma[i] / sum;
                    u[i] = ui;
                    weighted[i] = ui * seconds;
                }
                frames.push((weighted, seconds));
                unit.push(u);
            }
        }
        Self {
            frames,
            unit,
            monotonic,
        }
    }
}

/// Top Camelot key and harmonic confidence over `[start, end]`, matching
/// `tonal_profile(t, start, end)` bit-for-bit with zero heap allocations.
pub fn tonal_harmonic_summary(
    t: &TrackAnalysis,
    cache: Option<&TonalCache>,
    start: f32,
    end: f32,
) -> (Option<&'static str>, f32) {
    if !start.is_finite() || !end.is_finite() || end <= start {
        return (None, 0.);
    }
    let mut chroma = [0.; 12];
    let mut covered = 0.;
    let add = |chroma: &mut [f32; 12], covered: &mut f32, s: f32, e: f32, c: &[f32; 12]| {
        let seconds = (e.min(end) - s.max(start)).max(0.);
        let sum = c.iter().sum::<f32>();
        if seconds <= 0.
            || !sum.is_finite()
            || sum <= 1e-8
            || c.iter().any(|v| !v.is_finite() || *v < 0.)
        {
            return;
        }
        *covered += seconds;
        for i in 0..12 {
            chroma[i] += c[i] / sum * seconds;
        }
    };
    if t.tonal_frames.is_empty() {
        for b in t
            .bars
            .iter()
            .skip_while(|b| b.end_sec <= start)
            .take_while(|b| b.start_sec < end)
        {
            if b.rms > 0. {
                add(&mut chroma, &mut covered, b.start_sec, b.end_sec, &b.chroma);
            }
        }
    } else {
        let first = t.tonal_frames.partition_point(|f| f.end_sec <= start);
        let pre = cache.filter(|c| c.frames.len() == t.tonal_frames.len());
        if let Some(pre) = pre.filter(|c| c.monotonic) {
            let add_cached =
                |chroma: &mut [f32; 12], covered: &mut f32, idx: usize, s: f32, e: f32| {
                    if pre.frames[idx].1 <= 0. {
                        return;
                    }
                    let seconds = (e.min(end) - s.max(start)).max(0.);
                    if seconds <= 0. {
                        return;
                    }
                    *covered += seconds;
                    let u = &pre.unit[idx];
                    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
                    {
                        use std::arch::aarch64::*;
                        // SAFETY: NEON is enabled on aarch64; `chroma` and `u` have 12 f32s.
                        // `vmulq_f32` + `vaddq_f32` preserves exact `(c[i] / sum) * seconds`.
                        unsafe {
                            let sv = vdupq_n_f32(seconds);
                            let c0 = vaddq_f32(
                                vld1q_f32(chroma.as_ptr()),
                                vmulq_f32(vld1q_f32(u.as_ptr()), sv),
                            );
                            let c1 = vaddq_f32(
                                vld1q_f32(chroma.as_ptr().add(4)),
                                vmulq_f32(vld1q_f32(u.as_ptr().add(4)), sv),
                            );
                            let c2 = vaddq_f32(
                                vld1q_f32(chroma.as_ptr().add(8)),
                                vmulq_f32(vld1q_f32(u.as_ptr().add(8)), sv),
                            );
                            vst1q_f32(chroma.as_mut_ptr(), c0);
                            vst1q_f32(chroma.as_mut_ptr().add(4), c1);
                            vst1q_f32(chroma.as_mut_ptr().add(8), c2);
                        }
                    }
                    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
                    for i in 0..12 {
                        chroma[i] += u[i] * seconds;
                    }
                };
            let last = t.tonal_frames.partition_point(|f| f.start_sec < end);
            let mut inner_lo = first;
            while inner_lo < last && t.tonal_frames[inner_lo].start_sec < start {
                let f = &t.tonal_frames[inner_lo];
                add_cached(&mut chroma, &mut covered, inner_lo, f.start_sec, f.end_sec);
                inner_lo += 1;
            }
            let mut inner_hi = last;
            while inner_hi > inner_lo && t.tonal_frames[inner_hi - 1].end_sec > end {
                inner_hi -= 1;
            }
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            {
                use std::arch::aarch64::*;
                // SAFETY: NEON is enabled on aarch64; `chroma` and each `w` have 12 initialized f32s.
                // Invalid frames store `([0.; 12], 0.)`, so branchless lane-wise addition preserves
                // the exact IEEE-754 left-to-right sum for every chroma bin and `covered`.
                unsafe {
                    let mut c0 = vld1q_f32(chroma.as_ptr());
                    let mut c1 = vld1q_f32(chroma.as_ptr().add(4));
                    let mut c2 = vld1q_f32(chroma.as_ptr().add(8));
                    for &(ref w, sec) in &pre.frames[inner_lo..inner_hi] {
                        covered += sec;
                        c0 = vaddq_f32(c0, vld1q_f32(w.as_ptr()));
                        c1 = vaddq_f32(c1, vld1q_f32(w.as_ptr().add(4)));
                        c2 = vaddq_f32(c2, vld1q_f32(w.as_ptr().add(8)));
                    }
                    vst1q_f32(chroma.as_mut_ptr(), c0);
                    vst1q_f32(chroma.as_mut_ptr().add(4), c1);
                    vst1q_f32(chroma.as_mut_ptr().add(8), c2);
                }
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            for &(ref w, sec) in &pre.frames[inner_lo..inner_hi] {
                if sec > 0. {
                    covered += sec;
                    for i in 0..12 {
                        chroma[i] += w[i];
                    }
                }
            }
            for idx in inner_hi..last {
                let f = &t.tonal_frames[idx];
                add_cached(&mut chroma, &mut covered, idx, f.start_sec, f.end_sec);
            }
        } else {
            for (offset, f) in t.tonal_frames[first..]
                .iter()
                .take_while(|f| f.start_sec < end)
                .enumerate()
            {
                if let Some(pre) = pre {
                    if f.start_sec >= start && f.end_sec <= end {
                        let (ref w, sec) = pre.frames[first + offset];
                        if sec > 0. {
                            covered += sec;
                            for i in 0..12 {
                                chroma[i] += w[i];
                            }
                        }
                        continue;
                    }
                }
                add(&mut chroma, &mut covered, f.start_sec, f.end_sec, &f.chroma);
            }
        }
    }
    let coverage = (covered / (end - start)).clamp(0., 1.);
    if covered > 0. {
        for v in &mut chroma {
            *v /= covered;
        }
    }
    let Some((mode, root, cert)) = harmonic_top(&chroma) else {
        return (None, 0.);
    };
    let harmonic_confidence = cert * coverage;
    (Some(camelot_label(mode, root)), harmonic_confidence)
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TonalProfile {
    pub chroma: [f32; 12],
    pub candidates: Vec<KeyCandidate>,
    pub confidence: f32,
    pub harmonic_confidence: f32,
    /// Fraction of the requested time with usable observations. Silence and
    /// missing observations cannot borrow certainty from the rest of the song.
    pub coverage: f32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TonalWindow {
    pub start_sec: f32,
    pub end_sec: f32,
    pub profile: TonalProfile,
}

/// Exact clipped source interval. Old analyses can supply coarser bar evidence;
/// never substitute a whole-song label for a silent or missing local profile.
pub fn tonal_profile(t: &TrackAnalysis, start: f32, end: f32) -> TonalProfile {
    if !start.is_finite() || !end.is_finite() || end <= start {
        return TonalProfile::default();
    }
    let mut chroma = [0.; 12];
    let mut covered = 0.;
    let mut add = |s: f32, e: f32, c: &[f32; 12]| {
        let seconds = (e.min(end) - s.max(start)).max(0.);
        let sum = c.iter().sum::<f32>();
        if seconds <= 0.
            || !sum.is_finite()
            || sum <= 1e-8
            || c.iter().any(|v| !v.is_finite() || *v < 0.)
        {
            return;
        }
        covered += seconds;
        for i in 0..12 {
            chroma[i] += c[i] / sum * seconds;
        }
    };
    if t.tonal_frames.is_empty() {
        for b in t
            .bars
            .iter()
            .skip_while(|b| b.end_sec <= start)
            .take_while(|b| b.start_sec < end)
        {
            if b.rms > 0. {
                add(b.start_sec, b.end_sec, &b.chroma);
            }
        }
    } else {
        let first = t.tonal_frames.partition_point(|f| f.end_sec <= start);
        for f in t.tonal_frames[first..]
            .iter()
            .take_while(|f| f.start_sec < end)
        {
            add(f.start_sec, f.end_sec, &f.chroma);
        }
    }
    let coverage = (covered / (end - start)).clamp(0., 1.);
    if covered > 0. {
        for v in &mut chroma {
            *v /= covered;
        }
    }
    let scores = correlations(&chroma);
    let confidence = certainty(&scores, false) * coverage;
    let harmonic_confidence = certainty(&scores, true) * coverage;
    let candidates = scores
        .into_iter()
        .take(3)
        .map(|(s, m, r)| candidate(s, m, r))
        .collect();
    TonalProfile {
        chroma,
        candidates,
        confidence,
        harmonic_confidence,
        coverage,
    }
}

/// Bound the statistical context to 16 source seconds, matching the existing
/// detector's context, and split at every section boundary. This is an analysis
/// scale, not a claim that a musical phrase lasts sixteen seconds. No BPM/grid
/// interpretation changes the audio included in a local key estimate.
pub fn tonal_windows(t: &TrackAnalysis, start: f32, end: f32) -> Vec<TonalWindow> {
    tonal_intervals(t, start, end)
        .into_iter()
        .map(|(s, e)| TonalWindow {
            start_sec: s,
            end_sec: e,
            profile: tonal_profile(t, s, e),
        })
        .collect()
}

/// Shared context partition, also used to align two source clocks before
/// computing profiles. Constructing boundaries does not score unused spectra.
pub fn tonal_intervals(t: &TrackAnalysis, start: f32, end: f32) -> Vec<(f32, f32)> {
    if !start.is_finite() || !end.is_finite() || end <= start {
        return vec![];
    }
    let mut stack = [0f32; 32];
    let mut heap = Vec::new();
    let mut len = 2usize;
    stack[0] = start;
    stack[1] = end;
    for s in &t.sections {
        for sec in [s.start_sec, s.end_sec] {
            if sec > start && sec < end {
                if !heap.is_empty() {
                    heap.push(sec);
                } else if len < stack.len() {
                    stack[len] = sec;
                    len += 1;
                } else {
                    heap.reserve(len + 8);
                    heap.extend_from_slice(&stack[..len]);
                    heap.push(sec);
                }
            }
        }
    }
    let edges: &mut [f32] = if heap.is_empty() {
        &mut stack[..len]
    } else {
        &mut heap
    };
    if edges.len() <= 32 {
        for i in 1..edges.len() {
            let v = edges[i];
            let mut j = i;
            while j > 0 && v.total_cmp(&edges[j - 1]).is_lt() {
                edges[j] = edges[j - 1];
                j -= 1;
            }
            edges[j] = v;
        }
    } else {
        edges.sort_by(f32::total_cmp);
    }
    let mut dedup_len = 1usize;
    for i in 1..edges.len() {
        if (edges[i] - edges[dedup_len - 1]).abs() >= 0.001 {
            edges[dedup_len] = edges[i];
            dedup_len += 1;
        }
    }
    let edges = &edges[..dedup_len];
    let mut result = Vec::with_capacity(edges.len());
    for pair in edges.windows(2) {
        let count = ((pair[1] - pair[0]) / 16.).ceil().max(1.) as usize;
        for i in 0..count {
            // Equal pieces avoid a tiny final sliver deciding a long section.
            let s = pair[0] + (pair[1] - pair[0]) * i as f32 / count as f32;
            let e = pair[0] + (pair[1] - pair[0]) * (i + 1) as f32 / count as f32;
            result.push((s, e));
        }
    }
    result
}

/// Dominant observed local key and conservative agreement over the whole
/// requested interval. A mixture of keys must not invent a third, unobserved
/// key by averaging their chroma first. Used for section/region summaries;
/// overlap planning compares the individual windows in temporal order.
pub fn local_tonality(
    t: &TrackAnalysis,
    start: f32,
    end: f32,
) -> (Option<String>, Option<String>, f32) {
    let windows = tonal_windows(t, start, end);
    let mut votes: Vec<(&KeyCandidate, f32)> = vec![];
    for w in &windows {
        if let Some(c) = w.profile.candidates.first() {
            let weight = (w.end_sec - w.start_sec) * w.profile.confidence;
            if let Some((_, sum)) = votes.iter_mut().find(|(k, _)| k.camelot == c.camelot) {
                *sum += weight;
            } else {
                votes.push((c, weight));
            }
        }
    }
    let Some((best, weight)) = votes.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)) else {
        return (None, None, 0.);
    };
    (
        Some(best.key.clone()),
        Some(best.camelot.clone()),
        (weight / (end - start)).clamp(0., 1.),
    )
}
