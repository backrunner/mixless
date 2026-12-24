use super::*;
use mixless_protocol::{
    MixPlanSummary, Polyline, Section, SectionLabel as S, StemMix, StrategyId, TrackAnalysis,
};

fn fixture(bpm: f32, gain: f32, offset: f32) -> (TrackAnalysis, MixPlan) {
    let bar = 240. / bpm;
    let mut b = crate::tests::track(2, bpm, "8A", S::Intro, 64, 0.8, 0.4);
    b.stems = crate::vocals::chop_tests::track(false).stems;
    let template = b.stems.as_ref().unwrap().frames[0].clone();
    let mut frames = Vec::new();
    for i in 0..64 * 32 {
        let mut f = template.clone();
        f.start_sec = offset + i as f32 * bar / 32.;
        f.end_sec = offset + (i + 1) as f32 * bar / 32.;
        f.band_db = [[-100.; 3], [-15.; 3], [-15.; 3]];
        for db in f.band_db.iter_mut().flatten() {
            *db += 20. * gain.log10();
        }
        f.vocal_activity = 0.;
        frames.push(f);
    }
    b.stems.as_mut().unwrap().frames = frames;
    b.stems.as_mut().unwrap().notes.clear();
    b.duration_sec += offset;
    b.stems.as_mut().unwrap().duration_sec = b.duration_sec;
    for beat in b.tempo.beats.iter_mut().chain(&mut b.tempo.downbeats) {
        *beat += offset;
    }
    for f in &mut b.bars {
        f.start_sec += offset;
        f.end_sec += offset;
    }
    b.sections = [
        (0., 8., S::Intro),
        (8., 24., S::Drop),
        (24., 32., S::Break),
        (32., 64., S::Drop),
    ]
    .map(|(a, z, label)| Section {
        start_sec: offset + a * bar,
        end_sec: offset + z * bar,
        label,
    })
    .to_vec();
    let mut p = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (b.track_id, b.track_id),
            strategy: StrategyId::StemSwap,
            score: 1.,
            used_fallback: false,
            length_bars: 16,
        }),
        t_in_b: offset,
        t_end_b: offset + 16. * bar,
        t_in_a: offset,
        t_out_a: offset + 16. * bar,
        incoming_source: Polyline {
            nodes: vec![(0., offset), (16., offset + 16. * bar)],
        },
        outgoing_source: Polyline {
            nodes: vec![(0., offset), (16., offset + 16. * bar)],
        },
        clock: Polyline {
            nodes: vec![(0., 0.), (16., 16. * bar)],
        },
        stem_mix: Some(StemMix {
            outgoing: std::array::from_fn(|_| Polyline::constant(0.)),
            incoming: std::array::from_fn(|_| Polyline::constant(1.)),
        }),
        ..Default::default()
    };
    p.lanes.xfader = Polyline::constant(1.);
    for filter in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
        filter.hp_hz = Polyline::constant(20.);
        filter.lp_hz = Polyline::constant(20000.);
    }
    (b, p)
}

#[test]
fn silent_voice_and_delayed_bass_do_not_hide_an_established_melody() {
    for bpm in [90., 120., 175.] {
        for gain in [0.1, 1., 3.] {
            for offset in [0., 37.] {
                let (b, mut p) = fixture(bpm, gain, offset);
                p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(0.);
                p.stem_mix.as_mut().unwrap().incoming[3] = Polyline::constant(0.);
                assert_eq!(established_entry(&p, &b), offset);
                p.lanes.gain_b = Polyline::constant(-18.);
                assert_eq!(established_entry(&p, &b), offset);
                let mut unknown = b.clone();
                unknown.stems = None;
                assert!(established_entry(&p, &unknown) > offset + 15. * 240. / bpm);
            }
        }
    }
}

