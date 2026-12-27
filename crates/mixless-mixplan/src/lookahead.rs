//! Bounded one-track anticipation. Future compatibility can select between
//! safe current plans, but can never override their musical safety gates.
use crate::{PlanContext, Planner};
use mixless_protocol::{Cue, MixPlan, TrackAnalysis};
mod selection;

impl Planner {
    pub fn plan_with_following(
        &self,
        ctx: &PlanContext<'_>,
        following: Option<&TrackAnalysis>,
    ) -> MixPlan {
        self.plan_with_following_cues(ctx, following, &[], &[])
    }

    /// Exit cues belong to B's later departure, not its current entrance.
    pub fn plan_with_following_cues(
        &self,
        ctx: &PlanContext<'_>,
        following: Option<&TrackAnalysis>,
        incoming_exit_cues: &[Cue],
        following_entry_cues: &[Cue],
    ) -> MixPlan {
        Self::for_playback(self.ranked_with_following(
            ctx,
            following,
            incoming_exit_cues,
            following_entry_cues,
        ))
    }

    pub(super) fn ranked_with_following(
        &self,
        ctx: &PlanContext<'_>,
        following: Option<&TrackAnalysis>,
        incoming_exit_cues: &[Cue],
        following_entry_cues: &[Cue],
    ) -> MixPlan {
        // Stale evidence from a preceding mode cannot influence this departure.
        let following = following.filter(|track| self.options.accepts(track));
        let tracks: Vec<_> = [Some(ctx.outgoing), Some(ctx.incoming), following]
            .into_iter()
            .flatten()
            .collect();
        let session = crate::memo::Session::new(&tracks);
        let _scope = session.enter();
        let mut plan = self.anticipate(ctx, following, incoming_exit_cues, following_entry_cues);
        crate::pitch_recovery::arrange(
            self,
            ctx,
            following,
            incoming_exit_cues,
            following_entry_cues,
            &mut plan,
        );
        plan
    }

    fn anticipate(
        &self,
        ctx: &PlanContext<'_>,
        following: Option<&TrackAnalysis>,
        exit_cues: &[Cue],
        entry_cues: &[Cue],
    ) -> MixPlan {
        let Some(next) =
            following.filter(|t| t.tempo.global_bpm.is_finite() && t.tempo.global_bpm > 0.)
        else {
            let mut plan = self.standalone(ctx);
            if plan.failure_reason.is_some()
                && self.options.smooth
                && self.options.strategy.is_none()
            {
                let expanded = self.expanded_plan(ctx);
                if expanded.failure_reason.is_none() {
                    plan = expanded;
                }
            }
            crate::tempo_recovery::arrange(self, ctx, None, exit_cues, &mut plan);
            return plan;
        };
        if self.options.strategy.is_some() {
            return self.ranked_next(ctx);
        }
        let mut native = self.options.clone();
        native.harmonic_key_shift = false;
        // Holding a useful sounding tempo can avoid restoring B only to change
        // it again for C. This path is useful even when harmonic evidence is absent.
        let mut held = self.options.clone();
        held.strategy = Some(mixless_protocol::StrategyId::EnergyHold);
        let native_needed = self.options.harmonic_key_shift;
        let held_needed = held_can_differ(ctx);
        let native = Planner::with_options(native);
        let held = Planner::with_options(held);
        let empty = || MixPlan {
            failure_reason: Some("Skipped redundant lookahead branch".into()),
            ..Default::default()
        };
        // These forecasts share inputs but not carried state. Resolve them in
        // the original order so scheduling cannot change equal-score choices.
        // Trace collectors are thread-local; keep offline rejection audits on
        // their calling thread.
        let (first, alternative, held) = if cfg!(feature = "trace")
            || std::thread::available_parallelism().is_ok_and(|n| n.get() < 3)
        {
            (
                self.plan_choices(ctx, true),
                if native_needed {
                    native.ranked_next(ctx)
                } else {
                    empty()
                },
                if held_needed {
                    held.ranked_next(ctx)
                } else {
                    empty()
                },
            )
        } else {
            crate::memo::warm_pair(ctx.outgoing, ctx.incoming, self.options.stem_playback);
            let mut results = crate::order::parallel::map(3, |i| match i {
                0 => self.plan_choices(ctx, true),
                1 => vec![if native_needed {
                    native.ranked_next(ctx)
                } else {
                    empty()
                }],
                _ => vec![if held_needed {
                    held.ranked_next(ctx)
                } else {
                    empty()
                }],
            });
            let held = results.pop().unwrap().remove(0);
            let alternative = results.pop().unwrap().remove(0);
            (results.pop().unwrap(), alternative, held)
        };
        let best = selection::choose(
            ctx,
            self.options.harmonic_key_shift,
            first,
            [alternative, held],
            |p| crate::tempo_recovery::arrange(self, ctx, Some(next), exit_cues, p),
            |p| {
                crate::pitch_recovery::departure(
                    self,
                    ctx.incoming,
                    next,
                    p,
                    p.incoming_offset_end.pitch_semitones,
                    exit_cues,
                    entry_cues,
                )
                .map(|next_plan| crate::order::audible_cost(&next_plan, ctx.incoming, next, 0., 0.))
            },
        );
        if best.failure_reason.is_some() {
            // Exhaust the supplemental whole-bar smooth search before
            // resorting to a terminal EOF handoff.
            if self.options.smooth && self.options.strategy.is_none() {
                let mut expanded = self.expanded_plan(ctx);
                if expanded.failure_reason.is_none() {
                    crate::tempo_recovery::arrange(self, ctx, Some(next), exit_cues, &mut expanded);
                    return expanded;
                }
            }
            if let Some(prepared) = self.prepared_handoff(ctx, next) {
                return prepared;
            }
            return best;
        }
        best
    }
}

