//! Actual overlap for filter, echo and dry phrase transitions. A transition
//! name must not disguise a last-beat launch and a 40 ms crossfader cut.
use crate::{
    constraints::covers_user_range,
    grid::Grid,
    musical::{beatless, feature, percussion_only},
    policy::Technique,
    smooth::grid_reliable,
    PlanContext,
};
use mixless_protocol::{BarMap, MixPlan, MixStage, Polyline, StrategyId};

mod pivot;
mod stems;

fn ease(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    // Roundoff near one must not turn the complementary square root into NaN.
    (t * t * t * (10. + t * (-15. + 6. * t))).clamp(0., 1.)
}
fn db(gain: f32) -> f32 {
    if gain <= 0.00002 {
        -96.
    } else {
        (20. * gain.log10()).clamp(-96., 6.)
    }
}

pub(super) fn expand(
    plan: &mut MixPlan,
    ctx: &PlanContext<'_>,
    technique: Technique,
    harmonic: bool,
    stem_pair: bool,
) -> Option<()> {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let (ga, gb) = (Grid(a), Grid(b));
    let n = plan.summary.as_ref()?.length_bars as f32;
    let seconds = plan.clock.sample(n);
    if seconds < 0.5 {
        return miss!();
    }
    let a_start = ga.beat(plan.t_in_a);
    let b_start = gb.beat(plan.t_in_b);
    let ratio = ga.bpm(a_start) * ctx.offset_a.rate / (gb.bpm(b_start) * ctx.offset_b.rate);
    let factor = crate::grid::tempo_factor(ratio);
    let locked = (ratio * factor - 1.).abs() <= 0.08
        && ga.meter() == gb.meter()
        && grid_reliable(a, plan.t_in_a, plan.t_out_a)
        && grid_reliable(
            b,
            plan.t_in_b,
            gb.sec(b_start + n * ga.meter() * factor)
                .min(b.duration_sec),
        );
    let b_end = if locked {
        gb.sec(b_start + n * ga.meter() * factor)
    } else {
        plan.t_in_b + seconds * ctx.offset_b.rate
    };
    // Never let two unsynchronized drum patterns run together. Without a
    // shared grid a longer overlap needs one side with no drums at all: an
    // incoming intro of pads under the outgoing beat, or an outgoing outro
    // wash under the incoming beat.
    let native = !locked && n > 1.;
    let drumless = beatless(a, plan.t_in_a, plan.t_out_a) || beatless(b, plan.t_in_b, b_end);
    // Aligned stem buffers let the host fit each part's handover separately,
    // with a measured bed carrying the change between unrelated rhythms.
    let staged = native && stem_pair;
    if native && (n > 16. || !(drumless || staged)) {
        return miss!();
    }
    if b_end > b.duration_sec - 0.1
        || !covers_user_range(plan.t_in_b, b_end, ctx.cues_in, b.sample_rate)
    {
        return miss!();
    }
    if b.mix_regions.iter().any(|r| {
        r.kind == mixless_protocol::MixRegionKind::In && (r.anchor_sec - plan.t_in_b).abs() < 0.15
    }) && !b.mix_regions.iter().any(|r| {
        r.kind == mixless_protocol::MixRegionKind::In
            && (r.anchor_sec - plan.t_in_b).abs() < 0.15
            && b_end <= r.end_sec + 0.05
    }) {
        return miss!();
    }
    plan.bar_map = if locked && factor != 1. {
        BarMap::TwoToOne {
            outgoing_is_double: factor < 1.,
        }
    } else {
        BarMap::OneToOne
    };
    if staged {
        let mut staged_plan = plan.clone();
        staged_plan.clock.nodes.retain(|(u, _)| *u <= n);
        staged_plan.outgoing_source.nodes.retain(|(u, _)| *u <= n);
        staged_plan.incoming_start_bar = 0.;
        staged_plan.t_end_b = b_end;
        staged_plan.incoming_source = Polyline {
            nodes: staged_plan
                .clock
                .nodes
                .iter()
                .filter(|p| p.0 <= n)
                .map(|(u, sec)| (*u, staged_plan.t_in_b + sec * ctx.offset_b.rate))
                .collect(),
        };
        staged_plan.lanes.rate_b = Polyline::constant(ctx.offset_b.rate);
        staged_plan.incoming_offset_end.rate = ctx.offset_b.rate;
        let mut stem_trial = staged_plan.clone();
        if stems::arrange(&mut stem_trial, ctx, harmonic).is_some()
            && crate::foreground::preserved(&stem_trial, ctx)
        {
            *plan = stem_trial;
            return Some(());
        }
        if !drumless && (2. ..=4.).contains(&n) && tempo_pivot_wash(&mut staged_plan, ctx, harmonic)
        {
            *plan = staged_plan;
            return Some(());
        }
        if !drumless {
            return miss!();
        }
    }
    let beatless_flow = drumless
        && n >= 4.
        && crate::regime::classify_pair(a, (plan.t_in_a, plan.t_out_a), b, (plan.t_in_b, b_end))
            == crate::regime::AcousticRegime::BeatlessFlow;
    let outro_wash = beatless_flow
        || (drumless
            && stem_pair
            && beatless(a, plan.t_in_a, plan.t_out_a)
            && (0..=16).all(|i| {
                crate::continuity::voice_active(
                    a,
                    plan.t_in_a + (plan.t_out_a - plan.t_in_a) * i as f32 / 16.,
                ) < 0.25
            }));
    // Stem availability alone does not isolate a sustained pad. At this
    // point the separated arrangement has already declined the overlap.
    if !harmonic {
        let supported = if outro_wash {
            crate::score::tonal_tail_supported(
                a,
                b,
                (plan.t_in_a, plan.t_out_a),
                (plan.t_in_b, b_end),
                plan.outgoing_offset.pitch_semitones,
                plan.incoming_pitch_at(0.),
            )
        } else {
            percussion_only(a, plan.t_in_a, plan.t_out_a) || percussion_only(b, plan.t_in_b, b_end)
        };
        if !supported {
            return miss!();
        }
    }
    let mut voice = [0f32; 2];
    for i in 0..64 {
        let u = (i as f32 + 0.5) / 64. * n;
        let ta = plan.outgoing_source.sample(u);
        let tb = if locked {
            gb.sec(b_start + u * ga.meter() * factor)
        } else {
            plan.t_in_b + plan.clock.sample(u) * ctx.offset_b.rate
        };
        let va = feature(a, ta).map_or(1., |f| {
            if harmonic || outro_wash {
                crate::vocals::risk(f)
            } else {
                f.vocal_presence
            }
        });
        let vb = feature(b, tb).map_or(1., |f| {
            if harmonic || outro_wash {
                crate::vocals::risk(f)
            } else {
                f.vocal_presence
            }
        });
        voice[0] = voice[0].max(va);
        voice[1] = voice[1].max(vb);
        if va > 0.5 && vb > 0.5 {
            return miss!();
        }
    }
    let lanes = &mut plan.lanes;
    let trim = lanes.gain_b.sample(0.);
    for lane in [
        &mut lanes.xfader,
        &mut lanes.gain_a,
        &mut lanes.gain_b,
        &mut lanes.eq_a.low,
        &mut lanes.eq_b.low,
        &mut lanes.eq_a.mid,
        &mut lanes.eq_b.mid,
        &mut lanes.eq_a.high,
        &mut lanes.eq_b.high,
        &mut lanes.filter_a.lp_hz,
        &mut lanes.filter_b.hp_hz,
        &mut lanes.fx_send_a,
        &mut lanes.rate_b,
    ] {
        lane.nodes.clear();
    }
    plan.clock.nodes.retain(|(u, _)| *u <= n);
    plan.outgoing_source.nodes.retain(|(u, _)| *u <= n);
    plan.incoming_source = Polyline::default();
    plan.incoming_start_bar = 0.;
    plan.t_end_b = b_end;
    plan.handoff_bar = Some(n * 0.55);
    let echo = technique == Technique::EchoOut && harmonic;
    let filter = technique == Technique::FilterBridge || outro_wash;
    let mut previous_x = -1.;
    // Different foregrounds enter in stages; no filter reset while audible.
    for i in 0..=n as usize * 64 {
        let u = i as f32 / 64.;
        let t = u / n;
        let p = ease((t - 0.08) / 0.84);
        let xf = 2. * p - 1.;

        let la = 1. - ease((t - 0.88) / 0.12);
        let lb = ease(t / 0.12);
        let a = ((1. - xf) / 2.).sqrt() * la;
        let b = ((1. + xf) / 2.).sqrt() * lb;
        let routing = crate::part_routing::route([[a; 4], [b; 4]]);
        lanes.xfader.nodes.push((u, routing.crossfader));
        lanes.gain_a.nodes.push((
            u,
            if routing.crossfader == 1. && (previous_x == 1. || u >= n) {
                -96.
            } else {
                routing.gain_db
            },
        ));
        lanes.gain_b.nodes.push((u, trim + routing.gain_db));
        previous_x = routing.crossfader;
        let bass_width = if locked {
            (0.5 / (ga.meter() * n)).max(0.02)
        } else {
            0.16
        };
        let bass =
            ease((t - (0.55 - bass_width)) / (2. * bass_width)) * std::f32::consts::FRAC_PI_2;
        lanes
            .eq_a
            .low
            .nodes
            .push((u, db(bass.cos().max(0.) / a.max(0.00002))));
        lanes
            .eq_b
            .low
            .nodes
            .push((u, db(bass.sin().max(0.) / b.max(0.00002))));
        lanes.eq_a.mid.nodes.push((
            u,
            -if voice[1] > 0.5 { 12. } else { 4. } * ease((t - 0.4) / 0.5),
        ));
        lanes.eq_b.mid.nodes.push((
            u,
            -if voice[0] > 0.5 { 12. } else { 4. } * (1. - ease((t - 0.2) / 0.65)),
        ));
        lanes
            .eq_a
            .high
            .nodes
            .push((u, -6. * ease((t - 0.25) / 0.7)));
        lanes.eq_b.high.nodes.push((u, -3. * (1. - ease(t / 0.4))));
        lanes.filter_a.lp_hz.nodes.push((
            u,
            if filter {
                (20000f32.ln() + ease((t - 0.30) / 0.65) * (1600f32 / 20000.).ln()).exp()
            } else {
                20000.
            },
        ));
        lanes.filter_b.hp_hz.nodes.push((
            u,
            if filter {
                (450f32.ln() + ease(t / 0.7) * (20f32 / 450.).ln()).exp()
            } else {
                20.
            },
        ));
        lanes.fx_send_a.nodes.push((
            u,
            if echo {
                // Feed the echo while the outgoing phrase is still audible, then
                // close the send before the dry fade ends so only the tail rings out.
                0.26 * ease((t - 0.45) / 0.16) * (1. - ease((t - 0.76) / 0.12))
            } else {
                0.
            },
        ));
        let beat = b_start + u * ga.meter() * factor;
        let rate = if locked {
            ga.bpm(a_start + u * ga.meter()) * ctx.offset_a.rate * factor / gb.bpm(beat)
        } else {
            ctx.offset_b.rate
        };
        if !(0.5..=2.).contains(&rate) || !(0.88..=1.12).contains(&(rate / ctx.offset_b.rate)) {
            return miss!();
        }
        lanes.rate_b.nodes.push((u, rate));
        plan.incoming_source.nodes.push((
            u,
            if locked {
                gb.sec(beat)
            } else {
                plan.t_in_b + plan.clock.sample(u) * ctx.offset_b.rate
            },
        ));
    }
    plan.incoming_offset_end.rate = lanes.rate_b.sample(n);
    plan.summary.as_mut()?.strategy = if echo {
        StrategyId::EchoOut
    } else if filter {
        StrategyId::FilterSweep
    } else {
        StrategyId::PhraseBlend
    };
    plan.stages = vec![
        MixStage {
            start_bar: 0.,
            end_bar: n * 0.30,
            label: if filter {
                "Introduce filtered rhythm"
            } else {
                "Introduce rhythm"
            }
            .into(),
        },
        MixStage {
            start_bar: n * 0.30,
            end_bar: n * 0.55,
            label: "Open blend · exchange highs".into(),
        },
        MixStage {
            start_bar: n * 0.55,
            end_bar: n * 0.88,
            label: if echo {
                "Bass exchange · echo tail".into()
            } else if filter {
                "Bass exchange · filter release".into()
            } else {
                "Bass exchange".into()
            },
        },
        MixStage {
            start_bar: n * 0.88,
            end_bar: n,
            label: "Close outgoing level".into(),
        },
    ];
    Some(())
}