#[test]
fn loud_kit_cannot_credit_a_muted_melody_or_singer() {
    let (mut b, mut p) = fixture(120., 1., 0.);
    let late = Polyline {
        nodes: vec![(0., 0.), (12., 0.), (14., 1.), (16., 1.)],
    };
    p.stem_mix.as_mut().unwrap().incoming[2] = late.clone();
    assert!(established_entry(&p, &b) > 24.);
    p.stem_mix.as_mut().unwrap().incoming[2] = Polyline::constant(1.);
    for f in &mut b.stems.as_mut().unwrap().frames {
        f.band_db[0] = [-20.; 3];
        f.vocal_activity = 0.9;
    }
    p.stem_mix.as_mut().unwrap().incoming[0] = late;
    assert!(established_entry(&p, &b) > 24.);
    p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(1.);
    p.lanes.eq_b.mid = Polyline {
        nodes: vec![(0., -24.), (12., -24.), (14., 0.), (16., 0.)],
    };
    p.lanes.eq_b.high = p.lanes.eq_b.mid.clone();
    assert!(established_entry(&p, &b) > 24.);
}

#[test]
fn peak_opening_credits_its_own_bar_but_not_a_drum_only_preview() {
    for bpm in [90., 120., 175.] {
        let (b, mut p) = fixture(bpm, 1., 0.);
        let bar = 240. / bpm;
        p.stem_mix.as_mut().unwrap().incoming[2] = Polyline {
            nodes: vec![(0., 0.), (7.9, 0.), (8.2, 1.), (16., 1.)],
        };
        assert!((established_entry(&p, &b) - 8. * bar).abs() < 0.001);
        assert_eq!(arrival_debt(&p, &b), 0.);
        p.stem_mix.as_mut().unwrap().incoming[2] = Polyline {
            nodes: vec![(0., 0.), (8.9, 0.), (10., 1.), (16., 1.)],
        };
        assert!(established_entry(&p, &b) > 9. * bar);
        assert!(arrival_debt(&p, &b) > 0.);
    }
}

#[test]
fn foreground_gaps_are_not_hidden_by_a_long_reservation_or_loud_drums() {
    let (a, mut p) = fixture(120., 1., 0.);
    let mut b = a.clone();
    for f in &mut b.stems.as_mut().unwrap().frames {
        f.band_db[2] = [-100.; 3];
    }
    p.lanes.xfader = Polyline::constant(-1.);
    let mix = p.stem_mix.as_mut().unwrap();
    mix.outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    mix.incoming = std::array::from_fn(|_| Polyline::constant(0.));
    assert_eq!(continuity(&p, &a, &b).unwrap().foreground_gap_bars, 0.);
    p.stem_mix.as_mut().unwrap().outgoing[2] = Polyline {
        nodes: vec![
            (0., 1.),
            (4., 1.),
            (4.01, 0.),
            (6., 0.),
            (6.01, 1.),
            (16., 1.),
        ],
    };
    let loss = continuity(&p, &a, &b).unwrap();
    assert!((loss.foreground_gap_bars - 2.).abs() < 0.05);
    assert!((loss.longest_foreground_gap_bars - 2.).abs() < 0.05);
    assert!(needs_repair(&p, &a, &b));
    assert!(loss.gap_cost() > 0.1);
    let mut natural = a.clone();
    for f in &mut natural.stems.as_mut().unwrap().frames {
        if f.start_sec >= 8. && f.end_sec <= 12. {
            f.band_db[2] = [-100.; 3];
        }
    }
    assert!(continuity(&p, &natural, &b).unwrap().foreground_gap_bars < 0.05);
    assert!(!needs_repair(&p, &natural, &b));
    b.stems = None;
    assert!(continuity(&p, &a, &b).is_none());
}

