use super::*;
use mixless_protocol::{MixPlanSummary, SectionLabel, StemKind, StemNote, TransitionMode};

#[test]
fn shared_powers_preserve_original_sampling_and_float_operations() {
    fn original(t: &TrackAnalysis, sec: f32, width: f32) -> Option<([[f32; 3]; 4], f32, [f32; 3])> {
        let meters = t.stems.as_ref()?;
        let mut bands = [[0.; 3]; 4];
        let mut voice = 0f32;
        let mut onset = [0f32; 3];
        for i in 0..5 {
            let s = (sec + (i as f32 / 4. - 0.5) * width).clamp(0., t.duration_sec - 0.001);
            let f = meters.frame_at(s)?;
            voice = voice.max(f.vocal_activity);
            for part in 0..3 {
                onset[part] = onset[part].max(f.onset[part]);
                for band in 0..3 {
                    let target = if part == 2 && band == 0 { 3 } else { part };
                    bands[target][band] += 10f32.powf(f.band_db[part][band] / 10.) / 5.;
                }
            }
        }
        Some((bands, voice, onset))
    }
    let (mut a, b, _) = fixture();
    for (i, f) in a.stems.as_mut().unwrap().frames.iter_mut().enumerate() {
        for (j, db) in f.band_db.iter_mut().flatten().enumerate() {
            *db = -90. + ((i * 17 + j * 23) % 900) as f32 / 10.;
        }
    }
    a.stems.as_mut().unwrap().frames.remove(17);
    let mut missing = b.clone();
    missing.stems = None;
    let bits = |(power, voice, onset): ([[f32; 3]; 4], f32, [f32; 3])| {
        (
            power.map(|p| p.map(f32::to_bits)),
            voice.to_bits(),
            onset.map(f32::to_bits),
        )
    };
    for scoped in [false, true] {
        let evidence = crate::level::evidence::Evidence::new(&a, &b);
        let _scope = scoped.then(|| evidence.enter());
        for t in [&a, &b, &missing] {
            for sec in [-1., 0., 0.125, 2., 4.25, 20., t.duration_sec, f32::NAN] {
                for width in [0., 0.2, 1., 3.] {
                    assert_eq!(
                        powers(t, sec, width).map(bits),
                        original(t, sec, width).map(bits),
                        "scoped={scoped}, time={sec}, width={width}"
                    );
                }
            }
        }
    }
}

fn fixture() -> (TrackAnalysis, TrackAnalysis, MixPlan) {
    let mut a = crate::stem_regressions::with_stems(crate::tests::track(
        1,
        100.,
        "8A",
        SectionLabel::Outro,
        64,
        0.8,
        0.3,
    ));
    let mut b = crate::stem_regressions::with_stems(crate::tests::track(
        2,
        178.,
        "8A",
        SectionLabel::Intro,
        64,
        0.8,
        0.3,
    ));
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.;
            f.band_db[0] = [-65.; 3];
        }
        for bar in &mut t.bars {
            bar.vocal_presence = 0.;
            bar.vocal_confidence = Some(0.);
        }
    }
    let line = |start, end| Polyline {
        nodes: vec![(0., start), (4., end)],
    };
    let mut p = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::PhraseBlend,
            score: 0.8,
            used_fallback: false,
            length_bars: 4,
        }),
        clock: line(0., 9.6),
        outgoing_source: line(0., 9.6),
        incoming_source: line(0., 9.6),
        t_in_a: 0.,
        t_out_a: 9.6,
        t_in_b: 0.,
        t_end_b: 9.6,
        transition_mode: Some(TransitionMode::PhraseBridge),
        ..Default::default()
    };
    p.lanes.rate_a = Polyline::constant(1.);
    p.lanes.rate_b = Polyline::constant(1.);
    (a, b, p)
}
fn run(a: &TrackAnalysis, b: &TrackAnalysis, p: &mut MixPlan, harmonic: bool) -> Option<()> {
    arrange(
        p,
        &PlanContext {
            outgoing: a,
            incoming: b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        },
        harmonic,
    )
}

