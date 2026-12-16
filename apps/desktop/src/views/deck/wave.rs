//! Horizontal track overview and vertical performance waveform lanes.

use gpui::{IntoElement, MouseButton, SharedString, prelude::*, px};
use mixless_protocol::DeckId;

use super::deck_label;
use crate::{
    state::UiState,
    theme,
    views::{TextTip, ellipsized_text},
};

impl UiState {
    pub(crate) fn render_wave_info(
        &self,
        cx: &mut gpui::Context<Self>,
        deck: DeckId,
        compact_height: bool,
    ) -> gpui::AnyElement {
        let d = self.deck(deck);
        let track = self.deck_track(deck);
        let key = track
            .and_then(|t| t.camelot.as_deref().or(t.key.as_deref()))
            .map(|key| super::header::sounding_key(key, d))
            .unwrap_or_default();
        let dc = theme::deck_color(deck);
        let loaded = d.frames > 0;
        let title = d.title.clone().unwrap_or_default();
        let artist = d.artist.clone().unwrap_or_default();
        let title_tip = title.clone();
        let artist_tip = artist.clone();
        let initial = (d.title.as_deref().unwrap_or("♪"))
            .trim()
            .chars()
            .next()
            .map(|c| c.to_uppercase().next().unwrap_or('♪'))
            .unwrap_or('♪');

        gpui::div()
            .size_full()
            .flex()
            .items_center()
            .gap_2()
            .w(px(240.))
            .flex_none()
            .overflow_hidden()
            .child({
                let tile = gpui::div()
                    .flex_none()
                    .size(px(34.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .border_1()
                    .border_color(if loaded {
                        theme::with_alpha(dc, 0.35)
                    } else {
                        theme::LINE.into()
                    })
                    .bg(theme::PANEL_INSET);
                if let Some(image) = self.deck_artwork[deck.index()].image.clone() {
                    tile.child(
                        gpui::img(image)
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover),
                    )
                } else {
                    tile.text_size(px(15.))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(if loaded { dc } else { theme::MUTED })
                        .child(initial.to_string())
                }
            })
            .child(
                gpui::div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        gpui::div()
                            .id(("wave-title", deck.index()))
                            .debug_selector(move || format!("wave-title-{deck:?}"))
                            .when(!title_tip.is_empty(), |el| {
                                el.tooltip(move |_, cx| {
                                    cx.new(|_| TextTip(title_tip.clone())).into()
                                })
                            })
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT)
                            .child(ellipsized_text(title).w_full().h(px(if compact_height {
                                16.
                            } else {
                                18.
                            }))),
                    )
                    .child(
                        gpui::div()
                            .id(("wave-artist", deck.index()))
                            .debug_selector(move || format!("wave-artist-{deck:?}"))
                            .when(!artist_tip.is_empty(), |el| {
                                el.tooltip(move |_, cx| {
                                    cx.new(|_| TextTip(artist_tip.clone())).into()
                                })
                            })
                            .text_size(px(10.))
                            .text_color(theme::MUTED)
                            .child(ellipsized_text(artist).w_full().h(px(if compact_height {
                                14.
                            } else {
                                15.
                            }))),
                    ),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .items_end()
                    .justify_center()
                    .gap(px(if compact_height { 0. } else { 1. }))
                    .text_size(px(10.))
                    .line_height(px(if compact_height { 13. } else { 14. }))
                    .text_color(theme::MUTED)
                    .child(
                        gpui::div()
                            .text_size(px(12.))
                            .line_height(px(if compact_height { 15. } else { 16. }))
                            .text_color(theme::TEXT)
                            .child(
                                track
                                    .and_then(|t| t.bpm)
                                    .map(|b| format!("{b:.1}"))
                                    .unwrap_or_else(|| "—".into()),
                            ),
                    )
                    .child(
                        gpui::div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::key_color(
                                key.split_whitespace().next().unwrap_or(&key),
                            ))
                            .child(key),
                    )
                    .child(self.deck_time(deck, "strip", cx)),
            )
            .into_any_element()
    }

    pub(crate) fn render_wave_strip_cached(
        &mut self,
        cx: &mut gpui::Context<Self>,
        deck: DeckId,
        height: f32,
        compact_height: bool,
        scale: f32,
    ) -> gpui::AnyElement {
        let info = self.render_wave_info_cached(deck, compact_height, scale, cx);
        let mut d = self.deck(deck).clone();
        d.frame = self.presentation_frames[deck.index()].round() as u64;
        let wave = self.wave_cache[deck.index()].clone();
        let device_sr = self.snapshot.sample_rate;
        let dc = theme::deck_color(deck);

        gpui::div()
            .id(("wave-strip-menu", deck.index()))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |s, ev: &gpui::MouseDownEvent, window, cx| {
                    s.open_deck_menu(deck, ev.position, window, cx);
                }),
            )
            .flex()
            .flex_none()
            .h(px(height))
            .gap_3()
            .child(info)
            .child(
                crate::wave::wave_lane(
                    SharedString::new_static(if deck == DeckId::A {
                        "wave-strip-A"
                    } else {
                        "wave-strip-B"
                    }),
                    false,
                    deck,
                    d,
                    wave,
                    self.wave_tempo[deck.index()].clone(),
                    self.transition_window(deck),
                    device_sr,
                    dc,
                    cx,
                )
                .into_any_element(),
            )
            .into_any_element()
    }

    pub fn render_vertical_wave(
        &self,
        cx: &mut gpui::Context<Self>,
        deck: DeckId,
    ) -> gpui::AnyElement {
        let mut d = self.deck(deck).clone();
        d.frame = self.presentation_frames[deck.index()].round() as u64;
        let wave = self.wave_cache[deck.index()].clone();
        let device_sr = self.snapshot.sample_rate;
        let dc = theme::deck_color(deck);
        let loaded = d.frames > 0;

        gpui::div()
            .id(("vertical-wave-menu", deck.index()))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |s, ev: &gpui::MouseDownEvent, window, cx| {
                    s.open_deck_menu(deck, ev.position, window, cx);
                }),
            )
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .min_h_0()
            .child(
                gpui::div()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(if loaded { dc } else { theme::MUTED })
                    .child(deck_label(deck)),
            )
            .child(
                crate::wave::wave_lane(
                    SharedString::new_static(if deck == DeckId::A {
                        "vwave-A"
                    } else {
                        "vwave-B"
                    }),
                    true,
                    deck,
                    d,
                    wave,
                    self.wave_tempo[deck.index()].clone(),
                    self.transition_window(deck),
                    device_sr,
                    dc,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                self.deck_time(deck, "vertical", cx)
                    .text_size(px(10.))
                    .text_color(theme::MUTED)
                    .min_h(px(12.)),
            )
            .into_any_element()
    }
}