#[test]
fn scattered_short_dips_do_not_require_the_same_order_repair_as_a_sustained_hole() {
    let (a, mut p) = fixture(120., 1., 0.);
    let b = a.clone();
    p.lanes.xfader = Polyline::constant(-1.);
    let mix = p.stem_mix.as_mut().unwrap();
    mix.outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    mix.incoming = std::array::from_fn(|_| Polyline::constant(0.));
    let mut nodes = vec![(0., 1.)];
    for i in 0..8 {
        let start = i as f32 * 2. + 0.5;
        nodes.extend([
            (start, 1.),
            (start + 0.01, 0.),
            (start + 0.25, 0.),
            (start + 0.26, 1.),
        ]);
    }
    nodes.push((16., 1.));
    mix.outgoing[2] = Polyline { nodes };
    let observed = continuity(&p, &a, &b).unwrap();
    assert!(observed.foreground_gap_bars > 1.);
    assert!(observed.longest_foreground_gap_bars < 0.4);
    assert!(!needs_repair(&p, &a, &b));
}

#[test]
fn brief_foreground_attacks_do_not_hide_a_bar_level_retreat() {
    for bpm in [90., 120., 175.] {
        for gain in [0.1, 1., 3.] {
            for offset in [0., 37.] {
                let (a, mut p) = fixture(bpm, gain, offset);
                let b = a.clone();
                p.lanes.xfader = Polyline::constant(-1.);
                let mix = p.stem_mix.as_mut().unwrap();
                mix.outgoing = std::array::from_fn(|_| Polyline::constant(1.));
                mix.incoming = std::array::from_fn(|_| Polyline::constant(0.));
                let mut nodes = Vec::new();
                for i in 0..64 {
                    let at = i as f32 * 0.25;
                    nodes.extend([
                        (at, 1.),
                        (at + 0.03, 1.),
                        (at + 0.031, 0.),
                        (at + 0.249, 0.),
                    ]);
                }
                nodes.push((16., 1.));
                mix.outgoing[2] = Polyline { nodes };
                let c = continuity(&p, &a, &b).unwrap();
                assert!(c.foreground_gap_bars > 8.);
                assert!(c.longest_foreground_gap_bars < 0.5);
                assert!(minimum_bar_foreground_retention(&p, &a, &b).unwrap() < 0.25);
                assert!(needs_repair(&p, &a, &b), "{bpm} {gain} {offset}");
                // A quieter but sustained foreground is a different case.
                p.stem_mix.as_mut().unwrap().outgoing[2] = Polyline::constant(0.7);
                assert!(!needs_repair(&p, &a, &b));
            }
        }
    }
}

#[test]
fn losing_one_source_impact_does_not_invent_a_sustained_missing_part() {
    let (mut a, mut p) = fixture(120., 1., 0.);
    for (i, frame) in a.stems.as_mut().unwrap().frames.iter_mut().enumerate() {
        if i != 128 {
            frame.band_db[2] = [-100.; 3];
        }
    }
    let b = a.clone();
    p.lanes.xfader = Polyline::constant(-1.);
    let mix = p.stem_mix.as_mut().unwrap();
    mix.outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    mix.outgoing[2] = Polyline::constant(0.);
    mix.incoming = std::array::from_fn(|_| Polyline::constant(0.));
    assert!(continuity(&p, &a, &b).unwrap().foreground_gap_bars < 0.05);
    assert!(!needs_repair(&p, &a, &b));
}

#[test]
fn isolated_drum_hits_do_not_turn_into_sustained_overlap() {
    let (a, mut p) = fixture(120., 1., 0.);
    let mut b = a.clone();
    for f in &mut b.stems.as_mut().unwrap().frames {
        f.band_db = [[-100.; 3]; 3];
        if (f.start_sec / 2.).fract() < 0.031 {
            f.band_db[1] = [-15.; 3];
        }
    }
    p.lanes.xfader = Polyline::constant(0.);
    p.stem_mix.as_mut().unwrap().outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    let c = continuity(&p, &a, &b).unwrap();
    assert!(c.overlap_bars > 0.2 && c.overlap_bars < 1.);
    assert_eq!(c.foreground_gap_bars, 0.);
}

