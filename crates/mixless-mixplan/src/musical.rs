//! Source-time musical decisions shared by the smooth planner's envelopes.
use crate::{grid::Grid, phrasing::boundary_quality};
use mixless_protocol::{BarFeature, TrackAnalysis};

pub(crate) fn feature(track: &TrackAnalysis, sec: f32) -> Option<&BarFeature> {
    let i = track.bars.partition_point(|b| b.end_sec <= sec);
    track.bars.get(i).filter(|b| b.start_sec <= sec)
}

/// Weight partial bars by their actual duration; quiet bars are still evidence.
pub(crate) fn average_rms(t: &TrackAnalysis, start: f32, end: f32) -> Option<f32> {
    let mut power = 0.;
    let mut duration = 0.;
    for b in &t.bars {
        let overlap = (b.end_sec.min(end) - b.start_sec.max(start)).max(0.);
        if overlap > 0. && b.rms.is_finite() && b.rms >= 0. {
            power += b.rms * b.rms * overlap;
            duration += overlap;
        }
    }
    (duration > 0. && power > 0.).then(|| (power / duration).sqrt())
}

/// Swap on a shared phrase downbeat with an incoming kick, including 2:1
/// mappings. Ranking uses the material at the exchange, not the track's end.
pub(crate) fn bass_handoff(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    source_a: &crate::smooth::timing::SourceGrid,
    source_b: &crate::smooth::timing::SourceGrid,
    n: f32,
) -> Option<f32> {
    let mut best = None;
    let ga = Grid(a);
    let gb = Grid(b);
    let mut bar_a = 0usize;
    let mut bar_b = 0usize;
    fn bar_at<'a>(bars: &'a [BarFeature], hint: &mut usize, sec: f32) -> Option<&'a BarFeature> {
        if *hint > 0 && bars.get(*hint - 1).is_some_and(|b| b.end_sec > sec) {
            *hint = bars.partition_point(|b| b.end_sec <= sec);
        } else {
            while *hint < bars.len() && bars[*hint].end_sec <= sec {
                *hint += 1;
            }
        }
        bars.get(*hint).filter(|b| b.start_sec <= sec)
    }
    for bar in 1..n as usize {
        let u = bar as f32;
        // Leave room to introduce and remove the secondary layer.
        if u < n * 0.25 || u > n * 0.75 {
            continue;
        }
        let ta = source_a.sample(a, u);
        let tb = source_b.sample(b, u);
        if (ga.sec(ga.floor_bar(ta)) - ta).abs() > 0.02
            || (gb.sec(gb.floor_bar(tb)) - tb).abs() > 0.02
        {
            continue;
        }
        let (Some(fa), Some(fb)) = (
            bar_at(&a.bars, &mut bar_a, ta - 0.01),
            bar_at(&b.bars, &mut bar_b, tb + 0.01),
        ) else {
            continue;
        };
        // Don't remove a driving bassline to reveal an empty intro/breakdown.
        if fa.kick_salience > 0.5 && fb.kick_salience < 0.35 {
            continue;
        }
        let pa = boundary_quality(a, ta);
        let pb = boundary_quality(b, tb);
        let energy = 1. - (fa.kick_salience - fb.kick_salience).abs();
        // An eight-bar blend may have no internal phrase. Its midpoint is
        // still a valid shared downbeat, but measured phrases win decisively.
        let score =
            pa.min(pb) * 2. + energy * 0.4 + fb.kick_salience * 0.2 - (u / n - 0.5).abs() * 0.3;
        if best.is_none_or(|(_, previous)| score > previous) {
            best = Some((u, score));
        }
    }
    best.map(|(u, _)| u)
}

/// No drum pattern anywhere in the span: every bar lacks both a kick and a
/// hat pulse. Such a side can sound against a beat at an unrelated tempo.
pub(crate) fn beatless(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    // The separated drum part is the direct evidence: a bass line or a
    // plucked synth can excite the mixture kick and hat proxies, but not the
    // drum stem. Under a fifth of the track's usual kit (about -14 dB) there
    // is no beat to clash with.
    if let Some(stems) = &t.stems {
        let kit = crate::memo::kit_level(t, |t| {
            let Some(stems) = &t.stems else {
                return 0.;
            };
            let mut levels: Vec<f32> = stems.frames.iter().map(|f| f.rms[1]).collect();
            if levels.is_empty() {
                return 0.;
            }
            let idx = (levels.len() - 1) * 4 / 5;
            *levels.select_nth_unstable_by(idx, f32::total_cmp).1
        });
        if kit > 0.001 {
            let first = stems.frames.partition_point(|f| f.end_sec <= start);
            let last = stems.frames.partition_point(|f| f.start_sec < end);
            let span = &stems.frames[first..last.max(first)];
            if !span.is_empty() {
                // Judge each bar-sized stretch, so a single fill does not count.
                let bar = ((end - start) / ((end - start) / 2.).ceil().max(1.)).max(0.5);
                let chunk = ((bar / 0.05) as usize).max(1);
                let limit = kit * 0.2;
                return span
                    .chunks(chunk)
                    .all(|c| c.iter().map(|f| f.rms[1]).sum::<f32>() / (c.len() as f32) < limit);
            }
        }
    }
    let mut bars = t
        .bars
        .iter()
        .filter(|bar| bar.end_sec > start + 0.05 && bar.start_sec < end - 0.05)
        .peekable();
    bars.peek().is_some() && bars.all(|bar| bar.kick_salience < 0.3 && bar.hat_salience < 0.5)
}

/// Conservative permission for percussion layering across incompatible keys:
/// one entire overlap must be drum-only evidence, without a pitched foreground.
pub(crate) fn percussion_only(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    let mut covered = start;
    for bar in t
        .bars
        .iter()
        .filter(|bar| bar.end_sec > start && bar.start_sec < end)
    {
        if bar.start_sec > covered + 0.01
            || bar.rms <= 0.001
            || bar.vocal_presence > 0.2
            || bar.vocal_confidence.is_some_and(|v| v > 0.25)
            || bar.kick_salience < 0.5
            || bar.onset_density < 0.5
            || bar.chord.is_some()
            || bar.local_key.is_some()
        {
            return false;
        }
        // Normalized chroma should be diffuse for untuned percussion. Missing
        // chroma is unknown, not proof that a melody is absent.
        let sum: f32 = bar.chroma.iter().sum();
        let maximum = bar.chroma.iter().copied().fold(0., f32::max);
        if sum <= 0.001 || maximum / sum > 0.14 {
            return false;
        }
        covered = bar.end_sec.min(end);
    }
    covered >= end - 0.01
}
