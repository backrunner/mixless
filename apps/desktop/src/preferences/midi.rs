//! A complete control catalogue and clickable deck diagram share one editor.
use super::*;
use crate::views::{TextTip, ellipsized_text};
use mixless_controllers::ControlKind;
use mixless_controllers::MidiAddress;

mod actions;
mod diagram;

const MIDI_LABEL_WIDTH: f32 = 74.;
const MIDI_FIELD_GAP: f32 = 12.;
const MIDI_CONTROL_WIDTH: f32 = 194.;

fn address_label(address: &MidiAddress) -> String {
    match address {
        MidiAddress::Note { channel, number } => format!("Note {number} (Ch {})", channel + 1),
        MidiAddress::Cc { channel, number } => format!("CC {number} (Ch {})", channel + 1),
        MidiAddress::Cc14 { channel, msb, lsb } => {
            format!("CC14 {msb}/{lsb} (Ch {})", channel + 1)
        }
        MidiAddress::PitchBend { channel } => format!("Pitch bend (Ch {})", channel + 1),
        MidiAddress::Rpn { channel, parameter } => {
            format!("RPN {parameter} (Ch {})", channel + 1)
        }
        MidiAddress::Nrpn { channel, parameter } => {
            format!("NRPN {parameter} (Ch {})", channel + 1)
        }
        MidiAddress::Sysex { offset, bytes, .. } => {
            format!("SysEx byte {offset}, {bytes} bytes")
        }
    }
}

fn input_label(binding: &mixless_controllers::Binding) -> String {
    use mixless_controllers::InputSource;
    let source = match &binding.source {
        InputSource::Midi { address } => address_label(address),
        InputSource::Hid {
            report_id,
            bit_offset,
            bits,
            ..
        } => format!("HID report {report_id}, bit {bit_offset}, {bits} bits"),
    };
    if binding.endpoint == "main" {
        source
    } else {
        format!("{}: {source}", binding.endpoint)
    }
}

impl Preferences {
    fn mapping_profile(&self) -> Option<mixless_controllers::ControllerPreset> {
        let hub = self.core.midi.lock().expect("controllers").clone();
        hub.as_ref().and_then(|h| {
            if let Some(device) = &self.controller_device {
                h.assignments()
                    .iter()
                    .find(|a| &a.device_id == device)
                    .and_then(|a| h.preset(&a.preset_id))
            } else {
                self.selected_preset.as_ref().and_then(|id| h.preset(id))
            }
        })
    }

    fn mapping_sources(&self, target: &MidiTarget) -> Vec<String> {
        self.mapping_sources_in(target, self.mapping_profile().as_ref())
    }

    fn mapping_sources_in(
        &self,
        target: &MidiTarget,
        profile: Option<&mixless_controllers::ControllerPreset>,
    ) -> Vec<String> {
        if let Some(p) = profile {
            if let Some(adapter) = &p.adapter {
                return if adapter.controls.contains(target) {
                    vec!["Adapter".into()]
                } else {
                    vec![]
                };
            }
            p.bindings
                .iter()
                .filter(|b| &b.target == target)
                .map(input_label)
                .collect()
        } else {
            self.bindings
                .iter()
                .filter(|b| b.device_id == self.controller_device && &b.target == target)
                .map(|b| self.binding_text(b))
                .collect()
        }
    }

    fn midi_targets(&self) -> Vec<MidiTarget> {
        let six = self.core.six_stems();
        MidiTarget::all()
            .into_iter()
            .filter(|t| six || !t.requires_six_stems())
            .filter(|t| self.midi_group.is_none_or(|g| t.group() == g))
            .collect()
    }