#[test]
fn separated_rhythm_and_keys_have_exact_boundaries_and_neutral_endpoints() {
    for harmonic in [false, true] {
        let (a, b, mut p) = fixture();
        run(&a, &b, &mut p, harmonic).unwrap();
        let s = p.stem_mix.as_ref().unwrap();
        for part in 0..4 {
            assert_eq!(s.outgoing[part].sample(0.), 1.);
            assert_eq!(s.incoming[part].sample(0.), 0.);
            assert_eq!(s.outgoing[part].sample(4.), 0.);
            assert_eq!(s.incoming[part].sample(4.), 1.);
            for (d, line, beat) in [
                (0, &s.outgoing[part], 0.6),
                (1, &s.incoming[part], 60. / 178.),
            ] {
                for w in line.nodes.windows(2) {
                    let dt = p.clock.sample(w[1].0) - p.clock.sample(w[0].0);
                    // The crossfader now carries the common envelope. Test
                    // the routed amplitude, not a silent channel's stem knob.
                    let heard = |u: f32, stem: f32| {
                        let x = p.lanes.xfader.sample(u);
                        let cross = if d == 0 {
                            ((1. - x) / 2.).sqrt()
                        } else {
                            ((1. + x) / 2.).sqrt()
                        };
                        let gain = if d == 0 {
                            p.lanes.gain_a.sample(u)
                        } else {
                            p.lanes.gain_b.sample(u)
                        };
                        stem * cross * 10f32.powf(gain / 20.)
                    };
                    assert!(
                        (heard(w[1].0, w[1].1) - heard(w[0].0, w[0].1)).abs() * beat
                            <= dt * 1.2 + 0.011
                    );
                }
            }
        }
        for i in 0..=4096 {
            let u = 4. * i as f32 / 4096.;
            for part in [1, 3] {
                assert!(s.outgoing[part].sample(u) * s.incoming[part].sample(u) <= 0.0001);
            }
            if !harmonic {
                let a = [0, 2, 3]
                    .map(|s0| s.outgoing[s0].sample(u))
                    .into_iter()
                    .fold(0., f32::max);
                let b = [0, 2, 3]
                    .map(|s0| s.incoming[s0].sample(u))
                    .into_iter()
                    .fold(0., f32::max);
                assert!(a * b <= 0.0001);
            }
        }
        assert_eq!(p.lanes.gain_a.sample(0.), 0.);
        assert_eq!(p.lanes.gain_a.sample(4.), -96.);
        assert_eq!(p.lanes.gain_b.sample(4.), 0.);
        for eq in [&p.lanes.eq_a, &p.lanes.eq_b] {
            for line in [&eq.low, &eq.mid, &eq.high] {
                assert_eq!(line.sample(0.), 0.);
                assert_eq!(line.sample(4.), 0.);
                for w in line.nodes.windows(2) {
                    let dt = p.clock.sample(w[1].0) - p.clock.sample(w[0].0);
                    assert!((w[1].1 - w[0].1).abs() <= dt + 0.0001);
                }
            }
        }
        assert!(p.handoff_bar.unwrap() > 0.5);
        assert!(crate::level::worst_dip(&p, &a, &b) < 9.);
    }
}

#[test]
fn source_energy_changes_the_schedules_without_changing_the_transition_name() {
    let (a, b, mut plain) = fixture();
    run(&a, &b, &mut plain, true).unwrap();
    let mut late = b.clone();
    for f in &mut late.stems.as_mut().unwrap().frames {
        if f.start_sec < 5. {
            f.band_db[1] = [-70.; 3];
        } else {
            f.band_db[2] = [-70.; 3];
        }
    }
    let (_, _, mut changed) = fixture();
    run(&a, &late, &mut changed, true).unwrap();
    let x = plain.stem_mix.unwrap();
    let y = changed.stem_mix.unwrap();
    assert_ne!(x.incoming[1].nodes, y.incoming[1].nodes);
    assert_ne!(x.outgoing[2].nodes, y.outgoing[2].nodes);
    assert_ne!(y.incoming[1].nodes, y.incoming[2].nodes);
}

