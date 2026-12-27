//! Independent tonal/kit seeds retain their serial coordinate descent.
//! Keep all five kit anchors in each tonal job to reuse melodic windows and
//! amortize evidence setup. Ordered flattening keeps the first exact schedule.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[allow(clippy::too_many_arguments)]
pub(super) fn candidates(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    tonality: Tonality,
    frames: &[Frame],
    reference: [f32; 2],
    n: f32,
    manual: bool,
    voices: &[&[Fade]; 2],
    protected: f32,
    handoff: f32,
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
    window: Option<crate::memo::Blend>,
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
        window,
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
    voices: &[&[Fade]; 2],
    protected: f32,
    handoff: f32,
    samples: impl Fn() -> Option<&'a [participation::Sample]> + Sync,
    duration_reward: &(impl Fn(f32) -> f32 + Sync),
    parallel: bool,
    window: Option<crate::memo::Blend>,
) -> Vec<evaluation::Candidate> {
    // The level and overlap gates use source frames and bar positions.
    // Only the melody slope cost uses playback seconds. If any drum trial
    // reached a score, its winning width could change on a different clock.
    // A failed fit then says nothing about other playback rates.
    let scored_drum = AtomicBool::new(false);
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
    let phrases = layers::Phrases::new(p, ctx, manual);
    let candidate_with_score = |shape: Shape, score: Option<f32>| {
        // Count the audible overlap, not a reserved playback window.
        score.map(|c| {
            let base = (c / 100.).min(0.1)
                + harmony::cost(conflicts(), &shape, reference)
                + phrases.cost(&shape);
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
    let candidate = |shape: Shape,
                     failures: &mut search::Failures,
                     serial: Option<&mut search::SerialCache>| {
        let score = match serial {
            Some(local) => costs.get_serial(&shape, local, failures),
            None => costs.get_with_local(&shape, failures),
        };
        candidate_with_score(shape, score)
    };
    let job = |index: usize,
               windows: &mut crate::melody::Search<'_>,
               mut serial: Option<&mut search::SerialCache>| {
        let mut candidates = Vec::new();
        let mut seen = if index == 4 {
            search::FxHashSet::with_capacity_and_hasher(256, Default::default())
        } else {
            search::FxHashSet::default()
        };
        let mut failures = search::Failures::default();
        let mut shared_buf = cost::PreparedShared::default();
        if index == 4 {
            alternatives::for_each_shape(windows, p, ctx, voices, tonality, n, |group| {
                costs.batch_drums_group(
                    &group,
                    &mut failures,
                    &mut seen,
                    serial.as_deref_mut(),
                    &mut shared_buf,
                    |shape, score| {
                        if let Some(c) = candidate_with_score(shape, Some(score)) {
                            candidates.push(c);
                        }
                    },
                );
            });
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

            // Phrase alignment reads vocals, melody and bass only. Solve it
            // once per voice pair, then fill the kit lanes in original anchor
            // order so ties still go to the same schedule.
            let mut templates = Vec::with_capacity(pairs.len());
            let mut shape = [[Fade { start: 0., end: n }; 4]; 2];
            let bass_anchor = (handoff - 0.0625).max(0.25);
            for (part, anchor, width) in [(2, tonal, 2.), (3, bass_anchor, 0.0625)] {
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
                let shapes = if manual {
                    vec![shape]
                } else {
                    phrasing::shapes_with_arrival(
                        windows, p, ctx, shape, voices[1], tonality, protected, arrival, n,
                    )
                };

                if !shapes.is_empty() {
                    templates.push((shape, shapes));
                }
            }
            if templates.is_empty() {
                return candidates;
            }
            let mut drum_anchors = [0f32; 5];
            let mut d_count = 0usize;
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
                drum_anchors[d_count] = drums;
                d_count += 1;
            }
            let shared_rejected = |serial: &Option<&mut search::SerialCache>,
                                   failures: &search::Failures,
                                   k: &search::SharedKey| {
                match serial.as_deref() {
                    Some(local) => local.rejected.contains(k),
                    None => failures.shared.contains(k),
                }
            };
            let mut seed_shared_buf = cost::PreparedShared::default();
            let mut scored: Vec<(u8, u32, u32, Shape, f32)> = Vec::new();
            for (t_idx, (seed, shapes)) in templates.iter().enumerate() {
                // Only drum-independent rejections can eliminate all
                // widths before descent. A level failure can be repaired.
                if shapes.iter().all(|shape| {
                    shared_rejected(&serial, &failures, &search::shape_shared_key(shape))
                }) {
                    continue;
                }
                let seed_shared = search::shape_shared_key(seed);
                let mut seed_state = search::SharedState::Unprepared;
                let solve_drums = |drums: f32,
                                   serial: &mut Option<&mut search::SerialCache>,
                                   failures: &mut search::Failures,
                                   seed_shared_buf: &mut cost::PreparedShared,
                                   seed_state: &mut search::SharedState|
                 -> [Fade; 2] {
                    let mut shape = *seed;
                    for deck in &mut shape {
                        deck[1] = Fade {
                            start: drums,
                            end: (drums + 1.).min(n),
                        };
                    }
                    // Coordinate descent, with independent widths on the two decks.
                    // Voice fades stay inside measured silent breaths and bass stays
                    // complementary, so neither can be stretched into an unsafe line.
                    if *seed_state != search::SharedState::Rejected
                        && !shared_rejected(serial, failures, &seed_shared)
                    {
                        for deck in 0..2 {
                            if *seed_state == search::SharedState::Rejected {
                                break;
                            }
                            let mut selected = shape;
                            let mut trials = [shape; 5];
                            for (i, width) in [0.5, 1., 2., 4.].into_iter().enumerate() {
                                let mut variant = shape;
                                variant[deck][1].end = (variant[deck][1].start + width).min(n);
                                trials[i + 1] = variant;
                            }
                            let scores = costs.batch_drums_with_prepared(
                                &trials,
                                seed_shared,
                                serial.as_deref_mut(),
                                &mut failures.shared,
                                seed_shared_buf,
                                seed_state,
                            );
                            if scores.iter().any(Option::is_some) {
                                scored_drum.store(true, Ordering::Relaxed);
                            }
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
                    [shape[0][1], shape[1][1]]
                };

                let mut chosen_drums = [[Fade { start: 0., end: 0. }; 2]; 5];
                chosen_drums[0] = solve_drums(
                    drum_anchors[0],
                    &mut serial,
                    &mut failures,
                    &mut seed_shared_buf,
                    &mut seed_state,
                );
                let mut solved_rest = d_count <= 1;

                for (s_idx, &template) in shapes.iter().enumerate() {
                    let shared = search::shape_shared_key(&template);
                    if shared_rejected(&serial, &failures, &shared)
                        || failures.rejects_shared(&template)
                    {
                        continue;
                    }
                    let mut already_prepared = false;
                    if !solved_rest {
                        if shared == seed_shared {
                            if seed_state == search::SharedState::Rejected {
                                continue;
                            }
                            for d in 1..d_count {
                                chosen_drums[d] = solve_drums(
                                    drum_anchors[d],
                                    &mut serial,
                                    &mut failures,
                                    &mut seed_shared_buf,
                                    &mut seed_state,
                                );
                            }
                            solved_rest = true;
                        } else {
                            let mut first_variant = template;
                            first_variant[0][1] = chosen_drums[0][0];
                            first_variant[1][1] = chosen_drums[0][1];
                            if costs.is_cached(&first_variant, shared, serial.as_deref()) {
                                for d in 1..d_count {
                                    chosen_drums[d] = solve_drums(
                                        drum_anchors[d],
                                        &mut serial,
                                        &mut failures,
                                        &mut seed_shared_buf,
                                        &mut seed_state,
                                    );
                                }
                                solved_rest = true;
                            } else if costs.prepare_template_shared(
                                &first_variant,
                                shared,
                                &mut failures,
                                serial.as_deref_mut(),
                                &mut shared_buf,
                            ) {
                                already_prepared = true;
                                for d in 1..d_count {
                                    chosen_drums[d] = solve_drums(
                                        drum_anchors[d],
                                        &mut serial,
                                        &mut failures,
                                        &mut seed_shared_buf,
                                        &mut seed_state,
                                    );
                                }
                                solved_rest = true;
                            } else {
                                continue;
                            }
                        }
                    }
                    let scores = costs.score_template_drums(
                        template,
                        shared,
                        &chosen_drums[..d_count],
                        already_prepared,
                        &mut failures,
                        serial.as_deref_mut(),
                        &mut shared_buf,
                    );
                    for (d_idx, score) in scores[..d_count].iter().enumerate() {
                        if let Some(score) = *score {
                            let mut variant = template;
                            variant[0][1] = chosen_drums[d_idx][0];
                            variant[1][1] = chosen_drums[d_idx][1];
                            scored.push((d_idx as u8, t_idx as u32, s_idx as u32, variant, score));
                        }
                    }
                }

                // Preserve exact `scored_drum` semantics if a template was only
                // skipped via a local `failures.rejects_shared` conflict rather
                // than the shared-rejection cache.
                if !solved_rest
                    && !scored_drum.load(Ordering::Relaxed)
                    && !shapes.iter().all(|shape| {
                        shared_rejected(&serial, &failures, &search::shape_shared_key(shape))
                    })
                {
                    for d in 1..d_count {
                        chosen_drums[d] = solve_drums(
                            drum_anchors[d],
                            &mut serial,
                            &mut failures,
                            &mut seed_shared_buf,
                            &mut seed_state,
                        );
                    }
                }
            }
            scored.sort_unstable_by_key(|x| (x.0, x.1, x.2));
            for (_, _, _, shape, score) in scored {
                if seen.insert(search::key(&shape)) {
                    if let Some(c) = candidate_with_score(shape, Some(score)) {
                        candidates.push(c);
                    }
                }
            }
        }
        candidates
    };
    let mut serial_cache = (!parallel).then(search::SerialCache::default);
    let groups = if !parallel {
        // Pair-level workers visit all five anchors on this same clock.
        // Retain projected phrases and any exact gate queries between jobs.
        let mut windows = crate::melody::Search::new(ctx, p, n);
        let local = serial_cache.as_mut().unwrap();
        (0..5).map(|i| job(i, &mut windows, Some(local))).collect()
    } else {
        crate::order::parallel::map(5, |i| {
            evidence.run(|| job(i, &mut crate::melody::Search::new(ctx, p, n), None))
        })
    };
    let mut seen = search::FxHashSet::with_capacity_and_hasher(
        groups.iter().map(Vec::len).sum(),
        Default::default(),
    );
    let mut result: Vec<_> = groups
        .into_iter()
        .flatten()
        .filter(|c| seen.insert(search::key(&c.shape)))
        .collect();
    if result.is_empty() {
        if let Some(key) = window.filter(|_| !scored_drum.load(Ordering::Relaxed)) {
            key.reject_geometry();
        }
        return result;
    }
    let conflicts = conflicts();
    if !conflicts.is_empty() {
        let exchange = harmony::exchange(conflicts, p, ctx, protected, arrival);
        let mut rejected = search::Failures::default();
        for i in 0..result.len() {
            let shape = result[i].shape;
            let risk = harmony::cost(conflicts, &shape, reference);
            if risk == 0. {
                continue;
            }
            let tighter = exchange.map(|fade| {
                let mut variant = shape;
                variant[0][2] = fade;
                variant[1][2] = fade;
                variant
            });
            for variant in [harmony::together(shape, p.incoming_start_bar, n), tighter]
                .into_iter()
                .flatten()
            {
                if harmony::cost(conflicts, &variant, reference) < risk
                    && seen.insert(search::key(&variant))
                {
                    if let Some(c) = candidate(variant, &mut rejected, serial_cache.as_mut()) {
                        result.push(c);
                    }
                }
            }
        }
    }
    let ranked: Vec<_> = result.iter().map(|c| (c.lower_cost, c.shape)).collect();
    let mut rejected = search::Failures::default();
    for shape in layers::shapes(
        &ranked,
        &phrases,
        p.incoming_start_bar,
        arrival,
        protected,
        harmonic,
        n,
    ) {
        if seen.insert(search::key(&shape)) {
            if let Some(c) = candidate(shape, &mut rejected, serial_cache.as_mut()) {
                result.push(c);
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
    let mut rejected = search::Failures::default();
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
            if let Some(c) = candidate(shape, &mut rejected, serial_cache.as_mut()) {
                result.push(c);
            }
        }
    }
    result
}
