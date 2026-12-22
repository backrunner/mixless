use super::keys::{correction, relative, targets, KeyInterval};
use mixless_protocol::{tonal_harmonic_summary, tonal_intervals, TrackAnalysis};

/// How much tonal overlap a pair's measured evidence permits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tonality {
    /// Confident compatible keys: tonal parts may layer freely.
    Compatible,
    /// Weak labels without measured conflict: a quiet tail may overlap, and
    /// both foregrounds share at most one bar above -12 dB.
    Unknown,
    /// Confident or measured conflict: one bar of complementary exchange.
    Conflict,
}

/// Semitone and tritone collisions between two pitch-class distributions,
/// independent of level. Compatible material measures about 0.14 and
/// conflicting keys about 0.22 on real chroma; scales still share notes.
pub(crate) fn dissonance(x: &[f32; 12], y: &[f32; 12]) -> Option<f32> {
    let (sx, sy) = (x.iter().sum::<f32>(), y.iter().sum::<f32>());
    if !(sx > 1e-8 && sy > 1e-8) {
        return None;
    }
    // Only adjacent pitch classes and tritones contribute. Visit them in
    // ascending order so the accumulation rounds exactly as in a dense scan.
    const TERMS: [[(usize, f32); 3]; 12] = {
        let mut terms = [[(0, 0.); 3]; 12];
        let mut i = 0usize;
        while i < 12 {
            let (mut j, mut k) = (0, 0);
            while j < 12 {
                let d = i.abs_diff(j);
                if matches!(d, 1 | 6 | 11) {
                    terms[i][k] = (j, if d == 6 { 0.5 } else { 1. });
                    k += 1;
                }
                j += 1;
            }
            i += 1;
        }
        terms
    };
    let mut total = 0.;
    for (&xi, terms) in x.iter().zip(&TERMS) {
        for &(j, w) in terms {
            total += xi * y[j] * w;
        }
    }
    Some(total / (sx * sy))
}

/// Above this, simultaneous local chroma is treated as a measured conflict.
pub(crate) const DISSONANT: f32 = 0.15;
/// Minimum meaningful change in measured overlap dissonance.
pub(super) const MIN_GAIN: f32 = 0.03;

struct OverlapSamples {
    len: usize,
    ca: [[f32; 12]; 32],
    sx: [f32; 32],
    // Doubled chroma for zero-copy, zero-modulo cyclic rotation `&cb2[12 - shift..24 - shift]`.
    cb2: [[f32; 24]; 32],
}

impl OverlapSamples {
    fn extract(
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        ra: (f32, f32),
        rb: (f32, f32),
    ) -> Option<Self> {
        if a.tonal_frames.is_empty() || b.tonal_frames.is_empty() || ra.1 <= ra.0 || rb.1 <= rb.0 {
            return None;
        }
        let mut ia = a.tonal_frames.partition_point(|f| f.end_sec <= ra.0);
        let mut ib = b.tonal_frames.partition_point(|f| f.end_sec <= rb.0);
        let at = |frames: &[mixless_protocol::TonalFrame], idx: &mut usize, sec: f32| {
            while *idx < frames.len() && frames[*idx].end_sec <= sec {
                *idx += 1;
            }
            frames
                .get(*idx)
                .filter(|f| f.start_sec <= sec)
                .map(|f| f.chroma)
        };
        let mut out = Self {
            len: 0,
            ca: [[0.; 12]; 32],
            sx: [0.; 32],
            cb2: [[0.; 24]; 32],
        };
        for k in 0..32 {
            let x = (k as f32 + 0.5) / 32.;
            let (Some(ca), Some(cb)) = (
                at(&a.tonal_frames, &mut ia, ra.0 + (ra.1 - ra.0) * x),
                at(&b.tonal_frames, &mut ib, rb.0 + (rb.1 - rb.0) * x),
            ) else {
                continue;
            };
            let sx = ca.iter().sum::<f32>();
            if !(sx > 1e-8) {
                continue;
            }
            let idx = out.len;
            out.ca[idx] = ca;
            out.sx[idx] = sx;
            out.cb2[idx][..12].copy_from_slice(&cb);
            out.cb2[idx][12..].copy_from_slice(&cb);
            out.len = idx + 1;
        }
        (out.len >= 16).then_some(out)
    }