#[test]
fn common_gain_does_not_choose_a_different_handover() {
    let (a, b, template) = fixture();
    let mut base = template.clone();
    run(&a, &b, &mut base, true).unwrap();
    for gain in [0.25f32, 2.] {
        let (mut a, mut b, mut p) = (a.clone(), b.clone(), template.clone());
        for t in [&mut a, &mut b] {
            for f in &mut t.stems.as_mut().unwrap().frames {
                for band in f.band_db.iter_mut().flatten() {
                    *band += 20. * gain.log10();
                }
                for rms in &mut f.rms {
                    *rms *= gain;
                }
            }
        }
        run(&a, &b, &mut p, true).unwrap();
        assert!((p.handoff_bar.unwrap() - base.handoff_bar.unwrap()).abs() < 1e-5);
        for (a, b) in p
            .stem_mix
            .unwrap()
            .incoming
            .iter()
            .zip(&base.stem_mix.as_ref().unwrap().incoming)
        {
            for u in [0., 0.5, 1., 2., 3., 4.] {
                assert!((a.sample(u) - b.sample(u)).abs() < 1e-4);
            }
        }
    }
}

#[test]
fn no_bed_missing_stems_and_a_crossing_sung_note_are_not_authority_to_mix() {
    let (mut a, b, mut p) = fixture();
    a.stems = None;
    assert!(run(&a, &b, &mut p, true).is_none());
    let (mut a, mut b, mut p) = fixture();
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.band_db[0] = [-100.; 3];
            f.band_db[2] = [-100.; 3];
        }
    }
    assert!(
        run(&a, &b, &mut p, true).is_none(),
        "a drum-only gap has no tonal bed"
    );
    let (mut a, b, mut p) = fixture();
    let stem = a.stems.as_mut().unwrap();
    for f in &mut stem.frames {
        f.vocal_activity = 1.;
        f.rms[0] = 0.3;
    }
    stem.notes.push(StemNote {
        stem: StemKind::Vocals,
        start_sec: 0.,
        end_sec: 20.,
        midi: 60,
        confidence: 0.99,
    });
    assert!(
        run(&a, &b, &mut p, true).is_none(),
        "never cut a sustained word to fit the bridge"
    );
}

#[test]
fn muting_drums_does_not_make_a_plucked_foreground_beatless() {
    let (mut a, mut b, p) = fixture();
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.onset = [1.; 3];
        }
    }
    assert!(run(&a, &b, &mut p.clone(), true).is_none());
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.onset[2] = 0.;
        }
    }
    assert!(run(&a, &b, &mut p.clone(), true).is_some());
}

#[test]
fn prepared_cost_and_neon_gains_match_scalar_reference_bit_for_bit() {
    let duration = 12.;
    let frames: Vec<Frame> = (0..=64)
        .map(|i| {
            let sec = duration * i as f32 / 64.;
            let p = 0.01 + (i % 7) as f32 * 0.005;
            Frame {
                sec,
                u: i as f32 / 8.,
                bands: [[[p, p * 0.8, p * 0.6]; 4], [[p * 1.1, p * 0.7, p * 0.5]; 4]],
                voice: [if i < 20 { 0.6 } else { 0. }, if i > 40 { 0.6 } else { 0. }],
                onset: [[0.1, 0.5, 0.2], [0.2, 0.5, 0.1]],
            }
        })
        .collect();
    let shape: Shape = [
        [
            Fade {
                start: 2.0,
                end: 4.0,
            },
            Fade {
                start: 4.0,
                end: 6.0,
            },
            Fade {
                start: 3.0,
                end: 7.0,
            },
            Fade {
                start: 5.0,
                end: 5.0,
            },
        ],
        [
            Fade {
                start: 4.5,
                end: 6.5,
            },
            Fade {
                start: 6.0,
                end: 8.0,
            },
            Fade {
                start: 5.0,
                end: 9.0,
            },
            Fade {
                start: 5.5,
                end: 7.5,
            },
        ],
    ];
    for f in &frames {
        let fast = gains(&shape, f.sec);
        let scalar = gains_scalar(&shape, f.sec);
        for d in 0..2 {
            for s in 0..4 {
                assert_eq!(fast[d][s].to_bits(), scalar[d][s].to_bits());
            }
        }
    }
    let prepared = PreparedCost::new(&frames).unwrap();
    for harmonic in [false, true] {
        let expected = cost(&frames, &shape, harmonic);
        let actual = prepared.score(&shape, harmonic, f32::INFINITY);
        assert_eq!(actual.map(f32::to_bits), expected.map(f32::to_bits));
        if let Some(c) = expected {
            assert_eq!(
                prepared
                    .score(&shape, harmonic, (c + 0.01) * frames.len() as f32)
                    .map(f32::to_bits),
                Some(c.to_bits())
            );
            assert!(prepared
                .score(&shape, harmonic, (c - 0.01).max(0.) * frames.len() as f32)
                .is_none());
        }
    }
}

