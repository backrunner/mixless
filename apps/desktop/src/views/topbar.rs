//! Top bar: brand, device info, status chips, master knob. Traktor-style
//! grouped header with vertical dividers between control groups.

use gpui::prelude::*;
use gpui::{IntoElement, Rgba, Styled, px};

use crate::state::{UiState, WaveLayout};
use crate::theme;
mod automix;
mod master;
mod menu;
mod order_menu;
pub(crate) use menu::BrandMenu;
pub(crate) use order_menu::OrderMenu;

// GPUI's TestWindow does not implement start_window_move.
#[cfg(test)]
thread_local! {
    pub(super) static WINDOW_MOVE_REQUESTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn divider() -> gpui::Div {
    gpui::div()
        .flex_none()
        .w(px(1.))
        .h(px(16.))
        .mx_1()
        .bg(theme::LINE)
}

/// LED status chip: small pill with a dot that lights up when active.
fn led_chip(label: &str, on: bool, color: Rgba) -> gpui::Div {
    gpui::div()
        .block_mouse_except_scroll()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .h(px(20.))
        .px_2()
        .rounded(px(10.))
        .border_1()
        .border_color(if on {
            theme::with_alpha(color, 0.4)
        } else {
            theme::LINE.into()
        })
        .bg(if on {
            theme::with_alpha(color, 0.08)
        } else {
            theme::PANEL_INSET.into()
        })
        .child(
            gpui::div()
                .flex_none()
                .size(px(5.))
                .rounded_full()
                .bg(if on { color } else { gpui::rgb(0x3a3a40) }),
        )
        .child(
            gpui::div()
                .text_size(px(8.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if on { theme::TEXT } else { theme::MUTED })
                .child(label.to_string()),
        )
}

fn topbar_gap(width: f32) -> f32 {
    if width < 1280. {
        2.
    } else if width < 1400. {
        6.
    } else {
        8.
    }
}

impl UiState {
    pub(crate) fn render_topbar_main(
        &self,
        width: f32,
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        let wave_top = {
            let on = self.wave_layout == WaveLayout::Top;
            let el = gpui::div()
                .id("wave-top")
                .debug_selector(|| "wave-top".into())
                .flex()
                .items_center()
                .justify_center()
                .h(px(24.))
                .w(px(40.))
                .text_size(px(9.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if on { theme::ACCENT } else { theme::MUTED })
                .bg(if on {
                    theme::with_alpha(theme::ACCENT, 0.10)
                } else {
                    theme::PANEL_INSET.into()
                })
                .hover(|s| s.bg(theme::PANEL_RAISED))
                .child("TOP");
            let state = cx.entity();
            el.on_click(move |_ev, _window, cx| {
                state.update(cx, |s, cx| {
                    if let Err(error) = s.core.settings.update(|p| p.wave_layout = WaveLayout::Top)
                    {
                        s.error = error.into();
                    }
                    s.poll();
                    cx.notify();
                });
            })
        };
        let wave_center = {
            let on = self.wave_layout == WaveLayout::Center;
            let el = gpui::div()
                .id("wave-center")
                .debug_selector(|| "wave-center".into())
                .flex()
                .items_center()
                .justify_center()
                .h(px(24.))
                .w(px(52.))
                .text_size(px(9.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if on { theme::ACCENT } else { theme::MUTED })
                .bg(if on {
                    theme::with_alpha(theme::ACCENT, 0.10)
                } else {
                    theme::PANEL_INSET.into()
                })
                .hover(|s| s.bg(theme::PANEL_RAISED))
                .child("CENTER");
            let state = cx.entity();
            el.on_click(move |_ev, _window, cx| {
                state.update(cx, |s, cx| {
                    if let Err(error) = s
                        .core
                        .settings
                        .update(|p| p.wave_layout = WaveLayout::Center)
                    {
                        s.error = error.into();
                    }
                    s.poll();
                    cx.notify();
                });
            })
        };
        let layout_group = gpui::div()
            .block_mouse_except_scroll()
            .flex()
            .flex_none()
            .rounded(px(5.))
            .border_1()
            .border_color(theme::LINE)
            .overflow_hidden()
            .child(wave_top)
            .child(gpui::div().flex_none().w(px(1.)).h(px(24.)).bg(theme::LINE))
            .child(wave_center);

        let fx_btn = {
            let on = self.show_fx;
            let active = crate::fx::activity::active(&self.snapshot);
            let el = gpui::div()
                .id("fx-toggle")
                .debug_selector(|| "fx-toggle".into())
                .block_mouse_except_scroll()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .h(px(24.))
                .px_3()
                .rounded(px(5.))
                .border_1()
                .border_color(if on {
                    theme::with_alpha(theme::WARN, 0.5)
                } else {
                    theme::LINE.into()
                })
                .bg(if on {
                    theme::with_alpha(theme::WARN, 0.12)
                } else {
                    theme::PANEL_INSET.into()
                })
                .text_size(px(9.))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(if active {
                    theme::LED_GREEN
                } else if on {
                    theme::WARN
                } else {
                    theme::MUTED
                })
                .child("FX")
                .tooltip(crate::fx::activity::tooltip(cx.weak_entity()));
            let state = cx.entity();
            el.on_click(move |_ev, _window, cx| {
                state.update(cx, |s, cx| {
                    if let Err(error) = s.core.settings.update(|p| p.show_fx = !p.show_fx) {
                        s.error = error.into();
                    }
                    s.poll();
                    cx.notify();
                });
            })
        };

        gpui::div()
            .flex()
            .flex_1()
            .min_w_0()
            .w_full()
            .h_full()
            .items_center()
            .gap(px(topbar_gap(width)))
            .child(
                gpui::div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .id("brand-window-drag")
                    .debug_selector(|| "brand-window-drag".into())
                    .relative()
                    .child(gpui::img(crate::branding::mark()).flex_none().size(px(30.)))
                    .child(
                        gpui::div()
                            .text_size(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT)
                            .child(crate::branding::wordmark()),
                    )
                    .child(self.brand_menu.anchor_marker())
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|s, _, window, cx| s.open_brand_menu(window, cx)),
                    ),
            )
            .child(divider())
            .child(
                gpui::div()
                    .id("device-window-drag")
                    .flex()
                    .items_center()
                    .gap_2()
                    .max_w(px(if width < 1400. { 120. } else { 260. }))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(10.))
                    .text_color(theme::MUTED)
                    .child(
                        gpui::div()
                            .min_w_0()
                            .truncate()
                            .child(self.snapshot.device_name.clone()),
                    )
                    .when(width >= 1500., |el| {
                        el.child(gpui::div().flex_none().child(format!(
                            "{} Hz / {}",
                            self.snapshot.sample_rate, self.snapshot.block_frames
                        )))
                    }),
            )
            .child(gpui::div().flex_1().min_w_0())
            .child(
                led_chip("QUANTIZE", self.snapshot.quantize, theme::LED_GREEN)
                    .id("quantize-toggle")
                    .debug_selector(|| "quantize-toggle".into())
                    .cursor_pointer()
                    .tooltip(|_, cx| {
                        cx.new(|_| {
                            crate::views::TextTip(
                                "Snap cues, loops and beat jumps to the beat grid.".into(),
                            )
                        })
                        .into()
                    })
                    .on_click(cx.listener(|s, _, _, cx| {
                        let on = !s.snapshot.quantize;
                        if let Err(error) = s.core.settings.update(|p| p.quantize = on) {
                            s.error = error.into();
                        } else {
                            s.dispatch(mixless_protocol::Command::SetQuantize { on });
                        }
                        cx.notify();
                    })),
            )
            .child(
                gpui::div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        led_chip("AUTO", self.automix_active, theme::LED_GREEN)
                            .id("automix-toggle")
                            .debug_selector(|| "automix-toggle".into())
                            .cursor_pointer()
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.toggle_automix();
                                cx.notify();
                            })),
                    )
                    .when(self.automix_active, |row| {
                        row.child(self.render_automix_chip(width < 1280., cx))
                            .child(self.render_automix_controls(cx))
                    }),
            )
            .child(divider())
            .child(layout_group)
            .child(fx_btn)
            .child(divider())
            .child(self.render_record_button(cx))
            .into_any_element()
    }

    fn topbar_shell(
        &self,
        width: f32,
        main: gpui::AnyElement,
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        let master = self.render_master_controls(cx);
        gpui::div()
            .id("topbar")
            // Let gaps and read-only labels drag the window. Clickable controls
            // must block the press here, before GPUI fires on_click on release.
            .on_mouse_down(gpui::MouseButton::Left, |_, _window, cx| {
                cx.stop_propagation();
                #[cfg(not(test))]
                _window.start_window_move();
                #[cfg(test)]
                WINDOW_MOVE_REQUESTED.set(true);
            })
            .flex()
            .flex_none()
            .items_center()
            .gap(px(topbar_gap(width)))
            .h(px(44.))
            .pl(px(90.))
            .pr(px(12.))
            .rounded(px(8.))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::LINE)
            .child(main)
            .child(self.render_master_meter(cx))
            .child(master)
            .into_any_element()
    }

    pub fn render_topbar(&self, width: f32, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let main = self.render_topbar_main(width, cx);
        self.topbar_shell(width, main, cx)
    }

    pub(crate) fn render_topbar_cached(
        &mut self,
        width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        let main = self.render_topbar_main_cached(width, scale, cx);
        self.topbar_shell(width, main, cx)
    }
}
