//! The last failed lyric or bar is a cheap place to test the next shape.
//! Each screen belongs to one worker evaluating a single immutable window.
//! Only bypass rendering when even flat EQ cannot repair that failure.
use super::{cost::envelopes::Envelopes, Shape};
use crate::foreground::{foreground_lost, peak_lost, Failures};
use crate::level::routed::SourceGrid;
use crate::PlanContext;
use mixless_protocol::MixPlan;

pub(super) fn rejects(
    failures: &Failures,
    shape: &Shape,
    plan: &MixPlan,
    ctx: &PlanContext<'_>,
    n: f32,
    grid: &SourceGrid,
    reference: [f32; 2],
) -> bool {
    let Failures {
        lyric,
        peak,
        foreground,
    } = failures;
    if lyric.is_none() && peak.is_none() && foreground.is_none() {
        return false;
    }
    // The renderer merges close fade endpoints. If any endpoint could
    // displace a 1/16-bar sample, leave interpolation to the renderer.
    for fade in shape.iter().flatten() {
        for x in [fade.start, fade.end] {
            let u = (x * 16.).round() / 16.;
            if !(0.0..=n).contains(&x) || (x != u && (x - u).abs() < 1e-6) {
                return false;
            }
        }
    }
    let envelopes = Envelopes::new(shape);
    if let Some(i) = *lyric {
        let g = envelopes.at(i as f32 / 16.);
        // With both singers fully closed and A's bed still above half
        // level, the same source syllable is buried. The bed check does
        // not include EQ. A closed fader cannot pass it.
        if g[0][0] == 0. && g[1][0] == 0. {
            let r = crate::part_routing::route(g);
            let fader = ((1. - r.crossfader) * 0.5).clamp(0., 1.);
            if fader.sqrt() * r.stems[0][2] * 10f32.powf(r.gain_db / 20.) > 0.5 {
                return true;
            }
        }
    }
    // A threshold here must imply a rejection by foreground::preserved_inner.
    // The EQ has memory, so even identical parts on this bar alone would
    // not be sufficient proof. Bound every sample without attenuation.
    let power = |i: usize, mask| {
        let u = i as f32 / 16.;
        let g = envelopes.at(u);
        let route = crate::part_routing::route(g);
        grid.upper_power(plan, ctx, i, route, mask)
    };
    // Reproduce the full bar's circular accumulation exactly. The raw
    // reference and peak membership depend only on the source clocks.
    if let Some((end, next, raw)) = *peak {
        let mut sum = 0.;
        for slot in 0..16 {
            let i = end - 15 + (slot + 16 - next) % 16;
            let Some([a, b]) = power(i, [1.; 4]) else {
                return false;
            };
            sum += (a + b).max(1e-12);
            if !peak_lost(raw, sum) {
                break;
            }
        }
        if peak_lost(raw, sum) {
            return true;
        }
    }
    if let Some((end, raw)) = *foreground {
        let mut sum = 0.;
        for slot in 0..16 {
            let i = end - 15 + (slot + 16 - end % 16) % 16;
            let Some([a, b]) = power(i, [1., 0., 1., 0.]) else {
                return false;
            };
            sum += a / reference[0] + b / reference[1];
            if !foreground_lost(raw, sum / 16.) {
                return false;
            }
        }
        return true;
    }
    false
}
