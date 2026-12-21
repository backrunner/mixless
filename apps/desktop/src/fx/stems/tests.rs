use super::*;
use gpui::{AppContext, IntoElement, Modifiers, Render, TestAppContext};
use std::sync::Arc;

fn load(
    core: &Arc<crate::state::AppCore>,
    deck: DeckId,
    id: mixless_protocol::TrackId,
    bass: Option<bool>,
) {
    let source = Arc::new(mixless_engine::AudioBuffer {
        samples: vec![0.1; 512],
        frames: 256,
        sample_rate: 48000,
        loudness: Default::default(),
    });
    let wave = Arc::new(mixless_engine::compute_preview_waveform(&source, 16));
    core.engine
        .load_buffer_if(
            deck,
            id,
            source.clone(),
            wave,
            "Stem control fixture".into(),
            "".into(),
            || true,
        )
        .unwrap();
    if let Some(bass) = bass {
        let stems = if bass {
            mixless_engine::StemBuffer::six(
                48000,
                vec![0.; 512],
                vec![0.; 512],
                vec![0.; 512],
                vec![0.; 512],
                vec![0.; 512],
            )
        } else {
            mixless_engine::StemBuffer::new(48000, vec![0.; 512], vec![0.; 512])
        }
        .unwrap();
        assert!(
            core.engine
                .attach_stems(deck, id, &source, Arc::new(stems))
                .unwrap()
        );
    }
}

struct Grid(gpui::Entity<UiState>);
fn show_stems(s: &mut UiState) {
    for d in [DeckId::A, DeckId::B] {
        s.set_rack_page(d, true);
    }
    for r in &mut s.racks {
        r.advance(std::time::Instant::now(), true);
    }
}
const CONTROLS: [(DeckId, StemKind, &str, &str); 12] = [
    (
        DeckId::A,
        StemKind::Keys,
        "stem-control-A-Keys",
        "stem-toggle-A-Keys",
    ),
    (
        DeckId::A,
        StemKind::Sfx,
        "stem-control-A-Sfx",
        "stem-toggle-A-Sfx",
    ),
    (
        DeckId::B,
        StemKind::Keys,
        "stem-control-B-Keys",
        "stem-toggle-B-Keys",
    ),
    (
        DeckId::B,
        StemKind::Sfx,
        "stem-control-B-Sfx",
        "stem-toggle-B-Sfx",
    ),
    (
        DeckId::A,
        StemKind::Vocals,
        "stem-control-A-Vocals",
        "stem-toggle-A-Vocals",
    ),
    (
        DeckId::A,
        StemKind::Drums,
        "stem-control-A-Drums",
        "stem-toggle-A-Drums",
    ),
    (
        DeckId::A,
        StemKind::Bass,
        "stem-control-A-Bass",
        "stem-toggle-A-Bass",
    ),
    (
        DeckId::A,
        StemKind::Instruments,
        "stem-control-A-Instruments",
        "stem-toggle-A-Instruments",
    ),
    (
        DeckId::B,
        StemKind::Vocals,
        "stem-control-B-Vocals",
        "stem-toggle-B-Vocals",
    ),
    (
        DeckId::B,
        StemKind::Drums,
        "stem-control-B-Drums",
        "stem-toggle-B-Drums",
    ),
    (
        DeckId::B,
        StemKind::Bass,
        "stem-control-B-Bass",
        "stem-toggle-B-Bass",
    ),
    (
        DeckId::B,
        StemKind::Instruments,
        "stem-control-B-Instruments",
        "stem-toggle-B-Instruments",
    ),
];
impl Render for Grid {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        self.0.update(cx, |s, cx| s.render_fxbar(cx))
    }
}

