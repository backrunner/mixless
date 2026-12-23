//! Deterministic pitch/time voice leading, not instrument or lead identification.
//! Simultaneous notes compete in one assignment, so a low ostinato cannot absorb
//! an upper line merely because its note happens to appear first in storage.
use super::{notes, pulse_with_hint};
use crate::{StemNote, TrackAnalysis};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct InstrumentVoice {
    pub notes: Vec<StemNote>,
    /// Duration/confidence-weighted pitch centre, in MIDI semitones.
    pub register: f32,
    /// Links with a competing assignment within one semitone's cost.
    pub ambiguous_links: usize,
    pub ambiguous_at_sec: Vec<f32>,
}

/// Group existing notes into monophonic trajectories. Register is relative
/// evidence, not a claim that the highest voice is always the melody.
pub fn instrument_voices(t: &TrackAnalysis) -> Vec<InstrumentVoice> {
    let Some(stems) = &t.stems else { return vec![] };
    if !stems.valid(t.duration_sec) {
        return vec![];
    }
    let notes = notes(t);
    voices_from_notes(t, &notes)
}

pub(super) fn voices_from_notes(t: &TrackAnalysis, notes: &[StemNote]) -> Vec<InstrumentVoice> {
    let mut voices: Vec<InstrumentVoice> = vec![];
    let mut start = 0;
    let mut beat_hint = 0usize;
    let mut group: Vec<&StemNote> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    let mut cost_flat: Vec<f32> = Vec::new();
    let mut scratch = AssignmentScratch::default();
    let mut assigned: Vec<usize> = Vec::new();
    while start < notes.len() {
        let at = notes[start].start_sec;
        let Some(pulse) = pulse_with_hint(t, at, &mut beat_hint) else {
            break;
        };
        // 1/16 pulse absorbs small transcription onset disagreement, but
        // does not combine a normal arpeggio into one chord attack.
        let end = start + notes[start..].partition_point(|n| n.start_sec <= at + pulse / 16.);
        group.clear();
        group.extend(notes[start..end].iter());
        group.sort_by(|a, b| {
            a.midi
                .cmp(&b.midi)
                .then(a.start_sec.total_cmp(&b.start_sec))
        });
        active.clear();
        active.extend(voices.iter().enumerate().filter_map(|(i, v)| {
            let last = v.notes.last()?;
            // Keep a voice across a short rest; a long disappearance starts
            // a new trajectory rather than borrowing an unrelated old pitch.
            (at - last.end_sec <= pulse * 8.).then_some(i)
        }));
        let n_rows = group.len();
        let n_cols = active.len() + n_rows;
        cost_flat.clear();
        cost_flat.reserve(n_rows * n_cols);
        for &note in &group {
            for &i in &active {
                cost_flat.push(link(&voices[i], note, pulse));
            }
            // Each new note may start a voice, including during held chords.
            cost_flat.extend(std::iter::repeat_n(1.5, n_rows));
        }
        assignment_flat(&cost_flat, n_rows, n_cols, &mut scratch, &mut assigned);
        for (i, (&column, &note)) in assigned.iter().zip(&group).enumerate() {
            let row = &cost_flat[i * n_cols..(i + 1) * n_cols];
            if column < active.len() && row[column] < 1.5 {
                let alternative = row
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != column)
                    .map(|(_, x)| *x)
                    .fold(f32::INFINITY, f32::min);
                let v = &mut voices[active[column]];
                if alternative - row[column] < 1. / 12. {
                    v.ambiguous_links += 1;
                    v.ambiguous_at_sec.push(note.start_sec);
                }
                v.notes.push(note.clone());
            } else {
                voices.push(InstrumentVoice {
                    notes: vec![note.clone()],
                    register: 0.,
                    ambiguous_links: 0,
                    ambiguous_at_sec: vec![],
                });
            }
        }
        start = end;
    }
    for v in &mut voices {
        let (sum, weight) = v.notes.iter().fold((0., 0.), |(sum, weight), n| {
            let w = (n.end_sec - n.start_sec) * n.confidence;
            (sum + n.midi as f32 * w, weight + w)
        });
        v.register = sum / weight.max(1e-6);
    }
    voices
}