#[test]
fn terminal_quality_uses_the_heard_exit_and_includes_ordinary_dry_cuts() {
    let (a, mut p) = fixture(120., 1., 0.);
    let b = a.clone();
    p.t_in_a = 96.;
    p.t_out_a = 128.;
    p.outgoing_source.nodes = vec![(0., 96.), (16., 128.)];
    p.lanes.xfader.nodes = vec![(0., -1.), (4., 1.), (16., 1.)];
    p.stem_mix.as_mut().unwrap().outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    assert!(
        !terminal_handoff(&p, &a, &b),
        "a residual reservation is not a tail handoff"
    );
    p.summary.as_mut().unwrap().length_bars = 0;
    p.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
    p.t_in_a = 124.;
    p.t_out_a = 124.;
    assert!(!p.summary.as_ref().unwrap().used_fallback);
    assert!(terminal_handoff(&p, &a, &b));
    let mut overlap = p.clone();
    overlap.summary.as_mut().unwrap().length_bars = 8;
    overlap.summary.as_mut().unwrap().strategy = StrategyId::StemSwap;
    overlap.summary.as_mut().unwrap().score = 0.55;
    overlap.t_in_a = 80.;
    overlap.t_out_a = 96.;
    overlap.outgoing_source.nodes = vec![(0., 80.), (8., 96.)];
    overlap.incoming_source.nodes = vec![(0., 0.), (8., 16.)];
    overlap.lanes.xfader.nodes = vec![(0., -1.), (8., 1.)];
    p.summary.as_mut().unwrap().score = 0.6;
    assert!(
        merit(&overlap, &a, &b) > merit(&p, &a, &b),
        "current quality must survive raw-score pruning"
    );
}

#[test]
fn muted_intro_claws_back_unearned_intro_credit_invariantly_while_active_drum_intro_does_not() {
    for bpm in [96., 128., 174.] {
        for gain in [0.2, 1.0, 2.5] {
            for offset in [0., 19.] {
                let (mut b, mut p) = fixture(bpm, gain, offset);
                let bar = 240. / bpm;
                b.sections = [
                    (0., 4., S::Intro),
                    (4., 16., S::BuildUp),
                    (16., 48., S::Drop),
                    (48., 64., S::Outro),
                ]
                .map(|(a, z, label)| Section {
                    start_sec: offset + a * bar,
                    end_sec: offset + z * bar,
                    label,
                })
                .to_vec();

                // Counterexample: active drum StemSwap during Intro is audible from bar 0 -> zero Intro clawback.
                let active_debt = arrival_debt(&p, &b);
                assert_eq!(
                    active_debt, 0.,
                    "audible drum intro must not incur muted-intro debt ({bpm}, {gain}, {offset})"
                );

                // Positive case: completely muting Intro (0..5 bars, first audible in BuildUp) claws back Intro credit.
                let muted_intro = Polyline {
                    nodes: vec![(0., 0.), (5., 0.), (5.5, 1.), (16., 1.)],
                };
                p.stem_mix.as_mut().unwrap().incoming =
                    std::array::from_fn(|_| muted_intro.clone());
                let debt = arrival_debt(&p, &b);
                let expected_min = 0.065 / 1.4;
                assert!(
                    debt > expected_min && debt < expected_min + 0.01,
                    "unexpected muted-intro debt {debt} ({bpm}, {gain}, {offset})"
                );
            }
        }
    }
}