/// Across an unstretched tempo gap (2..=4 bars) where both tracks have drums
/// and 4-stem buffers, strip the outgoing drums and bass by the midpoint while
/// washing the outgoing melodic bed down under a warm low-pass filter, then
/// introduce the incoming drums only after the outgoing kit has completely
/// exited so unsynchronized rhythms never collide.
pub(super) fn vocal_rest_at(track: &mixless_protocol::TrackAnalysis, sec: f32) -> bool {
    if let Some(stems) = &track.stems {
        if let Some(result) = crate::level::evidence::with_track_vocal(track, |power, vi| {
            let i = power.frame_index_at(sec);
            let Some(f) = stems.frames.get(i).filter(|f| f.start_sec <= sec) else {
                return Some(false);
            };
            if vi
                .pattern_at(track, i, (f.start_sec + f.end_sec) * 0.5)
                .is_some()
            {
                return Some(true);
            }
            // Reject active frames and held notes before paying for continuation.
            if vi.is_active(i) {
                return Some(false);
            }
            let audible = !vi.all_negligible_in(i, i + 1);
            if audible
                && vi
                    .held_note(sec)
                    .unwrap_or_else(|| crate::vocals::held_note(track, sec))
            {
                return Some(false);
            }
            Some(!vi.continues_cached(track, sec))
        }) {
            return result;
        }
    }
    if crate::vocals::pattern::at(track, sec).is_some() {
        return true;
    }
    if crate::vocals::continues(track, sec) {
        return false;
    }
    if let Some(stems) = &track.stems {
        stems.frame_at(sec).is_some_and(|f| {
            let audible = f.rms[0].powi(2) > (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001;
            !(audible && (f.vocal_activity >= 0.2 || crate::vocals::held_note(track, sec)))
        })
    } else {
        crate::continuity::voice_active(track, sec) <= 0.35
    }
}

fn tempo_pivot_wash(plan: &mut MixPlan, ctx: &PlanContext<'_>, harmonic: bool) -> bool {
    if let Some(response) = pivot::response(plan, ctx) {
        if let Some(fitted) = fit_wash(&response.plan, ctx, harmonic, Some(&response)) {
            *plan = fitted;
            return true;
        }
    }
    if let Some(fitted) = fit_wash(plan, ctx, harmonic, None) {
        *plan = fitted;
        return true;
    }
    false
}

fn fit_wash(
    plan: &MixPlan,
    ctx: &PlanContext<'_>,
    harmonic: bool,
    response: Option<&pivot::Response>,
) -> Option<MixPlan> {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let n = plan.summary.as_ref()?.length_bars as f32;
    let duration = plan.clock.sample(n);
    if duration <= 0.5 {
        return None;
    }
    let mid_u = n * 0.5;
    let b_end = plan.t_end_b;
    if crate::drops::peaks(b)
        .iter()
        .any(|p| p.0 > plan.t_in_b + 0.08 && p.0 < b_end - 0.05)
        || crate::drops::inside_peak(a, plan.t_in_a + 0.05)
    {
        return None;
    }
    let vox_fade_a = plan.outgoing_source.sample(0.08 * n);
    let quiet_out = crate::vocals::safe_exit(a, vox_fade_a)
        && (crate::vocals::chops(a, vox_fade_a, plan.t_out_a)
            || (0..=10).all(|k| {
                let ta = vox_fade_a + (plan.t_out_a - vox_fade_a) * k as f32 / 10.;
                crate::continuity::voice_active(a, ta) < 0.26
            }));
    let vox_open_b = plan.incoming_source.sample(0.88 * n);
    let quiet_in = crate::vocals::chops(b, plan.t_in_b, vox_open_b)
        || (0..=10).all(|k| {
            let tb = plan.t_in_b + (vox_open_b - plan.t_in_b) * k as f32 / 10.;
            crate::continuity::voice_active(b, tb) < 0.28
        });
    let breath_routed = !(quiet_out && quiet_in);
    // In the wide fade both melodic beds can sound from 18% to 95%.
    // Compare simultaneous passages, not A's second half against B's first.
    let wide_fade = crate::score::tonal_tail_supported(
        a,
        b,
        (
            plan.outgoing_source.sample(0.18 * n),
            plan.outgoing_source.sample(0.95 * n),
        ),
        (
            plan.incoming_source.sample(0.18 * n),
            plan.incoming_source.sample(0.95 * n),
        ),
        plan.outgoing_offset.pitch_semitones,
        plan.incoming_pitch_at(mid_u),
    );
    let out_vox_cap: f32 = if !harmonic && !wide_fade { 0.42 } else { 0.50 };
    let (out_vox_span, in_vox_span) = if !breath_routed {
        (
            (0.10f32, if !harmonic && !wide_fade { 0.38 } else { 0.42 }),
            (0.55f32, 0.90f32),
        )
    } else {
        let w_t = (0.16 / duration).clamp(0.03, 0.12);
        let max_idx = (out_vox_cap * 96.).floor() as usize;
        let out_span = if quiet_out {
            (0.10, out_vox_cap.min(0.42))
        } else {
            let mut candidates = Vec::new();
            for idx in 0..=max_idx {
                let t0 = idx as f32 / 96.;
                let t1 = (t0 + w_t).min(out_vox_cap);
                if t1 - t0 < 0.025 {
                    continue;
                }
                let sa0 = plan.outgoing_source.sample(t0 * n);
                if !crate::vocals::safe_exit(a, sa0) {
                    continue;
                }
                let pad = (0.10 / duration).clamp(0.01, 0.04);
                let lo = (t0 - pad).max(0.);
                let hi = (t1 + pad).min(out_vox_cap + 0.04);
                let clean = (0..=6).all(|k| {
                    let tk = lo + (hi - lo) * k as f32 / 6.;
                    vocal_rest_at(a, plan.outgoing_source.sample(tk * n))
                });
                if !clean {
                    continue;
                }
                let sa1 = plan.outgoing_source.sample(t1 * n);
                let tail_quiet = crate::vocals::chops(a, sa1, plan.t_out_a)
                    || (0..=8).all(|k| {
                        let ta = sa1 + (plan.t_out_a - sa1) * k as f32 / 8.;
                        crate::continuity::voice_active(a, ta) < 0.30
                    });
                candidates.push((t0, t1, tail_quiet));
            }
            let (t0, t1, _) = candidates
                .iter()
                .rev()
                .copied()
                .find(|c| c.2)
                .or_else(|| candidates.last().copied())?;
            (t0, t1)
        };
        let floor_t = out_span.1.max(0.50);
        let in_span = if quiet_in {
            let s0 = floor_t.max(0.55);
            (s0, (s0 + 0.32).min(0.95))
        } else {
            let start_idx = (floor_t * 96.).ceil() as usize;
            let mut picked = None;
            for idx in start_idx..=90 {
                let t0 = idx as f32 / 96.;
                let t1 = (t0 + w_t).min(0.98);
                if t1 - t0 < 0.025 {
                    continue;
                }
                let sb0 = plan.incoming_source.sample(t0 * n);
                if !crate::vocals::safe_entry(b, sb0) {
                    continue;
                }
                let pad = (0.12 / duration).clamp(0.01, 0.05);
                let lo = (t0 - pad).max(0.);
                let hi = (t1 + pad).min(1.0);
                let clean = (0..=6).all(|k| {
                    let tk = lo + (hi - lo) * k as f32 / 6.;
                    vocal_rest_at(b, plan.incoming_source.sample(tk * n))
                });
                if clean {
                    picked = Some((t0, t1));
                    break;
                }
            }
            picked?
        };
        (out_span, in_span)
    };
    let tonal_pivot = out_vox_span.1.clamp(0.34, 0.42);
    let drum_pivot = (tonal_pivot + 0.22).min(0.64);
    let bar_a_sec = 240. / a.tempo.global_bpm.max(40.);
    let bar_b_sec = 240. / b.tempo.global_bpm.max(40.);
    let w_other_out = (1.25 * bar_a_sec / duration).clamp(0.28, tonal_pivot);
    let w_other_in = (1.25 * bar_b_sec / duration).clamp(0.28, (1. - tonal_pivot).max(0.28));
    let mut trial = plan.clone();
    let trim = trial.lanes.gain_b.sample(0.);
    for lane in [
        &mut trial.lanes.xfader,
        &mut trial.lanes.gain_a,
        &mut trial.lanes.gain_b,
        &mut trial.lanes.eq_a.low,
        &mut trial.lanes.eq_b.low,
        &mut trial.lanes.eq_a.mid,
        &mut trial.lanes.eq_b.mid,
        &mut trial.lanes.eq_a.high,
        &mut trial.lanes.eq_b.high,
        &mut trial.lanes.filter_a.lp_hz,
        &mut trial.lanes.filter_b.hp_hz,
        &mut trial.lanes.fx_send_a,
    ] {
        lane.nodes.clear();
    }
    let mut stems = mixless_protocol::StemMix {
        outgoing: std::array::from_fn(|_| Polyline::default()),
        incoming: std::array::from_fn(|_| Polyline::default()),
    };
    let steps = (n as usize * 32).max(32);
    let lp_start = if breath_routed {
        0.22f32.max(out_vox_span.1)
    } else {
        0.22
    };
    let lp_span = (0.90 - lp_start).max(0.18);
    for i in 0..=steps {
        let u = n * i as f32 / steps as f32;
        let t = u / n;
        let out_vox = 1. - ease((t - out_vox_span.0) / (out_vox_span.1 - out_vox_span.0).max(0.02));
        let out_drums = if !harmonic && !wide_fade {
            1. - ease((t - (drum_pivot - 0.16)) / 0.16)
        } else {
            1. - ease((t - 0.28) / 0.20)
        };
        let out_bass = if !harmonic && !wide_fade {
            1. - ease((t - (tonal_pivot - 0.18).max(0.)) / 0.18)
        } else {
            out_drums
        };
        let out_other = if wide_fade {
            1. - ease((t - 0.30) / 0.65)
        } else if harmonic {
            1. - ease((t - 0.20) / 0.42)
        } else {
            (1. - ease((t - (tonal_pivot - w_other_out).max(0.)) / w_other_out)).sqrt()
        };
        let in_vox = ease((t - in_vox_span.0) / (in_vox_span.1 - in_vox_span.0).max(0.02));
        let in_drums = if !harmonic && !wide_fade {
            ease((t - (drum_pivot + 0.02)) / 0.20)
        } else {
            ease((t - 0.50) / 0.22)
        };
        let in_bass = if !harmonic && !wide_fade {
            ease((t - tonal_pivot) / 0.22)
        } else {
            in_drums
        };
        let in_other = if wide_fade {
            ease((t - 0.18) / 0.55)
        } else if harmonic {
            ease((t - 0.42) / 0.38)
        } else {
            ease((t - tonal_pivot) / w_other_in).sqrt()
        };
        let mut parts = [
            [out_vox, out_drums, out_other, out_bass],
            [in_vox, in_drums, in_other, in_bass],
        ];
        if let Some(response) = response {
            response.route(t, &mut parts);
        }
        let routed = crate::part_routing::route(parts);
        let (stem_out, stem_in) = (routed.stems[0], routed.stems[1]);
        trial.lanes.xfader.nodes.push((u, routed.crossfader));
        trial
            .lanes
            .gain_a
            .nodes
            .push((u, if i == steps { -96. } else { routed.gain_db }));
        trial.lanes.gain_b.nodes.push((u, trim + routed.gain_db));
        let (eq_low_a, eq_low_b, hp_span_b) = if let Some(r) = response {
            (db(1. - ease((t - r.drums + 0.07) / 0.15)), 0., r.drums)
        } else if !harmonic && !wide_fade {
            (
                -3. * ease((t - tonal_pivot) / 0.16),
                0.,
                tonal_pivot.max(0.25),
            )
        } else {
            (
                db(1. - ease((t - 0.25) / 0.25)),
                db(ease((t - 0.48) / 0.22)),
                0.48,
            )
        };
        trial.lanes.eq_a.low.nodes.push((u, eq_low_a));
        trial.lanes.eq_b.low.nodes.push((u, eq_low_b));
        trial.lanes.eq_a.mid.nodes.push((u, 0.));
        trial.lanes.eq_b.mid.nodes.push((u, 0.));
        trial
            .lanes
            .eq_a
            .high
            .nodes
            .push((u, -4. * ease((t - lp_start.max(0.35)) / 0.55)));
        trial.lanes.eq_b.high.nodes.push((u, 0.));
        let lp = 20000. * (1100. / 20000f32).powf(ease((t - lp_start) / lp_span));
        trial
            .lanes
            .filter_a
            .lp_hz
            .nodes
            .push((u, lp.clamp(900., 20000.)));
        trial
            .lanes
            .filter_b
            .hp_hz
            .nodes
            .push((u, 220. * (20. / 220f32).powf(ease(t / hp_span_b))));
        trial.lanes.fx_send_a.nodes.push((u, 0.));

        for s in 0..4 {
            stems.outgoing[s].nodes.push((u, stem_out[s]));
            stems.incoming[s].nodes.push((u, stem_in[s]));
        }
    }
    trial.handoff_bar = Some(mid_u);
    trial.stem_mix = Some(stems);
    trial.requires_stems = true;
    if let Some(s) = trial.summary.as_mut() {
        s.strategy = StrategyId::FilterSweep;
    }
    trial.stages = vec![
        MixStage {
            start_bar: 0.,
            end_bar: mid_u,
            label: "Strip outgoing rhythm into filter wash".into(),
        },
        MixStage {
            start_bar: mid_u,
            end_bar: n,
            label: "Establish incoming groove".into(),
        },
    ];
    crate::level::compensate(&mut trial, a, b);
    crate::level::sanitize(&mut trial);
    if (breath_routed || response.is_some()) && crate::level::worst_dip(&trial, a, b) > 9. {
        return None;
    }
    if !crate::foreground::preserved(&trial, ctx) {
        return None;
    }
    Some(trial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, SectionLabel, TonalFrame};

    #[test]
    fn silent_drums_and_vocals_do_not_make_an_outro_pad_safe_to_layer() {
        let pad = |id, pc| {
            let mut t = crate::stem_regressions::with_stems(crate::tests::track(
                id,
                120.,
                "8B",
                SectionLabel::Outro,
                32,
                0.05,
                0.15,
            ));
            for f in &mut t.stems.as_mut().unwrap().frames {
                f.vocal_activity = 0.;
                f.rms[0] = 0.;
                if f.start_sec < 2. {
                    f.rms[1] = 0.;
                }
            }
            let mut chroma = [0.; 12];
            chroma[pc] = 1.;
            for bar in &mut t.bars {
                bar.vocal_presence = 0.;
                bar.vocal_confidence = Some(0.);
                bar.chroma = chroma;
            }
            t.tonal_frames = vec![TonalFrame {
                start_sec: 0.,
                end_sec: 2.,
                chroma,
            }];
            t
        };
        let (a, b) = (pad(1, 0usize), pad(2, 1usize));
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        assert!(beatless(&a, 0., 2.));
        let allowed = |pitch| {
            let mut p = MixPlan {
                summary: Some(MixPlanSummary {
                    pair: (a.track_id, b.track_id),
                    strategy: StrategyId::DryCut,
                    length_bars: 1,
                    score: 0.,
                    used_fallback: true,
                }),
                t_out_a: 2.,
                clock: Polyline {
                    nodes: vec![(0., 0.), (1., 2.)],
                },
                outgoing_source: Polyline {
                    nodes: vec![(0., 0.), (1., 2.)],
                },
                ..Default::default()
            };
            p.lanes.pitch_b = Polyline::constant(pitch);
            expand(&mut p, &ctx, Technique::FilterBridge, false, true).is_some()
        };
        assert!(!allowed(0.));
        assert!(allowed(-1.));
    }

    #[test]
    fn breath_routed_tempo_pivot_wash_preserves_words_and_rejects_unbroken_vocals() {
        use mixless_protocol::{StemKind, StemNote, TransitionMode};
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            135.,
            "4B",
            SectionLabel::Outro,
            32,
            0.85,
            0.28,
        ));
        let mut b = crate::stem_regressions::with_stems(crate::tests::track(
            2,
            175.,
            "12B",
            SectionLabel::Breakdown,
            32,
            0.85,
            0.28,
        ));
        let bar_a = 240. / 135.;
        let dur = 4. * bar_a; // 4-bar bridge (~7.11s); outgoing phrase edge at midpoint, incoming single section
        a.sections = vec![mixless_protocol::Section {
            start_sec: 0.,
            end_sec: a.duration_sec,
            label: SectionLabel::Outro,
        }];
        b.sections = vec![mixless_protocol::Section {
            start_sec: 0.,
            end_sec: b.duration_sec,
            label: SectionLabel::Breakdown,
        }];
        a.phrase_boundaries.clear();
        b.phrase_boundaries.clear();

        // Outgoing A sings [0 .. 1.9s], then rests cleanly [2.0s .. dur]; real drum & synth bed present.
        {
            let sa = a.stems.as_mut().unwrap();
            sa.notes.clear();
            for f in &mut sa.frames {
                f.onset[1] = 0.65;
                f.rms[2] = 0.28;
                f.band_db[2] = [-18., -12., -14.];
                let sung = f.end_sec <= 1.85;
                f.vocal_activity = if sung { 0.85 } else { 0. };
                f.rms[0] = if sung { 0.20 } else { 0. };
                f.band_db[0] = if sung { [-24., -14., -18.] } else { [-85.; 3] };
            }
            sa.notes.push(StemNote {
                stem: StemKind::Vocals,
                start_sec: 0.05,
                end_sec: 1.80,
                midi: 60,
                confidence: 0.95,
            });
        }
        // Incoming B sings an early pickup [0 .. 3.6s] (muted!), rests cleanly [3.7s .. 5.2s],
        // and enters on a fresh line [5.3s .. dur + 4s].
        {
            let sb = b.stems.as_mut().unwrap();
            sb.notes.clear();
            for f in &mut sb.frames {
                f.onset[1] = 0.65;
                f.rms[2] = 0.28;
                f.band_db[2] = [-18., -12., -14.];
                let sung = f.end_sec <= 3.55 || f.start_sec >= 5.35;
                f.vocal_activity = if sung { 0.85 } else { 0. };
                f.rms[0] = if sung { 0.20 } else { 0. };
                f.band_db[0] = if sung { [-24., -14., -18.] } else { [-85.; 3] };
            }
            for (s, e) in [(0.05, 3.50), (5.40, dur + 4.)] {
                sb.notes.push(StemNote {
                    stem: StemKind::Vocals,
                    start_sec: s,
                    end_sec: e,
                    midi: 64,
                    confidence: 0.95,
                });
            }
        }
        for bar in &mut a.bars {
            bar.vocal_presence = if bar.end_sec <= 1.9 { 0.8 } else { 0. };
            bar.vocal_confidence = Some(bar.vocal_presence);
        }
        for bar in &mut b.bars {
            bar.vocal_presence = if bar.end_sec <= 3.6 || bar.start_sec >= 5.3 {
                0.8
            } else {
                0.
            };
            bar.vocal_confidence = Some(bar.vocal_presence);
        }

        let make_plan = || {
            let mut p = MixPlan {
                summary: Some(MixPlanSummary {
                    pair: (a.track_id, b.track_id),
                    strategy: StrategyId::PhraseBlend,
                    length_bars: 4,
                    score: 0.7,
                    used_fallback: false,
                }),
                t_in_a: 0.,
                t_out_a: dur,
                t_in_b: 0.,
                t_end_b: dur,
                transition_mode: Some(TransitionMode::PhraseBridge),
                clock: Polyline {
                    nodes: vec![(0., 0.), (4., dur)],
                },
                outgoing_source: Polyline {
                    nodes: vec![(0., 0.), (4., dur)],
                },
                incoming_source: Polyline {
                    nodes: vec![(0., 0.), (4., dur)],
                },
                ..Default::default()
            };
            p.lanes.rate_a = Polyline::constant(1.);
            p.lanes.rate_b = Polyline::constant(1.);
            for flt in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
                flt.lp_hz = Polyline::constant(20000.);
                flt.hp_hz = Polyline::constant(20.);
            }
            p
        };

        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let mut p = make_plan();
        assert!(
            expand(&mut p, &ctx, Technique::FilterBridge, false, true).is_some(),
            "breath-routed 4-bar cross-BPM bridge should succeed"
        );
        assert!(p.requires_stems);
        assert!(crate::foreground::preserved(&p, &ctx));
        let mix = p.stem_mix.as_ref().expect("stem mix");
        for step in 0..=64 {
            let u = 4. * step as f32 / 64.;
            let out_p = [0usize, 2, 3]
                .into_iter()
                .map(|s| mix.outgoing[s].sample(u))
                .fold(0f32, f32::max);
            let in_p = [0usize, 2, 3]
                .into_iter()
                .map(|s| mix.incoming[s].sample(u))
                .fold(0f32, f32::max);
            assert!(
                out_p * in_p <= 1e-4,
                "non-harmonic pitched stems must not overlap in tempo_pivot_wash at u={u}"
            );
        }

        // Counterexample: unbroken outgoing vocal across the entire 4-bar bridge is rejected.
        let mut unbroken_a = a.clone();
        let sa = unbroken_a.stems.as_mut().unwrap();
        for f in &mut sa.frames {
            f.vocal_activity = 0.95;
            f.rms[0] = 0.24;
            f.band_db[0] = [-22., -13., -17.];
        }
        sa.notes = vec![StemNote {
            stem: StemKind::Vocals,
            start_sec: 0.,
            end_sec: dur + 3.,
            midi: 60,
            confidence: 0.99,
        }];
        let bad_ctx = PlanContext {
            outgoing: &unbroken_a,
            ..ctx
        };
        let mut bad_p = make_plan();
        assert!(
            expand(&mut bad_p, &bad_ctx, Technique::FilterBridge, false, true).is_none(),
            "continuous unbroken outgoing vocal must never be cut by tempo_pivot_wash"
        );
    }
}
