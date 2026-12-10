//! Opt-in CPU draw timings, including layout/paint, for local UI profiling.
//! Enable with MIXLESS_PROFILE_UI=1. This does not measure GPU presentation.
use std::{cell::RefCell, sync::OnceLock, time::Instant};

pub fn begin() -> Option<Instant> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    ENABLED
        .get_or_init(|| std::env::var_os("MIXLESS_PROFILE_UI").is_some())
        .then(Instant::now)
}

#[derive(Default)]
struct Samples {
    cpu: Vec<f64>,
    intervals: Vec<f64>,
    last: Option<Instant>,
}

pub fn finish(start: Option<Instant>, active_decks: usize) {
    let Some(start) = start else { return };
    thread_local! { static SAMPLES: RefCell<[Samples; 3]> = Default::default(); }
    SAMPLES.with(|samples| {
        let mut samples = samples.borrow_mut();
        let sample = &mut samples[active_decks.min(2)];
        let now = Instant::now();
        sample
            .cpu
            .push(now.duration_since(start).as_secs_f64() * 1000.);
        if let Some(last) = sample.last.replace(now) {
            let elapsed = now.duration_since(last).as_secs_f64() * 1000.;
            if elapsed < 1000. {
                sample.intervals.push(elapsed);
            }
        }
        if sample.cpu.len() >= 240 {
            sample.cpu.sort_by(f64::total_cmp);
            sample.intervals.sort_by(f64::total_cmp);
            tracing::info!(
                active_decks,
                cpu_p50_ms = sample.cpu[120],
                cpu_p99_ms = sample.cpu[237],
                interval_p99_ms = sample
                    .intervals
                    .get(sample.intervals.len() * 99 / 100)
                    .copied()
                    .unwrap_or(0.),
                "UI draw profile (240 frames; CPU only)"
            );
            sample.cpu.clear();
            sample.intervals.clear();
        }
    });
}

#[cfg(test)]
mod bench {
    use gpui::{TestAppContext, px, size};
    use mixless_protocol::{Command, DeckId, TempoMap, TempoSegment, TrackId, Waveform};
    use std::sync::Arc;
    use std::time::Instant;

    fn synthetic_waveform(columns: usize, duration_sec: f32) -> Arc<Waveform> {
        Arc::new(Waveform {
            columns: columns as u32,
            duration_sec,
            peak: (0..columns).map(|i| ((i * 37) % 220 + 30) as u8).collect(),
            peak_pos: (0..columns).map(|i| ((i * 29) % 210 + 35) as u8).collect(),
            peak_neg: (0..columns).map(|i| ((i * 31) % 210 + 35) as u8).collect(),
            rms: (0..columns).map(|i| ((i * 19) % 160 + 25) as u8).collect(),
            low: (0..columns).map(|i| ((i * 41) % 255) as u8).collect(),
            low_mid: (0..columns).map(|i| ((i * 23) % 255) as u8).collect(),
            mid: (0..columns).map(|i| ((i * 17) % 255) as u8).collect(),
            high: (0..columns).map(|i| ((i * 13) % 255) as u8).collect(),
            detail_pos: vec![],
            detail_neg: vec![],
            detail_rms: vec![],
        })
    }

    fn synthetic_tempo(bpm: f32, duration_sec: f32) -> TempoMap {
        let period = 60.0 / bpm;
        let count = (duration_sec / period) as usize;
        let beats: Vec<f32> = (0..count).map(|i| i as f32 * period).collect();
        let downbeats: Vec<f32> = beats.iter().step_by(4).copied().collect();
        TempoMap {
            global_bpm: bpm,
            meter_num: 4,
            meter_den: 4,
            beats,
            downbeats,
            segments: vec![TempoSegment {
                start_beat: 0.0,
                end_beat: count as f32,
                bpm,
                confidence: 0.95,
            }],
            ..Default::default()
        }
    }