#[gpui::test]
fn stem_grid_stays_visible_and_blocks_mouse_controls_until_audio_is_ready(cx: &mut TestAppContext) {
    let (_dir, core, ids) = crate::automix::tests::fixture();
    core.force_six_for_test();
    load(&core, DeckId::A, ids[0], None);
    // A retained value must not be reset or muted while its audio is unavailable.
    for deck in [DeckId::A, DeckId::B] {
        for stem in StemKind::MIXER {
            core.engine
                .dispatch(Command::SetStemGain {
                    deck,
                    stem,
                    value: 0.25,
                })
                .unwrap();
        }
    }
    let state = cx.new(|cx| {
        let mut s = UiState::new(core.clone(), cx);
        s.snapshot = core.engine.snapshot();
        show_stems(&mut s);
        s
    });
    let (grid, cx) = cx.add_window_view(|_, _| Grid(state.clone()));
    cx.simulate_resize(gpui::size(px(1180.), px(100.)));
    cx.run_until_parked();
    for (deck, stem, control, toggle) in CONTROLS {
        assert!(cx.debug_bounds(control).is_some());
        let label = cx.debug_bounds(toggle).unwrap();
        cx.simulate_click(label.center(), Modifiers::default());
        state.update(cx, |s, _| {
            let ctl = KnobCtl::Stem(deck, stem);
            s.begin_knob(ctl, 100.);
            s.drag_move(0., 0.);
            s.reset_knob(ctl);
            s.end_drag();
        });
        assert_eq!(
            core.engine.snapshot().deck(deck).stem_levels()[stem.index()],
            0.25
        );
    }
    // An incompatible cache never enables even the overlapping lanes.
    load(&core, DeckId::A, ids[0], Some(false));
    core.engine
        .dispatch(Command::SetStemGain {
            deck: DeckId::A,
            stem: StemKind::Bass,
            value: 0.25,
        })
        .unwrap();
    state.update(cx, |s, _| s.snapshot = core.engine.snapshot());
    grid.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    for (stem, selector, expected) in [
        (StemKind::Vocals, "stem-toggle-A-Vocals", 1.),
        (StemKind::Bass, "stem-toggle-A-Bass", 0.25),
    ] {
        let label = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(label.center(), Modifiers::default());
        assert_eq!(
            core.engine.snapshot().decks[0].stem_levels()[stem.index()],
            expected
        );
        assert!(!core.engine.snapshot().decks[0].stem_muted[stem.index()]);
    }
    load(&core, DeckId::A, ids[0], Some(true));
    state.update(cx, |s, _| s.snapshot = core.engine.snapshot());
    grid.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    let label = cx.debug_bounds("stem-toggle-A-Bass").unwrap();
    cx.simulate_click(label.center(), Modifiers::default());
    assert_eq!(
        core.engine.snapshot().decks[0].stem_gain[StemKind::Bass.index()],
        1.
    );
    assert!(core.engine.snapshot().decks[0].stem_muted[StemKind::Bass.index()]);
}

#[gpui::test]
fn stale_stem_input_and_an_existing_drag_cannot_change_a_replacement_track(
    cx: &mut TestAppContext,
) {
    let (_dir, core, ids) = crate::automix::tests::fixture();
    core.force_six_for_test();
    load(&core, DeckId::A, ids[0], Some(true));
    let state = cx.new(|cx| {
        let mut s = UiState::new(core.clone(), cx);
        s.snapshot = core.engine.snapshot();
        s
    });
    state.update(cx, |s, _| {
        s.begin_knob(KnobCtl::Stem(DeckId::A, StemKind::Vocals), 100.)
    });
    load(&core, DeckId::A, ids[1], None);
    // The old rendered UI still says ready; dispatch must check the engine.
    state.update(cx, |s, _| {
        s.dispatch(Command::SetStemGain {
            deck: DeckId::A,
            stem: StemKind::Vocals,
            value: 0.,
        })
    });
    assert_eq!(core.engine.snapshot().decks[0].stem_gain[0], 1.);
    // A replacement can finish before the next UI poll; track identity still
    // has to cancel the old gesture rather than resuming it on the new source.
    load(&core, DeckId::A, ids[1], Some(true));
    state.update(cx, |s, _| {
        s.dispatch(Command::SetStemGain {
            deck: DeckId::A,
            stem: StemKind::Vocals,
            value: 0.,
        })
    });
    assert_eq!(core.engine.snapshot().decks[0].stem_gain[0], 1.);
    state.update(cx, |s, _| {
        s.poll();
        s.drag_move(0., 200.);
    });
    assert_eq!(core.engine.snapshot().decks[0].stem_gain[0], 1.);
}

