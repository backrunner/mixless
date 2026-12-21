//! A compatible key does not imply matching chord progressions. Compare
//! short stretches on the two source clocks before rewarding a long layer.
use super::{cost::envelopes::gains, participation::Sample, Fade, Shape};
use crate::{score, PlanContext};
use mixless_protocol::{MixPlan, StemKind, StemNote};

// Four consecutive eighth-bar observations. An isolated passing tone must
// not decide a phrase, nor can a long clean intro dilute a held collision.
const SPAN: usize = 4;

pub(super) struct Conflict<'a> {
    samples: &'a [Sample],
    cost: f32,
    parts: Option<[usize; 2]>,
}

pub(super) fn conflicts<'a>(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    samples: &'a [Sample],
) -> Vec<Conflict<'a>> {
    if ctx.outgoing.tonal_frames.is_empty() || ctx.incoming.tonal_frames.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut recent = [0.; SPAN];
    let mut peaks = [[0; 2]; SPAN];
    let mut run = 0;
    // The advancing note cursors require monotone source clocks.
    let mut notes = [ctx.outgoing, ctx.incoming]
        .map(|t| t.stems.as_ref().map_or(&[][..], |s| s.notes.as_slice()));
    let check_parts =
        p.lanes.loop_a.is_none() && p.lanes.loop_b.is_none() && notes.iter().all(|n| !n.is_empty());
    // Price the quarter-bar of shared backing required below, not
    // an entire bar of conflict. Cap this secondary evidence at the
    // smallest dominant clash charge, and a sung accent at half that.
    const BACKING_CAP: f32 = 0.05;
    let mut accents = Vec::new();
    let mut confirmed = [false; SPAN];
    let mut previous = None;
    let mut held = 0;
    let mut mass = [0.; SPAN];
    for (i, f) in samples.iter().enumerate() {
        if f.u < p.incoming_start_bar {
            continue;
        }
        let Some(tension) = score::source_tension(p, ctx, f.u, check_parts) else {
            run = 0;
            held = 0;
            continue;
        };
        // Keep a separate vote for the same close pair ringing through
        // changing chords. Require the average joint share of a tone on
        // each side of two four-note chords for at least half a bar.
        if let Some((pair, weight)) = tension.neighbours {
            let active: [[bool; 4]; 2] = std::array::from_fn(|d| {
                sounding(&mut notes[d], p.source_seconds_at(d == 1, f.u), pair[d])
            });
            confirmed[i % SPAN] = active[0][2] && active[1][2];
            for parts in [[0, 2], [2, 0]] {
                if active[0][parts[0]] && active[1][parts[1]] {
                    accents.push(Conflict {
                        samples: std::slice::from_ref(f),
                        cost: (weight * 0.25).min(BACKING_CAP * 0.5),
                        parts: Some(parts),
                    });
                }
            }
            held = if Some(pair) == previous { held + 1 } else { 1 };
            previous = Some(pair);
            mass[i % SPAN] = weight;
            if held >= SPAN {
                let mean = mass.iter().sum::<f32>() / SPAN as f32;
                if mean >= 1. / 16. && confirmed.contains(&true) {
                    result.push(Conflict {
                        samples: &samples[i + 1 - SPAN..=i],
                        cost: (mean * 0.25).min(BACKING_CAP),
                        parts: Some([2, 2]),
                    });
                }
            }
        } else {
            held = 0;
        }
        let (pair, d) = (tension.dominant, tension.dissonance);
        if d <= score::DISSONANT {
            run = 0;
            continue;
        }
        run += 1;
        peaks[i % SPAN] = pair;
        recent[i % SPAN] = d;
        if run < SPAN {
            continue;
        }
        // A transient can take the top spot while the chord is held. All
        // samples must still conflict and a majority must agree on the
        // same adjacent pair. Alternating unrelated notes do not qualify.
        let cost = score::clash_cost(recent.iter().sum::<f32>() / SPAN as f32);
        if cost > 0.
            && peaks.iter().any(|pair| {
                matches!(pair[0].abs_diff(pair[1]), 1 | 11)
                    && peaks.iter().filter(|&p| p == pair).count() > SPAN / 2
            })
        {
            result.push(Conflict {
                samples: &samples[i + 1 - SPAN..=i],
                cost,
                parts: None,
            });
        }
    }
    // An isolated passing note cannot trigger a new arrangement. Once
    // a held backing collision is confirmed, avoid solving it by leaving
    // the outgoing chord under an exposed, clashing sung note instead.
    if result.iter().any(|c| c.parts.is_some()) {
        result.extend(accents);
    }
    result
}

