use super::*;

#[gpui::test]
fn automix_playlist_choice_fits_and_persists(cx: &mut TestAppContext) {
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        assert!(s.core.settings.get().automix_follow_playlist);
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("automix-playlist-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() {
            scroll(
                cx,
                content.center(),
                f32::from(content.bottom() - choice.bottom()) - 20.,
            );
        }
        click(cx, "automix-playlist-1");
        view.read_with(cx, |s, _| {
            assert!(!s.core.settings.get().automix_follow_playlist);
            assert!(
                !crate::settings::SettingsStore::load(s.core.settings.path.clone())
                    .get()
                    .automix_follow_playlist
            );
        });
        click(cx, "automix-playlist-0");
        view.read_with(cx, |s, _| {
            assert!(s.core.settings.get().automix_follow_playlist);
            assert!(
                crate::settings::SettingsStore::load(s.core.settings.path.clone())
                    .get()
                    .automix_follow_playlist
            );
        });
    }
}

#[gpui::test]
fn stem_storage_choices_fit_apply_and_persist(cx: &mut TestAppContext) {
    use mixless_stems::StorageFormat;
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        assert_eq!(s.core.settings.get().stem_storage, StorageFormat::QuaAudio);
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("stem-storage-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() {
            scroll(
                cx,
                content.center(),
                f32::from(content.bottom() - choice.bottom()) - 80.,
            );
        }
        for (id, format) in [
            ("stem-storage-0", StorageFormat::QuaAudio),
            ("stem-storage-1", StorageFormat::Flac),
            ("stem-storage-2", StorageFormat::Wav),
            ("stem-storage-3", StorageFormat::Mp3),
        ] {
            click(cx, id);
            view.read_with(cx, |s, _| {
                assert_eq!(s.core.settings.get().stem_storage, format);
                assert_eq!(s.core.stems.as_ref().unwrap().storage_format(), format);
                assert_eq!(
                    crate::settings::SettingsStore::load(s.core.settings.path.clone())
                        .get()
                        .stem_storage,
                    format
                );
            });
        }
    }
    view.update(cx, |s, _| {
        let blocked = s.core.settings.path.with_extension("json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        s.save_general(|p| p.stem_storage = StorageFormat::QuaAudio);
        assert_eq!(
            s.core.stems.as_ref().unwrap().storage_format(),
            StorageFormat::Mp3
        );
        assert_eq!(s.core.settings.get().stem_storage, StorageFormat::Mp3);
        std::fs::remove_dir(blocked).unwrap();
        s.reset_defaults();
        assert_eq!(
            s.core.stems.as_ref().unwrap().storage_format(),
            StorageFormat::QuaAudio
        );
        assert_eq!(
            crate::settings::SettingsStore::load(s.core.settings.path.clone())
                .get()
                .stem_storage,
            StorageFormat::QuaAudio
        );
    });
}

#[gpui::test]
fn jog_sensitivity_fits_and_persists(cx: &mut TestAppContext) {
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("jog-sensitivity-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() {
            scroll(
                cx,
                content.center(),
                f32::from(content.bottom() - choice.bottom()) - 20.,
            );
        }
        click(cx, "jog-sensitivity-3");
        view.read_with(cx, |s, _| {
            assert_eq!(s.core.settings.get().jog_sensitivity, 2.);
            assert_eq!(
                crate::settings::SettingsStore::load(s.core.settings.path.clone())
                    .get()
                    .jog_sensitivity,
                2.
            );
        });
        click(cx, "jog-sensitivity-2");
    }
}

#[gpui::test]
fn download_filename_choice_fits_and_persists(cx: &mut TestAppContext) {
    use mixless_acquire::DownloadFilename;
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("download-filename-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() {
            scroll(
                cx,
                content.center(),
                f32::from(content.bottom() - choice.bottom()) - 60.,
            );
        }
        for (id, value) in [
            ("download-filename-1", DownloadFilename::Title),
            ("download-filename-2", DownloadFilename::RecordingId),
            ("download-filename-0", DownloadFilename::ArtistTitle),
        ] {
            click(cx, id);
            view.read_with(cx, |s, _| {
                assert_eq!(s.core.settings.get().download_filename, value);
                assert_eq!(
                    crate::settings::SettingsStore::load(s.core.settings.path.clone())
                        .get()
                        .download_filename,
                    value
                );
            });
        }
    }
}

#[gpui::test]
fn stem_mixer_choice_persists_can_retry_and_can_cancel(cx: &mut TestAppContext) {
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        assert!(!s.core.settings.get().six_stems);
        assert!(!s.core.six_stems());
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("stem-layout-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() || choice.top() < content.top() {
            scroll(
                cx,
                content.center(),
                f32::from(content.center().y - choice.center().y),
            );
        }
        for selector in ["stem-layout-1", "stem-layout-1", "stem-layout-0"] {
            click(cx, selector);
            let enabled = selector == "stem-layout-1";
            view.read_with(cx, |s, _| {
                let stored =
                    crate::settings::SettingsStore::load(s.core.settings.path.clone()).get();
                assert_eq!(stored.six_stems, enabled);
                if !enabled || !mixless_stems::six_stems_supported() {
                    assert!(s.core.pending_stem_model().is_none());
                }
                assert!(!s.core.six_stems());
            });
        }
    }
}

#[gpui::test]
fn six_stem_model_and_fast_mode_persist_with_small_default(cx: &mut TestAppContext) {
    use crate::settings::SixStemModel;
    let (_temp, view, cx) = fixture(cx);
    view.update(cx, |s, cx| {
        s.tab = Tab::General;
        let stored = s.core.settings.get();
        assert_eq!(stored.six_stem_model, SixStemModel::DeFormerS);
        assert!(!stored.six_stem_fast);
        s.save_general(|p| p.six_stems = true);
        cx.notify();
    });
    for (width, height) in [(940., 820.), (720., 540.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let content = cx.debug_bounds("settings-content").unwrap();
        let choice = cx.debug_bounds("six-stem-model-switcher").unwrap();
        assert!(choice.left() >= content.left() && choice.right() <= content.right());
        if choice.bottom() > content.bottom() || choice.top() < content.top() {
            scroll(
                cx,
                content.center(),
                f32::from(content.center().y - choice.center().y),
            );
        }
        for (id, expected) in [
            ("six-stem-model-1", SixStemModel::DeFormerM),
            ("six-stem-model-0", SixStemModel::DeFormerS),
        ] {
            click(cx, id);
            view.read_with(cx, |s, _| {
                let stored =
                    crate::settings::SettingsStore::load(s.core.settings.path.clone()).get();
                assert_eq!(stored.six_stem_model, expected);
            });
        }
        let toggle = cx.debug_bounds("six-stem-fast").unwrap();
        assert!(toggle.left() >= content.left() && toggle.right() <= content.right());
        if toggle.bottom() > content.bottom() || toggle.top() < content.top() {
            scroll(
                cx,
                content.center(),
                f32::from(content.center().y - toggle.center().y),
            );
        }
        click(cx, "six-stem-fast");
        view.read_with(cx, |s, _| {
            let stored = crate::settings::SettingsStore::load(s.core.settings.path.clone()).get();
            assert!(stored.six_stem_fast);
            if let Some(p) = &s.core.stems {
                assert!(p.six_stem_fast());
            }
        });
        click(cx, "six-stem-fast");
        view.read_with(cx, |s, _| {
            let stored = crate::settings::SettingsStore::load(s.core.settings.path.clone()).get();
            assert!(!stored.six_stem_fast);
            if let Some(p) = &s.core.stems {
                assert!(!p.six_stem_fast());
            }
        });
    }
}
