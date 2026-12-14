//! Independent tonal/kit seeds retain their serial coordinate descent.
//! Keep all five kit anchors in each tonal job to reuse melodic windows and
//! amortize evidence setup. Ordered flattening keeps the first exact schedule.
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn candidates(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    tonality: Tonality,
    frames: &[Frame],
    reference: [f32; 2],
    n: f32,
    manual: bool,
    voices: &[Vec<Fade>; 2],
    protected: f32,
    handoff: f32,
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
) -> Vec<evaluation::Candidate> {
    // Most proposed windows fail to produce even one legal shape.
    // Delay the 1/8-bar power grid until the first viable seed.
    let samples = std::sync::OnceLock::new();
    generate(
        p,
        ctx,
        tonality,
        frames,
        reference,
        n,
        manual,
        voices,
        protected,
        handoff,
        || {
            samples
                .get_or_init(|| participation::samples(p, ctx, n))
                .as_deref()
        },
        duration_reward,
        !cfg!(feature = "trace") && !crate::order::parallel::busy(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn generate<'a>(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    tonality: Tonality,
    frames: &[Frame],
    reference: [f32; 2],
    n: f32,
    manual: bool,
    voices: &[Vec<Fade>; 2],
    protected: f32,
    handoff: f32,
    samples: impl Fn() -> Option<&'a [participation::Sample]> + Sync,
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
    parallel: bool,
) -> Vec<evaluation::Candidate> {
    let harmonic = tonality == Tonality::Compatible;
    let costs = search::Costs::new(frames, tonality);
    let measured = std::sync::OnceLock::new();
    let conflicts = || {
        measured.get_or_init(|| {
            samples()
                .filter(|_| harmonic && !manual && !ctx.cues_in.iter().any(|c| c.user_set))
                .map(|samples| harmony::conflicts(p, ctx, samples))
                .unwrap_or_default()
        })
    };
    let evidence = crate::evidence::Prepared::new(ctx, true);
    let arrival = crate::drops::peaks(ctx.incoming)
        .iter()
        .filter(|peak| peak.0 >= p.t_in_b - 0.05 && peak.0 < p.t_end_b - 0.05)
        .map(|peak| bar_at(&p.incoming_source, peak.0))
        .fold(n, f32::min);
    let candidate = |shape: Shape, local_rejected: &mut search::FxHashSet<_>| {
        // Count the audible overlap, not a reserved playback window.
        costs.get_with_local(&shape, local_rejected).map(|c| {
            let base = (c / 100.).min(0.1) + harmony::cost(conflicts(), &shape, reference);
            let upper = samples().map_or(n, |samples| {
                participation::upper(samples, &shape, reference)
            });
            let lower_cost = base
                + (duration_reward(n) - duration_reward(upper)).max(0.)
                + super::short_blend_deficit(upper, n, manual);
            // Keep these seeds for the variant generators. Even with no
            // attenuation a sub-bar overlap cannot pass the final gate.
            let measured = std::sync::OnceLock::new();
            if !manual && upper < 1. {
                let _ = measured.set(evaluation::Measurement::Infeasible);
            }
            evaluation::Candidate {
                shape,
                base,
                lower_cost,
                measured,
            }
        })
    };
    let job = |index: usize| {
        let mut windows = crate::melody::Search::new(ctx, p, n);
        let mut candidates = Vec::new();
        let mut seen = search::FxHashSet::default();
        let mut local_rejected = search::FxHashSet::default();
        let mut consider = |local_rejected: &mut search::FxHashSet<[u32; 12]>, shape: Shape| {
            let key = search::key(&shape);
            if !seen.insert(key) {
                return;
            }
            if let Some(c) = candidate(shape, local_rejected) {
                candidates.push(c);
            }
        };
        if index == 4 {
            for shape in alternatives::shapes(&mut windows, p, ctx, voices, tonality, n) {
                consider(&mut local_rejected, shape);
            }
        } else {
            // Short windows can clamp multiple seeds onto exactly the
            // same anchor. Keep the first occurrence in search order.
            let anchors =
                [handoff - 4., handoff, handoff + 4., protected].map(|u| u.clamp(1., n - 0.5));
            let tonal = anchors[index];
            if anchors[..index].contains(&tonal) {
                return candidates;
            }
            let pairs = voices::pairs(voices, tonal, handoff, harmonic);
            let mut previous = None;
            for drums in [
                handoff - 4.,
                handoff - 2.,
                handoff,
                handoff + 2.,
                handoff + 4.,
            ] {
                let drums = drums.clamp(0.5, n - 0.25);
                if previous == Some(drums) {
                    continue;
                }
                previous = Some(drums);
                let mut shape = [[Fade { start: 0., end: n }; 4]; 2];
                let bass_anchor = (handoff - 0.0625).max(0.25);
                for (part, anchor, width) in
                    [(1, drums, 1.), (2, tonal, 2.), (3, bass_anchor, 0.0625)]
                {
                    let end = (anchor + width).min(n);
                    shape[0][part] = Fade { start: anchor, end };
                    shape[1][part] = shape[0][part];
                }
                for &(voice_out, voice_in) in &pairs {
                    let mut shape = shape;
                    shape[0][0] = voice_out;
                    shape[1][0] = voice_in;
                    if !harmonic && manual {
                        // Unknown/different keys: every tonal part of A must be out
                        // before any tonal part of B is exposed. Drums can still ride.
                        let gate = voice_out.end.max(tonal).max(handoff);
                        if gate > n - 0.25 || voice_in.start < gate {
                            continue;
                        }
                        for part in [2, 3] {
                            shape[0][part] = Fade {
                                start: (gate - 1.).max(0.25),
                                end: gate,
                            };
                            shape[1][part] = Fade {
                                start: gate,
                                end: (gate + 1.).min(n),
                            };
                        }
                    }
                    // Coordinate descent, with independent widths on the two decks.
                    // Voice fades stay inside measured silent breaths and bass stays
                    // complementary, so neither can be stretched into an unsafe line.
                    let shared = search::shape_shared_key(&shape);
                    if !local_rejected.contains(&shared) {
                        for deck in 0..2 {
                            if deck == 1 && local_rejected.contains(&shared) {
                                break;
                            }
                            let mut selected = shape;
                            let mut trials = [shape; 5];
                            for (i, width) in [0.5, 1., 2., 4.].into_iter().enumerate() {
                                let mut variant = shape;
                                variant[deck][1].end = (variant[deck][1].start + width).min(n);
                                trials[i + 1] = variant;
                            }
                            let scores = costs.batch_drums(&trials, &mut local_rejected);
                            let mut current = scores[0].unwrap_or(f32::INFINITY);
                            for (variant, score) in trials.into_iter().zip(scores).skip(1) {
                                if let Some(c) = score.filter(|c| *c < current - 1e-4) {
                                    selected = variant;
                                    current = c;
                                }
                            }
                            shape = selected;
                        }
                    }
                    let shapes = if manual {
                        vec![shape]
                    } else {
                        phrasing::shapes_with_arrival(
                            &mut windows,
                            p,
                            ctx,
                            shape,
                            &voices[1],
                            tonality,
                            protected,
                            arrival,
                            n,
                        )
                    };
                    for shape in shapes {
                        consider(&mut local_rejected, shape);
                    }
                }
            }
        }
        candidates
    };
    let groups = if !parallel {
        (0..5).map(job).collect()
    } else {
        crate::order::parallel::map(5, |i| evidence.run(|| job(i)))
    };
    let mut seen = search::FxHashSet::default();
    let mut result: Vec<_> = groups
        .into_iter()
        .flatten()
        .filter(|c| seen.insert(search::key(&c.shape)))
        .collect();
    if result.is_empty() {
        return result;
    }
    let conflicts = conflicts();
    if !conflicts.is_empty() {
        let mut rejected = search::FxHashSet::default();
        for i in 0..result.len() {
            let shape = result[i].shape;
            let risk = harmony::cost(conflicts, &shape, reference);
            if risk == 0. {
                continue;
            }
            let Some(variant) = harmony::together(shape, p.incoming_start_bar, n) else {
                continue;
            };
            if harmony::cost(conflicts, &variant, reference) < risk
                && seen.insert(search::key(&variant))
            {
                if let Some(c) = candidate(variant, &mut rejected) {
                    result.push(c);
                }
            }
        }
    }
    // Only extend a viable drum-only lead-in. Other seeds can still
    // fail the final routed phrase or vocal checks.
    let Some(center) = samples().and_then(|samples| {
        participation::early_exchange(p, ctx, samples, reference, protected, n)
    }) else {
        return result;
    };
    if center + 0.75 > arrival || frames.iter().any(|f| f.u >= center && f.voice[0] >= 0.2) {
        return result;
    }
    let mut rejected = search::FxHashSet::default();
    for i in 0..result.len() {
        let mut shape = result[i].shape;
        if shape[1][1].end > center
            || [0, 2, 3]
                .iter()
                .any(|&part| shape[1][part].start < n - 0.25)
        {
            continue;
        }
        phrasing::exchange(&mut shape, center + 0.75);
        if seen.insert(search::key(&shape)) {
            if let Some(c) = candidate(shape, &mut rejected) {
                result.push(c);
            }
        }
    }
    result
}
