use super::*;
use crate::memo::{Blend, Session};
use std::sync::Arc;

const GRID: [f32; 5] = [0., 64., 0., 16., 1.];

fn key(ctx: &PlanContext<'_>, p: &MixPlan) -> Blend {
    Blend::new(ctx, p, GRID, false, Tonality::Compatible, 1.).unwrap()
}

#[test]
fn different_clocks_share_only_the_same_source_grid() {
    let (a, b, mut p) = fixture(1.);
    let mut c = ctx(&a, &b);
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    let first = key(&c, &p);
    let windows = first.sources(&c, &p).unwrap();
    let measure = |p: &MixPlan, c: &PlanContext<'_>| {
        evidence::measured_frames(p, c, [&windows[0], &windows[1]]).unwrap()
    };
    let before = measure(&p, &c);
    first.remember(Default::default());
    c.offset_a.rate = 1.03;
    c.offset_a.pitch_semitones = 1.;
    p.clock.nodes[1].1 = 31.;
    let changed = key(&c, &p);
    assert!(changed.lookup().is_none());
    let same = changed.sources(&c, &p).unwrap();
    assert!(Arc::ptr_eq(&same[0], &windows[0]));
    assert!(Arc::ptr_eq(&same[1], &windows[1]));
    let after = measure(&p, &c);
    assert_ne!(before[64].sec, after[64].sec);
    for (actual, expected) in after.iter().zip(frames(&p, &c).unwrap()) {
        assert_eq!(actual.bands, expected.bands);
        assert_eq!(actual.voice, expected.voice);
        assert_eq!(actual.sec.to_bits(), expected.sec.to_bits());
    }
    for (index, value) in [(0, 4.), (2, 8.), (3, 8.), (4, 0.5)] {
        let mut grid = GRID;
        grid[index] = value;
        let other = Blend::new(&c, &p, grid, false, Tonality::Compatible, 1.)
            .unwrap()
            .sources(&c, &p)
            .unwrap();
        assert_eq!(
            Arc::ptr_eq(&other[0], &windows[0]),
            index == 2 || index == 4
        );
        assert_eq!(Arc::ptr_eq(&other[1], &windows[1]), index == 0);
    }
    p.incoming_start_bar = 1.;
    assert!(Blend::new(&c, &p, GRID, false, Tonality::Compatible, 1.).is_none());
}

#[test]
fn only_an_empty_source_search_survives_a_tempo_change() {
    let (a, b, mut p) = fixture(1.);
    let mut c = ctx(&a, &b);
    let first = key(&c, &p);
    {
        let session = Session::new(&[&a, &b]);
        let _scope = session.enter();
        let data = frames(&p, &c).unwrap();
        let empty = seeds::candidates(
            &p,
            &c,
            Tonality::Compatible,
            &data,
            [1.; 2],
            16.,
            false,
            &[&[], &[]],
            0.,
            6.,
            &|_| 0.,
            Some(first),
        );
        assert!(empty.is_empty());
        c.offset_a.rate = 1.01;
        assert!(key(&c, &p).lookup().unwrap().is_empty());
        assert!(Blend::new(&c, &p, GRID, false, Tonality::Conflict, 1.)
            .unwrap()
            .lookup()
            .is_none());
        p.handoff_bar = Some(7.);
        assert!(key(&c, &p).lookup().is_none());
    }
    let session = Session::new(&[&a, &b]);
    let _scope = session.enter();
    assert!(first.lookup().is_none());
}

#[test]
fn shared_grid_does_not_alias_tracks_and_ends_with_its_session() {
    let (a, b, p) = fixture(1.);
    let c = ctx(&a, &b);
    let weak = {
        let session = Session::new(&[&a, &b]);
        let _scope = session.enter();
        let sources = key(&c, &p).sources(&c, &p).unwrap();
        assert!(!Arc::ptr_eq(&sources[0], &sources[1]));
        let measured = evidence::measured_frames(&p, &c, [&sources[0], &sources[1]]).unwrap();
        assert!(measured.iter().any(|f| f.voice[0] != f.voice[1]));
        let voices = sources[1].voices(&p.incoming_source, &b, 16.);
        let again = sources[1].voices(&p.incoming_source, &b, 16.);
        assert!(!voices.is_empty() && std::ptr::eq(voices, again));
        Arc::downgrade(&sources[1])
    };
    assert!(weak.upgrade().is_none());
}

#[test]
fn part_sampler_agrees_with_the_original_meter_on_three_and_four_stems() {
    let (mut a, b, _) = fixture(1.);
    for (i, frame) in a.stems.as_mut().unwrap().frames.iter_mut().enumerate() {
        frame.bass_band_db = (i % 2 == 0).then_some([-24., -40., -18.]);
    }
    for prepared in [false, true] {
        let power = crate::level::evidence::Evidence::new(&a, &b);
        let _scope = prepared.then(|| power.enter());
        crate::level::evidence::with_part_frames(&a, |frames| {
            for sec in [
                -1.,
                0.,
                0.05,
                0.1,
                0.125,
                0.25,
                0.5,
                3.75,
                7.25,
                a.duration_sec,
            ] {
                let expected =
                    crate::level::evidence::frame_with_bass(&a, sec).map(|(f, parts, bass)| {
                        let [vocals, drums, mut music] = parts;
                        let bass = if let Some(bass) = bass {
                            for i in 0..3 {
                                music[i] = (music[i] - bass[i]).max(0.);
                            }
                            bass
                        } else {
                            let low = music[0];
                            music[0] = 0.;
                            [low, 0., 0.]
                        };
                        (f.vocal_activity, [vocals, drums, music, bass])
                    });
                assert_eq!(frames.at(sec), expected);
            }
            Some(())
        })
        .unwrap();
    }
}