// One corroborating transcription on each deck at the same instant.
// Skip only an expired prefix: a long note can outlast later attacks.
fn sounding(notes: &mut &[StemNote], sec: f32, pc: usize) -> [bool; 4] {
    while notes.first().is_some_and(|n| n.end_sec <= sec) {
        *notes = &notes[1..];
    }
    let mut active = [false; 4];
    for n in notes.iter().take_while(|n| n.start_sec <= sec) {
        if n.end_sec > sec
            && n.confidence >= 0.45
            && n.midi as usize % 12 == pc
            && matches!(
                n.stem.tonal_part(),
                StemKind::Instruments | StemKind::Vocals
            )
        {
            active[n.stem.tonal_part().index()] = true;
        }
    }
    active
}

/// Whole-source chroma cannot identify a muted stem. Use it as a preference
/// for keeping a bass with its own backing, never to force a transposition.
/// A carried voice still counts after its backing leaves. Drums do not.
pub(super) fn cost(conflicts: &[Conflict<'_>], shape: &Shape, reference: [f32; 2]) -> f32 {
    let mut worst = 0.;
    for conflict in conflicts {
        if conflict.cost <= worst {
            continue;
        }
        if let Some(parts) = conflict.parts {
            // Require two consecutive eighth-bar samples of backing
            // above -20 dB. Sung accents use the exact transcribed slot.
            let needed = if parts == [2, 2] { 2 } else { 1 };
            let mut run = 0;
            for f in conflict.samples {
                let g = gains(shape, f.u);
                let both = (0..2)
                    .all(|d| f.parts[d][parts[d]] * g[d][parts[d]].powi(2) >= reference[d] * 0.01);
                run = if both { run + 1 } else { 0 };
                if run == needed {
                    worst = conflict.cost.max(worst);
                    break;
                }
            }
            continue;
        }
        if conflict.samples.iter().all(|f| {
            let g = gains(shape, f.u);
            // Same -20 dB participation floor as the overlap estimate.
            (0..2).all(|d| {
                let power = |s: usize| f.parts[d][s] * g[d][s].powi(2);
                power(0) + power(2) + power(3) >= reference[d] * 0.01
            })
        }) {
            worst = conflict.cost;
        }
    }
    worst
}

/// Try a complementary backing exchange at a joint chord change.
/// Keep the kit, bass, vocals and the full-length alternative intact.
pub(super) fn exchange(
    conflicts: &[Conflict<'_>],
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    protected: f32,
    arrival: f32,
) -> Option<Fade> {
    if !conflicts.iter().any(|c| c.parts.is_some()) {
        return None;
    }
    // Match the shortest normal 1.25-bar melodic window. The two
    // smooth envelopes share roughly half a bar above -12 dB.
    let center = p.handoff_bar?.round();
    let fade = Fade {
        start: center - 0.625,
        end: center + 0.625,
    };
    (fade.start >= protected.max(p.incoming_start_bar)
        && fade.end <= arrival
        && crate::melody::joint_change(p, ctx, center))
    .then_some(fade)
}

/// Let the bass follow the melodic exchange instead of underpinning the
/// other track's chords for a whole phrase. Keep a single complementary
/// swap on a downbeat and send it through the usual level and phrase gates.
pub(super) fn together(mut shape: Shape, launch: f32, n: f32) -> Option<Shape> {
    let [a, b] = shape.map(|deck| deck[2]);
    let downbeat = ((a.start + a.end + b.start + b.end) * 0.25).round();
    if downbeat - 0.25 < launch || downbeat > n {
        return None;
    }
    for deck in &mut shape {
        deck[3] = Fade {
            start: downbeat - 0.25,
            end: downbeat,
        };
    }
    Some(shape)
}