    fn dissonance_at(&self, pa: f32, pb: f32) -> Option<f32> {
        let shift = ((pb - pa).round() as i32).rem_euclid(12) as usize;
        let off = 12 - shift;
        let mut sum = 0f32;
        let mut count = 0usize;
        for idx in 0..self.len {
            let cb = &self.cb2[idx][off..off + 12];
            let sy: f32 = cb.iter().sum();
            if !(sy > 1e-8) {
                continue;
            }
            let ca = &self.ca[idx];
            let cb_arr: &[f32; 12] = cb.try_into().unwrap();
            let mut total = 0.;
            // Matches `dissonance(&ca, cb_arr)` bit-for-bit.
            const TERMS: [[(usize, f32); 3]; 12] = {
                let mut terms = [[(0, 0.); 3]; 12];
                let mut i = 0usize;
                while i < 12 {
                    let (mut j, mut k) = (0, 0);
                    while j < 12 {
                        let d = i.abs_diff(j);
                        if matches!(d, 1 | 6 | 11) {
                            terms[i][k] = (j, if d == 6 { 0.5 } else { 1. });
                            k += 1;
                        }
                        j += 1;
                    }
                    i += 1;
                }
                terms
            };
            for (&xi, terms) in ca.iter().zip(&TERMS) {
                for &(j, w) in terms {
                    total += xi * cb_arr[j] * w;
                }
            }
            sum += total / (self.sx[idx] * sy);
            count += 1;
        }
        (count >= 16).then(|| sum / count as f32)
    }
}

