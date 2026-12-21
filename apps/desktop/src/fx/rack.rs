//! The two pages share the same physical space. Switching a bank never
//! bypasses its processing. Only an actively held control is released.
use std::time::{Duration, Instant};

use super::activity;
use crate::{
    state::{DragCtl, KnobCtl, UiState},
    theme,
    views::deck::deck_label,
};
use gpui::{
    AnyElement, Context, FontWeight, IntoElement, MouseButton, div, linear_color_stop,
    linear_gradient, prelude::*, px, rgb,
};
use mixless_protocol::{DeckId, StemKind};

const HEIGHT: f32 = 66.;
const SLIDE: Duration = Duration::from_millis(180);

pub(crate) struct DeckRack {
    pub stems: bool,
    pub selected: StemKind,
    pub hover: Option<usize>,
    position: f32,
    slide: Option<(Instant, f32)>,
}

impl Default for DeckRack {
    fn default() -> Self {
        Self {
            stems: false,
            selected: StemKind::Vocals,
            hover: None,
            position: 0.,
            slide: None,
        }
    }
}

// Solve x(t) for the switch's timing function cubic-bezier(.24,.08,.20,1).
fn ease(x: f32) -> f32 {
    let sample = |t: f32, a: f32, b: f32| 3. * (1. - t) * t * ((1. - t) * a + t * b) + t * t * t;
    let (mut a, mut b) = (0., 1.);
    for _ in 0..14 {
        let t = (a + b) * 0.5;
        if sample(t, 0.24, 0.20) < x {
            a = t;
        } else {
            b = t;
        }
    }
    sample((a + b) * 0.5, 0.08, 1.)
}

impl DeckRack {
    pub(super) fn advance(&mut self, now: Instant, reduced: bool) -> bool {
        let Some((start, from)) = self.slide else {
            return false;
        };
        let elapsed = now.saturating_duration_since(start);
        let to = if self.stems { 1. } else { 0. };
        if elapsed >= SLIDE || reduced || to == from {
            self.position = to;
            self.slide = None;
            return false;
        }
        self.position = if elapsed.is_zero() {
            from
        } else {
            from + (to - from) * ease(elapsed.as_secs_f32() / SLIDE.as_secs_f32())
        };
        true
    }

    fn switch(&mut self, stems: bool, now: Instant, reduced: bool) {
        self.advance(now, reduced);
        if self.stems != stems {
            self.hover = None;
            self.stems = stems;
            self.slide = Some((now, self.position));
            self.advance(now, reduced);
        }
    }
}

#[derive(PartialEq)]
pub(crate) struct RackKey {
    stems: bool,
    position: f32,
    selected: StemKind,
    inspected: Option<usize>,
    edited: bool,
    live: bool,
    // A moving AutoMix lane on the hidden bank only invalidates its
    // indicator when it becomes active or returns to neutral.
    values: Option<StemValues>,
}

#[derive(PartialEq)]
struct StemValues {
    // A silent, unavailable bank still needs to update its status heading.
    status: Option<(Option<mixless_protocol::TrackId>, u64, u64)>,
    available: [bool; 6],
    gain: [f32; 6],
    muted: [bool; 6],
    eq: [[f32; 3]; 6],
}

impl UiState {
    pub(crate) fn advance_racks(&mut self) -> bool {
        if self.racks.iter().all(|r| r.slide.is_none()) {
            return false;
        }
        let now = Instant::now();
        let reduced = crate::motion::reduce_motion();
        let [a, b] = &mut self.racks;
        a.advance(now, reduced) | b.advance(now, reduced)
    }

    pub(crate) fn set_rack_page(&mut self, deck: DeckId, stems: bool) {
        if !self.core.six_stems() {
            return;
        }
        if self.racks[deck.index()].stems == stems {
            return;
        }
        if self
            .momentary_fx_slot()
            .is_some_and(|(held, _)| held == deck)
        {
            self.end_momentary_fx();
        }
        if matches!(&self.drag,Some(DragCtl::Knob{ctl:KnobCtl::Stem(d,_)|KnobCtl::StemEq(d,..)|KnobCtl::FxMix(d,_),..}) if *d==deck)
        {
            self.end_drag();
        }
        self.racks[deck.index()].switch(stems, Instant::now(), crate::motion::reduce_motion());
    }

