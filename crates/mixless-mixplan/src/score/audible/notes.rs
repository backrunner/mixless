//! Cross-check a marginal key correction against an exposed vocal and
//! the other deck's backing. Never infer which legacy bass notes are muted.
use super::{collision, samples, Levels};
use crate::score::tonal::{DISSONANT, MIN_GAIN};
use mixless_protocol::{MixPlan, StemKind, StemNote, TrackAnalysis};

/// Notes are sorted by start, not by end. Advance only past an expired
/// prefix so an overlapping sustained note stays in the histogram.
fn active(notes: &mut &[StemNote], sec: f32, levels: &Levels) -> [f32; 12] {
    while notes.first().is_some_and(|n| n.end_sec <= sec) {
        *notes = &notes[1..];
    }
    let mut bins = [0.; 12];
    for n in notes.iter().take_while(|n| n.start_sec <= sec) {
        if n.end_sec <= sec || n.confidence < 0.45 {
            continue;
        }
        let amp = match n.stem {
            StemKind::Vocals => levels.voice,
            StemKind::Instruments => levels.instruments,
            StemKind::Keys => levels.keys,
            StemKind::Bass => levels.bass,
            StemKind::Drums | StemKind::Sfx => continue,
        };
        bins[n.midi as usize % 12] += n.confidence * amp;
    }
    bins
}

pub(super) fn prefers_original(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    original: f32,
) -> bool {
    let (Some(sa), Some(sb)) = (&a.stems, &b.stems) else {
        return false;
    };
    let (mut na, mut nb) = (sa.notes.as_slice(), sb.notes.as_slice());
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    let mut weight = 0.;
    let (mut native, mut shifted, mut spectral_gain) = (0., 0., 0.);
    let mut last = None;
    let mut sustained = false;
    let mut chroma_hints = [0usize; 2];
    for s in samples(plan, a, b, 16.) {
        // A few vocal notes cannot authorize changing a layered backing
        // or undo a correction for differently tuned decks.
        let delta = original - s.pa;
        let backing = |l: &Levels| l.instruments > 0. || l.keys > 0. || l.bass > 0.;
        if (delta - delta.round()).abs() > 0.005
            || (backing(&s.a) && backing(&s.b))
            || (s.a.voice > 0. && s.b.voice > 0.)
        {
            return false;
        }
        let x = active(&mut na, s.sa, &s.a);
        let y = active(&mut nb, s.sb, &s.b);
        let w = x.iter().sum::<f32>().min(y.iter().sum()) * s.dt;
        if w <= 1e-8 {
            continue;
        }
        let Some((ca, cb)) = s.chroma_with_hints(a, b, &mut chroma_hints) else {
            continue;
        };
        let (Some(d0), Some(d1)) = (
            collision(&ca, &cb, s.pa, original),
            collision(&ca, &cb, s.pa, s.pb),
        ) else {
            continue;
        };
        let (Some(n0), Some(n1)) = (
            collision(&x, &y, s.pa, original),
            collision(&x, &y, s.pa, s.pb),
        ) else {
            continue;
        };
        weight += w;
        spectral_gain += w * (d1 - d0);
        native += w * n0;
        shifted += w * n1;
        // At least two consecutive sixteenths of a bar, not an isolated hit.
        if n1 > n0 {
            sustained |= last == Some(s.index);
            last = Some(s.index + 1);
        }
    }
    sustained
        && spectral_gain > 0.
        && native <= DISSONANT * weight
        && shifted > DISSONANT * weight
        && shifted - native >= MIN_GAIN * weight
}
