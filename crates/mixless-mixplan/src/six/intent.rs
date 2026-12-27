use super::*;

/// Choose a crossover near equal *audible* deck gain. Require activity on
/// both decks. A missing piano, guitar or bass is not a vote for a cut.
pub(super) fn arrange(ctx: &PlanContext<'_>, p: &mut MixPlan) {
    let Some([a, b]) = sources(ctx) else { return };
    let n = p.overlap_end_bar();
    let start = p.incoming_start_bar.max(0.);
    let span = n - start;
    let duration = p.clock.sample(n) - p.clock.sample(start);
    if span <= 0. || duration <= 0.3 {
        return;
    }
    p.source_sample_rates = [ctx.outgoing.sample_rate, ctx.incoming.sample_rate];
    let at = |i: usize| start + span * i as f32 / 128.;
    let mut center = (f32::INFINITY, start + span * 0.5);
    let mut hits = [[0usize; 6]; 2];
    for i in 1..128 {
        let u = at(i);
        let [left, right] = timing::channel_gains(p, u);
        if left.min(right) < 0.063 {
            continue;
        }
        let diff = (left / right).ln().abs();
        if diff < center.0 || (diff == center.0 && (u - at(64)).abs() < (center.1 - at(64)).abs()) {
            center = (diff, u);
        }
        let (Some(f), Some(g)) = (
            a.frame_at(p.source_seconds_at(false, u)),
            b.frame_at(p.source_seconds_at(true, u)),
        ) else {
            continue;
        };
        let (Some(x), Some(y)) = (&f.power, &g.power) else {
            continue;
        };
        // Drum, voice and bass swaps need both sources. A harmonic clash
        // can be a piano on one side meeting a guitar on the other. Count
        // their evidence separately, without giving a riser a vote.
        for (counts, (own, other)) in hits.iter_mut().zip([(x, y), (y, x)]) {
            let present = |lane: usize| own.rms[lane].min(other.rms[lane]) > 0.005;
            counts[VOICE] += usize::from(
                f.vocal_activity.min(g.vocal_activity) > 0.35
                    && x.rms[VOICE].min(y.rms[VOICE]) > 0.0015,
            );
            counts[DRUMS] +=
                usize::from(present(DRUMS) && x.bands[0][DRUMS].min(y.bands[0][DRUMS]) > 0.000063);
            counts[BASS] += usize::from(present(BASS));
            if other.rms[OTHER].max(other.rms[KEYS]) > 0.005 {
                for lane in [OTHER, KEYS] {
                    counts[lane] += usize::from(own.rms[lane] > 0.005);
                }
            }
        }
    }
    if center.0.is_infinite() {
        return;
    }
    let center = center.1;
    let clash = hits.iter().all(|side| side[OTHER].max(side[KEYS]) > 8)
        && !p.outgoing_source.nodes.is_empty()
        && !p.incoming_source.nodes.is_empty()
        && crate::progression::tension(
            ctx.outgoing,
            ctx.incoming,
            &p.outgoing_source,
            &p.incoming_source,
            n,
            p.lanes.pitch_a.sample(center),
            p.incoming_pitch_at(center),
        ) > 0.55;
    let enabled = hits.map(|h| {
        [
            h[VOICE] > 2,
            h[DRUMS] > 8,
            clash && h[OTHER] > 8,
            h[BASS] > 8 && (h[DRUMS] > 8 || clash),
            clash && h[KEYS] > 8,
            false, // Only the percussion test can link SFX to drums.
        ]
    });
    if !enabled.iter().flatten().any(|v| *v) {
        return;
    }
    p.six_stem_mix = Some(Box::new(envelopes(ctx, p, start, center, enabled)));
}

fn envelopes(
    ctx: &PlanContext<'_>,
    p: &MixPlan,
    start: f32,
    center: f32,
    enabled: [[bool; 6]; 2],
) -> SixStemMix {
    let n = p.overlap_end_bar();
    let span = n - start;
    let duration = p.clock.sample(n) - p.clock.sample(start);
    let at = |i: usize| start + span * i as f32 / 128.;
    let voice = (1..128)
        .map(at)
        .filter(|&u| (u - center).abs() < span * 0.30)
        .filter(|&u| {
            crate::continuity::voice_gap(ctx.outgoing, p.source_seconds_at(false, u)) == Some(true)
        })
        .min_by(|x, y| (x - center).abs().total_cmp(&(y - center).abs()))
        .unwrap_or(center);
    let build = |lane: usize, incoming: bool| {
        if !enabled[incoming as usize][lane] {
            return Polyline::constant(1.);
        }
        let middle = if lane == VOICE { voice } else { center };
        let width = if lane == BASS {
            (p.clock.sample((middle + 0.125).min(n)) - p.clock.sample((middle - 0.125).max(start)))
                .max(0.01)
        } else {
            (duration * 0.25).clamp(0.15, 8.).min(duration)
        };
        let floor = [0.18, 0.35, 0.25, 0., 0.25, 1.][lane];
        let mut nodes = Vec::with_capacity(20);
        let mut push = |u: f32, x: f32| {
            let v = if incoming { x } else { 1. - x };
            nodes.push((u, floor + (1. - floor) * v));
        };
        push(0., 0.);
        if start > 0. {
            push(start, 0.);
        }
        for i in 0..=16 {
            let x = i as f32 / 16.;
            let u = timing::bar(p, p.clock.sample(middle) + (x - 0.5) * width);
            if u > start && u < n {
                push(u, x * x * (3. - 2. * x));
            }
        }
        push(n, 1.);
        Polyline { nodes }
    };
    SixStemMix {
        outgoing: std::array::from_fn(|i| build(i, false)),
        incoming: std::array::from_fn(|i| build(i, true)),
    }
}