#[test]
fn non_harmonic_multi_section_bridge_uses_note_windows_instead_of_starving_incoming() {
    let (mut a, mut b, mut p) = fixture();
    a.camelot = Some("5B".into());
    b.camelot = Some("2B".into());
    let bar_a = 240. / 100.;
    let bar_b = 240. / 178.;
    a.sections = vec![
        mixless_protocol::Section {
            start_sec: 0.,
            end_sec: 56. * bar_a,
            label: SectionLabel::Drop,
        },
        mixless_protocol::Section {
            start_sec: 56. * bar_a,
            end_sec: 64. * bar_a,
            label: SectionLabel::Outro,
        },
    ];
    b.sections = vec![
        mixless_protocol::Section {
            start_sec: 0.,
            end_sec: 16. * bar_b,
            label: SectionLabel::Intro,
        },
        mixless_protocol::Section {
            start_sec: 16. * bar_b,
            end_sec: 64. * bar_b,
            label: SectionLabel::Drop,
        },
    ];
    a.phrase_boundaries = vec![mixless_protocol::PhraseBoundary {
        time_sec: 56. * bar_a,
        confidence: 0.9,
        novelty: 0.5,
    }];
    b.phrase_boundaries = vec![
        mixless_protocol::PhraseBoundary {
            time_sec: 0.,
            confidence: 0.9,
            novelty: 0.4,
        },
        mixless_protocol::PhraseBoundary {
            time_sec: 4. * bar_b,
            confidence: 0.8,
            novelty: 0.,
        },
        mixless_protocol::PhraseBoundary {
            time_sec: 16. * bar_b,
            confidence: 0.9,
            novelty: 0.5,
        },
    ];
    let rest_lo = 59.2 * bar_a;
    let rest_hi = 60.4 * bar_a;
    for f in &mut a.stems.as_mut().unwrap().frames {
        if f.start_sec >= rest_lo && f.end_sec <= rest_hi {
            f.rms[2] = 0.01;
            f.band_db[2] = [-60.; 3];
        } else if f.start_sec >= 58. * bar_a {
            f.rms[2] = 0.25;
        }
    }
    for (s, e, m) in [
        (58.0, 58.35, 60),
        (58.4, 58.75, 63),
        (58.8, 59.2, 67),
        (60.4, 62.0, 63),
    ] {
        a.stems.as_mut().unwrap().notes.push(StemNote {
            stem: StemKind::Instruments,
            start_sec: s * bar_a,
            end_sec: e * bar_a,
            midi: m,
            confidence: 0.9,
        });
    }
    let out_start = 58. * bar_a;
    let out_end = 64. * bar_a;
    let dur = out_end - out_start;
    p.summary.as_mut().unwrap().length_bars = 6;
    p.t_in_a = out_start;
    p.t_out_a = out_end;
    p.t_in_b = 0.;
    p.t_end_b = dur;
    p.clock = Polyline {
        nodes: vec![(0., 0.), (6., dur)],
    };
    p.outgoing_source = Polyline {
        nodes: vec![(0., out_start), (6., out_end)],
    };
    p.incoming_source = Polyline {
        nodes: vec![(0., 0.), (6., dur)],
    };
    assert!(
        run(&a, &b, &mut p, false).is_some(),
        "non-harmonic multi-section bridge should fit note windows instead of starving d=1"
    );
}