    pub(super) fn select_midi_target(&mut self, target: MidiTarget) {
        self.cancel_learn();
        self.midi_feedback = None;
        self.selector = None;
        self.editing = self
            .bindings
            .iter()
            .position(|b| b.target == target && b.device_id == self.controller_device);
        self.binding = self
            .editing
            .map(|i| self.bindings[i].clone())
            .unwrap_or_else(|| MidiBinding {
                address: None,
                inverted: false,
                sensitivity: 1.,
                ticks_per_revolution: None,
                pickup: false,
                device_id: self.controller_device.clone(),
                channel: self.binding.channel,
                number: 0,
                kind: if matches!(target.kind(), ControlKind::Button | ControlKind::Momentary) {
                    MidiSourceKind::Note
                } else {
                    MidiSourceKind::Cc
                },
                mode: MidiControlMode::Auto,
                target: target.clone(),
            });
        if let Some(canonical) = mixless_controllers::Binding::from_legacy(&self.binding)
            .legacy(self.binding.device_id.clone())
        {
            self.binding = canonical;
        }
        if self.midi_group.is_some_and(|g| g != target.group()) {
            self.midi_group = Some(target.group());
        }
        if let Some(index) = self.midi_targets().iter().position(|t| *t == target) {
            self.midi_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Top);
        }
    }

    fn quick_learn_target(&mut self, target: MidiTarget) {
        // A second click on the armed control must not discard a captured event.
        if self.quick_learning && self.binding.target == target {
            return;
        }
        self.select_midi_target(target.clone());
        let result = self.start_binding_learn();
        match result {
            Ok(()) => {
                self.learning = true;
                self.quick_learning = true;
            }
            Err(error) => self.midi_feedback = Some((error, true)),
        }
    }

    pub(super) fn finish_quick_learn(&mut self, message: LearnedInput) {
        // Preserve an explicitly chosen mode when relearning the same input.
        // A new physical control starts with the target's normal default.
        let same_input = self.binding.device_id.as_ref() == Some(&message.device_id)
            && self.binding.midi_address() == message.address;
        if !same_input {
            self.binding.mode = MidiControlMode::Auto;
            self.binding.inverted = false;
            self.binding.sensitivity = 1.;
            self.binding.ticks_per_revolution = None;
            self.binding.pickup = false;
        }
        self.controller_device = Some(message.device_id.clone());
        self.binding.device_id = Some(message.device_id);
        self.binding.set_address(message.address);
        let moved = self
            .source_conflict()
            .map(|b| b.target.label_for(self.core.six_stems()));
        let success = format!(
            "Mapped {}: {}{}",
            self.binding.target.label_for(self.core.six_stems()),
            self.binding_text(&self.binding),
            moved.map_or(String::new(), |from| format!(" (moved from {from})")),
        );
        // Keep performance commands suppressed through the write. Clear the
        // automatic flag before polling, so a failed write cannot retry itself.
        self.quick_learning = false;
        self.save_binding();
        self.cancel_learn();
        self.midi_feedback = Some((
            if self.error {
                self.status.clone()
            } else {
                success
            },
            self.error,
        ));
    }

    fn midi_learn_bar(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let (text, color) = if self.quick_learning {
            let action = match self.binding.target.kind() {
                ControlKind::Continuous => "Move a knob or fader to bind",
                ControlKind::Encoder => "Turn the encoder to bind",
                ControlKind::Button | ControlKind::Momentary => "Press a MIDI button to bind",
            };
            (
                format!(
                    "{}: {action}…",
                    self.binding.target.label_for(self.core.six_stems())
                ),
                theme::ACCENT,
            )
        } else if let Some((feedback, error)) = &self.midi_feedback {
            (
                feedback.clone(),
                if *error {
                    theme::DANGER
                } else {
                    theme::LED_GREEN
                },
            )
        } else {
            (
                if self.controller_device.is_some() {
                    "Click a control, then move the corresponding hardware control to learn it."
                        .into()
                } else {
                    "Select a device to learn controls, or choose a preset to view its mappings."
                        .into()
                },
                theme::MUTED,
            )
        };
        let tip = text.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(32.))
            .flex_none()
            .min_w_0()
            .px_2()
            .rounded(px(4.))
            .bg(theme::PANEL_INSET)
            .text_size(px(11.))
            .text_color(color)
            .child(
                div()
                    .id("midi-learn-message")
                    .flex_1()
                    .min_w_0()
                    .w_0()
                    .h(px(16.))
                    .child(ellipsized_text(text).w_full().h_full())
                    .tooltip(move |_, cx| cx.new(|_| TextTip(tip.clone())).into()),
            )
            .when(self.quick_learning, |el| {
                el.child(self.button(
                    "midi-quick-cancel",
                    "Cancel",
                    true,
                    |s, _, _| s.cancel_learn(),
                    cx,
                ))
            })
            .into_any_element()
    }

    fn binding_text(&self, binding: &MidiBinding) -> String {
        input_label(&mixless_controllers::Binding::from_legacy(binding))
    }

    fn midi_select(
        &self,
        selector: Selector,
        value: String,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let width = if matches!(selector, Selector::MidiNumber) {
            64.
        } else {
            MIDI_CONTROL_WIDTH
        };
        self.select_control(selector, value, !self.learning && self.job.is_none(), cx)
            .w(px(width))
            .into_any_element()
    }

    fn source_conflict(&self) -> Option<&MidiBinding> {
        self.bindings
            .iter()
            .enumerate()
            .find(|(index, b)| {
                Some(*index) != self.editing
                    && b.device_id == self.binding.device_id
                    && b.midi_address() == self.binding.midi_address()
            })
            .map(|(_, b)| b)
    }

    fn clear_selected_mapping(&mut self) {
        let Some(index) = self.editing else {
            return;
        };
        self.cancel_learn();
        let result = self
            .core
            .midi
            .lock()
            .expect("MIDI")
            .as_ref()
            .ok_or_else(|| "MIDI is unavailable".to_string())
            .and_then(|hub| hub.remove(index).map_err(|e| e.to_string()));
        self.result(result, "Mapping cleared");
        self.poll();
    }

    pub(super) fn midi_page(&self, width: f32, cx: &Context<Self>) -> gpui::AnyElement {
        let busy = self.job.is_some();
        let ready = self.core.midi.lock().expect("MIDI").is_some();
        let targets = self.midi_targets();
        let profile = self.mapping_profile();
        let sources: Vec<_> = targets
            .iter()
            .map(|t| self.mapping_sources_in(t, profile.as_ref()))
            .collect();
        let selected = self.binding.target.clone();
        let state = cx.entity();
        let six = self.core.six_stems();
        let table = gpui::uniform_list("midi-control-list", targets.len(), move |range, _, _| {
            range
                .map(|index| {
                    let target = targets[index].clone();
                    let mapped = &sources[index];
                    let address = mapped.first().cloned().unwrap_or("—".into());
                    let tooltip = format!("{}\n{}", target.label_for(six), address);
                    let active = selected == target;
                    let state = state.clone();
                    div()
                        .id(("midi-target", index))
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .min_w_0()
                        .h(px(30.))
                        .px_2()
                        .bg(if active {
                            theme::PANEL_RAISED
                        } else {
                            theme::PANEL_INSET
                        })
                        .border_b_1()
                        .border_color(theme::LINE_SOFT)
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::LINE_SOFT))
                        .child(
                            ellipsized_text(target.label_for(six))
                                .flex_1()
                                .min_w_0()
                                .w_0()
                                .h(px(16.)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(170.))
                                .h(px(16.))
                                .text_size(px(10.))
                                .text_color(theme::MUTED)
                                .child(ellipsized_text(address).w_full().h_full()),
                        )
                        .tooltip(move |_, cx| cx.new(|_| TextTip(tooltip.clone())).into())
                        .on_click(move |_, _, cx| {
                            state.update(cx, |s, cx| {
                                s.select_midi_target(target.clone());
                                cx.notify();
                            })
                        })
                        .into_any_element()
                })
                .collect()
        })
        .debug_selector(|| "mapping-list".into())
        .track_scroll(&self.midi_scroll)
        .h(px(310.))
        .w_full()
        .min_w_0();

        div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(1000.))
            .mx_auto()
            .gap_4()
            .child(self.controller_panel(width, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_3()
                    .border_t_1()
                    .border_color(theme::LINE)
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(if self.controller_device.is_some() {
                                "Device mappings"
                            } else {
                                "Preset mappings"
                            }),
                    )
                    .child(self.disclosure_button(
                        "midi-inputs",
                        "MIDI inputs",
                        self.midi_inputs_open,
                        !busy,
                        |s, _, _| s.midi_inputs_open = !s.midi_inputs_open,
                        cx,
                    )),
            )
            .when(self.midi_inputs_open, |el| el.child(self.midi_inputs(cx)))
            .child(self.midi_diagram(width, cx))
            .when(self.quick_learning || self.midi_feedback.is_some(), |el| {
                el.child(self.midi_learn_bar(cx))
            })
            .child(div().flex().child(self.segmented(
                "mapping-group",
                &[
                    (None, "All"),
                    (Some(MidiGroup::Mixer), "Mixer"),
                    (Some(MidiGroup::DeckA), "Deck A"),
                    (Some(MidiGroup::DeckB), "Deck B"),
                    (Some(MidiGroup::Library), "Library"),
                ],
                self.midi_group,
                |s, value| {
                    s.cancel_learn();
                    s.midi_group = value;
                    s.midi_scroll = gpui::UniformListScrollHandle::new();
                    if value.is_some_and(|group| s.binding.target.group() != group) {
                        if let Some(target) = s.midi_targets().into_iter().next() {
                            s.select_midi_target(target);
                        }
                    }
                },
                cx,
            )))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_3()
                    .min_w_0()
                    .child(
                        div()
                            .id("mapping-list-scroll-boundary")
                            .flex_1()
                            .min_w_0()
                            .border_1()
                            .border_color(theme::LINE)
                            .rounded(px(4.))
                            .overflow_hidden()
                            // Let the list consume the wheel first, then stop
                            // it before the enclosing settings page scrolls.
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .child(table),
                    )
                    .child(self.midi_editor(
                        ready
                            && !busy
                            && (self.controller_device.is_some() || self.editing.is_some()),
                        cx,
                    )),
            )
            .when_some(
                self.core.midi_error.lock().expect("MIDI error").clone(),
                |el, error| el.child(div().text_color(theme::DANGER).child(error)),
            )
            .into_any_element()
    }

    pub(super) fn midi_learn_available(&self) -> bool {
        self.controller_device.is_some()
            && !self
                .controller_devices
                .iter()
                .any(|d| Some(&d.id) == self.controller_device.as_ref() && d.hid)
    }

    fn midi_editor(&self, enabled: bool, cx: &Context<Self>) -> gpui::AnyElement {
        let sources = self.mapping_sources(&self.binding.target);
        let adapter = self.mapping_profile().is_some_and(|p| p.adapter.is_some());
        // Layered/adapter inputs need their full definition. Show the real source
        // when it cannot be edited here, or when no MIDI device is selected.
        if !self.midi_learn_available() || (self.editing.is_none() && !sources.is_empty()) {
            return div()
                .debug_selector(|| "mapping-preview".into())
                .w(px(MIDI_LABEL_WIDTH + MIDI_FIELD_GAP + MIDI_CONTROL_WIDTH))
                .flex_none()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(self.binding.target.label_for(self.core.six_stems())),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(theme::MUTED)
                        .when(sources.is_empty(), |el| el.child("Unmapped"))
                        .children(sources.into_iter().map(|source| {
                            div().child(if adapter {
                                "Defined by adapter".to_string()
                            } else {
                                source
                            })
                        })),
                )
                .when(self.selected_preset.is_some() && !adapter, |el| {
                    el.child(self.button(
                        "edit-preset-mapping",
                        "Edit MIDI / HID…",
                        self.job.is_none(),
                        |s, _, cx| {
                            if let Some(device) = &s.controller_device {
                                if let Some(assignment) = s.hub().ok().and_then(|h| {
                                    h.assignments().into_iter().find(|a| &a.device_id == device)
                                }) {
                                    s.selected_preset = Some(assignment.preset_id);
                                }
                            }
                            s.run_preset_action("edit", cx);
                        },
                        cx,
                    ))
                })
                .when_some(
                    self.mapping_profile()
                        .filter(|p| p.adapter.is_some())
                        .and_then(|p| p.community),
                    |el, c| {
                        el.child(self.button(
                            "adapter-source",
                            "View source",
                            true,
                            move |_, _, cx| cx.open_url(&c.source_url),
                            cx,
                        ))
                    },
                )
                .when(self.midi_learn_available() && !adapter, |el| {
                    el.child(self.button(
                        "midi-preview-learn",
                        if self.learning {
                            "Cancel learn"
                        } else {
                            "Learn"
                        },
                        enabled,
                        |s, _, _| {
                            if s.learning {
                                s.cancel_learn();
                            } else {
                                s.quick_learn_target(s.binding.target.clone());
                            }
                        },
                        cx,
                    ))
                })
                .into_any_element();
        }
        let field = |label: &str, control: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(MIDI_FIELD_GAP))
                .child(
                    div()
                        .w(px(MIDI_LABEL_WIDTH))
                        .flex_none()
                        .text_color(theme::MUTED)
                        .child(label.to_string()),
                )
                .child(control)
        };
        let select = |selector, text| self.midi_select(selector, text, cx);
        let assigned: Vec<_> = self
            .bindings
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                b.target == self.binding.target && b.device_id == self.controller_device
            })
            .collect();
        let conflict = self.source_conflict();
        div()
            .w(px(MIDI_LABEL_WIDTH + MIDI_FIELD_GAP + MIDI_CONTROL_WIDTH))
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .text_size(px(11.))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.binding.target.label_for(self.core.six_stems())),
            )
            .when(assigned.len() > 1, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children(assigned.iter().map(|(index, b)| {
                            let index = *index;
                            self.button(
                                format!("midi-assignment-{index}"),
                                self.binding_text(b),
                                enabled,
                                move |s, _, _| {
                                    s.cancel_learn();
                                    s.binding = s.bindings[index].clone();
                                    s.editing = Some(index);
                                },
                                cx,
                            )
                            .text_size(px(9.))
                            .px_1()
                            .text_color(
                                if self.editing == Some(index) {
                                    theme::ACCENT
                                } else {
                                    theme::MUTED
                                },
                            )
                        })),
                )
            })
            .child(field(
                "Device",
                select(
                    Selector::Source,
                    self.binding
                        .device_id
                        .as_ref()
                        .map_or("Any input".into(), |id| self.port_name(id)),
                ),
            ))
            .child(field(
                "Channel",
                select(
                    Selector::MidiChannel,
                    format!("{}", self.binding.channel + 1),
                ),
            ))
            .child(field(
                "Message",
                select(
                    Selector::MidiType,
                    match self.binding.midi_address() {
                        MidiAddress::Note { .. } => "Note",
                        MidiAddress::Cc14 { .. } => "14-bit CC",
                        MidiAddress::PitchBend { .. } => "Pitch bend",
                        _ => "CC",
                    }
                    .into(),
                ),
            ))
            .when(
                !matches!(self.binding.midi_address(), MidiAddress::PitchBend { .. }),
                |el| {
                    el.child(field(
                        if matches!(self.binding.midi_address(), MidiAddress::Cc14 { .. }) {
                            "MSB"
                        } else {
                            "Number"
                        },
                        select(Selector::MidiNumber, self.binding.number.to_string()),
                    ))
                },
            )
            .when_some(
                match self.binding.midi_address() {
                    MidiAddress::Cc14 { lsb, .. } => Some(lsb),
                    _ => None,
                },
                |el, lsb| el.child(field("LSB", select(Selector::MidiLsb, lsb.to_string()))),
            )
            .when(
                matches!(self.binding.midi_address(), MidiAddress::Cc { .. }),
                |el| {
                    el.child(field(
                        "Mode",
                        select(Selector::MidiMode, self.binding.mode.label().into()),
                    ))
                },
            )
            .when(
                matches!(
                    self.binding.target.kind(),
                    ControlKind::Continuous | ControlKind::Encoder
                ),
                |el| {
                    el.child(self.disclosure_button(
                        "mapping-calibration",
                        "Calibration",
                        self.mapping_calibration_open,
                        enabled,
                        |s, _, _| {
                            s.mapping_calibration_open = !s.mapping_calibration_open;
                        },
                        cx,
                    ))
                },
            )
            .when(
                self.mapping_calibration_open
                    && matches!(
                        self.binding.target.kind(),
                        ControlKind::Continuous | ControlKind::Encoder
                    ),
                |el| {
                    el.when(self.binding.mode.relative(&self.binding.target), |el| {
                        el.child(field(
                            "Sensitivity",
                            select(
                                Selector::MidiSensitivity,
                                format!("{}×", self.binding.sensitivity),
                            ),
                        ))
                    })
                    .when(
                        matches!(self.binding.target, MidiTarget::Jog { .. }),
                        |el| {
                            el.child(field(
                                "Ticks / turn",
                                select(
                                    Selector::MidiTicks,
                                    self.binding
                                        .ticks_per_revolution
                                        .unwrap_or(720.)
                                        .to_string(),
                                ),
                            ))
                        },
                    )
                    .child(self.button(
                        "mapping-direction",
                        if self.binding.inverted {
                            "Direction: inverted"
                        } else {
                            "Direction: normal"
                        },
                        enabled,
                        |s, _, _| {
                            s.binding.inverted = !s.binding.inverted;
                        },
                        cx,
                    ))
                    .when(
                        self.binding.target.kind() == ControlKind::Continuous
                            && !self.binding.mode.relative(&self.binding.target),
                        |el| {
                            el.child(self.button(
                                "mapping-pickup",
                                if self.binding.pickup {
                                    "Pickup: on"
                                } else {
                                    "Pickup: off"
                                },
                                enabled,
                                |s, _, _| {
                                    s.binding.pickup = !s.binding.pickup;
                                },
                                cx,
                            ))
                        },
                    )
                },
            )
            .when(self.binding.target.kind() == ControlKind::Encoder, |el| {
                el.child(
                    div()
                        .text_size(px(10.))
                        .text_color(theme::MUTED)
                        .child("Relative values are clockwise / counterclockwise."),
                )
            })
            .when_some(conflict, |el, other| {
                el.child(
                    div()
                        .text_size(px(10.))
                        .text_color(theme::WARN)
                        .child(format!(
                            "This input controls {}. Assign will move it here.",
                            other.target.label_for(self.core.six_stems())
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(self.button(
                        "midi-learn",
                        if self.learning {
                            "Cancel learn"
                        } else {
                            "Learn"
                        },
                        enabled,
                        |s, _, _| s.toggle_learn(),
                        cx,
                    ))
                    .child(self.primary_button(
                        "midi-assign",
                        "Assign",
                        enabled && !self.quick_learning,
                        |s, _, _| s.save_binding(),
                        cx,
                    ))
                    .when(self.editing.is_some(), |el| {
                        el.child(self.button(
                            "midi-clear",
                            "Clear",
                            enabled,
                            |s, _, _| s.clear_selected_mapping(),
                            cx,
                        ))
                    }),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(if self.learning {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    })
                    .child(if self.learning {
                        if self
                            .core
                            .midi
                            .lock()
                            .expect("MIDI")
                            .as_ref()
                            .and_then(|h| h.learned())
                            .is_some()
                        {
                            "Signal received. Assign to save.".into()
                        } else {
                            "Move a knob or press a button…".into()
                        }
                    } else {
                        self.last.as_ref().map_or("No MIDI signal".into(), |m| {
                            format!("Last: {}, value {}", address_label(&m.address), m.value)
                        })
                    }),
            )
            .into_any_element()
    }

    fn midi_inputs(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let busy = self.job.is_some();
        let mut panel = div()
            .flex()
            .flex_col()
            .px_3()
            .border_1()
            .border_color(theme::LINE)
            .rounded(px(4.))
            .child(row(
                "Enable MIDI",
                self.toggle(
                    "midi-enabled",
                    self.midi.enabled,
                    |s| s.midi.enabled = !s.midi.enabled,
                    cx,
                ),
            ))
            .child(row(
                "All input devices",
                self.toggle(
                    "midi-all",
                    self.midi.input_ids.is_none(),
                    |s| {
                        s.midi.input_ids = if s.midi.input_ids.is_none() {
                            Some(Vec::new())
                        } else {
                            None
                        };
                    },
                    cx,
                ),
            ));
        for port in &self.ports {
            let id = port.id.clone();
            let selected = self
                .midi
                .input_ids
                .as_ref()
                .is_none_or(|ids| ids.contains(&id));
            panel = panel.child(row(
                &port.name,
                self.button(
                    format!("midi-port-{id}"),
                    if selected { "✓" } else { "—" },
                    !busy,
                    move |s, _, _| {
                        let ids = s
                            .midi
                            .input_ids
                            .get_or_insert_with(|| s.ports.iter().map(|p| p.id.clone()).collect());
                        if ids.contains(&id) {
                            ids.retain(|p| p != &id);
                        } else {
                            ids.push(id.clone());
                        }
                    },
                    cx,
                )
                .into_any_element(),
            ));
        }
        if let Some(ids) = &self.midi.input_ids {
            for id in ids
                .iter()
                .filter(|id| !self.ports.iter().any(|p| &p.id == *id))
            {
                let id = id.clone();
                panel = panel.child(row(
                    &format!("Disconnected: {id}"),
                    self.button(
                        format!("missing-{id}"),
                        "Remove",
                        !busy,
                        move |s, _, _| {
                            if let Some(ids) = &mut s.midi.input_ids {
                                ids.retain(|p| p != &id);
                            }
                        },
                        cx,
                    )
                    .into_any_element(),
                ));
            }
        }
        panel
            .when(self.ports.is_empty(), |el| {
                el.child(info("Inputs", "No MIDI devices connected".into()))
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .py_2()
                    .child(self.button(
                        "refresh-midi",
                        "Refresh devices",
                        !busy,
                        |s, _, _| s.refresh(),
                        cx,
                    ))
                    .child(
                        self.button(
                            "apply-midi",
                            "Apply inputs",
                            !busy,
                            |s, _, _| s.apply_midi(),
                            cx,
                        )
                        .text_color(theme::ACCENT),
                    ),
            )
            .into_any_element()
    }
}
