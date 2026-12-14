//! A compatible key does not imply matching chord progressions. Compare
//! short stretches on the two source clocks before rewarding a long layer.
use super::{cost::envelopes::gains, participation::Sample, Fade, Shape};
use crate::{score, PlanContext};
use mixless_protocol::MixPlan;

// Four consecutive eighth-bar observations. An isolated passing tone must
// not decide a phrase, nor can a long clean intro dilute a held collision.
const SPAN: usize = 4;

pub(super) struct Conflict<'a> {
    samples: &'a [Sample],
    cost: f32,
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
    for (i, f) in samples.iter().enumerate() {
        if f.u < p.incoming_start_bar {
            continue;
        }
        let Some((pair, d)) = score::source_tension(p, ctx, f.u) else {
            run = 0;
            continue;
        };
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
            });
        }
    }
    result
}

/// Whole-source chroma cannot identify a muted stem. Use it as a preference
/// for keeping a bass with its own backing, never to force a transposition.
/// A carried voice still counts after its backing leaves. Drums do not.
pub(super) fn cost(conflicts: &[Conflict<'_>], shape: &Shape, reference: [f32; 2]) -> f32 {
    let mut worst = 0.;
    for conflict in conflicts {
        if conflict.cost > worst
            && conflict.samples.iter().all(|f| {
                let g = gains(shape, f.u);
                // Same -20 dB participation floor as the overlap estimate.
                (0..2).all(|d| {
                    let power = |s: usize| f.parts[d][s] * g[d][s].powi(2);
                    power(0) + power(2) + power(3) >= reference[d] * 0.01
                })
            })
        {
            worst = conflict.cost;
        }
    }
    worst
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