#[test]
fn staggered_vocal_breaths_fit_non_simultaneous_cross_bpm_phrase_bridge_without_tonal_overlap() {
    for gain in [0.25f32, 1.0, 2.5] {
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            95.,
            "4B",
            SectionLabel::Outro,
            64,
            0.85,
            0.3 * gain,
        ));
        let mut b = crate::stem_regressions::with_stems(crate::tests::track(
            2,
            180.,
            "12B",
            SectionLabel::Breakdown,
            64,
            0.85,
            0.3 * gain,
        ));
        let dur = 3. * (240. / 95.); // ~7.58s (3 outgoing bars at 95 BPM; 1 bar = 2.53s)
        let gain_db = 20. * gain.log10();
        // Outgoing A breathes in [2.55s .. 4.65s], singing [0..2.5s] and [4.7s..dur].
        // Incoming B breathes in [5.0s .. 6.55s], singing [0..4.95s] and [6.6s..dur].
        // Across [4.7s .. 4.95s] BOTH singers are actively singing — zero simultaneous breath!
        {
            let sa = a.stems.as_mut().unwrap();
            sa.notes.clear();
            for f in &mut sa.frames {
                let sung = f.end_sec <= 2.50 || (f.start_sec >= 4.70 && f.start_sec <= dur + 2.);
                f.vocal_activity = if sung { 0.88 } else { 0. };
                f.rms[0] = if sung { 0.10 * gain } else { 0. };
                f.band_db[0] = if sung {
                    [-30. + gain_db, -20. + gain_db, -24. + gain_db]
                } else {
                    [-85.; 3]
                };
                f.rms[1] *= gain;
                f.rms[2] = 0.30 * gain;
                for db in &mut f.band_db[1] {
                    *db += gain_db;
                }
                f.band_db[2] = [-19. + gain_db, -10.5 + gain_db, -12.5 + gain_db];
            }
            for (s, e) in [(0.05, 2.45), (4.75, dur + 1.5)] {
                sa.notes.push(StemNote {
                    stem: StemKind::Vocals,
                    start_sec: s,
                    end_sec: e,
                    midi: 62,
                    confidence: 0.95,
                });
            }
        }
        {
            let sb = b.stems.as_mut().unwrap();
            sb.notes.clear();
            for f in &mut sb.frames {
                let sung = f.end_sec <= 4.95 || f.start_sec >= 6.60;
                f.vocal_activity = if sung { 0.88 } else { 0. };
                f.rms[0] = if sung { 0.10 * gain } else { 0. };
                f.band_db[0] = if sung {
                    [-30. + gain_db, -20. + gain_db, -24. + gain_db]
                } else {
                    [-85.; 3]
                };
                f.rms[1] *= gain;
                f.rms[2] = 0.30 * gain;
                for db in &mut f.band_db[1] {
                    *db += gain_db;
                }
                f.band_db[2] = [-19. + gain_db, -10.5 + gain_db, -12.5 + gain_db];
            }
            for (s, e) in [(0.05, 4.90), (6.65, dur + 4.)] {
                sb.notes.push(StemNote {
                    stem: StemKind::Vocals,
                    start_sec: s,
                    end_sec: e,
                    midi: 65,
                    confidence: 0.95,
                });
            }
        }
        for bar in &mut a.bars {
            let sung = bar.end_sec <= 2.55 || bar.start_sec >= 4.65;
            bar.vocal_presence = if sung { 0.8 } else { 0. };
            bar.vocal_confidence = Some(bar.vocal_presence);
        }
        for bar in &mut b.bars {
            let sung = bar.end_sec <= 5.00 || bar.start_sec >= 6.55;
            bar.vocal_presence = if sung { 0.8 } else { 0. };
            bar.vocal_confidence = Some(bar.vocal_presence);
        }
        // Verify precondition: zero simultaneous safe_exit(a, s) && safe_entry(b, s) across (0, dur).
        for step in 1..140 {
            let s = dur * step as f32 / 140.;
            assert!(
                !(crate::vocals::safe_exit(&a, s) && crate::vocals::safe_entry(&b, s)),
                "fixture must have no simultaneous breath at {s:.2}s"
            );
        }
        let line = |start, end| Polyline {
            nodes: vec![(0., start), (3., end)],
        };
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::PhraseBlend,
                score: 0.8,
                used_fallback: false,
                length_bars: 3,
            }),
            clock: line(0., dur),
            outgoing_source: line(0., dur),
            incoming_source: line(0., dur),
            t_in_a: 0.,
            t_out_a: dur,
            t_in_b: 0.,
            t_end_b: dur,
            transition_mode: Some(TransitionMode::PhraseBridge),
            ..Default::default()
        };
        p.lanes.rate_a = Polyline::constant(1.);
        p.lanes.rate_b = Polyline::constant(1.);
        for flt in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
            flt.lp_hz = Polyline::constant(20000.);
            flt.hp_hz = Polyline::constant(20.);
        }

        assert!(
            run(&a, &b, &mut p, false).is_some(),
            "staggered cross-BPM vocal breaths must fit non-harmonic PhraseBridge (gain={gain})"
        );
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        assert!(
            crate::foreground::preserved(&p, &ctx),
            "staggered bridge must preserve complete outgoing and incoming words"
        );
        let mix = p.stem_mix.as_ref().expect("stem mix");
        for step in 0..=128 {
            let u = 3. * step as f32 / 128.;
            let out_tonal = [0usize, 2, 3]
                .into_iter()
                .map(|s| mix.outgoing[s].sample(u))
                .fold(0f32, f32::max);
            let in_tonal = [0usize, 2, 3]
                .into_iter()
                .map(|s| mix.incoming[s].sample(u))
                .fold(0f32, f32::max);
            assert!(
                out_tonal * in_tonal <= 1e-4,
                "non-harmonic tonal parts overlapped at u={u}: out={out_tonal}, in={in_tonal}"
            );
        }

        // Counterexample: continuous unbroken incoming word across the entire bridge must still be rejected.
        let mut unbroken_b = b.clone();
        let sb = unbroken_b.stems.as_mut().unwrap();
        for f in &mut sb.frames {
            f.vocal_activity = 0.95;
            f.rms[0] = 0.25 * gain;
            f.band_db[0] = [-22. + gain_db, -13. + gain_db, -17. + gain_db];
        }
        sb.notes = vec![StemNote {
            stem: StemKind::Vocals,
            start_sec: 0.,
            end_sec: dur + 4.,
            midi: 65,
            confidence: 0.99,
        }];
        let mut p_bad = p.clone();
        p_bad.stem_mix = None;
        assert!(
            run(&a, &unbroken_b, &mut p_bad, false).is_none(),
            "continuous unbroken incoming word must never be cut to fit a bridge"
        );
    }
}

