//! Active beat-loop extension rescue: when a tempo-compatible track only has
//! a brief rhythmic post-peak window before EOF (not enough bars for a normal
//! blend), lock a clean 1- or 2-bar outgoing beat loop and build an 8- or 4-bar
//! beat-matched LoopOut blend instead of playing out to a dry EOF cut.
use super::*;

pub(super) fn rescue(ctx: &PlanContext<'_>, options: &PlannerOptions) -> Option<MixPlan> {
    if options.strategy.is_some()
        || user_range(ctx.cues_out, ctx.outgoing.sample_rate).is_some()
        || user_range(ctx.cues_in, ctx.incoming.sample_rate).is_some()
    {
        return None;
    }
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let (ga, gb) = (Grid(a), Grid(b));
    if ga.meter() != gb.meter() {
        return None;
    }
    let stem_pair = options.stem_playback && a.stems.is_some() && b.stems.is_some();
    let min_start = options
        .earliest_outgoing_sec
        .max(crate::drops::owed_peak(a, options.outgoing_entry_sec).map_or(0., |p| p.1));
    // Search outgoing phrase/downbeat points after the owed peak for a clean
    // 2-bar or 1-bar rhythmic loop that stays completely inside source bounds.
    let mut out_beats: Vec<f32> = points(a, ctx.cues_out, true, min_start)
        .into_iter()
        .filter(|&beat| {
            let sec = ga.sec(beat);
            sec >= min_start - 0.05
                && !crate::drops::inside_peak(a, sec)
                && crate::vocals::safe_exit(a, sec)
        })
        .collect();
    // Prefer earlier clean post-peak exits over the final fading bars.
    out_beats.sort_by(f32::total_cmp);

    let mut in_beats: Vec<f32> = points(b, ctx.cues_in, false, 0.)
        .into_iter()
        .filter(|&beat| {
            let bin = gb.sec(beat);
            crate::drops::entry_allowed(b, bin) && crate::vocals::safe_entry(b, bin)
        })
        .collect();
    in_beats.sort_by(f32::total_cmp);
    let mut best: Option<(f32, MixPlan)> = None;

    for &loop_start_beat in out_beats.iter().take(12) {
        let loop_start = ga.sec(loop_start_beat);
        for &(loop_bars, blend_bars) in &[(2.0f32, 8.0f32), (1.0f32, 4.0f32)] {
            let loop_end_beat = loop_start_beat + loop_bars * ga.meter();
            let loop_end = ga.sec(loop_end_beat);
            let loop_len = loop_end - loop_start;
            if loop_len < 0.8 || loop_end > a.duration_sec - 0.1 {
                continue;
            }
            if !grid_reliable(a, loop_start, loop_end) {
                continue;
            }
            // Loop material must be rhythmic and audible (never silence/fade).
            let loop_ok = a
                .bars
                .iter()
                .filter(|bar| bar.start_sec < loop_end - 0.01 && bar.end_sec > loop_start + 0.01)
                .all(|bar| {
                    bar.rms > 0.005
                        && bar.kick_salience >= 0.45
                        && (stem_pair || crate::vocals::risk(bar) < 0.4)
                });
            if !loop_ok {
                continue;
            }
            if stem_pair
                && !crate::vocals::chops(a, loop_start, loop_end)
                && (0..=4).any(|k| {
                    let ta = loop_start + (loop_end - loop_start).min(0.6) * k as f32 / 4.0;
                    crate::continuity::voice_active(a, ta) >= 0.28
                })
            {
                continue;
            }
            let bpm_a = ga.bpm(loop_start_beat) * ctx.offset_a.rate;
            if !(20.0..=400.0).contains(&bpm_a) {
                continue;
            }
            for &in_beat in in_beats.iter().take(10) {
                let bin = gb.sec(in_beat);
                let bpm_b = gb.bpm(in_beat) * ctx.offset_b.rate;
                let ratio = bpm_a / bpm_b;
                let factor = crate::grid::tempo_factor(ratio);
                let correction = ratio * factor;
                if (correction - 1.0).abs() > 0.08 {
                    continue;
                }
                let b_end_beat = in_beat + blend_bars * ga.meter() * factor;
                let b_end = gb.sec(b_end_beat);
                if b_end > b.duration_sec - 1.0 || !grid_reliable(b, bin, b_end) {
                    continue;
                }
                // Never bury an incoming peak under the loop.
                if crate::drops::peaks(b)
                    .iter()
                    .any(|p| p.0 >= bin - 0.05 && p.0 < b_end - 0.05)
                {
                    continue;
                }
                // Check harmonic compatibility; without stems require native match.
                let (key, shift, reliable) = crate::score::overlap_key_match(
                    a,
                    b,
                    (loop_start, loop_end),
                    (bin, b_end),
                    ctx.offset_a.pitch_semitones,
                    ctx.offset_b.pitch_semitones,
                )
                .unwrap_or_else(|| {
                    window_key_match(
                        a,
                        b,
                        loop_end,
                        bin,
                        ctx.offset_a.pitch_semitones,
                        ctx.offset_b.pitch_semitones,
                    )
                });
                let harmonic = reliable && key >= 0.85 && shift == 0.0;
                if !harmonic
                    && !stem_pair
                    && !percussion_only(a, loop_start, loop_end)
                    && !percussion_only(b, bin, b_end)
                {
                    continue;
                }
                let mid_b = gb.sec(in_beat + (blend_bars * 0.5) * ga.meter() * factor);
                if !feature(b, mid_b + 0.01).is_some_and(|f| f.kick_salience >= 0.35) {
                    continue;
                }
                if stem_pair
                    && !crate::vocals::chops(b, bin, b_end)
                    && (0..=8).any(|k| {
                        let tb = bin + (mid_b - bin).max(0.0) * k as f32 / 8.0;
                        crate::continuity::voice_active(b, tb) >= 0.28
                    })
                {
                    continue;
                }
                if !crate::energy::handoff_supported(a, b, loop_end, b_end) {
                    continue;
                }
                let start_src_frame = (loop_start * a.sample_rate as f32).round().max(0.) as u64;
                let length_src_frames = (loop_len * a.sample_rate as f32).round().max(1.) as u64;
                let max_frames = (a.duration_sec * a.sample_rate as f32).floor() as u64;
                if start_src_frame.saturating_add(length_src_frames) > max_frames {
                    continue;
                }
                // Prefer natural forward progression over a 1–2 bar stutter loop
                // whenever Track A genuinely has `blend_bars` of clean rhythmic
                // audio ending on an evidenced phrase exit.
                let full_end_beat = loop_start_beat + blend_bars * ga.meter();
                let full_end = ga.sec(full_end_beat);
                let forward_progression = stem_pair
                    && full_end <= a.duration_sec - 0.1
                    && grid_reliable(a, loop_start, full_end)
                    && !crate::drops::peaks(a)
                        .iter()
                        .any(|p| p.0 < full_end - 0.05 && p.1 > loop_start + 0.05)
                    && crate::phrasing::exit_boundary(a, full_end)
                    && crate::vocals::safe_exit(a, full_end)
                    && crate::energy::handoff_supported(a, b, full_end, b_end)
                    && a.bars
                        .iter()
                        .filter(|bar| {
                            bar.start_sec < full_end - 0.01 && bar.end_sec > loop_start + 0.01
                        })
                        .all(|bar| bar.rms > 0.004 && bar.kick_salience >= 0.35);
                // Build exact monotonic clock, unwrapped source_a, and synced source_b.
                let mut lanes = neutral();
                lanes.rate_a.nodes.clear();
                lanes.rate_b.nodes.clear();
                lanes.pitch_a = Polyline::constant(ctx.offset_a.pitch_semitones);
                lanes.pitch_b = Polyline::constant(ctx.offset_b.pitch_semitones);
                let mut clock = Polyline::default();
                let mut source_a = Polyline::default();
                let mut source_b = Polyline::default();
                let mut master = Polyline::default();
                let steps = blend_bars as usize * 64;
                let mut wall = 0.0f64;
                let loop_period_sec = loop_len as f64;
                let rate_a = ctx.offset_a.rate;
                let bar_sec_a = loop_period_sec / loop_bars as f64;
                let mut prev_src_a = loop_start as f64;
                let mut ok_rates = true;
                for j in 0..=steps {
                    let u = j as f32 / 64.0;
                    let src_a = if forward_progression {
                        ga.sec(loop_start_beat + u * ga.meter()) as f64
                    } else {
                        loop_start as f64 + u as f64 * bar_sec_a
                    };
                    if j > 0 {
                        let ds = (src_a - prev_src_a).max(1e-6);
                        wall += ds / rate_a as f64;
                    }
                    prev_src_a = src_a;
                    let bb = in_beat + u * ga.meter() * factor;
                    let rb = bpm_a * factor / gb.bpm(bb);
                    if !(0.5..=2.0).contains(&rb)
                        || !(0.88..=1.12).contains(&(rb / ctx.offset_b.rate))
                    {
                        ok_rates = false;
                        break;
                    }
                    clock.nodes.push((u, wall as f32));
                    source_a.nodes.push((u, src_a as f32));
                    source_b.nodes.push((u, gb.sec(bb)));
                    master.nodes.push((u, bpm_a));
                    lanes.rate_a.nodes.push((u, rate_a));
                    lanes.rate_b.nodes.push((u, rb));
                }
                if !ok_rates {
                    continue;
                }
                if !forward_progression {
                    lanes.loop_a = Some(mixless_protocol::LoopOp {
                        start_src_frame,
                        length_bars: loop_bars as u16,
                        on_bar: 0.0,
                        off_bar: blend_bars,
                        length_src_frames,
                    });
                }
                let handoff = blend_bars * 0.5;
                lanes::shape(
                    &mut lanes,
                    true,
                    false,
                    blend_bars,
                    handoff,
                    0.0,
                    true,
                    ga.meter(),
                    0.0,
                    0.0,
                    0.0,
                    bpm_a,
                    Technique::LoopOut,
                    stem_pair,
                );
                let map = if factor == 1.0 {
                    BarMap::OneToOne
                } else {
                    BarMap::TwoToOne {
                        outgoing_is_double: factor == 0.5,
                    }
                };
                let exit_sec = if forward_progression {
                    full_end
                } else {
                    loop_end
                };
                let skipped_major = crate::drops::skipped(b, bin);
                let extra_peaks = crate::drops::peaks(b)
                    .iter()
                    .filter(|p| p.1 <= bin + 0.05)
                    .count()
                    .saturating_sub(skipped_major);
                let late_excess = (bin / b.duration_sec.max(1.0) - 0.45).max(0.0);
                let rank_score = (if forward_progression { 0.38 } else { 0.32 })
                    + 0.05 * crate::score::applied_key_score(key, shift, 0.)
                    + 0.03 * (blend_bars / 8.0)
                    - crate::drops::penalty(a, exit_sec, options.outgoing_entry_sec) * 0.5
                    - 0.06 * skipped_major as f32
                    - 0.03 * extra_peaks as f32
                    - 0.12 * late_excess;
                let stages = if forward_progression {
                    vec![
                        mixless_protocol::MixStage {
                            start_bar: 0.0,
                            end_bar: handoff,
                            label: "Strip outgoing melody".into(),
                        },
                        mixless_protocol::MixStage {
                            start_bar: handoff,
                            end_bar: handoff + 0.25,
                            label: "Bass exchange".into(),
                        },
                        mixless_protocol::MixStage {
                            start_bar: handoff + 0.25,
                            end_bar: blend_bars,
                            label: "Establish incoming track".into(),
                        },
                    ]
                } else {
                    vec![
                        mixless_protocol::MixStage {
                            start_bar: 0.0,
                            end_bar: handoff,
                            label: "Loop outgoing phrase".into(),
                        },
                        mixless_protocol::MixStage {
                            start_bar: handoff,
                            end_bar: handoff + 0.25,
                            label: "Bass exchange".into(),
                        },
                        mixless_protocol::MixStage {
                            start_bar: handoff + 0.25,
                            end_bar: blend_bars,
                            label: "Release outgoing loop".into(),
                        },
                    ]
                };
                let mut plan = MixPlan {
                    source_sample_rates: [a.sample_rate, b.sample_rate],
                    stem_mix: None,
                    six_stem_mix: None,
                    stages,
                    summary: Some(MixPlanSummary {
                        pair: (a.track_id, b.track_id),
                        strategy: if forward_progression {
                            S::StemSwap
                        } else {
                            S::LoopOut
                        },
                        score: rank_score
                            .clamp(0.22, if forward_progression { 0.50 } else { 0.44 }),
                        used_fallback: false,
                        length_bars: blend_bars as u16,
                    }),
                    incoming_offset_end: mixless_protocol::PerformanceOffset {
                        rate: lanes.rate_b.sample(blend_bars),
                        pitch_semitones: ctx.offset_b.pitch_semitones,
                    },
                    outgoing_offset: ctx.offset_a,
                    bar_map: map,
                    t_in_a: loop_start,
                    t_out_a: exit_sec,
                    t_in_b: bin,
                    t_end_b: b_end,
                    clock,
                    incoming_source: source_b,
                    outgoing_source: source_a,
                    incoming_start_bar: 0.0,
                    transition_mode: Some(TransitionMode::BeatBlend),
                    master_bpm: master,
                    lanes,
                    handoff_bar: Some(handoff),
                    literal_half_double: false,
                    failure_reason: None,
                    requires_stems: stem_pair && (!harmonic || forward_progression),
                    send_fx: None,
                    insert_a: None,
                    drum_build: None,
                    incoming_varispeed: false,
                };
                if stem_pair {
                    crate::stem_mix::loop_out(&mut plan);
                    // Avoid double-kit flamming on rescued loops (especially fast
                    // breakbeat/DnB): let A's loop drive until the bar before handoff,
                    // then swap drums cleanly alongside the bass exchange.
                    if let Some(mix) = plan.stem_mix.as_mut() {
                        let tease = (handoff - 1.0).max(0.25);
                        mix.outgoing[mixless_protocol::StemKind::Drums.index()] = Polyline {
                            nodes: vec![
                                (0.0, 1.0),
                                (handoff, 1.0),
                                ((handoff + 0.25).min(blend_bars), 0.15),
                                (blend_bars, 0.0),
                            ],
                        };
                        mix.incoming[mixless_protocol::StemKind::Drums.index()] = Polyline {
                            nodes: vec![
                                (0.0, 0.0),
                                (tease, 0.25),
                                (handoff, 1.0),
                                (blend_bars, 1.0),
                            ],
                        };
                    }
                }
                crate::level::sanitize(&mut plan);
                if !crate::foreground::preserved(&plan, ctx) {
                    continue;
                }
                let merit = crate::experience::merit(&plan, a, b);
                if best.as_ref().is_none_or(|(old, _)| merit > *old) {
                    best = Some((merit, plan));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{PhraseBoundary, Section, SectionLabel as L};

    #[test]
    fn loop_extend_rescues_short_post_drop_outro_and_rejects_tempo_gaps() {
        let bar = 240.0 / 128.0;
        let mut a = crate::tests::track(1, 128.0, "8A", L::Drop, 34, 0.85, 0.25);
        a.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 32.0 * bar,
                label: L::Drop,
            },
            Section {
                start_sec: 32.0 * bar,
                end_sec: 34.0 * bar,
                label: L::Outro,
            },
        ];
        a.phrase_boundaries = vec![PhraseBoundary {
            time_sec: 32.0 * bar,
            confidence: 0.9,
            novelty: 0.5,
        }];
        let mut b = crate::tests::track(2, 128.0, "8A", L::Intro, 48, 0.8, 0.25);
        b.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 16.0 * bar,
                label: L::Intro,
            },
            Section {
                start_sec: 16.0 * bar,
                end_sec: 48.0 * bar,
                label: L::Drop,
            },
        ];
        b.phrase_boundaries = vec![
            PhraseBoundary {
                time_sec: 0.0,
                confidence: 0.9,
                novelty: 0.4,
            },
            PhraseBoundary {
                time_sec: 16.0 * bar,
                confidence: 0.9,
                novelty: 0.5,
            },
        ];
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let plan =
            rescue(&ctx, &PlannerOptions::default()).expect("2-bar outro rescues to LoopOut");
        assert_eq!(plan.summary.as_ref().unwrap().strategy, S::LoopOut);
        assert!(plan.lanes.loop_a.is_some());
        assert!(plan.t_out_a <= a.duration_sec + 0.001);
        assert!(plan
            .outgoing_source
            .nodes
            .windows(2)
            .all(|w| w[1].1 > w[0].1));

        // Counterexample: incompatible tempo gap (>8%) must not rescue.
        let slow = crate::tests::track(3, 100.0, "8A", L::Intro, 48, 0.8, 0.25);
        let gap_ctx = PlanContext {
            incoming: &slow,
            ..ctx
        };
        assert!(rescue(&gap_ctx, &PlannerOptions::default()).is_none());
    }

    #[test]
    fn stem_loop_extend_never_chops_outgoing_word_or_unmutes_incoming_word_mid_phrase() {
        let bar = 240.0 / 128.0;
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            128.0,
            "8A",
            L::Drop,
            34,
            0.85,
            0.25,
        ));
        a.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 32.0 * bar,
                label: L::Drop,
            },
            Section {
                start_sec: 32.0 * bar,
                end_sec: 34.0 * bar,
                label: L::Outro,
            },
        ];
        a.phrase_boundaries = vec![PhraseBoundary {
            time_sec: 32.0 * bar,
            confidence: 0.9,
            novelty: 0.5,
        }];
        for f in &mut a.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.0;
            f.rms[0] = 0.0;
        }
        let mut b = crate::stem_regressions::with_stems(crate::tests::track(
            2,
            128.0,
            "8A",
            L::Intro,
            48,
            0.8,
            0.25,
        ));
        b.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 16.0 * bar,
                label: L::Intro,
            },
            Section {
                start_sec: 16.0 * bar,
                end_sec: 48.0 * bar,
                label: L::Drop,
            },
        ];
        b.phrase_boundaries = vec![PhraseBoundary {
            time_sec: 0.0,
            confidence: 0.9,
            novelty: 0.5,
        }];
        for f in &mut b.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.0;
            f.rms[0] = 0.0;
        }
        let opts = PlannerOptions {
            stem_playback: true,
            ..Default::default()
        };
        let clean_ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        assert!(
            rescue(&clean_ctx, &opts).is_some(),
            "instrumental stem pair rescues cleanly"
        );

        // Counterexample 1: outgoing singer active across loop_start (32*bar) must not be chopped at u=0.25.
        let mut sung_a = a.clone();
        for f in &mut sung_a.stems.as_mut().unwrap().frames {
            if f.end_sec > 31.5 * bar && f.start_sec < 33.5 * bar {
                f.vocal_activity = 0.95;
                f.rms[0] = 0.18;
            }
        }
        let chop_ctx = PlanContext {
            outgoing: &sung_a,
            ..clean_ctx
        };
        assert!(
            rescue(&chop_ctx, &opts).is_none(),
            "must not chop active outgoing vocal 1 beat into loop_start"
        );

        // Counterexample 2: incoming singer singing across the muted/unmuting midpoint must not be muted/revealed mid-word.
        let mut sung_b = b.clone();
        for f in &mut sung_b.stems.as_mut().unwrap().frames {
            if f.start_sec >= 1.0 * bar && f.end_sec <= 6.0 * bar {
                f.vocal_activity = 0.95;
                f.rms[0] = 0.18;
            }
        }
        let mid_reveal_ctx = PlanContext {
            incoming: &sung_b,
            ..clean_ctx
        };
        assert!(
            rescue(&mid_reveal_ctx, &opts).is_none(),
            "must not mute incoming lyrics across first half and unmute mid-phrase"
        );
    }

    #[test]
    fn loop_extend_reaches_post_peak_exit_after_many_peak_phrases_and_marks_cross_key_stems() {
        let bar = 240.0 / 128.0;
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            128.0,
            "8A",
            L::Drop,
            58,
            0.85,
            0.25,
        ));
        a.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 56.0 * bar,
                label: L::Drop,
            },
            Section {
                start_sec: 56.0 * bar,
                end_sec: 58.0 * bar,
                label: L::Outro,
            },
        ];
        // Populate >12 phrase boundaries inside the Peak/Drop before the post-peak Outro at bar 56.
        a.phrase_boundaries = (1..=14)
            .map(|k| PhraseBoundary {
                time_sec: (k * 4) as f32 * bar,
                confidence: 0.9,
                novelty: 0.5,
            })
            .collect();
        a.mix_regions.clear();
        for f in &mut a.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.0;
            f.rms[0] = 0.0;
            f.band_db[0] = [-120.0; 3];
        }

        let mut b_cross = crate::stem_regressions::with_stems(crate::tests::track(
            2,
            128.0,
            "2B",
            L::Intro,
            56,
            0.8,
            0.25,
        ));
        b_cross.mix_regions.clear();
        b_cross.sections = vec![
            Section {
                start_sec: 0.0,
                end_sec: 24.0 * bar,
                label: L::Verse,
            },
            Section {
                start_sec: 24.0 * bar,
                end_sec: 40.0 * bar,
                label: L::Intro,
            },
            Section {
                start_sec: 40.0 * bar,
                end_sec: 56.0 * bar,
                label: L::Drop,
            },
        ];
        // Populate >10 sung Verse phrase markers before the clean instrumental entry at bar 24.
        b_cross.phrase_boundaries = (0..11)
            .map(|k| PhraseBoundary {
                time_sec: (k * 2) as f32 * bar,
                confidence: 0.9,
                novelty: 0.5,
            })
            .chain(std::iter::once(PhraseBoundary {
                time_sec: 24.0 * bar,
                confidence: 0.9,
                novelty: 0.5,
            }))
            .collect();
        for f in &mut b_cross.stems.as_mut().unwrap().frames {
            if f.end_sec <= 23.0 * bar {
                f.vocal_activity = 0.95;
                f.rms[0] = 0.18;
            } else {
                f.vocal_activity = 0.0;
                f.rms[0] = 0.0;
                f.band_db[0] = [-120.0; 3];
            }
            // F# major chroma ("2B") so overlap_key_match sees a real cross-key pair against "8A".
            f.note_chroma = std::array::from_fn(|p| if p == 6 { 1.0 } else { 0.0 });
        }
        for bar_feat in &mut b_cross.bars {
            if bar_feat.end_sec <= 24.0 * bar {
                bar_feat.section = L::Verse;
                bar_feat.vocal_presence = 0.9;
                bar_feat.vocal_confidence = Some(0.9);
            } else if bar_feat.end_sec <= 40.0 * bar {
                bar_feat.section = L::Intro;
            } else {
                bar_feat.section = L::Drop;
            }
        }

        let opts = PlannerOptions {
            stem_playback: true,
            ..Default::default()
        };
        let cross_ctx = PlanContext {
            outgoing: &a,
            incoming: &b_cross,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let cross_plan = rescue(&cross_ctx, &opts)
            .expect("must not exhaust candidate budget on >12 peak phrases before post-peak exit");
        assert_eq!(cross_plan.summary.as_ref().unwrap().strategy, S::LoopOut);
        assert!((cross_plan.t_in_a - 56.0 * bar).abs() < 0.05);
        assert!((cross_plan.t_in_b - 24.0 * bar).abs() < 0.05);
        assert!(
            cross_plan.requires_stems,
            "cross-key LoopOut relies on stem bass separation and must set requires_stems"
        );

        // Counterexample: same-key stemless pair rescues without requiring stems.
        let mut a_no_stems = a.clone();
        a_no_stems.stems = None;
        a_no_stems.tonal_frames = Vec::new();
        let mut b_same_key = b_cross.clone();
        b_same_key.camelot = Some("8A".into());
        b_same_key.stems = None;
        b_same_key.tonal_frames = Vec::new();
        let same_ctx = PlanContext {
            outgoing: &a_no_stems,
            incoming: &b_same_key,
            ..cross_ctx
        };
        let same_plan = rescue(&same_ctx, &PlannerOptions::default())
            .expect("same-key stemless pair still rescues");
        assert!(!same_plan.requires_stems);
    }
}