    fn measure(
        label: &str,
        cx: &mut TestAppContext,
        show_fx: bool,
        glide_rate: bool,
        with_grid: bool,
        force_full_refresh: bool,
        real_track_velocity: bool,
    ) {
        let (_dir, core, ids) = crate::automix::tests::fixture();
        // Load two real audio decks so snapshots, presentation clock and meters are active.
        for (idx, deck) in [DeckId::A, DeckId::B].into_iter().enumerate() {
            let track = core.library.get_track(ids[idx]).unwrap();
            core.engine
                .load_file(
                    deck,
                    track.id,
                    std::path::Path::new(&track.path),
                    track.title.clone(),
                    track.artist.clone(),
                )
                .unwrap();
            let bpm = 128.0 + idx as f32 * 0.5;
            core.engine.set_bpm(deck, bpm);
            core.engine
                .set_waveform(deck, track.id, synthetic_waveform(2048, 240.0));
            let _ = core.engine.dispatch(Command::PlayPause { deck });
        }
        // Populate a realistic 250-track library list so O(N) lookups and cache keys are exercised.
        let mut tracks = core.library.list_tracks().unwrap();
        let template = tracks[0].clone();
        for i in tracks.len()..250 {
            let mut t = template.clone();
            t.id = TrackId(10_000 + i as i64);
            t.title = format!("Track {i:03}");
            t.artist = format!("Artist {:02}", i % 40);
            t.bpm = Some(124.0 + (i % 12) as f32);
            t.camelot = Some(format!("{}A", (i % 12) + 1));
            tracks.push(t);
        }
        let tracks = Arc::new(tracks);

        let (view, vcx) = cx.add_window_view(|_, cx| crate::state::UiState::new(core.clone(), cx));
        vcx.simulate_resize(size(px(1440.), px(900.)));
        view.update(vcx, |state, cx| {
            state.tracks = tracks;
            state.show_fx = show_fx;
            state.poll();
            cx.notify();
        });
        // Warm up initial wave cache & tiles so we measure steady-state rendering.
        for _ in 0..16 {
            std::thread::sleep(std::time::Duration::from_millis(8));
            view.update(vcx, |state, cx| {
                state.poll();
                if with_grid {
                    for i in 0..2 {
                        if state.wave_tempo[i].is_none() {
                            state.wave_tempo[i] =
                                Some(Arc::new(synthetic_tempo(128.0 + i as f32 * 0.5, 240.0)));
                        }
                    }
                }
                cx.notify();
            });
            vcx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }

        let mut samples_ms = Vec::with_capacity(120);
        for frame_i in 0..120usize {
            // Advance audio engine by ~16 ms (~768 frames @ 48kHz) so playheads,
            // jog angles, waveforms and VU levels genuinely advance every frame.
            if glide_rate {
                let rate = 1.0 + (frame_i as f32) * 0.00025;
                let _ = core.engine.dispatch(Command::SetRate {
                    deck: DeckId::A,
                    rate,
                });
            }
            let step_frames = if real_track_velocity { 32 } else { 768 };
            let _ = core.engine.render_offline(step_frames);
            let t0 = Instant::now();
            view.update(vcx, |_, cx| {
                cx.notify();
            });
            vcx.update(|window, cx| {
                if force_full_refresh {
                    window.refresh();
                }
                window.draw(cx).clear(cx);
            });
            samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        // Close this scenario's window so subsequent scenarios measure one window only.
        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();

        samples_ms.sort_by(f64::total_cmp);
        let p50 = samples_ms[samples_ms.len() / 2];
        let p95 = samples_ms[samples_ms.len() * 95 / 100];
        let p99 = samples_ms[samples_ms.len() * 99 / 100];
        let mean = samples_ms.iter().sum::<f64>() / samples_ms.len() as f64;
        eprintln!(
            "UI_BENCH {label:<28} mean={mean:.3}ms p50={p50:.3}ms p95={p95:.3}ms p99={p99:.3}ms"
        );
    }

    #[gpui::test]
    #[ignore = "opt-in UI frame CPU benchmark"]
    fn bench_ui_frame_cpu(cx: &mut TestAppContext) {
        measure("steady_2decks_nofx", cx, false, false, true, false, false);
        measure("steady_2decks_fxbar", cx, true, false, true, false, false);
        measure("glide_2decks_fxbar", cx, true, true, false, false, false);
        measure(
            "steady_cached_lib_fxbar",
            cx,
            true,
            false,
            true,
            false,
            true,
        );
        measure(
            "full_refresh_2decks_fxbar",
            cx,
            true,
            false,
            true,
            true,
            false,
        );
    }
}
