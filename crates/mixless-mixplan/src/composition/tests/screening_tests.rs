use super::*;
use crate::{
    foreground,
    level::{
        self,
        routed::{self, SourceGrid},
    },
};

#[test]
fn the_flat_power_bound_covers_the_rendered_mix_on_both_clocks() {
    for (scale, speed, launch) in [(0.01, 0.8, 0.), (1., 1., 1.5), (10., 1.1, 0.)] {
        let (a, b, mut p) = fixture(scale);
        p.clock.nodes[1].1 *= speed;
        p.incoming_start_bar = launch;
        let context = ctx(&a, &b);
        let _scope = level::evidence::Evidence::new(&a, &b).enter();
        let grid = SourceGrid::new(&p, &a, &b);
        let frames = evidence::frames(&p, &context).unwrap();
        let prep = render::Prepared::new(&p, &context, &frames, 16.);
        let mut buffers = render::Scratch::default();
        for width in [0., 0.25, 1.45, 6.] {
            let mut shape = [[Fade {
                start: 4.,
                end: 4. + width,
            }; 4]; 2];
            shape[1][1] = Fade { start: 0., end: 1. };
            shape[0][1] = Fade {
                start: 9.,
                end: 11.,
            };
            shape[0][0] = Fade {
                start: 3.,
                end: 3.25,
            };
            shape[1][0] = Fade {
                start: 12.,
                end: 14.,
            };
            render::apply_prepared_compact(&mut p, &frames, &shape, &prep, &mut buffers).unwrap();
            routed::with_projection(
                &p,
                &a,
                &b,
                Some(grid.clone()),
                Some(buffers.projection.clone()),
                || {
                    for i in 1..=16 * 16 {
                        let u = i as f32 / 16.;
                        let route = crate::part_routing::route(gains(&shape, u));
                        for (heard, mask) in [
                            (level::deck_power(&p, &a, &b, u), [1.; 4]),
                            (
                                level::foreground_power(&p, &a, &b, u).unwrap().1,
                                [1., 0., 1., 0.],
                            ),
                        ] {
                            let upper = grid.upper_power(&p, &context, i, route, mask).unwrap();
                            for d in 0..2 {
                                assert!(heard[d] <= upper[d], "bar {u}, {heard:?} > {upper:?}");
                            }
                        }
                    }
                },
            );
        }
    }
}

#[test]
fn a_rolling_gap_rejects_only_shapes_that_still_lose_the_bar() {
    for peak in [false, true] {
        let (mut a, mut b, mut p) = fixture(1.);
        for t in [&mut a, &mut b] {
            for f in &mut t.stems.as_mut().unwrap().frames {
                f.vocal_activity = 0.;
                f.rms[0] = 0.;
                f.band_db[0] = [-120.; 3];
            }
        }
        if peak {
            a.sections = vec![
                mixless_protocol::Section {
                    start_sec: 0.,
                    end_sec: 1.,
                    label: SectionLabel::Intro,
                },
                mixless_protocol::Section {
                    start_sec: 1.,
                    end_sec: 32.,
                    label: SectionLabel::Drop,
                },
                mixless_protocol::Section {
                    start_sec: 32.,
                    end_sec: a.duration_sec,
                    label: SectionLabel::Outro,
                },
            ];
            assert!(!crate::drops::peaks(&a).is_empty());
        }
        let context = ctx(&a, &b);
        let _scope = level::evidence::Evidence::new(&a, &b).enter();
        let reference = [&a, &b].map(|t| level::reference_power(t).unwrap());
        let grid = SourceGrid::new(&p, &a, &b);
        let frames = evidence::frames(&p, &context).unwrap();
        let prep = render::Prepared::new(&p, &context, &frames, 16.);
        let mut buffers = render::Scratch::default();
        let early = Fade { start: 4., end: 4. };
        let late = Fade {
            start: 10.,
            end: 10.,
        };
        let gap = [[early; 4], [late; 4]];
        render::apply_prepared_compact(&mut p, &frames, &gap, &prep, &mut buffers).unwrap();
        let mut failures = foreground::Failures::default();
        let rejects = |f: &foreground::Failures, shape: &Shape| {
            super::screening::rejects(f, shape, &p, &context, 16., &grid, reference)
        };
        assert!(!rejects(&failures, &gap));
        let passes = routed::with_projection(
            &p,
            &a,
            &b,
            Some(grid.clone()),
            Some(buffers.projection.clone()),
            || {
                foreground::preserved_without_melody(
                    &p,
                    &context,
                    &buffers.projection,
                    &mut failures,
                )
            },
        );
        assert!(!passes);
        assert_eq!(failures.peak.is_some(), peak);
        assert_eq!(failures.foreground.is_some(), !peak);
        // With exactly half the bar left, filter attenuation can tip a
        // real peak below the limit while its flat bound can still tie.
        // An earlier exit removes even that optimistic possibility.
        assert!(!foreground::peak_lost(1., 0.5));
        let earlier = Fade {
            start: 3.5,
            end: 3.5,
        };
        let wider_gap = [[earlier; 4], [late; 4]];
        assert!(rejects(&failures, &wider_gap));
        assert!(!rejects(&failures, &[[late; 4]; 2]));
        let mut shifted = wider_gap;
        shifted[1][1].start = 4f32.next_down();
        assert!(!rejects(&failures, &shifted));
    }
}

#[test]
fn an_audible_incoming_singer_can_repair_a_buried_lyric() {
    let (a, b, p) = fixture(1.);
    let context = ctx(&a, &b);
    let grid = SourceGrid::new(&p, &a, &b);
    let failures = foreground::Failures {
        lyric: Some(16 * 6),
        ..Default::default()
    };
    let rejects =
        |s: &Shape| super::screening::rejects(&failures, s, &p, &context, 16., &grid, [1.; 2]);
    let mut shape = [[Fade {
        start: 9.,
        end: 10.,
    }; 4]; 2];
    shape[0][0] = Fade { start: 1., end: 2. };
    assert!(rejects(&shape));
    shape[1][0] = shape[0][0];
    assert!(!rejects(&shape));
    shape[1][0] = Fade {
        start: f32::INFINITY,
        end: f32::INFINITY,
    };
    assert!(!rejects(&shape));
}
