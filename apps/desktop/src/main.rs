//! mixless — GPUI desktop app. Pure Rust UI, no web stack.

mod analysis;
mod automix;
mod beat_sync;
mod branding;
mod controls;
mod downgrade;
mod fader;
mod fx;
mod icons;
mod master;
mod menus;
mod motion;
mod performance;
mod preferences;
#[cfg(debug_assertions)]
mod queue_preview;
mod root;
#[cfg(target_os = "macos")]
mod self_install;
mod settings;
mod shortcuts;
mod state;
mod storage;
mod theme;
mod update;
mod views;
mod wave;

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds, WindowOptions, point,
    px, size,
};

/// Idle worker/MIDI wakeup; active rendering follows the display clock.
const UI_FRAME_INTERVAL: Duration = Duration::from_millis(50);

fn main() {
    // SAFETY: first operation in main, before any worker threads.
    unsafe { mixless_stems::disable_inference_telemetry() };
    #[cfg(debug_assertions)]
    queue_preview::check_environment();
    #[cfg(debug_assertions)]
    if views::preview_automix() {
        return;
    }
    #[cfg(debug_assertions)]
    if preferences::preview::run() {
        return;
    }

    if std::env::args().nth(1).as_deref() == Some("--check-bundled-models") {
        tracing_subscriber::fmt()
            .with_env_filter("mixless_stems=info,ort=warn")
            .with_writer(std::io::stderr)
            .init();
        #[cfg(target_os = "macos")]
        if let Some(bundle) = self_install::current_bundle() {
            match mixless_stems::verify_bundled_models(&bundle.join("Contents/Resources/models")) {
                Ok(()) => {
                    println!("Bundled stem and note models executed offline");
                    return;
                }
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        eprintln!("Expected a macOS app bundle with models");
        std::process::exit(1);
    }
    if std::env::args().nth(1).as_deref() == Some("--check-model-download") {
        tracing_subscriber::fmt()
            .with_env_filter("mixless_stems=info,ort=warn")
            .with_writer(std::io::stderr)
            .init();
        #[cfg(target_os = "macos")]
        if let Some(bundle) = self_install::current_bundle() {
            if bundle.join("Contents/Resources/models").exists() {
                eprintln!(
                    "Standard model-download check refused: bundle already contains Contents/Resources/models"
                );
                std::process::exit(1);
            }
        }
        let data_dir = downgrade::data_dir();
        let model_dir = std::env::var_os("MIXLESS_MODEL_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| data_dir.join("models"));
        let cache_dir = data_dir.join("stem-cache/.coreml");
        match mixless_stems::verify_downloaded_models(&model_dir, &cache_dir) {
            Ok(()) => {
                println!("Downloaded stem and note models verified and executed");
                return;
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    // Packaging reads the executable's identity before starting AppKit, audio
    // or self-installation. The bundle must never label a different build.
    if std::env::args().nth(1).as_deref() == Some("--build-info") {
        println!(
            "{}",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "channel": env!("MIXLESS_CHANNEL"),
                "revision": env!("MIXLESS_REVISION"),
                "profile": env!("MIXLESS_BUILD_PROFILE"),
                "built": env!("MIXLESS_BUILD_TIME"),
                "audio_source_archive": mixless_acquire_yt::audio_source_archive(),
            })
        );
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter("mixless=info,mixless_engine=info,mixless_stems=info")
        .init();
    let build_id = format!(
        "{} · {} · {}",
        env!("CARGO_PKG_VERSION"),
        env!("MIXLESS_REVISION"),
        env!("MIXLESS_BUILD_TIME")
    );
    tracing::info!(build = %build_id, profile = env!("MIXLESS_BUILD_PROFILE"), "starting mixless");

    let application = gpui_platform::application().with_assets(icons::Assets);
    application.run(|cx: &mut App| {
        branding::set_dock_icon();
        cx.spawn(async |cx| {
            // Return from applicationDidFinishLaunching before entering a
            // modal event loop. Keep the GPUI App borrow out of that loop.
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
            #[cfg(target_os = "macos")]
            self_install::relocate_from_disk_image();
            let session = downgrade::prepare_or_exit();
            cx.update(move |cx| open_workspace(session, cx));
        })
        .detach();
    });
}

fn open_workspace(data_session: downgrade::Session, cx: &mut App) {
    let core = state::app_core_with_session(data_session);
    #[cfg(debug_assertions)]
    queue_preview::start(&core);
    let shutdown_core = core.clone();
    cx.on_app_quit(move |_| {
        shutdown_core
            .shutting_down
            .store(true, std::sync::atomic::Ordering::Release);
        async {}
    })
    .detach();
    cx.on_window_closed(|cx, _| {
        // AppKit keeps the process alive by default, even with no windows.
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();

    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("mixless".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(16.), px(24.))),
        }),
        // Let the top bar distinguish window drags from knob gestures.
        app_owns_titlebar_drag: true,
        window_min_size: Some(size(px(1180.), px(760.))),
        window_background: WindowBackgroundAppearance::Opaque,
        ..Default::default()
    };

    let window_core = core.clone();
    let window_task = cx.open_window(options, move |_window, cx| {
        cx.new(|cx| state::UiState::new(window_core, cx))
    });

    cx.spawn(async move |cx| {
        let window = window_task.await.expect("open window");
        cx.update(|cx| {
            window
                .update(cx, |state, window, cx| {
                    cx.observe_window_activation(window, |state, window, cx| {
                        if !window.is_window_active() {
                            state.brand_menu.open = false;
                            state.end_drag();
                            state.end_momentary_fx();
                            state.cancel_transport_press();
                            cx.notify();
                        }
                    })
                    .detach();
                    let (controller_tx, controller_rx) = async_channel::bounded::<()>(1);
                    let wake: std::sync::Arc<dyn Fn() + Send + Sync> =
                        std::sync::Arc::new(move || {
                            let _ = controller_tx.try_send(());
                        });
                    *state.core.controller_wake.lock().expect("controller wake") =
                        Some(wake.clone());
                    if let Some(hub) = state.core.midi.lock().expect("controllers").as_ref() {
                        hub.set_notify(wake);
                    }
                    cx.spawn(async move |this, cx| {
                        while controller_rx.recv().await.is_ok() {
                            if this
                                .update(cx, |state, cx| {
                                    state.poll();
                                    cx.notify();
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    state.refresh_playlists();
                    state.poll();
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        loop {
                            // Active windows poll immediately before painting.
                            cx.background_executor().timer(UI_FRAME_INTERVAL).await;
                            if this
                                .update(cx, |state, cx| {
                                    // Poll unconditionally: the animating flag is
                                    // derived from poll-refreshed state, so gating
                                    // poll on it can latch a dead render chain and
                                    // freeze every polled surface for good.
                                    let animating = state.needs_continuous_repaint();
                                    let changed = state.poll();
                                    if changed || (!animating && state.needs_continuous_repaint()) {
                                        cx.notify();
                                    }
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                })
                .expect("init state");

            menus::init(core.clone(), window, cx);
            #[cfg(target_os = "macos")]
            if !cfg!(debug_assertions)
                || std::env::args().nth(1).as_deref() != Some("--preview-automix-queue")
            {
                update::launch(&core);
            }
            cx.activate(true);
        });
    })
    .detach();
}
