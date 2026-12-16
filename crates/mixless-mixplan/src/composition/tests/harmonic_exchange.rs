use super::*;
use mixless_protocol::{TonalFrame, TrackAnalysis};

fn note(start_sec: f32, end_sec: f32, root: usize) -> TonalFrame {
    let mut chroma = [0.; 12];
    chroma[root] = 1.;
    TonalFrame {
        start_sec,
        end_sec,
        chroma,
    }
}

fn passage(scale: f32, speed: f32) -> (TrackAnalysis, TrackAnalysis, MixPlan) {
    let (mut a, mut b, mut p) = fixture(scale);
    // Same key tags. The sources have independent time origins and rates.
    p.outgoing_source.nodes = vec![(0., 10.), (16., 10. + 32. / speed)];
    p.incoming_source.nodes = vec![(0., 3.), (16., 3. + 24. / speed)];
    a.tonal_frames = vec![note(10., 10. + 32. / speed, 11)];
    b.tonal_frames = vec![
        note(3., 3. + 6. / speed, 4),
        note(3. + 6. / speed, 3. + 7.5 / speed, 0),
        note(3. + 7.5 / speed, 3. + 24. / speed, 4),
    ];
    (a, b, p)
}

fn split() -> Shape {
    let mut shape = [[Fade {
        start: 9.,
        end: 11.,
    }; 4]; 2];
    for deck in &mut shape {
        deck[3] = Fade {
            start: 1.75,
            end: 2.,
        };
    }
    shape
}

fn risk(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis, shape: Shape) -> f32 {
    let c = ctx(a, b);
    let samples = participation::samples(p, &c, 16.).unwrap();
    let conflicts = harmony::conflicts(p, &c, &samples);
    let reference = [a, b].map(|t| crate::level::reference_power(t).unwrap());
    harmony::cost(&conflicts, &shape, reference)
}

#[test]
fn a_held_semitone_can_move_bass_to_the_melodic_exchange() {
    for (scale, speed) in [(1., 1.), (0.1, 0.8), (2., 1.2)] {
        let (a, b, mut p) = passage(scale, speed);
        let shape = split();
        assert!(risk(&p, &a, &b, shape) > 0.);
        let together = harmony::together(shape, 0., 16.).unwrap();
        for d in 0..2 {
            assert_eq!(together[d][3].end, 10.);
            for i in 0..3 {
                assert_eq!(together[d][i].start, shape[d][i].start);
                assert_eq!(together[d][i].end, shape[d][i].end);
            }
        }
        assert_eq!(risk(&p, &a, &b, together), 0.);
        assert!(harmony::together(shape, 10., 16.).is_none());
        p.lanes.pitch_a = Polyline::constant(1.);
        assert_eq!(risk(&p, &a, &b, shape), 0.);
        p.lanes.pitch_b = Polyline::constant(1.);
        assert!(risk(&p, &a, &b, shape) > 0.);
        p.incoming_start_bar = 5.;
        assert_eq!(risk(&p, &a, &b, shape), 0.);
    }
}

#[test]
fn passing_tones_muted_parts_and_missing_frames_do_not_vote() {
    let (a, mut b, p) = passage(1., 1.);
    let mut drums = split();
    drums[1][3] = drums[1][2];
    assert_eq!(risk(&p, &a, &b, drums), 0.);
    // The backing can also be silent with its control wide open.
    let mut silent = b.clone();
    for frame in &mut silent.stems.as_mut().unwrap().frames {
        frame.bass_band_db = Some([-120.; 3]);
        frame.bass_rms = Some(0.);
    }
    assert_eq!(risk(&p, &a, &silent, split()), 0.);
    b.tonal_frames[1].end_sec = 9.375;
    assert_eq!(risk(&p, &a, &b, split()), 0.);
    b.tonal_frames[1].end_sec = 9.75;
    assert!(risk(&p, &a, &b, split()) > 0.);
    b.tonal_frames[1].chroma = [1.; 12];
    assert_eq!(risk(&p, &a, &b, split()), 0.);
    b.tonal_frames.clear();
    assert_eq!(risk(&p, &a, &b, split()), 0.);
}

#[test]
fn a_passing_accent_differs_from_changing_chords_and_a_gap() {
    let (a, mut b, p) = passage(1., 1.);
    // The outgoing B natural rubs against C. A stronger B flat may take
    // one observation, but two changing pairs cannot claim a held note.
    let mut score = |notes: &[usize]| {
        b.tonal_frames = notes
            .iter()
            .enumerate()
            .map(|(i, &pitch)| {
                let start = 9. + i as f32 * 0.1875;
                note(start, start + 0.1875, pitch)
            })
            .collect();
        risk(&p, &a, &b, split())
    };
    assert!(score(&[0, 10, 0, 0]) > 0.);
    assert_eq!(score(&[0, 10, 0, 10]), 0.);
    assert_eq!(score(&[0, 11, 0, 0]), 0.);
    // A pitched vocal can still clash over the other backing.
    let (mut a, b, p) = passage(1., 1.);
    let mut shape = split();
    shape[0][2] = shape[0][3];
    assert!(risk(&p, &a, &b, shape) > 0.);
    for frame in &mut a.stems.as_mut().unwrap().frames {
        frame.band_db[0] = [-120.; 3];
    }
    assert_eq!(risk(&p, &a, &b, shape), 0.);
}

