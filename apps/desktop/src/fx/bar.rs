//! Mirrored deck FX slots, latch/hold controls and editor entry points.

use gpui::{IntoElement, MouseButton, MouseDownEvent, SharedString, prelude::*, px};
use mixless_protocol::DeckId;

use crate::{
    controls::{KnobSpec, knob},
    state::{KnobCtl, UiState},
    theme,
    views::deck::deck_label,
};

impl UiState {
    pub(super) fn fx_slot(
        &self,
        cx: &mut gpui::Context<Self>,
        deck: DeckId,
        slot: usize,
    ) -> gpui::AnyElement {
        let rack = self.core.six_stems();
        let fx = self.fx[deck.index()][slot].clone();
        let on = fx.on;
        let held = self.momentary_fx_active(deck, slot);
        let active = on || held;
        let automated = self.snapshot.automix_fx[deck.index()].insert == Some(slot);
        let dc = theme::deck_color(deck);
        let kind: SharedString = fx.kind.label().into();

        let arrow = |cx: &mut gpui::Context<Self>, dir: i32| {
            // B is a true horizontal mirror of A, including arrow direction,
            // rather than only reversing the child order.
            let arrow_glyph = match (deck, dir > 0) {
                (DeckId::A, true) | (DeckId::B, false) => "▶",
                (DeckId::A, false) | (DeckId::B, true) => "◀",
            };
            let dir_idx = if dir > 0 { 1usize } else { 0usize };
            let el = gpui::div()
                .id(("fx-arrow", (deck.index() * 8 + slot) * 2 + dir_idx))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .when(rack, |e| e.w(px(17.)).h(px(22.)))
                .when(!rack, |e| e.size(px(14.)))
                .rounded(px(3.))
                .text_size(px(if rack { 8. } else { 7. }))
                .text_color(if rack {
                    gpui::rgb(0xd5d1c8)
                } else {
                    theme::MUTED
                })
                .hover(|s| s.bg(theme::PANEL_RAISED))
                .child(arrow_glyph);
            let state = cx.entity();
            el.on_click(move |_ev, _window, cx| {
                state.update(cx, |s, cx| {
                    s.cycle_fx(deck, slot, dir);
                    cx.notify();
                });
            })
        };
        let kind_btn = {
            let state = cx.entity();
            let el = gpui::div()
                .id(("fx-kind", deck.index() * 8 + slot))
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .justify_center()
                .h(px(22.))
                .px_1()
                .rounded(px(4.))
                .border_1()
                .border_color(if active {
                    theme::with_alpha(dc, 0.65)
                } else {
                    if rack {
                        gpui::rgb(0x38383e).into()
                    } else {
                        theme::LINE.into()
                    }
                })
                .bg(if active {
                    theme::with_alpha(dc, if held { 0.30 } else { 0.16 })
                } else {
                    if rack {
                        gpui::rgb(0x101012).into()
                    } else {
                        theme::PANEL_INSET.into()
                    }
                })
                .text_size(px(if rack { 10. } else { 9. }))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(if active {
                    dc
                } else if rack {
                    theme::TEXT
                } else {
                    theme::MUTED
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .hover(|s| s.bg(theme::PANEL_RAISED))
                .child(gpui::div().min_w_0().truncate().child(kind.clone()));
            el.on_click(move |_ev, _window, cx| {
                state.update(cx, |s, cx| {
                    s.toggle_fx(deck, slot);
                    cx.notify();
                });
            })
        };

        let hold = {
            let down = cx.listener(move |s: &mut UiState, _ev: &MouseDownEvent, window, cx| {
                window.prevent_default();
                s.begin_momentary_fx(deck, slot);
                cx.notify();
            });
            gpui::div()
                .id(("fx-hold", deck.index() * 8 + slot))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .w(px(if rack { 39. } else { 40. }))
                .h(px(22.))
                .rounded(px(4.))
                .border_1()
                .border_color(if held {
                    theme::with_alpha(if rack { dc } else { theme::WARN }, 0.75)
                } else {
                    if rack {
                        gpui::rgb(0x38383e).into()
                    } else {
                        theme::LINE.into()
                    }
                })
                .bg(if held {
                    theme::with_alpha(if rack { dc } else { theme::WARN }, 0.24)
                } else {
                    if rack {
                        gpui::rgb(0x101012).into()
                    } else {
                        theme::PANEL_INSET.into()
                    }
                })
                .text_size(px(if rack { 9. } else { 8. }))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(if held {
                    if rack { dc } else { theme::WARN }
                } else if rack {
                    gpui::rgb(0xb3b0aa)
                } else {
                    theme::MUTED
                })
                .hover(|s| s.bg(theme::PANEL_RAISED))
                .on_mouse_down(MouseButton::Left, down)
                .child("HOLD")
        };

        let ctl = KnobCtl::FxMix(deck, slot);
        let key = ctl.element_key();
        let inspected = rack && self.rack_inspect(deck) == Some(key);
        let mix = gpui::div()
            .id(("rack-fx-mix", key))
            .when(rack, |el| {
                el.on_hover(cx.listener(move |s, hover: &bool, _, cx| {
                    s.rack_hover(deck, key, *hover);
                    cx.notify();
                }))
            })
            .flex()
            .when(deck == DeckId::B, |el| el.flex_row_reverse())
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .child(
                gpui::div()
                    .flex_none()
                    .text_size(px(if rack { 9. } else { 7. }))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(if inspected {
                        theme::TEXT
                    } else if automated {
                        theme::LED_GREEN
                    } else {
                        if rack {
                            gpui::rgb(0xaaa69f)
                        } else {
                            theme::MUTED
                        }
                    })
                    .child(if inspected {
                        format!("{:.0}%", fx.mix * 100.)
                    } else if automated {
                        "AUTO".into()
                    } else {
                        "MIX".into()
                    }),
            )
            .child(gpui::div().flex_none().child(knob(
                KnobSpec {
                    ctl,
                    value: fx.mix,
                    min: 0.0,
                    max: 1.0,
                    diameter: if rack { 19. } else { 18. },
                    color: if active { dc } else { gpui::rgb(0x5a5a60) },
                    label: "",
                    bipolar: false,
                },
                cx,
            )));

        gpui::div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .map(|el| {
                if rack {
                    el.gap(px(6.))
                        .h_full()
                        .relative()
                        .px(px(6.))
                        .py(px(5.))
                        .when(slot != 0, |el| {
                            if deck == DeckId::A {
                                el.border_l_1()
                            } else {
                                el.border_r_1()
                            }
                        })
                        .border_color(theme::PANEL_INSET)
                        .when(active, |el| {
                            el.bg(theme::with_alpha(dc, 0.045)).child(
                                gpui::div()
                                    .absolute()
                                    .left(px(7.))
                                    .right(px(7.))
                                    .bottom_0()
                                    .h(px(1.))
                                    .bg(dc),
                            )
                        })
                } else {
                    el.gap_1()
                        .h(px(60.))
                        .px(px(6.))
                        .py_1()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(if active {
                            theme::with_alpha(dc, 0.50)
                        } else {
                            theme::LINE_SOFT.into()
                        })
                        .bg(if active {
                            theme::with_alpha(gpui::rgb(0x0a0a0c), 0.9)
                        } else {
                            theme::PANEL_INSET.into()
                        })
                }
            })
            .child(
                gpui::div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(if rack { 2. } else { 4. }))
                    .when(deck == DeckId::B, |el| el.flex_row_reverse())
                    .child(arrow(cx, -1))
                    .child(kind_btn)
                    .child(arrow(cx, 1)),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(if rack { 2. } else { 4. }))
                    .when(deck == DeckId::B, |el| el.flex_row_reverse())
                    .child(mix)
                    .child(div_fx_edit(deck, slot, rack, cx))
                    .child(hold),
            )
            .into_any_element()
    }

