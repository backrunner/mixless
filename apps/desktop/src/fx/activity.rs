//! One readout for the deck, rack and AutoMix tooltip. The rack's manual
//! selections stay independent of the shared return and the drum repeat.
use gpui::{IntoElement, div, prelude::*, px};
use mixless_protocol::{DeckId, EngineSnapshot, FxKind};

use crate::{theme, views::deck::deck_label};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DeckFx {
    insert: Option<FxKind>,
    send: Option<FxKind>,
    filter: Option<&'static str>,
    drums: bool,
}

impl DeckFx {
    pub fn read(s: &EngineSnapshot, deck: DeckId) -> Self {
        let d = s.deck(deck);
        if s.automix_paused || !d.playing || d.track_id.is_none() {
            return Self::default();
        }
        let fx = s.automix_fx[deck.index()];
        Self {
            insert: fx
                .insert
                .and_then(|i| d.fx.get(i).filter(|f| f.on).map(|f| f.kind)),
            send: fx.send.filter(|_| d.send > 0.),
            filter: fx
                .filter
                .then_some(if d.filter_amount < 0. { "LPF" } else { "HPF" }),
            drums: fx.drum_build,
        }
    }

    pub fn active(self) -> bool {
        self != Self::default()
    }

    fn labels(self) -> impl Iterator<Item = &'static str> {
        [
            self.drums.then_some("Drum build"),
            self.insert.map(|kind| kind.label()),
            self.send.map(|kind| kind.label()),
            self.filter,
        ]
        .into_iter()
        .flatten()
    }

    pub fn badge(
        self,
        deck: DeckId,
        cx: &gpui::Context<crate::state::UiState>,
    ) -> impl IntoElement {
        let mut labels = self.labels();
        let mut name = labels.next().unwrap_or_default().to_owned();
        let others = labels.count();
        if others > 0 {
            name.push_str(&format!(" +{others}"));
        }
        div()
            .id(("auto-fx", deck.index()))
            .debug_selector(move || format!("auto-fx-{}", deck_label(deck)).into())
            .tooltip(tooltip(cx.weak_entity()))
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(4.))
            .h(px(15.))
            .rounded(px(3.))
            .bg(theme::with_alpha(theme::LED_GREEN, 0.10))
            .text_color(theme::LED_GREEN)
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .whitespace_nowrap()
            .child(div().flex_none().text_size(px(8.)).child("AUTO FX"))
            .child(div().min_w_0().text_size(px(10.)).truncate().child(name))
    }
}

fn percent(v: f32) -> u8 {
    (v * 100.).round().clamp(1., 100.) as u8
}

pub(crate) fn details(s: &EngineSnapshot) -> Vec<String> {
    let mut rows = Vec::new();
    if !active(s) {
        return rows;
    }
    for deck in [DeckId::A, DeckId::B] {
        let fx = DeckFx::read(s, deck);
        let d = s.deck(deck);
        let label = deck_label(deck);
        if fx.drums {
            rows.push(format!("{label}   Drum build"));
        }
        if let Some(kind) = fx.insert {
            rows.push(format!("{label}   {}", kind.label()));
        }
        if let Some(kind) = fx.send {
            rows.push(format!("{label}   {} {}%", kind.label(), percent(d.send)));
        }
        if let Some(filter) = fx.filter {
            rows.push(format!(
                "{label}   {filter} {}%",
                percent(d.filter_amount.abs())
            ));
        }
    }
    if let Some(kind) = s.automix_fx_tail {
        rows.push(format!("{} tail", kind.label()));
    }
    rows
}

pub(crate) fn active(s: &EngineSnapshot) -> bool {
    !s.automix_paused
        && (s.automix_fx_tail.is_some()
            || [DeckId::A, DeckId::B]
                .into_iter()
                .any(|deck| DeckFx::read(s, deck).active()))
}

struct FxTip {
    rows: Vec<String>,
    _subscription: Option<gpui::Subscription>,
}

pub(crate) fn tooltip(
    state: gpui::WeakEntity<crate::state::UiState>,
) -> impl Fn(&mut gpui::Window, &mut gpui::App) -> gpui::AnyView {
    move |_, cx| {
        cx.new(|cx: &mut gpui::Context<FxTip>| {
            let state = state.upgrade();
            let rows = state
                .as_ref()
                .map_or_else(Vec::new, |s| details(&s.read(cx).snapshot));
            let subscription = state.map(|s| {
                cx.observe(&s, |tip, state, cx| {
                    let rows = details(&state.read(cx).snapshot);
                    if tip.rows != rows {
                        tip.rows = rows;
                        cx.notify();
                    }
                })
            });
            FxTip {
                rows,
                _subscription: subscription,
            }
        })
        .into()
    }
}

impl gpui::Render for FxTip {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .py(px(5.))
            .px(px(8.))
            .rounded(px(4.))
            .bg(theme::PANEL_RAISED)
            .text_color(theme::TEXT)
            .font_family(theme::FONT_UI)
            .text_size(px(11.))
            .child(if self.rows.is_empty() {
                "Toggle FX and stems"
            } else {
                "AutoMix FX"
            })
            .children(
                self.rows
                    .iter()
                    .map(|line| div().text_color(theme::LED_GREEN).child(line.clone())),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::TrackId;

    #[test]
    fn only_live_automix_lanes_are_labelled_and_amounts_do_not_relayout_the_header() {
        let mut s = EngineSnapshot::default();
        for (i, d) in s.decks.iter_mut().enumerate() {
            d.track_id = Some(TrackId(i as i64 + 1));
            d.playing = true;
            d.filter_amount = -0.3;
            d.send = 0.4;
            d.fx[3].kind = FxKind::LoopRoll;
            d.fx[3].on = true;
        }
        assert!(!active(&s));
        assert!(details(&s).is_empty());
        s.automix_fx[0].filter = true;
        s.automix_fx[1].insert = Some(3);
        s.automix_fx[1].send = Some(FxKind::LowCutEcho);
        assert!(active(&s));
        assert_eq!(
            details(&s),
            ["A   LPF 30%", "B   Loop Roll", "B   Low Cut Echo 40%"]
        );
        let header = DeckFx::read(&s, DeckId::B);
        assert_eq!(
            header.labels().collect::<Vec<_>>(),
            ["Loop Roll", "Low Cut Echo"]
        );
        s.decks[1].send = 0.234;
        assert!(header == DeckFx::read(&s, DeckId::B));
        assert_eq!(details(&s)[2], "B   Low Cut Echo 23%");
        s.automix_paused = true;
        assert!(!active(&s));
        assert!(details(&s).is_empty());
        s.automix_paused = false;
        s.automix_fx = Default::default();
        s.automix_fx_tail = Some(FxKind::Echo);
        assert_eq!(details(&s), ["Echo tail"]);
        s.automix_fx_tail = None;
        s.automix_fx[0].drum_build = true;
        assert_eq!(details(&s), ["A   Drum build"]);
        s.decks[0].playing = false;
        assert!(!active(&s));
    }
}
