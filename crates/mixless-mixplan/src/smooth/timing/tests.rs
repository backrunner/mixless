use super::*;
use mixless_protocol::SectionLabel;

fn track(id: i64, bpm: f32) -> TrackAnalysis {
    crate::tests::track(id, bpm, "8A", SectionLabel::Intro, 128, 0.7, 0.4)
}

#[test]
fn delayed_clock_has_the_same_rates_knots_and_rejections() {
    let mut rejected = false;
    let mut accepted = false;
    for (bpm, factor, hold) in [
        (120., 1., true),
        (121., 1., false),
        (170., 1., true),
        (60., 0.5, true),
        (240., 2., true),
    ] {
        let a = track(1, 120.);
        let b = track(2, bpm);
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_in: &[],
            cues_out: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let fit = |defer| {
            prepare(
                &ctx,
                TransitionMode::BeatBlend,
                16.,
                4.,
                0.,
                0.,
                factor,
                hold,
                1.,
                true,
                false,
                defer,
                None,
            )
        };
        let mut late = fit(true).unwrap();
        let done = late.pending.take().unwrap().integrate(
            &ctx,
            &mut late.lanes,
            &late.source_a,
            &late.source_b,
        );
        match (fit(false), done) {
            (None, None) => rejected = true,
            (Some(early), Some((clock, master, _))) => {
                accepted = true;
                let bits = |l: Polyline| {
                    l.nodes
                        .into_iter()
                        .map(|(u, t)| (u.to_bits(), t.to_bits()))
                        .collect::<Vec<_>>()
                };
                let grid_bits = |g: &SourceGrid, t: &TrackAnalysis| {
                    g.to_vec(t)
                        .into_iter()
                        .map(|(u, sec)| (u.to_bits(), sec.to_bits()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(bits(early.clock), bits(clock));
                assert_eq!(bits(early.master), bits(master));
                assert_eq!(bits(early.lanes.rate_a), bits(late.lanes.rate_a));
                assert_eq!(bits(early.lanes.rate_b), bits(late.lanes.rate_b));
                assert_eq!(
                    grid_bits(&early.source_a, &a),
                    grid_bits(&late.source_a, &a)
                );
                assert_eq!(
                    grid_bits(&early.source_b, &b),
                    grid_bits(&late.source_b, &b)
                );
            }
            _ => panic!("timing result changed for {bpm} BPM"),
        }
    }
    assert!(rejected && accepted);
}

#[test]
fn voice_cursor_matches_original_queries_with_grid_rounding_gaps_and_wraps() {
    let mut t = track(1, 138.);
    t.bars.remove(9);
    for (i, b) in t.bars.iter_mut().enumerate() {
        b.vocal_presence = (i % 4) as f32 / 4.;
        b.vocal_confidence = (i % 3 == 0).then_some(0.98);
    }
    for n in [1, 7, 31, 87, 128] {
        let source = Polyline {
            nodes: (0..=n * 64)
                .map(|i| (i as f32 / 64., Grid(&t).sec(4.5 + i as f32 / 16.)))
                .collect(),
        };
        let grid = SourceGrid::Explicit(source.nodes.clone());
        let mut cursor = VoiceCursor::new(&t, &grid);
        for meter in [3, 4, 7] {
            let samples = n * meter * 4;
            for j in 0..samples {
                let u = n as f32 * ((j as f32 + 0.5) / samples as f32);
                let sec = cursor.source(u);
                assert_eq!(sec.to_bits(), source.sample(u).to_bits());
                let query = if j % 37 == 0 {
                    sec.rem_euclid(1.7)
                } else {
                    sec
                };
                for confidence in [true, false] {
                    let want = feature(&t, query).map_or(1., |b| {
                        if confidence {
                            crate::vocals::risk(b)
                        } else {
                            b.vocal_presence
                        }
                    });
                    assert_eq!(cursor.level(query, confidence).to_bits(), want.to_bits());
                }
            }
        }
    }
}