#[test]
fn terminal_handoff_ignores_trailing_eof_silence_padding() {
    let (mut a, mut p) = fixture(120., 1., 0.);
    let b = a.clone();
    // Mark bars 52..64 (104..128s) as trailing EOF Silence; audible track ends at 104s.
    a.sections = vec![
        Section {
            start_sec: 0.,
            end_sec: 104.,
            label: S::Outro,
        },
        Section {
            start_sec: 104.,
            end_sec: 128.,
            label: S::Silence,
        },
    ];
    for bar in &mut a.bars[52..] {
        bar.section = S::Silence;
        bar.rms = 0.0;
    }
    p.summary.as_mut().unwrap().length_bars = 1;
    p.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
    p.t_in_a = 100.;
    p.t_out_a = 102.;
    p.outgoing_source.nodes = vec![(0., 100.), (1., 102.)];
    p.incoming_source.nodes = vec![(0., 0.), (1., 2.)];
    p.lanes.xfader.nodes = vec![(0., -1.), (1., 1.)];
    assert!(
        terminal_handoff(&p, &a, &b),
        "102s is 98% of audible_end (104s), even though 102/128 = 79.7% of padded duration"
    );

    // Counterexample: an exit well before the audible tail (80s / 104s = 77%) is not a terminal handoff.
    p.t_in_a = 78.;
    p.t_out_a = 80.;
    p.outgoing_source.nodes = vec![(0., 78.), (1., 80.)];
    assert!(!terminal_handoff(&p, &a, &b));
}

#[test]
fn an_established_sung_phrase_can_take_over_without_four_bars_of_layered_leads() {
    let (a, mut p) = fixture(120., 1., 0.);
    let mut b = a.clone();
    p.requires_stems = true;
    p.t_in_a = 96.;
    p.t_out_a = 128.;
    p.outgoing_source.nodes = vec![(0., 96.), (16., 128.)];
    p.lanes.xfader.nodes = vec![(0., -1.), (10., -1.), (12., 1.), (16., 1.)];
    p.stem_mix.as_mut().unwrap().outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    assert!(terminal_handoff(&p, &a, &b));
    for f in &mut b.stems.as_mut().unwrap().frames {
        if (24. ..29.).contains(&f.start_sec) {
            f.vocal_activity = 1.;
            f.band_db[0] = [-15.; 3];
        }
    }
    assert!(
        terminal_handoff(&p, &a, &b),
        "a solo after a cut cannot earn overlap"
    );
    p.lanes.xfader.nodes = vec![(0., -1.), (10., -1.), (12., 0.85), (15., 0.85), (16., 1.)];
    let release = Polyline {
        nodes: vec![(0., 1.), (10., 1.), (12., 0.3), (16., 0.3)],
    };
    p.stem_mix.as_mut().unwrap().outgoing = std::array::from_fn(|_| release.clone());
    assert!(!terminal_handoff(&p, &a, &b));
    p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(0.);
    assert!(terminal_handoff(&p, &a, &b));
}

#[test]
fn closed_fader_edges_match_full_overlap_scan() {
    let (a, mut p) = fixture(120., 1., 0.);
    let (b, _) = fixture(120., 0.5, 0.);
    p.stem_mix.as_mut().unwrap().outgoing = std::array::from_fn(|_| Polyline::constant(1.));
    let reference = [&a, &b].map(|t| crate::level::reference_power(t).unwrap());
    for (left, right) in [(0., 16.), (2.03, 13.94), (7.75, 8.25), (3., 15.)] {
        p.lanes.xfader.nodes = vec![(0., -1.), (left, -1.), (right, 1.), (16., 1.)];
        p.lanes.xfader.nodes.dedup();
        let mut full = 0.;
        for i in 0..128 {
            let [x, y] = crate::level::deck_power(&p, &a, &b, (i as f32 + 0.5) / 8.);
            let (x, y) = (x / reference[0], y / reference[1]);
            if x.min(y) > 0.01 && x.min(y) > (x + y) * 0.01 {
                full += 0.125;
            }
        }
        assert!(full > 0.);
        assert_eq!(overlap_with_reference(&p, &a, &b, reference), full);
    }
}

