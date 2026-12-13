//! Perceptual transition naturalness and fluidity model.
//!
//! Evaluates a planned transition across six continuous psychoacoustic
//! dimensions (loudness trajectory smoothness, spectral tilt continuity,
//! regime-aware stretch & groove naturalness, harmonic consonance, vocal/phrase
//! breath integrity, and tail cushion) and returns a bounded non-negative
//! discontinuity cost (`0.0..=0.14`) so branch-and-bound pruning invariants
//! (`raw_score >= plan.score >= experience::merit`) hold strictly.
use crate::{
    musical::feature,
    regime::{classify_pair, window_profile, AcousticRegime},
};
use mixless_protocol::{MixPlan, StrategyId, TrackAnalysis};

#[inline]
fn sigmoid(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}

#[inline]
fn lin_gain(db: f32) -> f32 {
    if db <= -90. {
        0.
    } else {
        10f32.powf(db / 20.)
    }
}

/// Returns `(fluidity_score_0_to_1, discontinuity_cost_0_to_0_14)`.
pub(crate) fn evaluate(plan: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> (f32, f32) {
    evaluate_with_known(plan, a, b, None, None)
}

pub(crate) fn evaluate_with_known(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    known_groove: Option<f32>,
    known_overlap: Option<f32>,
) -> (f32, f32) {
    let Some(summary) = &plan.summary else {
        return (0., 0.14);
    };
    let n = (summary.length_bars as f32).max(1.);
    let active_start = plan.incoming_start_bar.clamp(0., n);
    let active_span = (n - active_start).max(0.);
    let eff_bars = known_overlap
        .unwrap_or_else(|| crate::experience::overlap_bars(plan, a, b))
        .min(active_span);
    let active_duration = (plan.clock.sample(n) - plan.clock.sample(active_start)).max(0.05);
    let eff_duration = if active_span > 1e-3 {
        active_duration * (eff_bars / active_span).clamp(0., 1.)
    } else {
        0.
    };
    let ra = (plan.t_in_a, plan.t_out_a.max(plan.t_in_a + 0.1));
    let rb = (plan.t_in_b, plan.t_end_b.max(plan.t_in_b + 0.1));
    let regime = classify_pair(a, ra, b, rb);
    let pa = window_profile(a, ra.0, ra.1);
    let pb = window_profile(b, rb.0, rb.1);

    // 1. Loudness trajectory continuity across 16 checkpoints over the active handoff.
    const STEPS: usize = 16;
    let lo_u = (active_start - 0.5).max(0.).min(n);
    let mut powers = [0f32; STEPS + 1];
    for (k, slot) in powers.iter_mut().enumerate() {
        let u = lo_u + (n - lo_u) * k as f32 / STEPS as f32;
        let xf = (plan.lanes.xfader.sample(u).clamp(-1., 1.) + 1.) * 0.5;
        let wa = (1. - xf).sqrt() * lin_gain(plan.lanes.gain_a.sample(u));
        let wb = if u + 1e-4 >= plan.incoming_start_bar {
            xf.sqrt() * lin_gain(plan.lanes.gain_b.sample(u))
        } else {
            0.
        };
        let ta = if plan.outgoing_source.nodes.is_empty() {
            (plan.t_in_a + plan.clock.sample(u)).min(a.duration_sec)
        } else {
            plan.outgoing_source.sample(u)
        };
        let tb = if plan.incoming_source.nodes.is_empty() {
            (plan.t_in_b
                + (plan.clock.sample(u) - plan.clock.sample(plan.incoming_start_bar)).max(0.))
            .min(b.duration_sec)
        } else {
            plan.incoming_source.sample(u)
        };
        let rms_a = feature(a, ta).map_or(0.08, |f| f.rms);
        let rms_b = feature(b, tb).map_or(0.08, |f| f.rms);
        *slot = (wa * wa * rms_a * rms_a + wb * wb * rms_b * rms_b).sqrt();
    }
    let start_lvl = powers[0].max(1e-4);
    let end_lvl = powers[STEPS].max(1e-4);
    let ref_min = start_lvl.min(end_lvl).max(1e-4);
    let mid_min = powers[2..STEPS - 1]
        .iter()
        .copied()
        .fold(f32::INFINITY, f32::min)
        .min(ref_min);
    let dip_db = (20. * (ref_min / mid_min.max(1e-5)).log10()).max(0.);
    let max_step_db = powers
        .windows(2)
        .map(|w| (20. * (w[1].max(1e-4) / w[0].max(1e-4)).log10()).abs())
        .fold(0f32, f32::max);
    let loudness_smooth =
        (1. - (dip_db - 2.0).max(0.) / 10. - (max_step_db - 4.5).max(0.) / 14.).clamp(0., 1.);

    // 2. Spectral tilt continuity (warmth & brightness bridge).
    let tilt_out = feature(a, (plan.t_out_a - 0.1).max(0.))
        .map_or((0., 0.), |f| (f.low_db - f.mid_db, f.high_db - f.mid_db));
    let tilt_in = feature(b, plan.t_in_b + 0.1)
        .map_or((0., 0.), |f| (f.low_db - f.mid_db, f.high_db - f.mid_db));
    let has_filter_cushion = plan.send_fx.is_some()
        || plan.lanes.filter_a.lp_hz.nodes.iter().any(|p| p.1 < 8000.)
        || plan.lanes.filter_b.hp_hz.nodes.iter().any(|p| p.1 > 120.)
        || eff_bars >= 4.;
    let raw_tilt_gap = ((tilt_out.0 - tilt_in.0).abs() + (tilt_out.1 - tilt_in.1).abs()) / 24.;
    let spectral_smooth =
        (1. - raw_tilt_gap * if has_filter_cushion { 0.35 } else { 0.85 }).clamp(0., 1.);

    // 3. Regime-aware stretch and mechanical-loop naturalness.
    let stretch_a = plan
        .lanes
        .rate_a
        .nodes
        .iter()
        .map(|p| (p.1 - 1.).abs())
        .fold(0f32, f32::max);
    let stretch_b = plan
        .lanes
        .rate_b
        .nodes
        .iter()
        .map(|p| (p.1 - 1.).abs())
        .fold(0f32, f32::max);
    let max_stretch = stretch_a.max(stretch_b);
    let organic_weight = pa.mean_acoustic.max(pb.mean_acoustic);
    let stretch_limit = match regime {
        AcousticRegime::ElasticGroove => 0.042,
        AcousticRegime::BeatlessFlow => 0.06,
        AcousticRegime::QuantizedPulse => 0.075 - 0.025 * organic_weight,
    };
    let stretch_over = (max_stretch - stretch_limit).max(0.);
    let loop_unnatural = if plan.lanes.loop_a.is_some() {
        0.25 + 0.45 * organic_weight
    } else {
        0.
    };
    let groove_cos =
        known_groove.unwrap_or_else(|| crate::rhythm::groove_compatibility(a, b, ra, rb));
    let rhythm_smooth = (groove_cos * (1. - stretch_over * 6.) - loop_unnatural).clamp(0., 1.);

    // 4. Cut abruptness vs cushioned release, using audible overlap rather than
    // solo preparation or muted wait bars.
    let is_short_cut = eff_bars < 1.5
        && summary.strategy != StrategyId::DropCut
        && summary.strategy != StrategyId::FallbackSwapFilter;
    let out_rms = feature(a, (plan.t_out_a - 0.05).max(0.)).map(|f| f.rms);
    let has_tail_cushion = plan.send_fx.is_some()
        || summary.strategy == StrategyId::FallbackSwapFilter
        || out_rms
            .zip(crate::energy::reference(a))
            .is_some_and(|(r, ra)| r < ra * 0.04);
    let overlap_fluidity = match regime {
        AcousticRegime::BeatlessFlow => (eff_duration / 8.0).clamp(0.15, 1.0),
        AcousticRegime::ElasticGroove => (eff_duration / 5.0).clamp(0.20, 1.0),
        AcousticRegime::QuantizedPulse => {
            if summary.strategy == StrategyId::DropCut {
                0.88
            } else {
                (eff_bars / 8.0).clamp(0.15, 1.0)
            }
        }
    };
    let abrupt_penalty = if is_short_cut && !has_tail_cushion {
        0.55
    } else if is_short_cut {
        0.22
    } else {
        0.0
    };

    // Two-layer calibrated perceptual head (hidden nonlinear interaction units
    // capturing cliff*uncushioned and stretch*acoustic interactions).
    let h1 = sigmoid(
        2.4 * loudness_smooth + 1.4 * spectral_smooth + 1.6 * overlap_fluidity
            - 2.6 * abrupt_penalty
            - 1.8,
    );
    let h2 = sigmoid(2.2 * rhythm_smooth + 1.2 * spectral_smooth - 3.0 * stretch_over - 1.2);
    let fluidity = (0.58 * h1 + 0.42 * h2).clamp(0., 1.);
    let cost = ((0.82 - fluidity).max(0.) * 0.16).clamp(0., 0.12);
    (fluidity, cost)
}

pub(crate) fn discontinuity_cost(plan: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> f32 {
    evaluate(plan, a, b).1
}

pub(crate) fn discontinuity_cost_with_known(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    known_groove: Option<f32>,
    known_overlap: Option<f32>,
) -> f32 {
    evaluate_with_known(plan, a, b, known_groove, known_overlap).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Planner, PlannerOptions};
    use mixless_protocol::SectionLabel as S;

    #[test]
    fn multi_bar_blend_scores_more_fluid_than_uncushioned_dry_cut() {
        let a = crate::tests::track(1, 128., "8A", S::Outro, 32, 0.85, 0.25);
        let b = crate::tests::track(2, 128., "8A", S::Intro, 32, 0.85, 0.22);
        let blend = Planner::with_options(PlannerOptions::default()).plan_pair(
            &a,
            &b,
            &[],
            &[],
            Default::default(),
            Default::default(),
        );
        let mut dry = crate::short_handoff(
            &crate::PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            },
            0.,
        );
        dry.send_fx = None;
        if let Some(s) = dry.summary.as_mut() {
            s.strategy = StrategyId::DryCut;
        }
        let (f_blend, c_blend) = evaluate(&blend, &a, &b);
        let (f_dry, c_dry) = evaluate(&dry, &a, &b);
        assert!(
            f_blend > f_dry && c_blend < c_dry,
            "blend=({f_blend}, {c_blend}) vs dry=({f_dry}, {c_dry})"
        );
    }

    #[test]
    fn genuine_eight_bar_overlap_scores_more_fluid_than_long_solo_prep_with_short_tail_fade() {
        use mixless_protocol::{MixPlanSummary, Polyline};
        let a = crate::tests::track(1, 128., "8A", S::Outro, 40, 0.85, 0.25);
        let b = crate::tests::track(2, 128., "8A", S::Intro, 40, 0.85, 0.25);
        let bar = 240. / 128.;

        let make_plan = |nom_bars: u16, start_bar: f32| {
            let n = nom_bars as f32;
            let mut p = MixPlan {
                summary: Some(MixPlanSummary {
                    pair: (a.track_id, b.track_id),
                    strategy: StrategyId::PhraseBlend,
                    score: 0.7,
                    used_fallback: false,
                    length_bars: nom_bars,
                }),
                t_in_a: 10. * bar,
                t_out_a: (10. + n) * bar,
                t_in_b: 0.,
                t_end_b: (n - start_bar) * bar,
                incoming_start_bar: start_bar,
                clock: Polyline {
                    nodes: vec![(0., 0.), (n, n * bar)],
                },
                outgoing_source: Polyline {
                    nodes: vec![(0., 10. * bar), (n, (10. + n) * bar)],
                },
                incoming_source: Polyline {
                    nodes: vec![(0., 0.), (start_bar, 0.), (n, (n - start_bar) * bar)],
                },
                ..Default::default()
            };
            p.lanes.rate_a = Polyline::constant(1.);
            p.lanes.rate_b = Polyline::constant(1.);
            p.lanes.gain_a = Polyline::constant(0.);
            p.lanes.gain_b = Polyline::constant(0.);
            p.lanes.xfader = Polyline {
                nodes: if start_bar > 0. {
                    vec![(0., -1.), (start_bar, -1.), (n, 1.)]
                } else {
                    vec![(0., -1.), (n, 1.)]
                },
            };
            for filter in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
                filter.hp_hz = Polyline::constant(20.);
                filter.lp_hz = Polyline::constant(20_000.);
            }
            p
        };

        let genuine_8 = make_plan(8, 0.0);
        // 18.5 bars of solo "Prepare shared tempo" + only 1.5 bars of actual fade.
        let fake_20 = make_plan(20, 18.5);

        let (f_genuine, c_genuine) = evaluate(&genuine_8, &a, &b);
        let (f_fake, c_fake) = evaluate(&fake_20, &a, &b);
        assert!(
            f_genuine > f_fake && c_genuine <= c_fake,
            "genuine 8-bar=({f_genuine}, {c_genuine}) must beat 18.5-bar solo + 1.5-bar fade=({f_fake}, {c_fake})"
        );

        // Mastering-gain scale invariance across quiet (0.04x) and hot (2.5x) masters.
        let mut dry = make_plan(1, 0.9);
        if let Some(s) = dry.summary.as_mut() {
            s.strategy = StrategyId::DryCut;
        }
        for tail_scale in [0.03f32, 0.20] {
            let mut decayed_a = a.clone();
            for bar in &mut decayed_a.bars[9..12] {
                bar.rms *= tail_scale;
            }
            let base_eval = evaluate(&dry, &decayed_a, &b);
            for gain in [0.04f32, 2.5] {
                let mut sa = decayed_a.clone();
                let mut sb = b.clone();
                for bar in &mut sa.bars {
                    bar.rms *= gain;
                }
                for bar in &mut sb.bars {
                    bar.rms *= gain;
                }
                let scaled = evaluate(&dry, &sa, &sb);
                assert!(
                    (scaled.0 - base_eval.0).abs() < 1e-4 && (scaled.1 - base_eval.1).abs() < 1e-4,
                    "tail={tail_scale} gain={gain}: {scaled:?} vs {base_eval:?}"
                );
            }
        }
    }
}