    pub(super) fn render_four_fxbar(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let live = crate::fx::activity::active(&self.snapshot);
        let ch_a = {
            let dc = theme::deck_color(DeckId::A);
            let mut ch_el = gpui::div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(px(6.));
            ch_el = ch_el.child(
                gpui::div()
                    .flex_none()
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(dc)
                    .child(deck_label(DeckId::A)),
            );
            for slot in 0..self.fx[DeckId::A.index()].len() {
                ch_el = ch_el.child(self.fx_slot(cx, DeckId::A, slot));
            }
            ch_el.into_any_element()
        };
        let ch_b = {
            let dc = theme::deck_color(DeckId::B);
            let mut ch_el = gpui::div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_row_reverse()
                .items_center()
                .gap(px(6.));
            ch_el = ch_el.child(
                gpui::div()
                    .flex_none()
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(dc)
                    .child(deck_label(DeckId::B)),
            );
            for slot in 0..self.fx[DeckId::B.index()].len() {
                ch_el = ch_el.child(self.fx_slot(cx, DeckId::B, slot));
            }
            ch_el.into_any_element()
        };

        gpui::div()
            .id("fxbar")
            .flex()
            .flex_none()
            .w_full()
            .items_center()
            .h(px(68.))
            .gap_2()
            .px_2()
            .rounded(px(8.))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::LINE)
            .child(ch_a)
            .child(
                gpui::div()
                    .flex()
                    .flex_none()
                    .w(px(28.))
                    .justify_center()
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .flex_col()
                    .items_center()
                    .text_color(if live { theme::LED_GREEN } else { theme::MUTED })
                    .when(live, |el| {
                        el.child(gpui::div().text_size(px(8.)).child("AUTO"))
                    })
                    .child("FX")
                    .when(self.snapshot.automix_fx_tail.is_some(), |el| {
                        el.child(gpui::div().text_size(px(8.)).child("TAIL"))
                    }),
            )
            .child(ch_b)
            .into_any_element()
    }
}

fn div_fx_edit(
    deck: DeckId,
    slot: usize,
    rack: bool,
    cx: &mut gpui::Context<UiState>,
) -> gpui::AnyElement {
    gpui::div()
        .id(("fx-edit", deck.index() * 8 + slot))
        .when(rack, |el| {
            el.flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(px(17.))
                .h(px(22.))
                .text_size(px(12.))
                .text_color(gpui::rgb(0xaaa69f))
        })
        .when(!rack, |el| {
            el.text_size(px(9.)).text_color(theme::MUTED).px_1()
        })
        .cursor_pointer()
        .child("⋯")
        .on_click(cx.listener(move |s, _, _, cx| {
            s.end_drag();
            s.end_momentary_fx();
            s.fx_editor = Some((deck, slot));
            cx.notify();
        }))
        .into_any_element()
}
