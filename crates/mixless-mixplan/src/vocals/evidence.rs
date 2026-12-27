//! Distinguish an exposed vocal from an uncertain separator/note estimate.
use mixless_protocol::{StemFrame, StemKind, StemNote, TrackAnalysis, VocalPattern};
use std::{cell::Cell, sync::OnceLock};
mod cache;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Continuation {
    Released,
    Uncertain,
    Continuing,
}

impl Continuation {
    pub(crate) fn cost(self) -> f32 {
        match self {
            Self::Released => 0.,
            Self::Uncertain => 0.05,
            Self::Continuing => 1.,
        }
    }
}

fn pulse(t: &TrackAnalysis, sec: f32) -> f32 {
    let grid = crate::grid::Grid(t);
    normalized_pulse(grid.bpm(grid.beat(sec)))
}

pub(crate) fn normalized_pulse(mut bpm: f32) -> f32 {
    if !bpm.is_finite() || bpm <= 0. {
        return 0.5;
    }
    while bpm > 160. {
        bpm *= 0.5;
    }
    while bpm < 80. {
        bpm *= 2.;
    }
    60. / bpm
}

fn present(f: &StemFrame) -> bool {
    f.rms[0].powi(2) > (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001
}

/// A note estimate needs an audible body. A quiet tail retains the evidence
/// from the SAME note's earlier body; a new faint estimate does not inherit
/// certainty from an unrelated loud syllable nearby. Absolute recording gain
/// cannot change this comparison.
pub(crate) fn note_supported(t: &TrackAnalysis, note: &StemNote) -> bool {
    let Some(stems) = &t.stems else { return false };
    let lo = stems
        .frames
        .partition_point(|f| f.end_sec <= note.start_sec);
    let hi = stems.frames.partition_point(|f| f.start_sec < note.end_sec);
    let frames = &stems.frames[lo..hi.max(lo)];
    if frames.iter().any(|f| present(f) && f.vocal_activity >= 0.2) {
        return true;
    }
    // Activity can miss a sustained vowel. Compare its own peak with the
    // surrounding vocal body over one perceptual bar on either side. A note
    // wholly >9 dB below that body is ambiguous, not proof of a sung sentence.
    // This grades note-only evidence; active frames still support their own note.
    let margin = 4. * pulse(t, (note.start_sec + note.end_sec) * 0.5);
    let first = stems
        .frames
        .partition_point(|f| f.end_sec <= note.start_sec - margin);
    let last = stems
        .frames
        .partition_point(|f| f.start_sec < note.end_sec + margin);
    let peak = frames
        .iter()
        .filter(|f| present(f))
        .map(|f| f.rms[0].powi(2))
        .fold(0., f32::max);
    let surrounding = stems.frames[first..last.max(first)]
        .iter()
        .map(|f| f.rms[0].powi(2))
        .fold(0., f32::max);
    peak > 0. && peak >= surrounding * 0.125
}

struct VocalNote {
    start_sec: f32,
    end_sec: f32,
    confidence: f32,
    supported: bool,
}

struct ActiveFrame {
    start_sec: f32,
    end_sec: f32,
    active: bool,
    rms0_sq: f32,
}

/// Immutable per-track vocal evidence index built lazily on `TrackPower`.
/// Provides lock-free O(log N) exact `continuation` and `held_note` queries.
pub(crate) struct VocalIndex {
    monotonic_ends: bool,
    monotonic_notes: bool,
    notes_valid_spans: bool,
    notes: Vec<VocalNote>,
    prefix_max_end: Vec<f32>,
    prefix_max_supported_end: Vec<f32>,
    active_frames: Vec<ActiveFrame>,
    rms0_sq: Vec<f32>,
    // `next_active_idx[i]` is the first `j >= i` with `vocal_activity >= 0.2 && !negligible`.
    next_active_idx: Vec<u32>,
    // `next_non_neg_idx[i]` is the first `j >= i` with `!negligible`.
    next_non_neg_idx: Vec<u32>,
    // `gap_prefix[i]` counts adjacent pairs `j < i` with `!(frames[j].end_sec >= frames[j + 1].start_sec)`.
    gap_prefix: Vec<u32>,
    replies: cache::Replies,
    patterns: OnceLock<Box<[OnceLock<Option<VocalPattern>>]>>,
}

impl VocalIndex {
    pub(crate) fn new(t: &TrackAnalysis) -> Self {
        let Some(stems) = &t.stems else {
            return Self {
                monotonic_ends: true,
                monotonic_notes: true,
                notes_valid_spans: true,
                notes: Vec::new(),
                prefix_max_end: Vec::new(),
                prefix_max_supported_end: Vec::new(),
                active_frames: Vec::new(),
                rms0_sq: Vec::new(),
                next_active_idx: vec![0],
                next_non_neg_idx: vec![0],
                gap_prefix: vec![0],
                replies: cache::Replies::default(),
                patterns: OnceLock::new(),
            };
        };
        let monotonic_notes = stems.notes.windows(2).all(|w| {
            w[0].start_sec.is_finite()
                && w[1].start_sec.is_finite()
                && w[0].start_sec <= w[1].start_sec
        });
        let mut notes = Vec::new();
        let mut notes_valid_spans = true;
        for n in &stems.notes {
            if n.stem == StemKind::Vocals && n.confidence >= 0.45 {
                if !n.start_sec.is_finite() || !n.end_sec.is_finite() || n.start_sec > n.end_sec {
                    notes_valid_spans = false;
                }
                notes.push(VocalNote {
                    start_sec: n.start_sec,
                    end_sec: n.end_sec,
                    confidence: n.confidence,
                    supported: note_supported(t, n),
                });
            }
        }
        let mut prefix_max_end = Vec::with_capacity(notes.len());
        let mut prefix_max_supported_end = Vec::with_capacity(notes.len());
        let mut max_end = f32::NEG_INFINITY;
        let mut max_sup_end = f32::NEG_INFINITY;
        for n in &notes {
            max_end = max_end.max(n.end_sec);
            if n.supported {
                max_sup_end = max_sup_end.max(n.end_sec);
            }
            prefix_max_end.push(max_end);
            prefix_max_supported_end.push(max_sup_end);
        }
        let mut monotonic_ends = true;
        let mut prev_start = f32::NEG_INFINITY;
        let mut prev_end = f32::NEG_INFINITY;
        let mut rms0_sq = Vec::with_capacity(stems.frames.len());
        let mut active_frames = Vec::new();
        for f in &stems.frames {
            if !f.start_sec.is_finite()
                || !f.end_sec.is_finite()
                || f.start_sec < prev_start
                || f.end_sec < prev_end
            {
                monotonic_ends = false;
            }
            prev_start = f.start_sec;
            prev_end = f.end_sec;
            let r0 = f.rms[0].powi(2);
            rms0_sq.push(r0);
            if !present(f) {
                continue;
            }
            let active = f.vocal_activity >= 0.2;
            let keep = active
                || (monotonic_notes && {
                    let at = (f.start_sec + f.end_sec) * 0.5;
                    let hi = notes.partition_point(|n| n.start_sec < at - 0.04);
                    hi > 0 && prefix_max_end[hi - 1] > at + 0.04
                });
            if keep {
                active_frames.push(ActiveFrame {
                    start_sec: f.start_sec,
                    end_sec: f.end_sec,
                    active,
                    rms0_sq: r0,
                });
            }
        }
        let frame_count = stems.frames.len();
        let mut next_active_idx = vec![frame_count as u32; frame_count + 1];
        let mut next_non_neg_idx = vec![frame_count as u32; frame_count + 1];
        let mut cur_active = frame_count as u32;
        let mut cur_non_neg = frame_count as u32;
        for i in (0..frame_count).rev() {
            let f = &stems.frames[i];
            let neg = f.rms[0].powi(2) <= (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001;
            if !neg {
                cur_non_neg = i as u32;
                if f.vocal_activity >= 0.2 {
                    cur_active = i as u32;
                }
            }
            next_active_idx[i] = cur_active;
            next_non_neg_idx[i] = cur_non_neg;
        }
        let mut gap_prefix = Vec::with_capacity(frame_count + 1);
        gap_prefix.push(0u32);
        let mut gaps = 0u32;
        for i in 0..frame_count {
            if i + 1 < frame_count && !(stems.frames[i].end_sec >= stems.frames[i + 1].start_sec) {
                gaps += 1;
            }
            gap_prefix.push(gaps);
        }
        Self {
            monotonic_ends,
            monotonic_notes,
            notes_valid_spans,
            notes,
            prefix_max_end,
            prefix_max_supported_end,
            active_frames,
            rms0_sq,
            next_active_idx,
            next_non_neg_idx,
            gap_prefix,
            replies: cache::Replies::default(),
            patterns: OnceLock::new(),
        }
    }

    #[inline]
    pub(crate) fn notes_len(&self) -> usize {
        self.notes.len()
    }

    #[inline]
    pub(crate) fn monotonic_ends(&self) -> bool {
        self.monotonic_ends
    }

    #[inline]
    pub(crate) fn has_any_pattern_near(&self, lo: f32, hi: f32) -> bool {
        if self.notes.len() < 6 {
            return false;
        }
        if !self.monotonic_notes || !lo.is_finite() || !hi.is_finite() {
            return true;
        }
        let max_start = hi + 6.01;
        let min_end = lo - 6.01;
        let upper = self.notes.partition_point(|n| n.start_sec < max_start);
        if upper < 6 || self.prefix_max_end[upper - 1] <= min_end {
            return false;
        }
        let mut count = 0usize;
        for k in (0..upper).rev() {
            if self.prefix_max_end[k] <= min_end {
                break;
            }
            if self.notes[k].end_sec > min_end {
                count += 1;
                if count >= 6 {
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    pub(crate) fn is_active(&self, idx: usize) -> bool {
        self.next_active_idx[idx] == idx as u32
    }

    #[inline]
    pub(crate) fn any_active_in(&self, first: usize, last: usize) -> bool {
        self.next_active_idx[first] < last as u32
    }

    #[inline]
    pub(crate) fn all_negligible_in(&self, first: usize, last: usize) -> bool {
        self.next_non_neg_idx[first] >= last as u32
    }

    #[inline]
    pub(crate) fn contiguous_in(&self, first: usize, last: usize) -> bool {
        last <= first + 1 || self.gap_prefix[last - 1] == self.gap_prefix[first]
    }

    #[inline]
    pub(crate) fn has_supported_note(&self, start: f32, end: f32) -> Option<bool> {
        if !self.monotonic_notes {
            return None;
        }
        let hi = self.notes.partition_point(|n| n.start_sec < end);
        Some(hi > 0 && self.prefix_max_supported_end[hi - 1] > start)
    }

    /// True iff any vocal note (`confidence >= 0.45`) satisfies `lo < end_sec < hi`.
    #[inline]
    pub(crate) fn has_note_ending_in(&self, lo: f32, hi: f32) -> Option<bool> {
        if !self.monotonic_notes || !self.notes_valid_spans || !lo.is_finite() || !hi.is_finite() {
            return None;
        }
        let upper = self.notes.partition_point(|n| n.start_sec < hi);
        if upper == 0 || self.prefix_max_end[upper - 1] <= lo {
            return Some(false);
        }
        for k in (0..upper).rev() {
            if self.prefix_max_end[k] <= lo {
                break;
            }
            let e = self.notes[k].end_sec;
            if e > lo && e < hi {
                return Some(true);
            }
        }
        Some(false)
    }

    /// True iff any vocal note (`confidence >= 0.45`) has `start_sec < max_start && end_sec > min_end`.
    #[inline]
    pub(crate) fn has_note_spanning(&self, max_start: f32, min_end: f32) -> Option<bool> {
        if !self.monotonic_notes || !max_start.is_finite() || !min_end.is_finite() {
            return None;
        }
        let upper = self.notes.partition_point(|n| n.start_sec < max_start);
        Some(upper > 0 && self.prefix_max_end[upper - 1] > min_end)
    }

    /// True iff any vocal note (`confidence >= min_conf`) has `(start_sec - sec).abs() < tol`.
    #[inline]
    pub(crate) fn has_note_starting_near(&self, sec: f32, tol: f32, min_conf: f32) -> Option<bool> {
        if !self.monotonic_notes || !sec.is_finite() {
            return None;
        }
        let lo = self.notes.partition_point(|n| n.start_sec <= sec - tol);
        for n in &self.notes[lo..] {
            if n.start_sec >= sec + tol {
                break;
            }
            if (n.start_sec - sec).abs() < tol && n.confidence >= min_conf {
                return Some(true);
            }
        }
        Some(false)
    }

    #[inline]
    pub(crate) fn continues_cached(&self, t: &TrackAnalysis, sec: f32) -> bool {
        if t.stems.is_none() || sec <= 0.001 || sec >= t.duration_sec - 0.001 {
            return false;
        }
        let cont = if cfg!(feature = "trace") {
            self.continuation(t, sec)
        } else {
            self.replies.get(sec, || self.continuation(t, sec))
        }
        .unwrap_or_else(|| measure_continuation(t, sec));
        cont == Continuation::Continuing
    }

    pub(crate) fn pattern_at(
        &self,
        t: &TrackAnalysis,
        frame_idx: usize,
        mid_sec: f32,
    ) -> Option<VocalPattern> {
        if self.notes.len() < 6 {
            return None;
        }
        // `vocal_pattern` normalizes pulse to <= 0.75 s and uses span <= 16 * pulse
        // (half-span <= 6.0 s), requiring >= 6 vocal notes in `[start, end]`.
        if self.monotonic_notes && mid_sec.is_finite() {
            let max_start = mid_sec + 6.01;
            let min_end = mid_sec - 6.01;
            let hi = self.notes.partition_point(|n| n.start_sec < max_start);
            if hi < 6 || self.prefix_max_end[hi - 1] <= min_end {
                return None;
            }
            let mut count = 0usize;
            for k in (0..hi).rev() {
                if self.prefix_max_end[k] <= min_end {
                    break;
                }
                if self.notes[k].end_sec > min_end {
                    count += 1;
                    if count >= 6 {
                        break;
                    }
                }
            }
            if count < 6 {
                return None;
            }
        }
        let table = self.patterns.get_or_init(|| {
            let len = t.stems.as_ref().map_or(0, |s| s.frames.len());
            (0..len).map(|_| OnceLock::new()).collect()
        });
        if let Some(slot) = table.get(frame_idx) {
            *slot.get_or_init(|| mixless_protocol::vocal_pattern(t, mid_sec))
        } else {
            mixless_protocol::vocal_pattern(t, mid_sec)
        }
    }

    pub(crate) fn held_note(&self, sec: f32) -> Option<bool> {
        if !self.monotonic_notes {
            return None;
        }
        let hi = self.notes.partition_point(|n| n.start_sec < sec - 0.04);
        Some(hi > 0 && self.prefix_max_supported_end[hi - 1] > sec + 0.04)
    }

    fn continuation(&self, t: &TrackAnalysis, sec: f32) -> Option<Continuation> {
        let Some(stems) = &t.stems else {
            return Some(Continuation::Released);
        };
        if sec <= 0.001 || sec >= t.duration_sec - 0.001 {
            return Some(Continuation::Released);
        }
        if !self.monotonic_ends || !self.monotonic_notes {
            return None;
        }
        let gap = 2. * pulse(t, sec);
        let first = self
            .active_frames
            .partition_point(|f| f.end_sec <= sec - gap);
        let last = self
            .active_frames
            .partition_point(|f| f.start_sec < sec + gap);
        let slice = &self.active_frames[first..last.max(first)];
        if slice.is_empty() {
            return Some(Continuation::Released);
        }
        let b_idx = slice.partition_point(|f| f.start_sec < sec - 0.05);
        if b_idx == 0 {
            return Some(Continuation::Released);
        }
        let a_idx = slice.partition_point(|f| f.end_sec <= sec + 0.05);
        if a_idx >= slice.len() {
            return Some(Continuation::Released);
        }
        if slice[a_idx].start_sec - slice[b_idx - 1].end_sec >= gap {
            return Some(Continuation::Released);
        }
        if super::pattern::boundary(t, sec) {
            return Some(Continuation::Released);
        }
        let active_here = stems
            .frame_at(sec)
            .is_some_and(|f| present(f) && f.vocal_activity >= 0.2);
        // The closest frames already passed the gap and pattern checks.
        // When all three observations are active they establish both sides
        // at full strength, independent of any other notes in the window.
        if active_here && slice[b_idx - 1].active && slice[a_idx].active {
            return Some(Continuation::Continuing);
        }
        let body = if active_here {
            0.
        } else {
            let margin = 2. * gap;
            let lo = stems.frames.partition_point(|f| f.end_sec <= sec - margin);
            let hi = stems.frames.partition_point(|f| f.start_sec < sec + margin);
            self.rms0_sq[lo..hi.max(lo)]
                .iter()
                .copied()
                .fold(0f32, f32::max)
        };
        let body_floor = body * 0.125;
        let mut before = [None; 2];
        let mut after = [None; 2];
        let sec_lo = sec - gap;
        let sec_hi = sec + gap;
        for f in slice {
            let strength = if f.active && (active_here || f.rms0_sq >= body_floor) {
                2
            } else {
                let at = (f.start_sec + f.end_sec) * 0.5;
                let max_start = if f.active {
                    (at - 0.04).min(sec - 0.04).min(sec_hi)
                } else {
                    (at - 0.04).min(sec_hi)
                };
                let min_end = if f.active {
                    (at + 0.04).max(sec + 0.04).max(sec_lo)
                } else {
                    (at + 0.04).max(sec_lo)
                };
                let hi = self.notes.partition_point(|n| n.start_sec < max_start);
                // Every note in the prefix starts before max_start. The
                // maximum end therefore proves existence even for overlapping
                // notes whose end times are out of order.
                if hi > 0 && self.prefix_max_supported_end[hi - 1] > min_end {
                    2
                } else {
                    usize::from(f.active || (hi > 0 && self.prefix_max_end[hi - 1] > min_end))
                }
            };
            for threshold in 1..=strength {
                if f.start_sec < sec - 0.05 {
                    before[threshold - 1] = Some(f.end_sec);
                }
                if f.end_sec > sec + 0.05 && after[threshold - 1].is_none() {
                    after[threshold - 1] = Some(f.start_sec);
                }
            }
        }
        let joined = |i: usize| before[i].zip(after[i]).is_some_and(|(a, b)| b - a < gap);
        Some(if joined(1) {
            Continuation::Continuing
        } else if joined(0) {
            Continuation::Uncertain
        } else {
            Continuation::Released
        })
    }
}

pub(crate) fn held_note(t: &TrackAnalysis, sec: f32) -> bool {
    if let Some(hit) = crate::level::evidence::with_vocal_index(t, |idx| idx.held_note(sec)) {
        return hit;
    }
    t.stems.as_ref().is_some_and(|stems| {
        stems.notes[..stems.notes.partition_point(|n| n.start_sec < sec - 0.04)]
            .iter()
            .any(|n| {
                n.stem == StemKind::Vocals
                    && n.end_sec > sec + 0.04
                    && n.confidence >= 0.45
                    && note_supported(t, n)
            })
    })
}

/// Two nearby vocal observations suggest continuity, but faint remote events
/// do not prove that the same line spans their rest. Keep uncertain association
/// in ranking; active frames and supported held notes retain their protection.
pub(crate) fn continuation(t: &TrackAnalysis, sec: f32) -> Continuation {
    if t.stems.is_none() || sec <= 0.001 || sec >= t.duration_sec - 0.001 {
        return Continuation::Released;
    }
    crate::level::evidence::with_vocal_index(t, |idx| {
        if cfg!(feature = "trace") {
            idx.continuation(t, sec)
        } else {
            idx.replies.get(sec, || idx.continuation(t, sec))
        }
    })
    .unwrap_or_else(|| measure_continuation(t, sec))
}

fn measure_continuation(t: &TrackAnalysis, sec: f32) -> Continuation {
    let Some(stems) = &t.stems else {
        return Continuation::Released;
    };
    if sec <= 0.001 || sec >= t.duration_sec - 0.001 {
        return Continuation::Released;
    }
    // Repetition connects rhythmic samples, not words in a sentence. Keep
    // each slice intact, but do not bridge its rest to the next repetition.
    if super::pattern::boundary(t, sec) {
        return Continuation::Released;
    }
    let gap = 2. * pulse(t, sec);
    let first = stems.frames.partition_point(|f| f.end_sec <= sec - gap);
    let last = stems.frames.partition_point(|f| f.start_sec < sec + gap);
    let frames = &stems.frames[first..last];
    let notes: Vec<_> = stems.notes[..stems.notes.partition_point(|n| n.start_sec < sec + gap)]
        .iter()
        .filter(|n| n.stem == StemKind::Vocals && n.confidence >= 0.45 && n.end_sec > sec - gap)
        .map(|n| (n, Cell::new(None)))
        .collect();
    // Activity is an energy estimate, not a lyric classifier. Remote, faint
    // observations cannot by themselves join two sides of a quiet interval.
    // Use the same local 9 dB body floor as note-only evidence, but never
    // downgrade activity at the boundary itself or a supported held note.
    let margin = 4. * pulse(t, sec);
    let lo = stems.frames.partition_point(|f| f.end_sec <= sec - margin);
    let hi = stems.frames.partition_point(|f| f.start_sec < sec + margin);
    let body = stems.frames[lo..hi.max(lo)]
        .iter()
        .map(|f| f.rms[0].powi(2))
        .fold(0., f32::max);
    let active_here = stems
        .frame_at(sec)
        .is_some_and(|f| present(f) && f.vocal_activity >= 0.2);
    let evidence = |f: &StemFrame| {
        if !present(f) {
            return 0;
        }
        let active = f.vocal_activity >= 0.2;
        if active && (active_here || f.rms[0].powi(2) >= body * 0.125) {
            return 2;
        }
        let at = (f.start_sec + f.end_sec) * 0.5;
        notes
            .iter()
            .filter(|(n, _)| n.start_sec < at - 0.04 && n.end_sec > at + 0.04)
            // A quiet event's own note cannot prove association with another
            // event across this rest. A note actually spanning the boundary
            // retains its supported body, including an audible held tail.
            .filter(|(n, _)| !active || (n.start_sec < sec - 0.04 && n.end_sec > sec + 0.04))
            .map(|(n, cached)| {
                let supported = cached.get().unwrap_or_else(|| {
                    let supported = note_supported(t, n);
                    cached.set(Some(supported));
                    supported
                });
                if supported {
                    2
                } else {
                    1
                }
            })
            .max()
            .unwrap_or(usize::from(active))
    };
    let mut before = [None; 2];
    let mut after = [None; 2];
    for frame in frames {
        let strength = evidence(frame);
        for threshold in 1..=strength {
            if frame.start_sec < sec - 0.05 {
                before[threshold - 1] = Some(frame.end_sec);
            }
            if frame.end_sec > sec + 0.05 && after[threshold - 1].is_none() {
                after[threshold - 1] = Some(frame.start_sec);
            }
        }
    }
    let joined = |i: usize| before[i].zip(after[i]).is_some_and(|(a, b)| b - a < gap);
    if joined(1) {
        Continuation::Continuing
    } else if joined(0) {
        Continuation::Uncertain
    } else {
        Continuation::Released
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet_observations(ratio: f32) -> TrackAnalysis {
        let mut t = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.3,
        ));
        for f in &mut t.stems.as_mut().unwrap().frames {
            let body = (3.0..3.5).contains(&f.start_sec);
            let quiet = (4.1..4.4).contains(&f.start_sec) || (5.0..5.3).contains(&f.start_sec);
            f.vocal_activity = if body || quiet { 0.8 } else { 0. };
            f.rms = [
                if body {
                    0.1
                } else if quiet {
                    0.1 * ratio.sqrt()
                } else {
                    0.
                },
                0.1,
                0.2,
            ];
        }
        t.stems.as_mut().unwrap().notes = [(4.1, 4.4), (5.0, 5.3)]
            .into_iter()
            .map(|(start_sec, end_sec)| StemNote {
                stem: StemKind::Vocals,
                start_sec,
                end_sec,
                midi: 60,
                confidence: 0.9,
            })
            .collect();
        t
    }

    #[test]
    fn indexed_continuation_matches_scan_with_nested_notes_and_quiet_gaps() {
        for ratio in [0.04, 0.15, 1.] {
            let mut t = quiet_observations(ratio);
            let notes = &mut t.stems.as_mut().unwrap().notes;
            for (start_sec, end_sec) in [(3.25, 5.4), (4.2, 4.3), (4.25, 4.4)] {
                notes.push(StemNote {
                    stem: StemKind::Vocals,
                    start_sec,
                    end_sec,
                    midi: 66,
                    confidence: 0.9,
                });
            }
            notes.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
            let index = VocalIndex::new(&t);
            for i in 0..=350 {
                let sec = i as f32 * 0.02;
                assert_eq!(
                    index.continuation(&t, sec),
                    Some(measure_continuation(&t, sec)),
                    "{sec}"
                );
                assert_eq!(index.held_note(sec), Some(held_note(&t, sec)), "{sec}");
            }
        }
    }

    #[test]
    fn faint_remote_activity_is_uncertain_association_not_permission_to_cut_a_voice() {
        for bpm in [60., 120., 240.] {
            for speed in [0.8, 1., 1.2] {
                for gain in [0.01, 1., 4.] {
                    for shift in [0., 12.] {
                        let mut t = quiet_observations(0.04);
                        t.tempo.global_bpm = bpm / speed;
                        t.tempo.beats.clear();
                        t.tempo.segments.clear();
                        t.duration_sec = t.duration_sec * speed + shift;
                        for f in &mut t.stems.as_mut().unwrap().frames {
                            f.start_sec = f.start_sec * speed + shift;
                            f.end_sec = f.end_sec * speed + shift;
                            for rms in &mut f.rms {
                                *rms *= gain;
                            }
                        }
                        for note in &mut t.stems.as_mut().unwrap().notes {
                            note.start_sec = note.start_sec * speed + shift;
                            note.end_sec = note.end_sec * speed + shift;
                        }
                        let at = |sec: f32| sec * speed + shift;
                        assert_eq!(continuation(&t, at(4.7)), Continuation::Uncertain);
                        assert_eq!(continuation(&t, at(4.25)), Continuation::Continuing);
                        assert!(!super::super::safe_entry(&t, at(4.25)));
                        assert!(!crate::continuity::voice_cut_safe(&t, at(4.25)));
                        // A held note with an audible earlier body protects its
                        // entire tail, even through low activity and power.
                        t.stems.as_mut().unwrap().notes.push(StemNote {
                            stem: StemKind::Vocals,
                            start_sec: at(3.2),
                            end_sec: at(5.3),
                            midi: 60,
                            confidence: 0.9,
                        });
                        t.stems
                            .as_mut()
                            .unwrap()
                            .notes
                            .sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
                        assert_eq!(continuation(&t, at(4.7)), Continuation::Continuing);
                        assert!(held_note(&t, at(4.7)));
                    }
                }
            }
        }
    }

    #[test]
    fn a_consistently_quiet_phrase_keeps_its_interword_rest_protected() {
        let mut t = quiet_observations(0.04);
        for f in &mut t.stems.as_mut().unwrap().frames {
            if f.start_sec < 4. {
                f.vocal_activity = 0.;
                f.rms[0] = 0.;
            }
        }
        assert_eq!(continuation(&t, 4.7), Continuation::Continuing);
        assert!(!super::super::safe_entry(&t, 4.7));
    }

    #[test]
    fn association_strength_changes_monotonically_at_the_existing_body_floor() {
        for ratio in [0.05, 0.10, 0.12, 0.13, 0.15, 0.25] {
            let t = quiet_observations(ratio);
            assert_eq!(
                continuation(&t, 4.7),
                if ratio >= 0.125 {
                    Continuation::Continuing
                } else {
                    Continuation::Uncertain
                }
            );
            assert_eq!(continuation(&t, 4.25), Continuation::Continuing);
        }
    }

    #[test]
    fn isolated_quiet_estimates_are_uncertain_but_an_exposed_notes_tail_is_protected() {
        for bpm in [60., 120., 240.] {
            for gain in [0.01, 1., 4.] {
                for shift in [0., 12.] {
                    let mut t = crate::stem_regressions::with_stems(crate::tests::track(
                        1,
                        bpm,
                        "8A",
                        mixless_protocol::SectionLabel::Outro,
                        64,
                        0.8,
                        0.3,
                    ));
                    for f in &mut t.stems.as_mut().unwrap().frames {
                        let at = f.start_sec - shift;
                        let body = (2. ..3.).contains(&at);
                        let estimate = (3.8..4.6).contains(&at);
                        f.vocal_activity = if body { 0.9 } else { 0. };
                        f.rms = [
                            if body {
                                0.1
                            } else if estimate {
                                0.003
                            } else {
                                0.
                            },
                            0.1,
                            0.2,
                        ];
                        for v in &mut f.rms {
                            *v *= gain;
                        }
                    }
                    let note = StemNote {
                        stem: StemKind::Vocals,
                        start_sec: shift + 3.8,
                        end_sec: shift + 4.6,
                        midi: 60,
                        confidence: 0.9,
                    };
                    t.stems.as_mut().unwrap().notes = vec![note.clone()];
                    assert!(!note_supported(&t, &note));
                    assert_eq!(continuation(&t, shift + 3.6), Continuation::Uncertain);
                    assert!(!super::super::continues(&t, shift + 3.6));
                    assert!(!held_note(&t, shift + 4.2));
                    // A lingering note with a real body keeps its protection,
                    // even though the tail has the same low level as above.
                    t.stems.as_mut().unwrap().notes[0].start_sec = shift + 2.3;
                    assert_eq!(continuation(&t, shift + 3.6), Continuation::Continuing);
                    assert!(held_note(&t, shift + 4.2));
                    // A detector can miss an entire sustained foreground;
                    // strong note-local power is independent corroboration.
                    for f in &mut t.stems.as_mut().unwrap().frames {
                        f.vocal_activity = 0.;
                        if (shift + 2.3..shift + 4.6).contains(&f.start_sec) {
                            f.rms[0] = 0.1 * gain;
                        }
                    }
                    assert_eq!(continuation(&t, shift + 3.6), Continuation::Continuing);
                    assert!(held_note(&t, shift + 4.2));
                }
            }
        }
    }

    #[test]
    fn note_support_is_monotonic_near_the_relative_body_floor() {
        let mut t = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.3,
        ));
        let note = StemNote {
            stem: StemKind::Vocals,
            start_sec: 4.,
            end_sec: 4.8,
            midi: 60,
            confidence: 0.9,
        };
        for ratio in [0.05, 0.10, 0.12, 0.13, 0.15, 0.25] {
            for f in &mut t.stems.as_mut().unwrap().frames {
                f.vocal_activity = 0.;
                f.rms[0] = if (4. ..4.8).contains(&f.start_sec) {
                    0.1 * f32::sqrt(ratio)
                } else {
                    0.1
                };
            }
            assert_eq!(note_supported(&t, &note), ratio >= 0.125);
        }
    }
}