#[test]
fn rhythm_screen_respects_manual_peak_overrides_on_each_deck() {
    use mixless_protocol::{Cue, CueKind};
    let (mut a, mut b, p) = fixture();
    for t in [&mut a, &mut b] {
        let end = t.duration_sec * 0.5;
        t.sections[0].label = SectionLabel::Drop;
        t.sections[0].end_sec = end;
        t.sections.push(mixless_protocol::Section {
            start_sec: end,
            end_sec: t.duration_sec,
            label: SectionLabel::Outro,
        });
    }
    let manual = [Cue {
        index: 0,
        frame: 0,
        kind: CueKind::In,
        user_set: true,
    }];
    let mut ctx = PlanContext {
        outgoing: &a,
        incoming: &b,
        cues_in: &[],
        cues_out: &[],
        offset_a: Default::default(),
        offset_b: Default::default(),
    };
    let duration = p.clock.sample(4.);
    assert!(rhythm(&p, &ctx, duration).is_none());
    ctx.cues_in = &manual;
    assert!(rhythm(&p, &ctx, duration).is_none());
    let out = [Cue {
        kind: CueKind::Out,
        ..manual[0].clone()
    }];
    ctx.cues_out = &out;
    assert!(rhythm(&p, &ctx, duration).is_some());
    ctx.cues_in = &[];
    assert!(rhythm(&p, &ctx, duration).is_none());
}
