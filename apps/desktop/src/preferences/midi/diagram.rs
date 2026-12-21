//! Clickable wireframe following the native deck, mixer and full-width FX layout.
use super::*;
use mixless_protocol::{DeckId, EqBand, StemKind};

#[derive(Clone, Copy)]
enum Shape {
    Button,
    Rack,
    Knob,
    Jog,
    Progress,
    Fader,
    Crossfader,
}

impl Preferences {
    fn map_control(
        &self,
        target: MidiTarget,
        label: &str,
        rect: [f32; 4],
        shape: Shape,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let h = rect[3];
        let selected = self.binding.target == target;
        let assigned = self.mapping_sources(&target);
        let color = if selected && self.quick_learning {
            theme::ACCENT
        } else if assigned.is_empty() {
            if selected {
                theme::ACCENT
            } else {
                theme::MUTED
            }
        } else {
            theme::LED_GREEN
        };
        let mut tip = format!(
            "{}\n{}",
            target.label_for(self.core.six_stems()),
            if assigned.is_empty() {
                "Unmapped".into()
            } else {
                assigned.join("\n")
            }
        );
        if let Some(hint) = target.availability_hint_for(self.core.six_stems()) {
            tip.push('\n');
            tip.push_str(hint);
        }
        let mut control = diagram_rect(rect)
            .occlude()
            .debug_selector(|| format!("diagram-{target:?}"))
            // Reset a visible tooltip when an automatic bind changes its text.
            .id(SharedString::from(format!("map-diagram-{target:?}-{tip}")))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(2.))
            .text_size(px(if matches!(shape, Shape::Knob) { 7. } else { 8. }))
            .line_height(px(10.))
            .whitespace_nowrap()
            .text_color(color)
            .cursor_pointer()
            .rounded(px(3.))
            .when(selected, |el| {
                el.bg(theme::with_alpha(
                    color,
                    if self.quick_learning { 0.18 } else { 0.08 },
                ))
            })
            .hover(|el| el.bg(theme::PANEL_RAISED));
        control = match shape {
            Shape::Rack => control
                .border_1()
                .border_color(theme::with_alpha(color, 0.55))
                .justify_around()
                .child("FX")
                .child("STEMS")
                .child(
                    div()
                        .absolute()
                        .top(gpui::relative(0.5))
                        .w_full()
                        .h(px(1.))
                        .bg(theme::LINE),
                ),
            Shape::Button => control
                .border_1()
                .border_color(theme::with_alpha(color, if selected { 0.9 } else { 0.45 }))
                .child(label.to_owned()),
            Shape::Knob => control
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .size(px(14.))
                        .rounded_full()
                        .border_1()
                        .border_color(color)
                        .child(
                            div()
                                .absolute()
                                .top(px(2.))
                                .left(gpui::relative(0.5))
                                .w(px(1.))
                                .h(px(4.))
                                .bg(color),
                        ),
                )
                .when(!label.is_empty(), |el| el.child(label.to_owned())),
            Shape::Progress => control.child(
                div()
                    .size(px(h - 4.))
                    .rounded_full()
                    .border_2()
                    .border_color(color),
            ),
            Shape::Jog => control.child(
                div()
                    .relative()
                    .flex_none()
                    .size(px((h - 4.).min(84.)))
                    .rounded_full()
                    .border_1()
                    .border_color(color)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px((h - 14.).min(74.)))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::with_alpha(color, 0.35))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(px((h - 36.).min(52.)))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme::with_alpha(color, 0.55))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(label.to_owned()),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(1.))
                            .left(gpui::relative(0.5))
                            .w(px(2.))
                            .h(px(6.))
                            .bg(color),
                    ),
            ),
            Shape::Fader => control
                .child(
                    div()
                        .relative()
                        .w(px(2.))
                        .h(px((h - 16.).max(16.)))
                        .bg(theme::LINE)
                        .child(
                            div()
                                .absolute()
                                .left(px(-4.))
                                .top(gpui::relative(0.45))
                                .w(px(10.))
                                .h(px(6.))
                                .bg(theme::PANEL_RAISED)
                                .border_1()
                                .border_color(color),
                        ),
                )
                .when(!label.is_empty(), |el| el.child(label.to_owned())),
            Shape::Crossfader => control.px_1().child(
                div().relative().w_full().h(px(2.)).bg(theme::LINE).child(
                    div()
                        .absolute()
                        .left(gpui::relative(0.5))
                        .top(px(-4.))
                        .w(px(5.))
                        .h(px(10.))
                        .bg(theme::PANEL_RAISED)
                        .border_1()
                        .border_color(color),
                ),
            ),
        };
        control
            .tooltip(move |_, cx| cx.new(|_| TextTip(tip.clone())).into())
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |s, _, window, cx| {
                    window.prevent_default();
                    if s.midi_learn_available() {
                        s.quick_learn_target(target.clone());
                    } else {
                        s.select_midi_target(target.clone());
                    }
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    pub(super) fn midi_diagram(&self, width: f32, cx: &Context<Self>) -> gpui::AnyElement {
        use MidiTarget::*;
        let six = self.core.six_stems();
        let extra = if six { 48. } else { 0. };
        let mut diagram = div()
            .debug_selector(|| "controller-diagram".into())
            .relative()
            // Absolute percentage children need a definite containing width.
            // Intrinsic measurement of this all-absolute flex item yields zero.
            .w(px(width))
            .h(px(342. + extra))
            .flex_none()
            .child(diagram_panel([0., 36., 370., 204.]))
            .child(diagram_panel([380., 36., 240., 204.]))
            .child(diagram_panel([630., 36., 370., 204.]))
            .child(diagram_panel([0., 248., 1000., 54. + extra]));
        for (target, label, x, w) in [
            (Quantize, "Q", 0., 40.),
            (Automix, "AUTO", 50., 65.),
            (AutomixPause, "PAUSE", 125., 65.),
            (AutomixSkip, "SKIP", 200., 55.),
            (AutomixShuffle, "SHUFFLE", 265., 75.),
        ] {
            diagram =
                diagram.child(self.map_control(target, label, [x, 4., w, 21.], Shape::Button, cx));
        }
        for (target, label, x) in [
            (CueMix, "CUE MIX", 580.),
            (MasterGain, "MASTER GAIN", 690.),
            (Master, "MASTER", 800.),
            (CueGain, "CUE VOL", 910.),
        ] {
            diagram =
                diagram.child(self.map_control(target, label, [x, 0., 90., 30.], Shape::Knob, cx));
        }
        for deck in [DeckId::A, DeckId::B] {
            diagram = self.diagram_deck(diagram, deck, cx);
            diagram = self.diagram_channel(diagram, deck, cx);
            diagram = self.diagram_fx(diagram, deck, cx);
        }
        diagram = diagram
            .child(diagram_label("A", [410., 220., 18., 16.], theme::DECK_A))
            .child(self.map_control(Xfader, "", [428., 220., 144., 16.], Shape::Crossfader, cx))
            .child(diagram_label("B", [572., 220., 18., 16.], theme::DECK_B))
            .when(six, |el| {
                el.child(diagram_rect([499., 253., 2., 92.]).bg(theme::LINE))
            })
            .when(!six, |el| {
                el.child(diagram_label("FX", [480., 267., 40., 16.], theme::MUTED))
            });
        for (target, label, x, w) in [
            (BrowsePlaylists, "PLAYLIST ↕", 0., 165.),
            (BrowseTracks, "TRACK ↕", 175., 205.),
            (LoadSelected { deck: DeckId::A }, "LOAD A", 390., 120.),
            (LoadSelected { deck: DeckId::B }, "LOAD B", 520., 120.),
            (LoadFocused, "LOAD FOCUS", 650., 160.),
        ] {
            diagram = diagram.child(self.map_control(
                target,
                label,
                [x, 312. + extra, w, 22.],
                Shape::Button,
                cx,
            ));
        }
        diagram
            .child(diagram_label(
                "Mapped",
                [870., 315. + extra, 130., 16.],
                theme::LED_GREEN,
            ))
            .into_any_element()
    }

    fn diagram_deck(&self, mut diagram: gpui::Div, deck: DeckId, cx: &Context<Self>) -> gpui::Div {
        use MidiTarget::*;
        let six = self.core.six_stems();
        let jog = if six { 165. } else { 189. };
        // Match the deck's outer controls, jog in the middle, gain/balance
        // inside. Only the body and performance groups mirror; cue numbers
        // and the track header still read left to right on both decks.
        let origin = if deck == DeckId::A { 0. } else { 630. };
        let rect = |[x, y, w, h]: [f32; 4]| {
            [
                origin + (if deck == DeckId::A { x } else { 390. - x - w }) * 370. / 390.,
                y,
                w * 370. / 390.,
                h,
            ]
        };
        diagram = diagram
            .child(diagram_label(
                if deck == DeckId::A {
                    "DECK A"
                } else {
                    "DECK B"
                },
                [origin + 10., 43., 70., 16.],
                theme::deck_color(deck),
            ))
            .child(diagram_rect([origin + 90., 49., 125., 2.]).bg(theme::LINE))
            .child(diagram_rect([origin + 90., 55., 75., 1.]).bg(theme::LINE_SOFT))
            .child(diagram_label(
                "BPM / KEY",
                [origin + 260., 43., 100., 16.],
                theme::MUTED,
            ));
        diagram = diagram.child(self.map_control(
            TimeDisplay { deck },
            "TIME",
            [origin + 214., 43., 42., 17.],
            Shape::Button,
            cx,
        ));
        for (target, label, r, shape) in [
            (Tempo { deck }, "TEMPO", [8., 94., 34., 90.], Shape::Fader),
            (Sync { deck }, "SYNC", [49., 71., 65., 17.], Shape::Button),
            (
                KeyLock { deck },
                "KEY LOCK",
                [49., 92., 65., 17.],
                Shape::Button,
            ),
            (
                Pitch { deck },
                "KEY",
                if six {
                    [60., 120., 43., 32.]
                } else {
                    [118., 71., 34., 30.]
                },
                Shape::Knob,
            ),
            (
                Position { deck },
                "",
                [jog, 77., 112., 107.],
                Shape::Progress,
            ),
            // Same rotation/touch targets as the platter. Paused jog audition
            // uses the monitor bus; position remains a separate absolute target.
            (Jog { deck }, "JOG", [jog + 16., 93., 80., 75.], Shape::Jog),
            (
                DeckGain { deck },
                "GAIN",
                [335., 73., 47., 31.],
                Shape::Knob,
            ),
            (
                Balance { deck },
                "BALANCE",
                [329., 151., 59., 31.],
                Shape::Knob,
            ),
            (Play { deck }, "▶", [10., 213., 48., 20.], Shape::Button),
            (
                TemporaryCue { deck },
                "CUE",
                [64., 213., 48., 20.],
                Shape::Button,
            ),
            (
                LoopDouble { deck },
                "▲",
                [325., 190., 55., 11.],
                Shape::Button,
            ),
            (Loop { deck }, "LOOP", [325., 204., 55., 16.], Shape::Button),
            (
                LoopHalve { deck },
                "▼",
                [325., 222., 55., 11.],
                Shape::Button,
            ),
        ] {
            diagram = diagram.child(self.map_control(target, label, rect(r), shape, cx));
        }
        // SHIFT is a native UI modifier, not an independently mappable target.
        diagram = diagram.child(
            diagram_label("SHIFT", rect([8., 71., 34., 17.]), theme::MUTED)
                .border_1()
                .border_color(theme::LINE)
                .rounded(px(2.)),
        );
        if !six {
            // Keep the same four always-visible slots as the native deck. Learning
            // stays available even while the live performance controls are disabled.
            for (stem, label, r) in [
                (StemKind::Vocals, "VOCAL", [49., 110., 40., 26.]),
                (StemKind::Drums, "DRUMS", [94., 110., 40., 26.]),
                (StemKind::Bass, "BASS", [49., 140., 40., 26.]),
                (StemKind::Instruments, "OTHER", [94., 140., 40., 26.]),
            ] {
                diagram = diagram.child(self.map_control(
                    Stem { deck, stem },
                    label,
                    rect(r),
                    Shape::Knob,
                    cx,
                ));
            }
        }
        let pads_x = rect([120., 0., 194., 0.])[0];
        for index in 0..8 {
            diagram = diagram.child(self.map_control(
                Cue { deck, index },
                &(index + 1).to_string(),
                [
                    pads_x + (index % 4) as f32 * 49. * 370. / 390.,
                    190. + (index / 4) as f32 * 23.,
                    47. * 370. / 390.,
                    20.,
                ],
                Shape::Button,
                cx,
            ));
        }
        diagram
    }

    fn diagram_channel(
        &self,
        mut diagram: gpui::Div,
        deck: DeckId,
        cx: &Context<Self>,
    ) -> gpui::Div {
        use MidiTarget::*;
        let origin = if deck == DeckId::A { 384. } else { 504. };
        diagram = diagram.child(diagram_label(
            if deck == DeckId::A { "A" } else { "B" },
            [origin, 41., 112., 13.],
            theme::deck_color(deck),
        ));
        // TRIM/FILTER/RES retain their order; EQ and fader columns mirror.
        for (i, (target, label)) in [
            (Gain { deck }, "TRIM"),
            (Filter { deck }, "FILTER"),
            (Resonance { deck }, "RES"),
        ]
        .into_iter()
        .enumerate()
        {
            diagram = diagram.child(self.map_control(
                target,
                label,
                [origin + i as f32 * 38., 58., 34., 29.],
                Shape::Knob,
                cx,
            ));
        }
        let (eq_x, kill_x, fader_x, meter_x) = if deck == DeckId::A {
            (405., 386., 456., 445.)
        } else {
            (559., 600., 509., 549.)
        };
        for (i, (band, label)) in [
            (EqBand::High, "HI"),
            (EqBand::Mid, "MID"),
            (EqBand::Low, "LOW"),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 94. + i as f32 * 36.;
            diagram = diagram
                .child(self.map_control(
                    Eq { deck, band },
                    label,
                    [eq_x, y, 36., 30.],
                    Shape::Knob,
                    cx,
                ))
                .child(self.map_control(
                    EqKill { deck, band },
                    "",
                    [kill_x, y + 7., 14., 10.],
                    Shape::Button,
                    cx,
                ));
        }
        for row in 0..18 {
            for side in 0..2 {
                diagram = diagram.child(
                    diagram_rect([meter_x + side as f32 * 4., 94. + row as f32 * 5.5, 2., 3.])
                        .bg(theme::LINE),
                );
            }
        }
        diagram
            .child(self.map_control(
                Fader { deck },
                "",
                [fader_x, 91., 35., 105.],
                Shape::Fader,
                cx,
            ))
            .child(self.map_control(
                Pfl { deck },
                "PFL",
                [fader_x - 2., 202., 39., 15.],
                Shape::Button,
                cx,
            ))
    }

    fn diagram_fx(&self, mut diagram: gpui::Div, deck: DeckId, cx: &Context<Self>) -> gpui::Div {
        use MidiTarget::*;
        let rect =
            |[x, y, w, h]: [f32; 4]| [if deck == DeckId::A { x } else { 1000. - x - w }, y, w, h];
        let six = self.core.six_stems();
        diagram = diagram.child(diagram_label(
            if deck == DeckId::A { "A" } else { "B" },
            rect(if six {
                [3., 291., 20., 16.]
            } else {
                [6., 267., 20., 16.]
            }),
            theme::deck_color(deck),
        ));
        if six {
            // Both banks remain visible while learning. Selecting a mix or
            // mute changes the adjacent three EQ targets just as on the deck.
            diagram = diagram.child(self.map_control(
                RackToggle { deck },
                "",
                rect([25., 253., 51., 92.]),
                Shape::Rack,
                cx,
            ));
            let selected = self
                .binding
                .target
                .stem_lane()
                .filter(|(owner, _)| *owner == deck)
                .map_or(StemKind::Vocals, |(_, stem)| stem);
            for (i, stem) in StemKind::MIXER.into_iter().enumerate() {
                let x = 81. + i as f32 * 46.;
                if selected == stem {
                    diagram = diagram.child(
                        diagram_rect(rect([x, 301., 45., 44.]))
                            .bg(theme::with_alpha(theme::deck_color(deck), 0.10)),
                    );
                }
                diagram = diagram
                    .child(self.map_control(
                        StemMute { deck, stem },
                        crate::fx::stem_name(stem),
                        rect([x, 302., 45., 17.]),
                        Shape::Button,
                        cx,
                    ))
                    .child(self.map_control(
                        MidiTarget::stem_mix(deck, stem),
                        "",
                        rect([x, 321., 45., 23.]),
                        Shape::Knob,
                        cx,
                    ));
            }
            let x = rect([362., 301., 132., 44.])[0];
            diagram = diagram
                .child(diagram_panel([x, 301., 132., 44.]).bg(theme::PANEL_INSET))
                .child(diagram_label(
                    &format!("{} EQ", crate::fx::stem_name(selected)),
                    [x, 301., 132., 14.],
                    theme::deck_color(deck),
                ));
            for (i, (band, label)) in [
                (EqBand::High, "HI"),
                (EqBand::Mid, "MID"),
                (EqBand::Low, "LOW"),
            ]
            .into_iter()
            .enumerate()
            {
                diagram = diagram.child(self.map_control(
                    StemEq {
                        deck,
                        stem: selected,
                        band,
                    },
                    label,
                    [x + i as f32 * 44., 315., 44., 30.],
                    Shape::Knob,
                    cx,
                ));
            }
        }
        let (start, step, width) = if six {
            (81., 104., 102.)
        } else {
            (32., 112., 106.)
        };
        for slot in 0..4 {
            let x = start + slot as f32 * step;
            diagram =
                diagram.child(diagram_panel(rect([x, 253., width, 44.])).bg(theme::PANEL_INSET));
            for (target, label, r, shape) in [
                (
                    FxPrevious { deck, slot },
                    if deck == DeckId::A { "◀" } else { "▶" },
                    [x + 4., 257., 14., 16.],
                    Shape::Button,
                ),
                (
                    FxOn { deck, slot },
                    "",
                    [
                        x + if six { 21. } else { 22. },
                        257.,
                        if six { 60. } else { 62. },
                        16.,
                    ],
                    Shape::Button,
                ),
                (
                    FxNext { deck, slot },
                    if deck == DeckId::A { "▶" } else { "◀" },
                    [x + width - 18., 257., 14., 16.],
                    Shape::Button,
                ),
                (
                    FxMix { deck, slot },
                    "",
                    [x + 26., 276., 22., 18.],
                    Shape::Knob,
                ),
            ] {
                let label = if matches!(target, FxOn { .. }) {
                    format!("FX {}", slot + 1)
                } else {
                    label.into()
                };
                diagram = diagram.child(self.map_control(target, &label, rect(r), shape, cx));
            }
            // HOLD has no MIDI target; retain its outline as a visual landmark.
            diagram = diagram
                .child(diagram_label(
                    "MIX",
                    rect([x + 4., 278., 22., 14.]),
                    theme::MUTED,
                ))
                .child(diagram_label(
                    "…",
                    rect([x + 50., 277., 15., 14.]),
                    theme::MUTED,
                ))
                .child(
                    diagram_label(
                        "HOLD",
                        rect([x + if six { 66. } else { 68. }, 276., 34., 18.]),
                        theme::MUTED,
                    )
                    .border_1()
                    .border_color(theme::LINE)
                    .rounded(px(2.)),
                );
        }
        diagram
    }
}

// Horizontal coordinates share a 1000-unit viewbox; vertical dimensions stay
// legible at the Preferences window's 720px minimum width.
fn diagram_rect([x, y, w, h]: [f32; 4]) -> gpui::Div {
    div()
        .absolute()
        .left(gpui::relative(x / 1000.))
        .top(px(y))
        .w(gpui::relative(w / 1000.))
        .h(px(h))
}

fn diagram_panel(rect: [f32; 4]) -> gpui::Div {
    diagram_rect(rect)
        .border_1()
        .border_color(theme::LINE)
        .rounded(px(4.))
}

fn diagram_label(label: &str, rect: [f32; 4], color: gpui::Rgba) -> gpui::Div {
    diagram_rect(rect)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(7.))
        .line_height(px(10.))
        .whitespace_nowrap()
        .text_color(color)
        .child(label.to_owned())
}