    pub(super) fn rack_hover(&mut self, deck: DeckId, key: usize, hovering: bool) {
        let hover = &mut self.racks[deck.index()].hover;
        if hovering {
            *hover = Some(key);
        } else if *hover == Some(key) {
            *hover = None;
        }
    }

    pub(super) fn rack_inspect(&self, deck: DeckId) -> Option<usize> {
        match self.drag.as_ref() {
            Some(DragCtl::Knob { ctl, .. }) => Some(ctl.element_key()),
            Some(_) => None,
            None => self.racks[deck.index()].hover,
        }
    }

    fn rack_edited(&self, deck: DeckId) -> bool {
        let d = self.deck(deck);
        StemKind::MIXER.iter().any(|&stem| {
            let i = stem.index();
            d.stem_available(stem)
                && (d.stem_levels()[i] != 1. || d.stem_muted[i] || d.stem_eq_db[i] != [0.; 3])
        })
    }

    fn live_fx(&self, deck: DeckId) -> bool {
        self.fx[deck.index()].iter().any(|s| s.on)
            || activity::DeckFx::read(&self.snapshot, deck).active()
            || self.momentary_fx_slot().is_some_and(|(d, _)| d == deck)
    }

    pub(crate) fn rack_key(&self, deck: DeckId) -> RackKey {
        let r = &self.racks[deck.index()];
        let d = self.deck(deck);
        RackKey {
            stems: r.stems,
            position: r.position,
            selected: r.selected,
            inspected: self.rack_inspect(deck),
            edited: self.rack_edited(deck),
            live: self.live_fx(deck),
            values: (r.position > 0.).then(|| StemValues {
                status: (!d.six_stems_ready).then_some((
                    d.track_id,
                    self.analysis_revision,
                    self.core.settings.revision(),
                )),
                available: StemKind::MIXER.map(|s| d.stem_available(s)),
                gain: d.stem_levels(),
                muted: d.stem_muted,
                eq: d.stem_eq_db,
            }),
        }
    }