/// Whether a dedicated `EnergyHold` branch can legally run a `BeatBlend` and
/// differ from a normal constant-tempo blend. Skips provably impossible (>8.5%
/// tempo gap across all segments, or mismatched meter) and provably redundant
/// (constant identical sounding BPMs) branches.
fn held_can_differ(ctx: &PlanContext<'_>) -> bool {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    if a.tempo.meter_num != b.tempo.meter_num {
        return false;
    }
    let bpms = |t: &TrackAnalysis| -> Vec<f32> {
        let mut v: Vec<f32> = t
            .tempo
            .segments
            .iter()
            .map(|s| s.bpm)
            .filter(|bpm| bpm.is_finite() && *bpm > 0.0)
            .collect();
        if v.is_empty() && t.tempo.global_bpm.is_finite() && t.tempo.global_bpm > 0.0 {
            v.push(t.tempo.global_bpm);
        }
        v
    };
    let ba = bpms(a);
    let bb = bpms(b);
    let mut any_within_blend = false;
    let mut any_differs = false;
    for &x in &ba {
        let sx = x * ctx.offset_a.rate;
        for &y in &bb {
            let sy = y * ctx.offset_b.rate;
            if sy <= 0.0 {
                continue;
            }
            let ratio = sx / sy;
            let factor = crate::grid::tempo_factor(ratio);
            let err = (ratio * factor - 1.0).abs();
            if err <= 0.085 {
                any_within_blend = true;
                if err > 0.002 {
                    any_differs = true;
                }
            }
        }
    }
    any_within_blend && any_differs
}

/// What the listener keeps hearing after the handoff: a transposition or a
/// tempo offset the incoming record still carries once the plan, including
/// its solo recovery, has finished, in proportion to how much of the record
/// remains. A candidate that leaves the record as recorded wins a near tie.
pub(crate) fn carried_offset(p: &MixPlan, ctx: &PlanContext<'_>) -> f32 {
    let b = ctx.incoming;
    let remaining = ((b.duration_sec - p.t_end_b) / b.duration_sec).clamp(0., 1.);
    let end = p.incoming_offset_end;
    let pitch = (end.pitch_semitones - ctx.offset_b.pitch_semitones).abs();
    let tempo = (end.rate / ctx.offset_b.rate).ln().abs();
    if !remaining.is_finite() || !pitch.is_finite() || !tempo.is_finite() {
        return 0.;
    }
    remaining * (2. * crate::score::shift_cost(pitch) + 0.4 * tempo)
}