#[test]
fn repair_only_an_audible_fragment_not_a_withheld_singer_or_a_complete_line() {
    for gain in [0.1, 1., 2.] {
        let (mut b, mut p) = fixture(120., gain, 0.);
        for frame in &mut b.stems.as_mut().unwrap().frames {
            if frame.start_sec < 8. && !(6.5..7.).contains(&frame.start_sec) {
                frame.vocal_activity = 0.9;
                frame.band_db[0] = [-15. + 20. * gain.log10(); 3];
            }
        }
        assert!(!vocal_fragment(&p, &b));
        p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(0.);
        assert!(!vocal_fragment(&p, &b));
        p.stem_mix.as_mut().unwrap().incoming[0] = Polyline {
            nodes: vec![(0., 0.), (3.25, 0.), (3.5, 1.)],
        };
        assert!(vocal_fragment(&p, &b));
        p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(1.);
        p.t_in_b = 7.;
        p.incoming_source.nodes = vec![(0., 7.), (16., 39.)];
        p.t_end_b = 39.;
        assert!(vocal_fragment(&p, &b));
        p.incoming_source.nodes.clear();
        p.summary.as_mut().unwrap().length_bars = 0;
        p.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
        p.t_end_b = p.t_in_b + 0.25;
        assert!(vocal_fragment(&p, &b));
        for frame in &mut b.stems.as_mut().unwrap().frames {
            if (5.5..7.).contains(&frame.start_sec) {
                frame.vocal_activity = 0.;
            }
        }
        assert!(!vocal_fragment(&p, &b));
    }
}

#[test]
fn skipped_peak_bound_requires_silence_beyond_the_opening_bar() {
    use crate::composition::Fade;
    for (bpm, gain, offset) in [(90., 0.1, 37.), (120., 1., 0.), (175., 3., 37.)] {
        let (mut b, mut p) = fixture(bpm, gain, offset);
        let floor = ArrivalFloor::new(&p, &b).unwrap();
        let open = Fade { start: 0., end: 0. };
        for start in [7.9, 8.5, 9., 9.5, 12.] {
            let late = Fade {
                start,
                end: start + 0.25,
            };
            let line = Polyline {
                nodes: vec![(0., 0.), (late.start, 0.), (late.end, 1.), (16., 1.)],
            };
            for part in [0, 2] {
                p.stem_mix.as_mut().unwrap().incoming[part] = line.clone();
            }
            let debt = floor.minimum(&[late, open, late, open]);
            assert!(debt <= arrival_debt(&p, &b));
            assert_eq!(debt > 0., start > 9.);
            assert_eq!(floor.minimum(&[late, open, open, open]), 0.);
        }
        b.stems.as_mut().unwrap().frames.truncate(11 * 32);
        assert!(ArrivalFloor::new(&p, &b).is_none());
        b.stems = None;
        assert!(ArrivalFloor::new(&p, &b).is_none());
    }
}

#[test]
fn playing_a_record_dry_costs_more_than_leaving_near_its_end() {
    let (mut a, mut p) = fixture(120., 1., 0.);
    let b = a.clone();
    p.summary.as_mut().unwrap().length_bars = 0;
    p.summary.as_mut().unwrap().strategy = StrategyId::DryCut;
    p.t_in_a = a.duration_sec;
    p.t_out_a = a.duration_sec;
    assert!(terminal_handoff(&p, &a, &b));
    assert!(
        !ran_dry(&p, &a),
        "a record still driving can be cut at its end"
    );
    let driving = merit(&p, &a, &b);
    let last = a.bars.len() - 4;
    for (i, bar) in a.bars[last..].iter_mut().enumerate() {
        bar.rms *= [0.3, 0.1, 0.05, 0.03][i];
    }
    assert!(ran_dry(&p, &a));
    assert!(merit(&p, &a, &b) < driving - 0.1);
    // Leaving before the fade is an ordinary exit of the same record.
    p.t_out_a = a.bars[last].start_sec;
    assert!(!ran_dry(&p, &a));
    // Too little material to know a usual level is not evidence of a fade.
    a.bars.truncate(6);
    assert!(!ran_dry(&p, &a));
}
