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
    let windows = first.sources(&c).unwrap();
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
    let same = changed.sources(&c).unwrap();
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
            .sources(&c)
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
            &[vec![], vec![]],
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
