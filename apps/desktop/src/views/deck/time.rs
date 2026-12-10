//! One time mode per deck, shared by its header and both waveform layouts.
use super::*;

impl UiState {
    pub(crate) fn deck_displayed_sec(&self, deck: DeckId) -> u64 {
        let d = self.deck(deck);
        let sr = if d.src_sample_rate > 0 {
            d.src_sample_rate
        } else {
            self.snapshot.sample_rate
        };
        if sr == 0 {
            return 0;
        }
        let frame = (self.presentation_frames[deck.index()].max(0.) as u64).min(d.frames);
        let shown = if self.deck_elapsed[deck.index()] {
            frame
        } else {
            d.frames.saturating_sub(frame)
        };
        shown / sr as u64
    }

    pub(super) fn deck_time(
        &self,
        deck: DeckId,
        surface: &'static str,
        cx: &gpui::Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let sec = self.deck_displayed_sec(deck);
        let elapsed = self.deck_elapsed[deck.index()];
        let time = if elapsed {
            format!("{}:{:02}", sec / 60, sec % 60)
        } else {
            format!("-{}:{:02}", sec / 60, sec % 60)
        };
        let id_prefix = match surface {
            "deck" => "deck-time",
            "strip" => "strip-time",
            _ => "vertical-time",
        };
        gpui::div()
            .id((id_prefix, deck.index()))
            .debug_selector(move || format!("{surface}-time-{deck:?}"))
            .cursor_pointer()
            .rounded(px(3.))
            .hover(|s| s.bg(theme::PANEL_RAISED))
            .tooltip(move |_, cx| {
                cx.new(|_| {
                    crate::views::TextTip(
                        if elapsed {
                            "Show remaining time"
                        } else {
                            "Show elapsed time"
                        }
                        .into(),
                    )
                })
                .into()
            })
            .child(time)
            .on_click(cx.listener(move |s, _, _, cx| {
                s.toggle_deck_time(deck);
                cx.stop_propagation();
                cx.notify();
            }))
    }
}
