//! Staged handovers: who owns the low end, where the bass lands, what counts as shared.
use super::*;
use mixless_protocol::PhraseBoundary;

fn mark(t: &mut mixless_protocol::TrackAnalysis, bars: &[f32], confidence: f32) {
    t.phrase_boundaries = bars
        .iter()
        .map(|bar| PhraseBoundary {
            time_sec: bar * 2.,
            confidence,
            novelty: 0.9,
        })
        .collect();
}

fn swap_at(bar: f32) -> Shape {
    let mut shape = [[Fade {
        start: bar - 1.,
        end: bar + 1.,
    }; 4]; 2];
    for deck in &mut shape {
        deck[3] = Fade {
            start: bar - 0.0625,
            end: bar + 0.0625,
        };
    }
    shape
}

#[test]
fn only_a_second_kick_loses_its_low_end() {
    let full = [1.; 4];
    let kit = [0., 1., 0., 0.];
    assert!(
        highpass(kit, full) > 200.,
        "B's kit under A's kick and bass"
    );
    let with_instruments = [0., 1., 1., 0.];
    assert!(
        highpass(with_instruments, full) > 200.,
        "joining instruments must not bring the second kick back"
    );
    let bass_without_kit = [1., 0., 1., 1.];
    assert_eq!(
        highpass(kit, bass_without_kit),
        20.,
        "the only kick drives the other record's bass"
    );
    assert_eq!(highpass(full, kit), 20., "the owner keeps its low end");
    let singer = [1., 1., 0., 0.];
    assert_eq!(highpass(singer, full), 20., "a voice keeps its body");
}

#[test]
fn a_bass_exchange_costs_less_on_a_phrase_both_records_share() {
    let (mut a, mut b, p) = fixture(1.);
    mark(&mut a, &[0., 8., 16.], 0.9);
    mark(&mut b, &[0., 8., 16.], 0.9);
    let c = ctx(&a, &b);
    let phrases = layers::Phrases::new(&p, &c, false);
    let shared = phrases.cost(&swap_at(8.));
    assert!(shared < 1e-3, "{shared}");
    assert!(
        phrases.cost(&swap_at(12.)) < 1e-3,
        "a four-bar half is a line"
    );
    assert!(phrases.cost(&swap_at(9.)) > 0.03);
    assert!(phrases.cost(&swap_at(8.5)) > phrases.cost(&swap_at(8.)) + 0.02);
    assert_eq!(
        layers::Phrases::new(&p, &c, true).cost(&swap_at(9.)),
        0.,
        "a user's range decides its own exchange"
    );

    // One bar between the records' phrases cannot be repaired by the swap.
    mark(&mut b, &[1., 9., 17.], 0.9);
    let c = ctx(&a, &b);
    let phrases = layers::Phrases::new(&p, &c, false);
    for bar in [8., 9.] {
        assert!(phrases.cost(&swap_at(bar)) > 0.05);
    }

    // Weak or missing marks are not evidence of a misplaced exchange.
    mark(&mut a, &[1.], 0.2);
    mark(&mut b, &[], 0.9);
    let c = ctx(&a, &b);
    assert_eq!(layers::Phrases::new(&p, &c, false).cost(&swap_at(7.)), 0.);
}

#[test]
fn staged_shapes_layer_or_trade_the_kits_and_keep_tonal_fades() {
    let (mut a, mut b, p) = fixture(1.);
    mark(&mut a, &[0., 8., 16.], 0.9);
    mark(&mut b, &[0., 8., 16.], 0.9);
    let c = ctx(&a, &b);
    let seed = swap_at(9.);
    let phrases = layers::Phrases::new(&p, &c, false);
    let make = |harmonic, launch, arrival| {
        layers::shapes(&[(0., seed)], &phrases, launch, arrival, 0., harmonic, 16.)
    };
    let shapes = make(true, 0., 16.);
    assert!(shapes
        .iter()
        .any(|s| { s[1][1].start == 0. && s[1][3].end == 8. && s[0][1].end >= 8. }));
    assert!(
        shapes
            .iter()
            .any(|s| s[0][1].end == s[1][1].end && s[1][1].end + 4. <= s[1][3].end),
        "B's kit can carry A's bass for a phrase"
    );
    for s in &shapes {
        for d in 0..2 {
            for part in [0, 2] {
                assert_eq!(s[d][part].start, seed[d][part].start);
                assert_eq!(s[d][part].end, seed[d][part].end);
            }
            for fade in s[d] {
                assert!(fade.start >= 0. && fade.start <= fade.end && fade.end <= 16.);
            }
        }
        assert_eq!(s[0][3].end, s[1][3].end, "one bass at a time");
    }
    // Across keys the bass stays beside the exchange its gates accepted.
    assert!(make(false, 0., 16.)
        .iter()
        .all(|s| (s[1][3].end - 9.).abs() <= 0.5));
    // Nothing may be staged before B launches or after its peak arrives.
    for s in make(true, 6., 10.) {
        assert!(s[1][1].start >= 6. - 1e-3 && s[1][3].end <= 10.);
    }
}

#[test]
fn a_ghost_layer_participates_without_counting_as_a_shared_bar() {
    let (a, b, mut p) = fixture(1.);
    let c = ctx(&a, &b);
    let reference = [
        crate::level::reference_power(&a).unwrap(),
        crate::level::reference_power(&b).unwrap(),
    ];
    let mut at = |db: f32| {
        p.lanes.xfader = Polyline::constant(0.);
        for filter in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
            filter.lp_hz = Polyline::constant(20000.);
            filter.hp_hz = Polyline::constant(20.);
        }
        p.lanes.gain_a = Polyline::constant(0.);
        p.lanes.gain_b = Polyline::constant(db);
        crate::experience::participation(&p, c.outgoing, c.incoming, reference)
    };
    let [heard, present] = at(-6.);
    assert!(heard > 15. && present > 15., "{heard} {present}");
    let [heard, present] = at(-16.);
    assert!(heard > 15., "still above the feasibility floor: {heard}");
    assert!(
        present < 1.,
        "but not a second record in the mix: {present}"
    );
}

#[test]
fn a_kit_layer_sits_nearer_than_a_second_melody() {
    use render::separation;
    assert!((separation([0., 1., 0., 0.]) - 0.5).abs() < 1e-6);
    assert!((separation([0., 1., 1., 0.]) - 0.125).abs() < 1e-6);
    assert!((separation([1., 1., 0., 0.]) - 0.125).abs() < 1e-6);
    assert!(
        separation([0., 1., 0.5, 0.]) < 0.5,
        "it closes as a melody opens"
    );
}
