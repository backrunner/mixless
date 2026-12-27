use super::*;

impl Preferences {
    pub(super) fn general(&self, wide: bool, cx: &Context<Self>) -> gpui::AnyElement {
        let settings = self.core.settings.get();
        let workspace = setting_group(
            "Workspace",
            vec![
                row(
                    "Waveforms",
                    self.segmented(
                        "layout",
                        &[(WaveLayout::Top, "Top"), (WaveLayout::Center, "Center")],
                        settings.wave_layout,
                        |s, value| s.save_general(|p| p.wave_layout = value),
                        cx,
                    ),
                ),
                row(
                    if self.core.six_stems() {
                        "FX and stems"
                    } else {
                        "FX"
                    },
                    self.toggle(
                        "show-fx",
                        settings.show_fx,
                        |s| s.save_general(|p| p.show_fx = !p.show_fx),
                        cx,
                    ),
                ),
            ],
        );
        let decks = setting_group(
            "Deck playback",
            vec![
                row(
                    "Quantize",
                    self.toggle(
                        "quantize",
                        settings.quantize,
                        |s| s.save_general(|p| p.quantize = !p.quantize),
                        cx,
                    ),
                ),
                row(
                    "Key lock",
                    self.toggle(
                        "keylock",
                        settings.keylock,
                        |s| s.save_general(|p| p.keylock = !p.keylock),
                        cx,
                    ),
                ),
                row(
                    "Jog sensitivity",
                    self.segmented(
                        "jog-sensitivity",
                        &[
                            (0.25, "0.25×"),
                            (0.5, "0.5×"),
                            (1., "1×"),
                            (2., "2×"),
                            (4., "4×"),
                        ],
                        settings.jog_sensitivity,
                        |s, value| s.save_general(|p| p.jog_sensitivity = value),
                        cx,
                    ),
                ),
                row(
                    "Vinyl mode",
                    self.toggle(
                        "vinyl",
                        settings.vinyl,
                        |s| s.save_general(|p| p.vinyl = !p.vinyl),
                        cx,
                    ),
                ),
                row(
                    "Slip mode",
                    self.toggle(
                        "slip",
                        settings.slip,
                        |s| s.save_general(|p| p.slip = !p.slip),
                        cx,
                    ),
                ),
            ],
        );
        let mixer = setting_group(
            "Mixer",
            vec![
                row(
                    "FX fade in / out",
                    self.toggle(
                        "fx-auto-fade",
                        settings.fx_auto_fade,
                        |s| s.save_general(|p| p.fx_auto_fade = !p.fx_auto_fade),
                        cx,
                    ),
                ),
                row(
                    "Filter / EQ resonance",
                    self.toggle(
                        "filter-resonance",
                        settings.filter_resonance,
                        |s| s.save_general(|p| p.filter_resonance = !p.filter_resonance),
                        cx,
                    ),
                ),
                row(
                    "Crossfader reverse",
                    self.toggle(
                        "xf-reverse",
                        settings.xf_reverse,
                        |s| s.save_general(|p| p.xf_reverse = !p.xf_reverse),
                        cx,
                    ),
                ),
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(div().text_size(px(12.)).child("Crossfader curve"))
                    .child(self.segmented(
                        "curve",
                        &[
                            (XfCurve::Linear, "Linear"),
                            (XfCurve::EqualPower, "Equal power"),
                            (XfCurve::Cut, "Cut"),
                            (XfCurve::Scratch, "Scratch"),
                        ],
                        settings.xf_curve,
                        |s, value| s.save_general(|p| p.xf_curve = value),
                        cx,
                    )),
            ],
        );
        let automix = setting_group(
            "AutoMix",
            vec![
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(div().text_size(px(12.)).child("On playlist change"))
                    .child(self.segmented(
                        "automix-playlist",
                        &[(true, "Follow selected"), (false, "Keep current")],
                        settings.automix_follow_playlist,
                        |s, value| s.save_general(|p| p.automix_follow_playlist = value),
                        cx,
                    )),
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(
                        row(
                            "Live moves",
                            self.segmented(
                                "moves",
                                &[
                                    (LiveMoves::Off, "Off"),
                                    (LiveMoves::Subtle, "Subtle"),
                                    (LiveMoves::Active, "Active"),
                                ],
                                settings.live_moves,
                                |s, value| s.save_general(|p| p.live_moves = value),
                                cx,
                            ),
                        )
                        .border_0()
                        .px_0()
                        .min_h(px(28.))
                        .py_0(),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(theme::MUTED)
                            .child("Active adds spinbacks to filter and drum moves."),
                    ),
            ],
        );

        let download_dir = self.core.download_dir();
        let folder = crate::state::display_dir(&download_dir);
        let folder_tip = folder.clone();
        let active = self.core.stem_model();
        let pending = self.core.pending_stem_model();
        let detail = if pending.is_some() {
            format!("Using {} until both decks and AutoMix stop.", active.name())
        } else if settings.six_stems && !active.six() {
            if mixless_stems::six_stems_supported() {
                "Four stems are active. Free up memory and select 6 stems to retry."
            } else {
                "Six stems need Apple Silicon, Metal, macOS 14 or later, 6 CPU cores and 8 GB of memory."
            }.to_string()
        } else if active == mixless_protocol::StemModel::DeFormerS {
            "New separations use DeFormer-S. Noncommercial use only (CC BY-NC 4.0).".to_string()
        } else if active.six() {
            "New separations use DeFormer-M. Noncommercial use only (CC BY-NC 4.0).".to_string()
        } else {
            "BS-RoFormer is active. Six stems default to DeFormer-S (CC BY-NC 4.0).".to_string()
        };
        let processor = self.core.stem_processor();
        let show_six_options = settings.six_stems || active.six();
        let model_detail = if settings.six_stem_model == crate::settings::SixStemModel::DeFormerM
            && active == mixless_protocol::StemModel::DeFormerS
        {
            "DeFormer-M needs 10 CPU cores, 16 GB of memory and normal memory pressure. Using DeFormer-S."
        } else if settings.six_stem_model == crate::settings::SixStemModel::DeFormerM {
            "Higher separation detail with slower processing. New stems only."
        } else {
            "Default six-stem model for faster processing. New stems only."
        };
        let mut library_rows = vec![setting_detail(
            "Stem mixer",
            &detail,
            self.segmented(
                "stem-layout",
                &[(false, "4 stems"), (true, "6 stems")],
                pending.unwrap_or(active).six(),
                |s, six| {
                    if six && s.core.settings.get().six_stems {
                        s.core.request_stem_mode(true);
                    } else {
                        s.save_general(|p| p.six_stems = six)
                    }
                },
                cx,
            ),
        )];
        if show_six_options {
            library_rows.push(setting_detail(
                "Six-stem model",
                model_detail,
                self.segmented(
                    "six-stem-model",
                    &[
                        (crate::settings::SixStemModel::DeFormerS, "DeFormer-S"),
                        (crate::settings::SixStemModel::DeFormerM, "DeFormer-M"),
                    ],
                    settings.six_stem_model,
                    |s, value| {
                        if value == s.core.settings.get().six_stem_model {
                            s.core.request_stem_mode(true);
                        } else {
                            s.save_general(|p| p.six_stem_model = value);
                        }
                    },
                    cx,
                ),
            ));
            library_rows.push(setting_detail(
                "Fast separation",
                "Uses INT8 acceleration on supported Apple Silicon for faster processing with reduced separation precision. New stems only.",
                self.toggle(
                    "six-stem-fast",
                    settings.six_stem_fast,
                    |s| s.save_general(|p| p.six_stem_fast = !p.six_stem_fast),
                    cx,
                ),
            ));
        }
        library_rows.extend([
                setting_detail(
                    "Stem & note analysis",
                    if !mixless_stems::inference_supported() {
                        "Play imported stems on this Mac. Separation requires Apple Silicon."
                    } else if processor.as_ref().is_some_and(|s| s.has_bundled_models()) {
                        "Uses the included models offline."
                    } else if processor.as_ref().is_some_and(|s| s.models_ready()) {
                        "Models downloaded. Runs locally."
                    } else if active.six() {
                        "Downloads the selected model and Basic Pitch. Six-stem analysis can take longer than playback."
                    } else {
                        "Downloads models on first use, then runs locally."
                    },
                    self.toggle(
                        "deep-analysis",
                        settings.deep_analysis,
                        |s| s.save_general(|p| p.deep_analysis = !p.deep_analysis),
                        cx,
                    ),
                ),
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(div().text_size(px(12.)).child("Stem storage"))
                    .child(self.segmented(
                        "stem-storage",
                        &[
                            (mixless_stems::StorageFormat::QuaAudio, "QuaAudio"),
                            (mixless_stems::StorageFormat::Flac, "FLAC"),
                            (mixless_stems::StorageFormat::Wav, "WAV"),
                            (mixless_stems::StorageFormat::Mp3, "MP3"),
                        ],
                        settings.stem_storage,
                        |s, value| s.save_general(|p| p.stem_storage = value),
                        cx,
                    ))
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(theme::MUTED)
                            .child(match settings.stem_storage {
                                mixless_stems::StorageFormat::QuaAudio => {
                                    "24-bit lossless solid archive"
                                }
                                mixless_stems::StorageFormat::Flac => "24-bit lossless FLAC",
                                mixless_stems::StorageFormat::Wav => "32-bit float WAV",
                                mixless_stems::StorageFormat::Mp3 => "320 kbps lossy MP3",
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(theme::MUTED)
                            .child("New stems only."),
                    ),
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(div().text_size(px(12.)).child("Download filename"))
                    .child(self.segmented(
                        "download-filename",
                        &[
                            (
                                mixless_acquire::DownloadFilename::ArtistTitle,
                                "Artist - Title",
                            ),
                            (mixless_acquire::DownloadFilename::Title, "Title"),
                            (
                                mixless_acquire::DownloadFilename::RecordingId,
                                "Recording ID",
                            ),
                        ],
                        settings.download_filename,
                        |s, value| s.save_general(|p| p.download_filename = value),
                        cx,
                    ))
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(theme::MUTED)
                            .child("New downloads only. Readable names include the recording ID."),
                    ),
                row(
                    "Library & preferences",
                    self.button(
                        "data-folder",
                        "Show in Finder",
                        true,
                        |s, _, cx| {
                            if let Some(dir) = s.core.settings.path.parent() {
                                cx.reveal_path(dir);
                            }
                        },
                        cx,
                    )
                    .into_any_element(),
                ),
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(
                        row(
                            "Downloaded audio",
                            div()
                                .flex()
                                .gap_2()
                                .child(self.button(
                                    "audio-folder-show",
                                    "Show in Finder",
                                    true,
                                    |s, _, cx| {
                                        let dir = s.core.download_dir();
                                        std::fs::create_dir_all(&dir).ok();
                                        cx.reveal_path(&dir);
                                    },
                                    cx,
                                ))
                                .child(self.button(
                                    "audio-folder-change",
                                    "Change…",
                                    self.job.is_none(),
                                    |s, _, cx| s.pick_download_dir(cx),
                                    cx,
                                ))
                                .when(settings.download_dir.is_some(), |el| {
                                    el.child(self.button(
                                        "audio-folder-default",
                                        "Use default",
                                        self.job.is_none(),
                                        |s, _, _| s.save_general(|p| p.download_dir = None),
                                        cx,
                                    ))
                                })
                                .into_any_element(),
                        )
                        .border_0()
                        .px_0()
                        .min_h(px(30.))
                        .py_0(),
                    )
                    .child(
                        div()
                            .id("download-folder-path")
                            .w_full()
                            .h(px(16.))
                            .text_size(px(11.))
                            .text_color(theme::MUTED)
                            .child(crate::views::ellipsized_text(folder).w_full().h_full())
                            .tooltip(move |_, cx| {
                                cx.new(|_| crate::views::TextTip(folder_tip.clone())).into()
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(theme::MUTED)
                            .child("Spotify downloads are grouped by playlist."),
                    ),
        ]);
        let library = setting_group("Library", library_rows);

        setting_stack()
            .w_full()
            .max_w(px(880.))
            .mx_auto()
            .child(
                div()
                    .flex()
                    .gap(px(20.))
                    .when(!wide, |el| el.flex_col())
                    .child(setting_stack().flex_1().child(workspace).child(decks))
                    .child(setting_stack().flex_1().child(mixer).child(automix)),
            )
            .child(library)
            .into_any_element()
    }
}
