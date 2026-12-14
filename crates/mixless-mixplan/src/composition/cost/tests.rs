use super::*;
use crate::composition::Fade;

#[test]
fn prepared_reductions_match_original_cost_bits_for_success_and_rejection() {
    let mut seed = 19u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / 16777216.
    };
    let frames: Vec<_> = (0..129)
        .map(|i| Frame {
            u: i as f32 / 8.,
            sec: i as f32 / 4.,
            bands: std::array::from_fn(|_| {
                std::array::from_fn(|_| std::array::from_fn(|_| 0.0001 + next() * 0.01))
            }),
            voice: [0., 0.],
        })
        .collect();
    let (mut accepted, mut rejected, mut shared) = (0, 0, 0);
    for tonality in [Tonality::Compatible, Tonality::Unknown, Tonality::Conflict] {
        let prepared = Prepared::new(&frames, tonality);
        for i in 0..160 {
            let mut shape: Shape = std::array::from_fn(|d| {
                std::array::from_fn(|s| {
                    let start = ((i * (s + 1) + d * 3) % 60) as f32 / 4.;
                    Fade {
                        start,
                        end: (start + (s + 1) as f32 / 4.).min(16.),
                    }
                })
            });
            if i % 4 == 0 {
                shape = [[Fade { start: 4., end: 8. }; 4]; 2];
            }
            let expected = reference::cost(&frames, &shape, tonality).map(f32::to_bits);
            let actual = prepared.score(&shape).ok().map(f32::to_bits);
            assert_eq!(actual, expected, "shape {i}, {tonality:?}");
            if prepared
                .score(&shape)
                .is_err_and(|reason| reason.independent_of_drums())
            {
                shared += 1;
                for offset in [-4., 0., 4., 20.] {
                    let mut changed = shape;
                    changed[0][1] = Fade {
                        start: offset,
                        end: offset + 0.5,
                    };
                    changed[1][1] = Fade {
                        start: offset - 2.,
                        end: offset + 4.,
                    };
                    assert_eq!(reference::cost(&frames, &changed, tonality), None);
                }
            }
            if actual.is_some() {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
    }
    assert!(accepted >= 40 && rejected >= 40);
    assert!(shared >= 40);
}

#[test]
fn skipped_schedules_fail_the_original_full_frame_score() {
    use crate::composition::search::{Costs, Failures};
    let mut skipped = 0;
    let mut accepted = 0;
    for n in [4., 11., 32., 64.] {
        let frames: Vec<_> = (0..=128)
            .map(|i| Frame {
                u: n * i as f32 / 128.,
                sec: i as f32 / 4.,
                bands: std::array::from_fn(|d| {
                    std::array::from_fn(|s| {
                        let active = (i / 7 + d + s) % 3 != 0;
                        [if active { 0.01 } else { 0.000001 }; 3]
                    })
                }),
                voice: if i % 19 == 0 { [0.8; 2] } else { [0.; 2] },
            })
            .collect();
        for tonality in [Tonality::Compatible, Tonality::Conflict, Tonality::Unknown] {
            let costs = Costs::new(&frames, tonality);
            let mut failures = Failures::default();
            for i in 0..256 {
                let mut shape: Shape = std::array::from_fn(|d| {
                    std::array::from_fn(|s| {
                        let x = (i * (2 * s + 1) + d * 7 + s * 3) % 32;
                        let start = x as f32 * n / 32.;
                        Fade {
                            start,
                            end: (start + ((i + s) % 4) as f32 * 0.25).min(n),
                        }
                    })
                });
                if i % 13 == 0 {
                    shape = [[Fade { start: 1., end: 3. }; 4]; 2];
                }
                for j in 0..5 {
                    let at = n * j as f32 / 5.;
                    shape[1][1] = Fade {
                        start: at,
                        end: at + 1.,
                    };
                    if j == 3 {
                        shape[1][0] = Fade { start: n, end: n };
                    }
                    let expected = reference::cost(&frames, &shape, tonality).map(f32::to_bits);
                    if failures.rejects(&shape) {
                        skipped += 1;
                        assert_eq!(expected, None, "{tonality:?} {i} {j}");
                    } else {
                        let actual = costs
                            .get_with_local(&shape, &mut failures)
                            .map(f32::to_bits);
                        accepted += usize::from(actual.is_some());
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    }
    assert!(skipped > 100 && accepted > 100);
}
