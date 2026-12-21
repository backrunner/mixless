//! Six mix knobs and a shared, non-scrolling editor for the selected stem.
use crate::{
    controls::paint_knob,
    state::{KnobCtl, UiState},
    theme,
    views::TextTip,
};
use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, IntoElement, MouseButton, MouseDownEvent, canvas,
    div, linear_color_stop, linear_gradient, prelude::*, px, rgb,
};
use mixless_protocol::{Command, DeckId, DeckSnapshot, EqBand, StemKind};

const BANDS: [(EqBand, &str); 3] = [
    (EqBand::High, "HI"),
    (EqBand::Mid, "MID"),
    (EqBand::Low, "LOW"),
];

pub(crate) fn name(stem: StemKind) -> &'static str {
    match stem {
        StemKind::Vocals => "VOCAL",
        StemKind::Drums => "DRUMS",
        StemKind::Bass => "BASS",
        StemKind::Keys => "KEYS",
        StemKind::Sfx => "SFX",
        StemKind::Instruments => "OTHER",
    }
}

impl UiState {
    fn stem_wait_label(&self, d: &DeckSnapshot) -> &'static str {
        use crate::analysis::StemStatus;
        let Some(id) = d.track_id else {
            return "NO TRACK";
        };
        if !self.core.settings.get().deep_analysis {
            return "ANALYSIS OFF";
        }
        match self.core.analysis.stem_status(id) {
            Some(StemStatus::Queued) => "QUEUED",
            Some(StemStatus::Running(_)) => "ANALYZING",
            Some(StemStatus::Failed(_)) => "UNAVAILABLE",
            _ => "LOADING",
        }
    }

    fn stem_dial(
        &self,
        cx: &mut Context<Self>,
        deck: DeckId,
        stem: StemKind,
        band: Option<(EqBand, &'static str)>,
    ) -> AnyElement {
        let d = self.deck(deck);
        let enabled = d.six_stems_ready && d.stem_available(stem);
        let ctl = band.map_or(KnobCtl::Stem(deck, stem), |(b, _)| {
            KnobCtl::StemEq(deck, stem, b)
        });
        let key = ctl.element_key();
        let reading = enabled && self.rack_inspect(deck) == Some(key);
        let muted = d.stem_muted[stem.index()] || d.stem_levels()[stem.index()] == 0.;
        let value = self.knob_value(ctl);
        let eq = band.is_some();
        let position = if eq {
            mixless_protocol::stem_eq_position(value)
        } else {
            value
        };
        let color = if enabled {
            theme::deck_color(deck)
        } else {
            theme::MUTED
        };
        let size = if eq { 31. } else { 39. };
        let down = cx.listener(move |state: &mut Self, ev: &MouseDownEvent, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
            if ev.click_count >= 2 {
                state.end_drag();
                state.reset_knob(ctl);
            } else {
                state.begin_knob(ctl, ev.position.y.into());
            }
            cx.notify();
        });
        let knob = div()
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(size))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| paint_knob(window, bounds, position, eq, color),
                )
                .size_full()
                .when(muted && !eq && !reading, |el| el.opacity(0.46)),
            )
            .when(reading && !eq, |el| {
                el.child(
                    div()
                        .absolute()
                        .size(px(28.))
                        .left(px(5.5))
                        .top(px(5.5))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme::with_alpha(theme::PANEL, 0.96))
                        .text_color(theme::TEXT)
                        .text_size(px(9.))
                        .font_weight(FontWeight::BOLD)
                        .child(format!("{:.0}%", value * 100.)),
                )
            });
        div()
            .id(("knob", key))
            .debug_selector(move || format!("knob-{ctl:?}-"))
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .when(!eq, |el| el.w_full())
            .when(enabled, |el| {
                el.cursor(CursorStyle::ResizeUpDown)
                    .on_hover(cx.listener(move |s, over: &bool, _, cx| {
                        s.rack_hover(deck, key, *over);
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Left, down)
            })
            .when(!enabled, |el| el.opacity(0.38))
            .when(reading, |el| el.bg(theme::with_alpha(theme::TEXT, 0.025)))
            .child(knob)
            .when_some(band, |el, (_, label)| {
                el.child(
                    div()
                        .text_size(px(8.5))
                        .line_height(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if reading {
                            color
                        } else if value != 0. {
                            theme::TEXT
                        } else {
                            rgb(0xb5b1ac)
                        })
                        .child(label),
                )
            })
            .into_any_element()
    }

    fn stem_channel(&self, cx: &mut Context<Self>, deck: DeckId, stem: StemKind) -> AnyElement {
        let d = self.deck(deck);
        let i = stem.index();
        let enabled = d.six_stems_ready && d.stem_available(stem);
        let selected = self.racks[deck.index()].selected == stem;
        // A closed fader can be temporary automation. Strike the label
        // only for the independent mute switch, as on MIDI feedback.
        let muted = d.stem_muted[i];
        let edited = d.stem_eq_db[i] != [0.; 3];
        let dc = theme::deck_color(deck);
        let label = name(stem);
        let tip = if d.track_id.is_none() {
            "Load a track to use stems"
        } else if !enabled && !self.core.settings.get().deep_analysis {
            "Turn on Stem & note analysis in Preferences"
        } else if !enabled && d.stems_ready {
            "Reanalyze this track for six stems"
        } else if !enabled {
            "Stem audio is not ready"
        } else if muted {
            "Unmute this stem"
        } else {
            "Mute this stem"
        };
        let toggle = div()
            .id(("stem", deck.index() * 6 + i))
            .debug_selector(move || format!("stem-toggle-{deck:?}-{stem:?}"))
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .h(px(22.))
            .w_full()
            .font_weight(FontWeight::BOLD)
            .text_size(px(10.))
            .whitespace_nowrap()
            .text_color(if muted {
                rgb(0xa09c98)
            } else if selected {
                dc
            } else {
                rgb(0xe3dfd7)
            })
            .tooltip(move |_, cx| cx.new(|_| TextTip(tip.into())).into())
            .child(
                div()
                    .relative()
                    .child(label)
                    .when(muted || (!selected && edited), |el| {
                        el.child(div().absolute().w_full().left_0().map(|el| {
                            if muted {
                                el.top(gpui::relative(0.5)).h(px(1.5)).bg(rgb(0xfb795e))
                            } else {
                                el.bottom(px(-1.)).h(px(1.)).bg(dc)
                            }
                        }))
                    }),
            )
            .when(!enabled, |el| el.opacity(0.48))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|s| s.bg(theme::with_alpha(theme::TEXT, 0.04)))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        let muted = !s.deck(deck).stem_muted[i];
                        s.dispatch(Command::SetStemMuted { deck, stem, muted });
                        cx.notify();
                    }))
            });
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .debug_selector(move || format!("stem-control-{deck:?}-{stem:?}"))
            .when(stem != StemKind::Vocals, |el| {
                el.map(|el| {
                    if deck == DeckId::B {
                        el.border_r_1()
                    } else {
                        el.border_l_1()
                    }
                })
                .border_color(theme::with_alpha(theme::TEXT, 0.04))
            })
            .when(selected && enabled, |el| {
                el.bg(linear_gradient(
                    180.,
                    linear_color_stop(theme::with_alpha(dc, 0.13), 0.),
                    linear_color_stop(theme::with_alpha(dc, 0.04), 1.),
                ))
                .child(div().absolute().top_0().w_full().h(px(2.)).bg(dc))
            })
            .child(toggle)
            .child(self.stem_dial(cx, deck, stem, None))
            .into_any_element()
    }

    pub(super) fn render_six_stems(
        &self,
        cx: &mut Context<Self>,
        deck: DeckId,
        d: &DeckSnapshot,
    ) -> AnyElement {
        let stem = self.racks[deck.index()].selected;
        let dc = theme::deck_color(deck);
        let enabled = d.six_stems_ready && d.stem_available(stem);
        let flip = deck == DeckId::B;
        let reading = BANDS.into_iter().find(|(band, _)| {
            enabled
                && self.rack_inspect(deck) == Some(KnobCtl::StemEq(deck, stem, *band).element_key())
        });
        let title = if !enabled {
            self.stem_wait_label(d).to_owned()
        } else if let Some((band, label)) = reading {
            let db = d.stem_eq_db[stem.index()][band.index()];
            format!("{} {label} {db:+.1} dB", name(stem))
        } else {
            format!("{} EQ", name(stem))
        };
        let line = || div().flex_1().min_w_0().h(px(1.)).bg(rgb(0x343437));
        let header = div()
            .h(px(19.))
            .flex_none()
            .w_full()
            .flex()
            .px(px(6.))
            .gap(px(7.))
            .items_center()
            .child(line())
            .child(
                div()
                    .text_size(px(9.))
                    .font_weight(FontWeight::BOLD)
                    .whitespace_nowrap()
                    .text_color(if enabled { dc } else { theme::MUTED })
                    .child(title),
            )
            .child(line());
        let mut eq = div().flex().w_full().flex_1().min_h_0();
        for band in BANDS {
            eq = eq.child(self.stem_dial(cx, deck, stem, Some(band)));
        }
        let editor = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(gpui::relative(0.3275))
            .h_full()
            .px(px(5.))
            .debug_selector(move || format!("stem-eq-{deck:?}-{stem:?}"))
            .map(|el| {
                if flip {
                    el.border_r_1()
                } else {
                    el.border_l_1()
                }
            })
            .border_color(theme::PANEL_INSET)
            .bg(rgb(0x101012))
            .child(header)
            .child(eq);
        let mut channels = div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(flip, |el| el.flex_row_reverse());
        for stem in StemKind::MIXER {
            channels = channels.child(self.stem_channel(cx, deck, stem));
        }
        div()
            .flex()
            .size_full()
            .min_w_0()
            .when(flip, |el| el.flex_row_reverse())
            .child(channels)
            .child(editor)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