#[test]
fn coordinated_bass_is_searched_alongside_the_original_shape() {
    let (mut a, mut b, mut p) = fixture(1.);
    a.tonal_frames = vec![note(0., 32., 4)];
    b.tonal_frames = vec![note(8., 10., 5)];
    for t in [&mut a, &mut b] {
        for f in &mut t.stems.as_mut().unwrap().frames {
            f.vocal_activity = 0.;
            f.rms[0] = 0.;
            f.band_db[0] = [-120.; 3];
        }
        for time_sec in [20., 24., 32.] {
            t.phrase_boundaries.push(mixless_protocol::PhraseBoundary {
                time_sec,
                confidence: 0.95,
                novelty: 0.8,
            });
        }
    }
    p.handoff_bar = Some(2.);
    let c = ctx(&a, &b);
    let samples = participation::samples(&p, &c, 16.).unwrap();
    let frames = frames(&p, &c).unwrap();
    let reference = [&a, &b].map(|t| crate::level::reference_power(t).unwrap());
    let voices = [
        vec![Fade {
            start: 10.,
            end: 10.25,
        }],
        vec![Fade {
            start: 12.,
            end: 12.25,
        }],
    ];
    let run = |parallel| {
        seeds::generate(
            &p,
            &c,
            Tonality::Compatible,
            &frames,
            reference,
            16.,
            false,
            &[&voices[0], &voices[1]],
            10.,
            2.,
            || Some(&samples),
            &duration_reward,
            parallel,
            None,
        )
    };
    let serial = run(false);
    let keys = |choices: &[evaluation::Candidate]| {
        choices
            .iter()
            .map(|c| {
                (
                    search::key(&c.shape),
                    c.base.to_bits(),
                    c.lower_cost.to_bits(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&serial), keys(&run(true)));
    let conflicts = harmony::conflicts(&p, &c, &samples);
    assert!(
        serial.iter().any(|old| {
            if harmony::cost(&conflicts, &old.shape, reference) == 0. {
                return false;
            }
            let Some(variant) = harmony::together(old.shape, 0., 16.) else {
                return false;
            };
            serial.iter().any(|new| {
                search::key(&new.shape) == search::key(&variant)
                    && new.base < old.base
                    && harmony::cost(&conflicts, &new.shape, reference) == 0.
            })
        }),
        "expected both an early split and a lower-risk bass exchange"
    );
}

fn transcribed(start_sec: f32, end_sec: f32, midi: u8) -> mixless_protocol::StemNote {
    mixless_protocol::StemNote {
        stem: mixless_protocol::StemKind::Instruments,
        start_sec,
        end_sec,
        midi,
        confidence: 0.8,
    }
}

#[test]
fn inner_chord_tones_need_sustained_spectral_and_simultaneous_note_evidence() {
    for (scale, speed) in [(0.1, 0.8), (1., 1.), (2., 1.2)] {
        let (mut a, mut b, mut p) = passage(scale, speed);
        // A natural sits below a stronger Eb on deck A. Only B moves up
        // a semitone. The dominant pitch pair alone misses the rub.
        a.tonal_frames[0].chroma = [0.; 12];
        a.tonal_frames[0].chroma[3] = 0.75 * scale;
        a.tonal_frames[0].chroma[9] = 0.25 * scale;
        b.tonal_frames[1].chroma = [0.; 12];
        b.tonal_frames[1].chroma[9] = 1.;
        b.tonal_frames = vec![b.tonal_frames[1].clone()];
        a.stems.as_mut().unwrap().notes = vec![transcribed(10., 10. + 10. / speed, 69)];
        b.stems.as_mut().unwrap().notes = vec![transcribed(3. + 6. / speed, 3. + 7.5 / speed, 69)];
        let mut shape = split();
        shape[1][2] = shape[1][3];
        assert_eq!(risk(&p, &a, &b, shape), 0.);
        p.lanes.pitch_b = Polyline::constant(1.);
        assert!(risk(&p, &a, &b, shape) > 0.);
        assert_eq!(risk(&p, &a, &b, split()), 0.);
        p.lanes.pitch_b = Polyline::constant(0.5);
        assert_eq!(risk(&p, &a, &b, shape), 0.);
        p.lanes.pitch_a = Polyline::constant(-0.5);
        assert!(risk(&p, &a, &b, shape) > 0.);
        b.stems.as_mut().unwrap().notes[0].stem = mixless_protocol::StemKind::Vocals;
        assert_eq!(risk(&p, &a, &b, shape), 0.);
        b.stems.as_mut().unwrap().notes[0].stem = mixless_protocol::StemKind::Instruments;
        a.stems.as_mut().unwrap().notes[0].end_sec = 10. + 8. / speed;
        assert_eq!(risk(&p, &a, &b, shape), 0.);
    }
}

#[test]
fn compact_exchange_requires_a_shared_release_and_respects_protected_music() {
    let (mut a, mut b, mut p) = fixture(1.);
    for (t, pitch) in [(&mut a, 60), (&mut b, 61)] {
        t.stems.as_mut().unwrap().notes = vec![
            transcribed(8., 12., pitch),
            transcribed(12., 16., pitch + 5),
        ];
        t.tonal_frames = vec![note(8., 12., pitch as usize % 12)];
        t.phrase_boundaries = vec![mixless_protocol::PhraseBoundary {
            time_sec: 28.,
            confidence: 0.9,
            novelty: 0.6,
        }];
    }
    let c = ctx(&a, &b);
    let samples = participation::samples(&p, &c, 16.).unwrap();
    let conflicts = harmony::conflicts(&p, &c, &samples);
    let fade = harmony::exchange(&conflicts, &p, &c, 0., 16.).unwrap();
    let cues = [mixless_protocol::Cue {
        index: 0,
        frame: 0,
        kind: mixless_protocol::CueKind::In,
        user_set: true,
    }];
    let manual = PlanContext {
        cues_in: &cues,
        ..ctx(&a, &b)
    };
    assert!(harmony::exchange(&conflicts, &p, &manual, 0., 16.).is_none());
    assert!(harmony::exchange(&conflicts, &p, &c, 6., 16.).is_none());
    assert!(harmony::exchange(&conflicts, &p, &c, 0., 6.).is_none());
    let mut shape = split();
    for deck in &mut shape {
        deck[2] = fade;
        deck[3] = Fade {
            start: 5.9375,
            end: 6.,
        };
    }
    assert!(crate::melody::preserved_for_shape(&shape, &p, &c, 16.));
    // Rendering replaces the nominal handoff with the actual bass entry.
    let mut other = shape;
    other[1][3] = Fade {
        start: 9.,
        end: 9.25,
    };
    assert!(!crate::melody::preserved_for_shape(&other, &p, &c, 16.));
    let fs = frames(&p, &c).unwrap();
    render::apply(&mut p, &fs, &shape, &c).unwrap();
    assert!(crate::melody::preserved(&p, &c));
    assert!(!crate::phrasing::exit_boundary(&a, 12.));
    b.stems.as_mut().unwrap().notes[0].end_sec = 13.;
    assert!(!crate::melody::preserved_for_shape(
        &shape,
        &p,
        &ctx(&a, &b),
        16.
    ));
    assert!(!crate::melody::preserved(&p, &ctx(&a, &b)));
}

#[test]
fn a_short_vocal_accent_only_matters_alongside_a_confirmed_chord_clash() {
    let (mut a, mut b, p) = fixture(1.);
    a.tonal_frames = vec![note(8., 11.25, 3)];
    a.tonal_frames[0].chroma[3] = 0.75;
    a.tonal_frames[0].chroma[9] = 0.25;
    b.tonal_frames = vec![note(8., 11.25, 3)];
    let mut sung = transcribed(11., 11.25, 69);
    sung.stem = mixless_protocol::StemKind::Vocals;
    a.stems.as_mut().unwrap().notes = vec![transcribed(8., 10., 69), sung];
    b.stems.as_mut().unwrap().notes = vec![transcribed(8., 11.25, 70)];
    let mut layered = split();
    layered[1][2] = layered[1][3];
    let mut vocal = layered;
    vocal[0][2] = Fade { start: 3., end: 4. };
    // The same pair just below and above a joint chroma share of 1/16.
    for share in [0.24, 0.26] {
        b.tonal_frames[0].chroma[3] = 1. - share;
        b.tonal_frames[0].chroma[10] = share;
        let chord = risk(&p, &a, &b, layered);
        let accent = risk(&p, &a, &b, vocal);
        if share < 0.25 {
            assert_eq!((chord, accent), (0., 0.));
        } else {
            assert!(chord > 0. && chord <= 0.05);
            assert!(accent > 0. && accent <= 0.025);
        }
    }
    vocal[0][0] = vocal[0][2];
    assert_eq!(risk(&p, &a, &b, vocal), 0.);
    a.stems.as_mut().unwrap().notes.remove(0);
    assert_eq!(risk(&p, &a, &b, layered), 0.);
}