#[gpui::test]
fn rack_at_minimum_width_has_independent_pages_and_real_controls(cx: &mut TestAppContext) {
    use gpui::{MouseUpEvent, point};
    let (_dir, core, ids) = crate::automix::tests::fixture();
    core.force_six_for_test();
    for (deck, id) in [(DeckId::A, ids[0]), (DeckId::B, ids[1])] {
        load(&core, deck, id, Some(true));
        assert!(core.engine.six_stems_ready(deck));
    }
    let (view, cx) = cx.add_window_view(|_, cx| UiState::new(core.clone(), cx));
    cx.simulate_resize(gpui::size(px(1180.), px(760.)));
    cx.run_until_parked();
    let a = cx.debug_bounds("rack-A-STEMS").unwrap();
    let b = cx.debug_bounds("rack-B-STEMS").unwrap();
    assert!(a.size.height >= px(32.) && a.size.width >= px(50.));
    assert!(cx.debug_bounds("stem-control-A-Vocals").is_none());
    cx.simulate_click(a.center(), Modifiers::default());
    view.update(cx, |s, cx| {
        assert!(s.racks[0].stems && !s.racks[1].stems);
        s.racks[0].advance(std::time::Instant::now(), true);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("stem-control-B-Keys").is_none());
    let mut right = a.right();
    for stem in StemKind::MIXER {
        let cell = cx
            .debug_bounds(
                CONTROLS
                    .iter()
                    .find(|(deck, lane, ..)| *deck == DeckId::A && *lane == stem)
                    .unwrap()
                    .2,
            )
            .unwrap();
        assert!(
            cell.size.width >= px(51.)
                && cell.left() >= right - px(1.)
                && cell.left() <= right + px(2.),
            "{stem:?} {cell:?} previous {right:?}"
        );
        right = cell.right();
    }
    let key = cx.debug_bounds("knob-Stem(A, Keys)-").unwrap().center();
    cx.simulate_click(key, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("stem-eq-A-Keys").is_some());
    assert_eq!(core.engine.snapshot().decks[0].stem_levels()[4], 1.);
    cx.simulate_mouse_down(key, MouseButton::Left, Modifiers::default());
    let down = point(key.x, key.y + px(40.));
    cx.simulate_mouse_move(down, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(down, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(core.engine.snapshot().decks[0].stem_levels()[4], 0.75);
    let low = cx
        .debug_bounds("knob-StemEq(A, Keys, Low)-")
        .unwrap()
        .center();
    let fine = Modifiers {
        shift: true,
        ..Default::default()
    };
    cx.simulate_mouse_down(low, MouseButton::Left, fine);
    cx.simulate_mouse_up(point(low.x, low.y + px(40.)), MouseButton::Left, fine);
    cx.run_until_parked();
    let [first, second] = core.engine.snapshot().decks;
    assert_eq!(first.stem_eq_db[4], [-1.5, 0., 0.]);
    assert_eq!(second.stem_eq_db[4], [0.; 3]);
    cx.simulate_event(MouseDownEvent {
        position: low,
        button: MouseButton::Left,
        click_count: 2,
        modifiers: Modifiers::default(),
        first_mouse: false,
    });
    cx.simulate_event(MouseUpEvent {
        position: low,
        button: MouseButton::Left,
        click_count: 2,
        modifiers: Modifiers::default(),
    });
    cx.run_until_parked();
    assert_eq!(core.engine.snapshot().decks[0].stem_eq_db[4], [0.; 3]);
    let label = cx.debug_bounds("stem-toggle-A-Keys").unwrap();
    for muted in [true, false] {
        cx.simulate_click(label.center(), Modifiers::default());
        cx.run_until_parked();
        let d = &core.engine.snapshot().decks[0];
        assert_eq!(d.stem_muted[4], muted);
        assert_eq!(d.stem_levels()[4], 0.75);
    }
    cx.simulate_click(b.center(), Modifiers::default());
    view.update(cx, |s, cx| {
        assert!(s.racks[1].stems);
        s.racks[1].advance(std::time::Instant::now(), true);
        cx.notify();
    });
    cx.run_until_parked();
    let mut left = b.left();
    for stem in StemKind::MIXER {
        let cell = cx
            .debug_bounds(
                CONTROLS
                    .iter()
                    .find(|(deck, lane, ..)| *deck == DeckId::B && *lane == stem)
                    .unwrap()
                    .2,
            )
            .unwrap();
        assert!(cell.right() <= left + px(1.) && cell.right() >= left - px(2.));
        left = cell.left();
    }
    let fx = cx.debug_bounds("rack-A-FX").unwrap();
    cx.simulate_click(fx.center(), Modifiers::default());
    view.update(cx, |s, _| {
        assert!(!s.racks[0].stems && s.racks[1].stems);
        assert_eq!(s.racks[0].selected, StemKind::Keys);
        assert_eq!(s.racks[1].selected, StemKind::Vocals);
        assert_eq!(s.deck(DeckId::A).stem_levels()[4], 0.75);
    });
}

#[gpui::test]
fn a_page_change_only_ends_the_owner_hold_and_leaves_latched_effects_alone(
    cx: &mut TestAppContext,
) {
    let (_dir, core, _) = crate::automix::tests::fixture();
    core.force_six_for_test();
    let view = cx.new(|cx| UiState::new(core.clone(), cx));
    view.update(cx, |s, _| {
        s.toggle_fx(DeckId::A, 0);
        s.begin_momentary_fx(DeckId::B, 2);
        s.set_rack_page(DeckId::A, true);
        assert!(s.momentary_fx_active(DeckId::B, 2));
        assert!(s.fx[0][0].on);
        s.set_rack_page(DeckId::B, true);
        assert!(!s.momentary_fx_active(DeckId::B, 2));
        assert!(!s.fx[1][2].on);
        s.set_rack_page(DeckId::A, false);
        assert!(s.fx[0][0].on);
    });
}