impl Planner {
    fn prepared_handoff(&self, ctx: &PlanContext<'_>, next: &TrackAnalysis) -> Option<MixPlan> {
        let native = ctx.incoming.tempo.global_bpm;
        let sounding = native * ctx.offset_b.rate;
        let following = [0.5, 1., 2.]
            .into_iter()
            .map(|factor| next.tempo.global_bpm * factor)
            .min_by(|a, b| ((sounding / a).ln().abs()).total_cmp(&(sounding / b).ln().abs()))?;
        let low = (native * 0.9201)
            .max(following * 0.9201)
            .max(sounding * 0.9201);
        let high = (native * 1.0799)
            .min(following * 1.0799)
            .min(sounding * 1.0799);
        if !low.is_finite() || !high.is_finite() || native <= 0. || low > high {
            return None;
        }
        let rate = sounding.clamp(low, high) / native;
        if (rate - ctx.offset_b.rate).abs() < 0.0001 {
            return None;
        }
        let prepared = PlanContext {
            offset_b: mixless_protocol::PerformanceOffset {
                rate,
                ..ctx.offset_b
            },
            ..*ctx
        };
        let mut plan = crate::handoff::short_with_pitch(
            &prepared,
            self.options.earliest_outgoing_sec,
            self.options.harmonic_key_shift,
        );
        // Only an actual boundary cut has a silent incoming deck throughout
        // the outgoing phrase. Never change an overlapping fallback's clock.
        if plan.failure_reason.is_some()
            || plan.summary.as_ref()?.strategy != mixless_protocol::StrategyId::DryCut
            || plan.incoming_start_bar < plan.summary.as_ref()?.length_bars as f32
        {
            return None;
        }
        plan.stages[0].label = "Complete phrase at prepared tempo".into();
        Some(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel as S;

    #[test]
    fn carried_offset_charges_what_remains_audible_after_the_plan() {
        let a = crate::tests::track(1, 120., "8A", S::Outro, 64, 0.8, 0.2);
        let b = crate::tests::track(2, 120., "8A", S::Intro, 64, 0.8, 0.2);
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let plan = |pitch: f32, rate: f32, end: f32| MixPlan {
            t_end_b: end,
            incoming_offset_end: mixless_protocol::PerformanceOffset {
                rate,
                pitch_semitones: pitch,
            },
            ..Default::default()
        };
        assert_eq!(carried_offset(&plan(0., 1., 16.), &ctx), 0.);
        let semitone = carried_offset(&plan(1., 1., 16.), &ctx);
        assert!((semitone - 0.05 * (1. - 16. / b.duration_sec)).abs() < 1e-6);
        assert_eq!(carried_offset(&plan(-1., 1., 16.), &ctx), semitone);
        // Less of the record left to hear, less to charge.
        assert!(carried_offset(&plan(1., 1., 96.), &ctx) < semitone);
        assert_eq!(carried_offset(&plan(1., 1., b.duration_sec), &ctx), 0.);
        // The second semitone costs far more than the first.
        assert!(carried_offset(&plan(2., 1., 16.), &ctx) > 4. * semitone);
        // A kept six percent costs about half a kept semitone.
        let tempo = carried_offset(&plan(0., 1.06, 16.), &ctx);
        assert!(tempo > 0.4 * semitone && tempo < 0.6 * semitone);
        // An explicit deck setting is the reference, not an offset.
        let manual = PlanContext {
            offset_b: mixless_protocol::PerformanceOffset {
                rate: 1.06,
                pitch_semitones: 1.,
            },
            ..ctx
        };
        assert_eq!(carried_offset(&plan(1., 1.06, 16.), &manual), 0.);
    }
    #[test]
    fn terminal_entry_can_prepare_the_next_clock_without_touching_the_sung_exit() {
        for scale in [0.8, 1., 1.1] {
            let mut a = crate::tests::track(1, 147. * scale, "8A", S::Verse, 32, 0.8, 0.9);
            for bar in &mut a.bars {
                bar.vocal_presence = 0.9;
                bar.vocal_confidence = Some(0.9);
            }
            let b = crate::tests::track(2, 152. * scale, "3B", S::Intro, 64, 0.8, 0.1);
            let c = crate::tests::track(3, 174. * scale, "3B", S::Intro, 64, 0.8, 0.1);
            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            let p = Planner::new().prepared_handoff(&ctx, &c).unwrap();
            assert_eq!(p.t_out_a, a.duration_sec);
            assert!(p.incoming_start_bar >= p.summary.as_ref().unwrap().length_bars as f32);
            assert!((p.incoming_offset_end.rate - 174. * 0.9201 / 152.).abs() < 0.0001);
            assert_eq!(p.lanes.rate_a.sample(0.), 1.);
            assert_eq!(p.incoming_offset_end.pitch_semitones, 0.);
            let far = crate::tests::track(4, 210. * scale, "3B", S::Intro, 64, 0.8, 0.1);
            assert!(Planner::new().prepared_handoff(&ctx, &far).is_none());
        }
    }

    #[test]
    fn anticipate_exhausts_supplemental_smooth_search_before_terminal_prepared_handoff() {
        for scale in [0.8, 1.0, 1.2] {
            let bpm_a = 128. * scale;
            let bar_a = 240. / bpm_a;
            let mut a = crate::stem_regressions::with_stems(crate::tests::track(
                1,
                bpm_a,
                "8A",
                S::Outro,
                32,
                0.35,
                0.25,
            ));
            a.mix_regions.clear();
            a.phrase_boundaries = vec![mixless_protocol::PhraseBoundary {
                time_sec: 31.0 * bar_a,
                confidence: 0.9,
                novelty: 0.5,
            }];
            for f in &mut a.stems.as_mut().unwrap().frames {
                if (f.end_sec > 22.5 * bar_a && f.start_sec < 28.2 * bar_a)
                    || f.start_sec >= 31.02 * bar_a
                {
                    f.vocal_activity = 0.95;
                    f.rms[0] = 0.18;
                } else {
                    f.vocal_activity = 0.0;
                    f.rms[0] = 0.0;
                    f.band_db[0] = [-120.0; 3];
                }
            }
            for (idx, bar) in a.bars.iter_mut().enumerate() {
                let sung = (23..=28).contains(&idx) || idx == 31;
                bar.vocal_presence = if sung { 0.9 } else { 0.0 };
                bar.vocal_confidence = Some(bar.vocal_presence);
            }

            let bpm_b = 128. * scale;
            let bar_b = 240. / bpm_b;
            let mut b = crate::stem_regressions::with_stems(crate::tests::track(
                2,
                bpm_b,
                "1A",
                S::Chorus,
                64,
                0.75,
                0.25,
            ));
            b.phrase_boundaries.clear();
            b.mix_regions.clear();
            for f in &mut b.stems.as_mut().unwrap().frames {
                if f.end_sec <= 1.5 * bar_b {
                    f.vocal_activity = 0.0;
                    f.rms = [0.0; 3];
                    f.band_db = [[-120.0; 3]; 3];
                } else if f.start_sec < 8.5 * bar_b || f.end_sec > 10.5 * bar_b {
                    f.vocal_activity = 0.95;
                    f.rms[0] = 0.18;
                } else {
                    f.vocal_activity = 0.0;
                    f.rms[0] = 0.0;
                    f.band_db[0] = [-120.0; 3];
                }
                // G#-minor / B-major ("1A", +1 semitone from A-minor "8A")
                f.note_chroma = std::array::from_fn(|p| if p == 11 { 1.0 } else { 0.0 });
            }
            for (idx, bar) in b.bars.iter_mut().enumerate() {
                let sung = (1..=8).contains(&idx) || idx >= 10;
                bar.vocal_presence = if sung { 0.9 } else { 0.0 };
                bar.vocal_confidence = Some(bar.vocal_presence);
            }
            let c = crate::tests::track(3, 146. * scale, "1A", S::Intro, 64, 0.35, 0.22);
            let opts = crate::PlannerOptions {
                earliest_outgoing_sec: 21.0 * bar_a,
                stem_playback: true,
                ..Default::default()
            };
            let ctx = PlanContext {
                outgoing: &a,
                incoming: &b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            };
            let planner = Planner::with_options(opts);
            let direct = planner.plan_next(&ctx);
            assert!(
                direct.failure_reason.is_some(),
                "ordinary bounded search [4] lands mid-word on B at scale={scale}: got {:?}",
                direct.summary
            );
            assert!(
                planner.prepared_handoff(&ctx, &c).is_some(),
                "prepared_handoff must be available for faster following track"
            );
            let plan = planner.plan_with_following(&ctx, Some(&c));
            assert!(
                plan.failure_reason.is_none(),
                "scale={scale}: {:?}",
                plan.failure_reason
            );
            assert_ne!(
                plan.summary.as_ref().unwrap().strategy,
                mixless_protocol::StrategyId::DryCut,
                "must choose supplemental smooth blend before terminal DryCut"
            );
            assert!(plan.summary.as_ref().unwrap().length_bars >= 5);

            // Counterexample: when the outgoing tail is sung right up to EOF
            // so supplemental search also has no valid smooth blend, prepared_handoff remains.
            let mut sung_all = a.clone();
            for f in &mut sung_all.stems.as_mut().unwrap().frames {
                f.vocal_activity = 0.95;
                f.rms[0] = 0.18;
                f.band_db[0] = [-20.0; 3];
            }
            for bar in &mut sung_all.bars {
                bar.vocal_presence = 0.9;
                bar.vocal_confidence = Some(0.9);
            }
            let fallback_ctx = PlanContext {
                outgoing: &sung_all,
                incoming: &b,
                ..ctx
            };
            let handoff = planner.plan_with_following(&fallback_ctx, Some(&c));
            assert_eq!(
                handoff.summary.as_ref().unwrap().strategy,
                mixless_protocol::StrategyId::DryCut
            );
        }
    }
}
