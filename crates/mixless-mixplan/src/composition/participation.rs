//! An optimistic overlap bound avoids rendering schedules that cannot win.
use super::{cost::envelopes::gains, Shape};
use crate::PlanContext;
use mixless_protocol::MixPlan;

pub(super) struct Sample {
    pub(super) u: f32,
    pub(super) parts: [[f32; 4]; 2],
}

pub(super) fn samples(p: &MixPlan, ctx: &PlanContext<'_>, n: f32) -> Option<Vec<Sample>> {
    (0..(n * 8.) as usize)
        .map(|i| {
            // These are exact nodes of render::apply's 1/64-bar grid and of the
            // final overlap predictor. No interpolation or new sampling clock.
            let u = (i as f32 + 0.5) / 8.;
            Some(Sample {
                u,
                parts: [
                    crate::level::unmixed_parts(ctx.outgoing, p.outgoing_source.sample(u))?,
                    if u + 0.0001 >= p.incoming_start_bar {
                        crate::level::unmixed_parts(ctx.incoming, p.incoming_source.sample(u))?
                    } else {
                        [0.; 4]
                    },
                ],
            })
        })
        .collect()
}

pub(super) fn upper(samples: &[Sample], shape: &Shape, reference: [f32; 2]) -> f32 {
    let mut overlap = 0.;
    let begin = shape[1]
        .iter()
        .map(|f| f.start.min(f.end))
        .fold(f32::INFINITY, f32::min);
    let end = shape[0]
        .iter()
        .map(|f| f.start.max(f.end))
        .fold(0., f32::max);
    let first = samples.partition_point(|f| f.u < begin);
    let last = samples.partition_point(|f| f.u <= end);
    for f in &samples[first..last.max(first)] {
        let g = gains(shape, f.u);
        let power: [f32; 2] = std::array::from_fn(|d| {
            (0..4).map(|s| f.parts[d][s] * g[d][s].powi(2)).sum::<f32>() / reference[d]
        });
        // Final EQ and filters only attenuate these powers. The absolute
        // source floor therefore bounds participation; omit the relative mix
        // share floor, since unequal attenuation can increase that share.
        // A small rounding margin keeps floating-point routing conservative.
        if power.iter().all(|p| *p >= 0.01 * 0.999) {
            overlap += 0.125;
        }
    }
    overlap
}

/// A drum-only lead-in can go quiet before a strong landing even with all
/// of A left open. Compare each source to its own active power. A source
/// rest, a lone impact, or a still-driving kit must not trigger a swap.
pub(super) fn early_exchange(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    samples: &[Sample],
    reference: [f32; 2],
    protected: f32,
    n: f32,
) -> Option<f32> {
    if p.lanes.loop_a.is_some()
        || p.lanes.loop_b.is_some()
        || ctx
            .cues_out
            .iter()
            .chain(ctx.cues_in)
            .any(|cue| cue.user_set)
        || p.incoming_start_bar > n - 2.
    {
        return None;
    }
    // Same 9 dB dip and 6 dB exchange budgets as the main blend gates.
    // Require half a bar of supporting instruments. Reserve the last beat
    // for an intentional stop before the new downbeat.
    let mut weak = 0;
    for f in &samples.last_chunk::<8>()?[..6] {
        let [a, b] = f.parts;
        let available = b.iter().sum::<f32>() / reference[1];
        let bed = a.iter().sum::<f32>() / reference[0] + b[1] / reference[1];
        if bed < 0.125 && bed < available * 0.25 && b[2] > reference[1] * 0.125 {
            weak += 1;
        }
    }
    if weak < 4 {
        return None;
    }
    // Use the latest shared phrase edge in the final four-bar phrase.
    // This only proposes a shape. All melodic, peak, vocal and key gates
    // still apply to the resulting arrangement, including both bass fades.
    (2..=4).map(|bars| n - bars as f32).find(|&at| {
        at >= protected - 0.05
            && at >= p.incoming_start_bar + 0.75
            && crate::phrasing::exit_boundary(ctx.outgoing, p.outgoing_source.sample(at))
            && crate::phrasing::exit_boundary(ctx.incoming, p.incoming_source.sample(at))
    })
}