/// A transposition for B, within the automatic limit, that measured simultaneous
/// chroma supports when key labels are too weak to choose one. It must reach
/// the compatible range and clearly improve on the native pitch. Pitch
/// recovery may later restore B's original key in a solo window.
pub(crate) fn measured_shift(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<f32> {
    let samples = OverlapSamples::extract(a, b, ra, rb)?;
    let native = samples.dissonance_at(pa, pb)?;
    targets(pa)
        .filter_map(|target| {
            let shift = target - pb;
            (shift.abs() > 0.5)
                .then(|| samples.dissonance_at(pa, target).map(|d| (shift, d)))
                .flatten()
        })
        .filter(|(_, d)| {
            (*d <= DISSONANT - 0.02 && native - *d >= MIN_GAIN)
                || (native >= 0.20 && *d <= DISSONANT && native - *d >= 0.06)
        })
        .min_by(|x, y| (x.1 + 0.005 * x.0.abs()).total_cmp(&(y.1 + 0.005 * y.0.abs())))
        .map(|(shift, _)| shift)
}

/// Confident incompatible labels stay a conflict whatever the chroma says.
/// Weak labels need low measured collision before any tonal layering, and a
/// measured transposition reaches only that bounded tier.
pub(crate) fn tonality(harmonic: bool, reliable: bool, dissonance: Option<f32>) -> Tonality {
    if harmonic {
        Tonality::Compatible
    } else if !reliable && dissonance.is_some_and(|d| d <= DISSONANT) {
        Tonality::Unknown
    } else {
        Tonality::Conflict
    }
}

/// Time-aligned local chroma collision across the two overlap ranges, after
/// the sounding pitch offsets. Each instant compares what plays together;
/// one averaged profile would hide a conflicting half under a matching one.
pub(crate) fn overlap_dissonance(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<f32> {
    OverlapSamples::extract(a, b, ra, rb)?.dissonance_at(pa, pb)
}

/// Allow a quiet pitched release only with measured support at the actual
/// sounding offsets. A missing frame is not a low dissonance measurement.
/// A confident local key conflict cannot be excused by a shared chord.
pub(crate) fn tonal_tail_supported(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> bool {
    if crate::musical::percussion_only(a, ra.0, ra.1)
        || crate::musical::percussion_only(b, rb.0, rb.1)
    {
        return true;
    }
    if !overlap_dissonance(a, b, ra, rb, pa, pb).is_some_and(|d| d <= DISSONANT) {
        return false;
    }
    local_keys(a, b, ra, rb).is_some_and(|keys| keys.permits(pa, pb))
}

const RELIABLE: f32 = 0.55;

struct Piece {
    interval: Option<KeyInterval>,
    certainty: f32,
    start: f32,
    weight: f32,
}

impl Piece {
    fn score(&self, delta: i32) -> f32 {
        self.interval.map_or(0., |pair| pair.compatibility(delta))
    }
}

pub(crate) struct LocalKeys(Vec<Piece>);

impl LocalKeys {
    /// A weak or missing section cannot erase a measured conflict elsewhere.
    /// All reliable pieces must accept the same sounding interval.
    fn permits(&self, pa: f32, pb: f32) -> bool {
        self.permits_where(pa, pb, |_| true)
    }

    fn permits_where(&self, pa: f32, pb: f32, audible: impl Fn(&Piece) -> bool) -> bool {
        let delta = pb - pa;
        !self.0.is_empty()
            && delta.is_finite()
            && self
                .0
                .iter()
                .filter(|piece| piece.certainty >= RELIABLE)
                .all(|piece| {
                    ((delta - delta.round()).abs() <= 0.005
                        && piece.score(relative(pa, pb)) >= 0.85)
                        || !audible(piece)
                })
    }

    /// A chroma-only correction must respect reliable sections where the
    /// two tonal parts actually meet. Check after the stem exchange is set.
    pub(crate) fn permits_mix(
        &self,
        plan: &mixless_protocol::MixPlan,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        pb: f32,
    ) -> bool {
        let lead = plan.incoming_start_bar;
        let n = plan.overlap_end_bar() - lead;
        let sounding = super::audible::tonal_audibility(plan);
        self.permits_where(plan.lanes.pitch_a.sample(lead), pb, |piece| {
            let start = lead + piece.start * n;
            let length = piece.weight * n;
            let steps = (length * 4.).ceil() as usize;
            (0..steps).any(|i| {
                let u = start + length * (i as f32 + 0.5) / steps as f32;
                sounding(a, false, u, plan.source_seconds_at(false, u))
                    && sounding(b, true, u, plan.source_seconds_at(true, u))
            })
        })
    }

    pub(super) fn reliable(&self) -> bool {
        !self.0.is_empty() && self.0.iter().all(|piece| piece.certainty >= RELIABLE)
    }

    pub(crate) fn match_at(
        &self,
        pa: f32,
        pb: f32,
        collision: impl Fn(f32) -> Option<f32>,
    ) -> (f32, f32, bool) {
        if self.0.is_empty() || !pa.is_finite() || !pb.is_finite() {
            return (0., 0., false);
        }
        if !self.reliable() {
            let delta = relative(pa, pb);
            let mut native = 0.;
            for piece in &self.0 {
                let c = piece.score(delta);
                let certainty = piece.certainty;
                native += piece.weight * (certainty * c + (1. - certainty) * 0.5);
            }
            return (native, 0., false);
        }
        let (score, shift) = correction(
            pa,
            pb,
            |delta| {
                self.0
                    .iter()
                    .map(|piece| piece.score(delta))
                    .fold(1., f32::min)
            },
            collision,
        );
        (score, shift, true)
    }
}

pub(crate) fn overlap_key_match(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
    pa: f32,
    pb: f32,
) -> Option<(f32, f32, bool)> {
    local_keys(a, b, ra, rb).map(|keys| {
        keys.match_at(pa, pb, |target| {
            overlap_dissonance(a, b, ra, rb, pa, target)
        })
    })
}

/// Compare simultaneous local contexts, splitting at boundaries on either
/// source clock. A single pitch correction must fit every part of the overlap.
pub(crate) fn local_keys(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    ra: (f32, f32),
    rb: (f32, f32),
) -> Option<LocalKeys> {
    if ![ra.0, ra.1, rb.0, rb.1].iter().all(|v| v.is_finite()) || ra.1 <= ra.0 || rb.1 <= rb.0 {
        return Some(LocalKeys(Vec::new()));
    }
    // Legacy analyses without any local pitch observations can still use the
    // existing region fallback. A measured but unpitched window cannot.
    let has_local = |t: &TrackAnalysis| {
        !t.tonal_frames.is_empty() || t.bars.iter().any(|bar| bar.chroma.iter().any(|v| *v > 0.))
    };
    match (has_local(a), has_local(b)) {
        (false, false) => return None,
        (true, true) => {}
        _ => return Some(LocalKeys(Vec::new())),
    }
    let mut stack = [0f32; 32];
    let mut heap = Vec::new();
    let mut len = 2usize;
    stack[0] = 0.;
    stack[1] = 1.;
    for (t, range) in [(a, ra), (b, rb)] {
        let span = range.1 - range.0;
        for (start, end) in tonal_intervals(t, range.0, range.1) {
            for sec in [start, end] {
                let v = ((sec - range.0) / span).clamp(0., 1.);
                if !heap.is_empty() {
                    heap.push(v);
                } else if len < stack.len() {
                    stack[len] = v;
                    len += 1;
                } else {
                    heap.reserve(len + 8);
                    heap.extend_from_slice(&stack[..len]);
                    heap.push(v);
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
        if (edges[i] - edges[dedup_len - 1]).abs() >= 0.0001 {
            edges[dedup_len] = edges[i];
            dedup_len += 1;
        }
    }
    let edges = &edges[..dedup_len];
    let cache_a = crate::memo::tonal_cache(a);
    let cache_b = crate::memo::tonal_cache(b);
    let mut pieces = Vec::with_capacity(edges.len().saturating_sub(1));
    for edge in edges.windows(2) {
        let sa = ra.0 + (ra.1 - ra.0) * edge[0];
        let ea = ra.0 + (ra.1 - ra.0) * edge[1];
        let (ka, ca) = tonal_harmonic_summary(a, cache_a.as_deref(), sa, ea);
        let sb = rb.0 + (rb.1 - rb.0) * edge[0];
        let eb = rb.0 + (rb.1 - rb.0) * edge[1];
        let (kb, cb) = tonal_harmonic_summary(b, cache_b.as_deref(), sb, eb);
        let certainty = ca.min(cb);
        let interval = ka.zip(kb).and_then(|(a, b)| KeyInterval::new(a, b));
        pieces.push(Piece {
            interval,
            certainty,
            start: edge[0],
            weight: edge[1] - edge[0],
        });
    }
    Some(LocalKeys(pieces))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{tonal_profile, tonal_windows, Section, SectionLabel as S, TonalFrame};

    #[test]
    fn sparse_collisions_match_the_dense_interval_sum() {
        let dense = |a: [f32; 12], b: [f32; 12]| {
            let mut total = 0.;
            for (i, x) in a.iter().enumerate() {
                for (j, y) in b.iter().enumerate() {
                    total += x
                        * y
                        * match i.abs_diff(j) {
                            1 | 11 => 1.,
                            6 => 0.5,
                            _ => 0.,
                        };
                }
            }
            total / (a.iter().sum::<f32>() * b.iter().sum::<f32>())
        };
        for i in 0..12 {
            for j in 0..12 {
                let one = |k| std::array::from_fn(|p| if p == k { 1. } else { 0. });
                for (a, b) in [(one(i), one(j)), (chroma(i), chroma(j))] {
                    assert_eq!(dissonance(&a, &b), Some(dense(a, b)));
                }
            }
        }
        assert_eq!(dissonance(&[0.; 12], &chroma(0)), None);
    }

    fn chroma(root: usize) -> [f32; 12] {
        let c = [
            6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
        ];
        std::array::from_fn(|i| c[(i + 12 - root) % 12])
    }
    fn track(keys: &[usize]) -> TrackAnalysis {
        let mut t = crate::tests::track(1, 120., "8B", S::Intro, 32, 0.8, 0.2);
        t.sections.clear();
        t.tonal_frames = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                t.sections.push(Section {
                    start_sec: i as f32 * 8.,
                    end_sec: (i + 1) as f32 * 8.,
                    label: S::Verse,
                });
                TonalFrame {
                    start_sec: i as f32 * 8.,
                    end_sec: (i + 1) as f32 * 8.,
                    chroma: chroma(*k),
                }
            })
            .collect();
        t
    }
    #[test]
    fn half_semitone_offsets_match_by_relative_interval_in_both_directions() {
        for (root, pa, pb) in [(1, 0.5, -0.5), (11, -0.5, 0.5)] {
            let a = track(&[0]);
            let b = track(&[root]);
            let keys = local_keys(&a, &b, (0., 8.), (0., 8.)).unwrap();
            let cam = if root == 1 { "3B" } else { "1B" };
            assert_eq!(keys.match_at(pa, pb, |_| None), (1., 0., true));
            assert_eq!(super::super::match_keys("8B", cam, pa, pb), Some((1., 0.)));
            assert_eq!(keys.match_at(pa, 0., |_| None), (1., pb, true));
            assert!(keys.permits(pa, pb));
            assert!(!keys.permits(pa, -pb));
        }
    }

    #[test]
    fn a_weak_section_cannot_retune_a_confident_match_into_a_clash() {
        let mut a = track(&[0, 0]);
        let mut b = track(&[0, 1]);
        // Two seconds of matching C major, then sparse observations a
        // semitone apart. The long second part dominates the collision mean.
        for (t, pc) in [(&mut a, 0), (&mut b, 1)] {
            t.sections[0].end_sec = 2.;
            t.sections[1].start_sec = 2.;
            t.tonal_frames[0].end_sec = 2.;
            t.tonal_frames[1].start_sec = 2.;
            t.tonal_frames[1].chroma = [0.; 12];
            t.tonal_frames[1].chroma[pc] = 1.;
        }
        let r = (0., 16.);
        let keys = local_keys(&a, &b, r, r).unwrap();
        assert!(!keys.match_at(0., 0., |_| None).2);
        assert!(keys.permits(0., 0.));
        assert!(!keys.permits(0., -1.));
        assert!(overlap_dissonance(&a, &b, r, r, 0., -1.).unwrap() < 0.13);
        let shift = measured_shift(&a, &b, r, r, 0., 0.).unwrap();
        assert_eq!(shift, -1.);
        let mut plan = mixless_protocol::MixPlan {
            summary: Some(mixless_protocol::MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: mixless_protocol::StrategyId::PhraseBlend,
                score: 1.,
                used_fallback: false,
                length_bars: 8,
            }),
            ..Default::default()
        };
        plan.lanes.pitch_b = mixless_protocol::Polyline::constant(shift);
        plan.clock.nodes = vec![(0., 0.), (8., 16.)];
        plan.outgoing_source = plan.clock.clone();
        plan.incoming_source = plan.clock.clone();
        assert!(!keys.permits_mix(&plan, &a, &b, shift));
        // B joins only after the conflicting section.
        plan.lanes.xfader.nodes = vec![(0., -1.), (1., -1.), (2., 1.)];
        assert!(keys.permits_mix(&plan, &a, &b, shift));
        assert!(!tonal_tail_supported(&a, &b, r, r, 0., -1.));
        plan.transition_mode = Some(mixless_protocol::TransitionMode::BeatBlend);
        let unity = || std::array::from_fn(|_| mixless_protocol::Polyline::constant(1.));
        plan.stem_mix = Some(mixless_protocol::StemMix {
            outgoing: unity(),
            incoming: unity(),
        });
        use super::super::Tuning;
        plan.incoming_offset_end.pitch_semitones = shift;
        let tuning = |plan: &mixless_protocol::MixPlan, b: &TrackAnalysis| {
            super::super::tuning(
                plan,
                &crate::PlanContext {
                    outgoing: &a,
                    incoming: b,
                    cues_out: &[],
                    cues_in: &[],
                    offset_a: Default::default(),
                    offset_b: Default::default(),
                },
            )
        };
        assert_eq!(tuning(&plan, &b), Tuning::Planned);
        // No pitched exchange, or unison during the only audible exchange.
        let audible = plan.lanes.xfader.clone();
        plan.lanes.xfader = mixless_protocol::Polyline::constant(-1.);
        assert_eq!(tuning(&plan, &b), Tuning::Either);
        plan.lanes.xfader = audible;
        b.tonal_frames[1].chroma = a.tonal_frames[1].chroma;
        assert_eq!(tuning(&plan, &b), Tuning::Original);
        b.tonal_frames[1].chroma.rotate_right(1);
        // A correction supported by the reliable section remains available.
        b.tonal_frames[0].chroma = chroma(1);
        let keys = local_keys(&a, &b, r, r).unwrap();
        plan.lanes.xfader = mixless_protocol::Polyline::constant(0.);
        assert!(keys.permits_mix(&plan, &a, &b, shift));
    }

    #[test]
    fn local_overlap_overrides_identical_global_tags_and_cannot_average_away_modulation() {
        let a = track(&[0, 0]);
        let b = track(&[0, 6]);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 8.), (0., 8.), 0., 0.),
            Some((1., 0., true))
        );
        let tail = overlap_key_match(&a, &b, (8., 16.), (8., 16.), 0., 0.).unwrap();
        assert!(tail.1 != 0. && tail.2);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.),
            Some((0., 0., true))
        );
    }
    #[test]
    fn unobserved_and_flat_parts_never_borrow_the_global_key_or_prepare_pitch() {
        let a = track(&[0, 0]);
        let mut b = track(&[2, 2]);
        b.tonal_frames[1].chroma = [1.; 12];
        let p = overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.).unwrap();
        assert_eq!(p.1, 0.);
        assert!(!p.2);
        b.tonal_frames.pop();
        let p = overlap_key_match(&a, &b, (8., 16.), (8., 16.), 0., 0.).unwrap();
        assert_eq!(p.1, 0.);
        assert!(!p.2);
    }

    #[test]
    fn a_short_conflicting_tail_cannot_hide_in_a_confident_average() {
        let a = track(&[0, 0]);
        let mut b = track(&[0, 6]);
        b.tonal_frames[0].end_sec = 14.4;
        b.tonal_frames[1].start_sec = 14.4;
        b.sections[0].end_sec = 14.4;
        b.sections[1].start_sec = 14.4;
        let average = tonal_profile(&b, 0., 16.);
        assert_eq!(average.candidates[0].camelot, "8B");
        assert!(average.harmonic_confidence > 0.55);
        assert_eq!(
            overlap_key_match(&a, &b, (0., 16.), (0., 16.), 0., 0.),
            Some((0., 0., true))
        );
    }
    #[test]
    fn matched_modulations_survive_time_gain_and_grid_transformations() {
        for speed in [0.8, 1., 1.2] {
            for gain in [0.01, 1., 100.] {
                for shift in [0., 31.] {
                    let mut a = track(&[0, 6]);
                    let mut b = track(&[0, 6]);
                    for t in [&mut a, &mut b] {
                        for f in &mut t.tonal_frames {
                            f.start_sec = f.start_sec / speed + shift;
                            f.end_sec = f.end_sec / speed + shift;
                            f.chroma = f.chroma.map(|v| v * gain);
                        }
                        for s in &mut t.sections {
                            s.start_sec = s.start_sec / speed + shift;
                            s.end_sec = s.end_sec / speed + shift;
                        }
                    }
                    b.tempo.global_bpm *= 0.5;
                    assert_eq!(
                        overlap_key_match(
                            &a,
                            &b,
                            (shift, shift + 16. / speed),
                            (shift, shift + 16. / speed),
                            0.35,
                            0.35
                        ),
                        Some((1., 0., true))
                    );
                }
            }
        }
    }
    #[test]
    fn sections_keep_distinct_keys_and_candidates_without_inventing_an_average_key() {
        let t = track(&[0, 6]);
        let windows = tonal_windows(&t, 0., 16.);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].profile.candidates[0].camelot, "8B");
        assert_eq!(windows[1].profile.candidates[0].camelot, "2B");
        let (_, cam, confidence) = mixless_protocol::local_tonality(&t, 0., 16.);
        assert!(["8B", "2B"].contains(&cam.as_deref().unwrap()));
        assert!(confidence <= 0.5);
        let exact = tonal_profile(&t, 8.1, 15.9);
        assert_eq!(exact.candidates[0].camelot, "2B");
        assert_eq!(exact.candidates.len(), 3);
    }

    #[test]
    fn measured_shift_rescues_severe_carried_pitch_clash_within_dissonant_ceiling() {
        // Energy-domain diatonic chroma (realistic sparse scale energy, where
        // compatible keys measure ~0.14 — between 0.13 and DISSONANT=0.15 — and
        // a carried-pitch tritone collision measures >0.25).
        let diatonic = [
            6.0, 0.45, 2.4, 0.45, 4.2, 3.1, 0.4, 5.1, 0.45, 2.6, 0.45, 1.9,
        ];
        let rot =
            |root: usize| -> [f32; 12] { std::array::from_fn(|i| diatonic[(i + 12 - root) % 12]) };
        let mut a = track(&[0, 0]);
        let mut b = track(&[7, 7]);
        for f in &mut a.tonal_frames {
            f.chroma = rot(0); // +1 carried => sounding C#/Db (root 1)
        }
        for f in &mut b.tonal_frames {
            f.chroma = rot(7); // native G (root 7, tritone against C#/Db)
        }
        let native_d = overlap_dissonance(&a, &b, (0., 16.), (0., 16.), 1., 0.).unwrap();
        assert!(
            native_d >= 0.20,
            "expected severe tritone clash, got {native_d}"
        );
        let shift = measured_shift(&a, &b, (0., 16.), (0., 16.), 1., 0.);
        assert!(
            shift.is_some(),
            "expected measured_shift to rescue clash (native={native_d})"
        );
        let target = shift.unwrap();
        let shifted_d = overlap_dissonance(&a, &b, (0., 16.), (0., 16.), 1., target).unwrap();
        assert!(
            shifted_d > DISSONANT - 0.02 && shifted_d <= DISSONANT && native_d - shifted_d >= 0.06,
            "expected rescue inside (0.13, 0.15], got shifted_d={shifted_d} from native_d={native_d}"
        );
    }
}