fn link(v: &InstrumentVoice, n: &StemNote, pulse: f32) -> f32 {
    let last = v.notes.last().unwrap();
    let overlap = last.end_sec - n.start_sec;
    // Short release tails may overlap. Held notes remain an independent voice.
    if overlap > pulse / 4. || n.start_sec <= last.start_sec + pulse / 16. {
        return 1e6;
    }
    let interval = n.midi as f32 - last.midi as f32;
    let trend = v.notes.iter().rev().nth(1).map_or(0., |previous| {
        let delta = last.midi as f32 - previous.midi as f32;
        // A stable moving line can cross another voice; pitch ordering is not
        // hard coded. Limit extrapolation to an octave, and keep proximity first.
        (interval - delta.clamp(-12., 12.)).abs() / 24.
    });
    interval.abs() / 12. + (n.start_sec - last.end_sec).max(0.) / (8. * pulse) + trend
}

#[derive(Default)]
struct AssignmentScratch {
    u: Vec<f32>,
    v: Vec<f32>,
    p: Vec<usize>,
    way: Vec<usize>,
    minimum: Vec<f32>,
    used: Vec<bool>,
}

/// Minimum-cost rectangular assignment (rows <= columns). One predecessor per
/// note and one successor per voice; deterministic equal-cost ties use columns.
fn assignment_flat(
    cost: &[f32],
    n: usize,
    m: usize,
    s: &mut AssignmentScratch,
    result: &mut Vec<usize>,
) {
    s.u.clear();
    s.u.resize(n + 1, 0.);
    s.v.clear();
    s.v.resize(m + 1, 0.);
    s.p.clear();
    s.p.resize(m + 1, 0);
    s.way.clear();
    s.way.resize(m + 1, 0);
    for i in 1..=n {
        s.p[0] = i;
        let mut j = 0;
        s.minimum.clear();
        s.minimum.resize(m + 1, f32::INFINITY);
        s.used.clear();
        s.used.resize(m + 1, false);
        loop {
            s.used[j] = true;
            let (mut delta, mut next) = (f32::INFINITY, 0);
            let row_offset = (s.p[j] - 1) * m;
            let u_pj = s.u[s.p[j]];
            for k in 1..=m {
                if s.used[k] {
                    continue;
                }
                let reduced = cost[row_offset + (k - 1)] - u_pj - s.v[k];
                if reduced < s.minimum[k] {
                    s.minimum[k] = reduced;
                    s.way[k] = j;
                }
                if s.minimum[k] < delta {
                    delta = s.minimum[k];
                    next = k;
                }
            }
            for k in 0..=m {
                if s.used[k] {
                    s.u[s.p[k]] += delta;
                    s.v[k] -= delta;
                } else {
                    s.minimum[k] -= delta;
                }
            }
            j = next;
            if s.p[j] == 0 {
                break;
            }
        }
        loop {
            let previous = s.way[j];
            s.p[j] = s.p[previous];
            j = previous;
            if j == 0 {
                break;
            }
        }
    }
    result.clear();
    result.resize(n, 0);
    for j in 1..=m {
        if s.p[j] != 0 {
            result[s.p[j] - 1] = j - 1;
        }
    }
}

#[cfg(test)]
fn assignment(cost: &[Vec<f32>]) -> Vec<usize> {
    let n = cost.len();
    let m = cost[0].len();
    let flat: Vec<f32> = cost.iter().flat_map(|r| r.iter().copied()).collect();
    let mut scratch = AssignmentScratch::default();
    let mut out = Vec::new();
    assignment_flat(&flat, n, m, &mut scratch, &mut out);
    out
}

#[cfg(test)]
mod tests;