    fn rack_selector(&self, cx: &mut Context<Self>, deck: DeckId) -> AnyElement {
        let r = &self.racks[deck.index()];
        let dc = theme::deck_color(deck);
        let flip = deck == DeckId::B;
        let mark = div()
            .absolute()
            .top(px(r.position * HEIGHT / 2.))
            .w_full()
            .h(px(HEIGHT / 2.))
            .bg(linear_gradient(
                if flip { 270. } else { 90. },
                linear_color_stop(theme::with_alpha(dc, 0.09), 0.),
                linear_color_stop(theme::with_alpha(dc, 0.14), 1.),
            ))
            .map(|el| {
                if flip {
                    el.border_l_2()
                } else {
                    el.border_r_2()
                }
            })
            .border_color(dc);
        let mut tabs = div()
            .relative()
            .flex()
            .flex_col()
            .w(px(54.))
            .h_full()
            .flex_none()
            .bg(rgb(0x161619))
            .child(mark);
        for stems in [false, true] {
            let selected = r.stems == stems;
            let changed = if stems {
                self.rack_edited(deck)
            } else {
                self.live_fx(deck)
            };
            let label = if stems { "STEMS" } else { "FX" };
            tabs = tabs.child(
                div()
                    .id(("rack-tab", deck.index() * 2 + stems as usize))
                    .debug_selector(move || format!("rack-{deck:?}-{label}"))
                    .relative()
                    .flex()
                    .flex_none()
                    .w_full()
                    .h(px(HEIGHT / 2.))
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if !selected {
                        rgb(0xaaa8a2)
                    } else if flip {
                        rgb(0xff795a)
                    } else {
                        dc
                    })
                    .hover(|s| s.bg(theme::with_alpha(theme::TEXT, 0.045)))
                    .child(label)
                    .when(changed && !selected, |el| {
                        el.child(
                            div()
                                .absolute()
                                .bottom(px(5.))
                                .left(px(21.))
                                .w(px(12.))
                                .h(px(1.5))
                                .bg(if stems { dc } else { theme::LED_GREEN }),
                        )
                    })
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.set_rack_page(deck, stems);
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_none()
            .w(px(74.))
            .h_full()
            .when(flip, |el| el.flex_row_reverse())
            .map(|el| {
                if flip {
                    el.border_l_1()
                } else {
                    el.border_r_1()
                }
            })
            .border_color(theme::PANEL_INSET)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(px(19.))
                    .h_full()
                    .items_center()
                    .justify_center()
                    .bg(rgb(0x0e0e10))
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(12.))
                    .text_color(dc)
                    .child(deck_label(deck)),
            )
            .child(
                tabs.child(
                    div()
                        .absolute()
                        .top(px(HEIGHT / 2.))
                        .w_full()
                        .h(px(1.))
                        .bg(theme::PANEL_INSET),
                ),
            )
            .into_any_element()
    }

    fn rack_deck(&self, cx: &mut Context<Self>, deck: DeckId) -> AnyElement {
        let r = &self.racks[deck.index()];
        let flip = deck == DeckId::B;
        let mut viewport = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden();
        let page = |offset: f32| {
            div()
                .absolute()
                .left_0()
                .top(px((offset - r.position) * HEIGHT))
                .flex()
                .w_full()
                .h(px(HEIGHT))
                .when(flip, |e| e.flex_row_reverse())
        };
        if r.position < 1. {
            let mut fx = page(0.);
            for slot in 0..self.fx[deck.index()].len() {
                fx = fx.child(self.fx_slot(cx, deck, slot));
            }
            viewport = viewport.child(fx);
        }
        if r.position > 0. {
            viewport =
                viewport.child(page(1.).child(self.render_six_stems(cx, deck, self.deck(deck))));
        }
        // Keep the selector accessible for immediate reversal, but never
        // let a moving dial grab the pointer from the departing bank.
        if r.slide.is_some() {
            viewport = viewport.child(
                div()
                    .id(("rack-transition", deck.index()))
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(|_, _, cx| cx.stop_propagation()),
            );
        }
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(flip, |e| e.flex_row_reverse())
            .child(self.rack_selector(cx, deck))
            .child(viewport)
            .into_any_element()
    }

    pub fn render_fxbar(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.core.six_stems() {
            return self.render_four_fxbar(cx);
        }
        let tail = self.snapshot.automix_fx_tail.is_some();
        div()
            .id("fxbar")
            .flex()
            .flex_none()
            .w_full()
            .h(px(HEIGHT + 2.))
            .rounded(px(6.))
            .overflow_hidden()
            .bg(linear_gradient(
                180.,
                linear_color_stop(rgb(0x1d1d20), 0.),
                linear_color_stop(rgb(0x141416), 1.),
            ))
            .border_1()
            .border_color(rgb(0x36363b))
            .child(self.rack_deck(cx, DeckId::A))
            .child(
                div()
                    .id("rack-divider")
                    .flex_none()
                    .w(px(5.))
                    .h_full()
                    .border_x_1()
                    .border_color(rgb(0x3a3a3d))
                    .bg(if tail {
                        theme::LED_GREEN
                    } else {
                        theme::PANEL_INSET
                    })
                    .tooltip(activity::tooltip(cx.weak_entity())),
            )
            .child(self.rack_deck(cx, DeckId::B))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_is_local_continuous_and_honours_reduced_motion() {
        let mut r = DeckRack::default();
        let t = Instant::now();
        r.switch(true, t, false);
        assert_eq!(r.position, 0.);
        let mid = t + SLIDE / 2;
        assert!(r.advance(mid, false));
        let p = r.position;
        assert!((0.5..1.).contains(&p));
        r.switch(false, mid, false);
        assert_eq!(r.position, p);
        assert!(!r.advance(mid + SLIDE, false));
        assert_eq!(r.position, 0.);
        r.switch(true, mid + SLIDE, true);
        assert_eq!(r.position, 1.);
        assert!(r.slide.is_none());
    }
}
