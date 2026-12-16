use super::*;
use std::sync::{Mutex, mpsc::channel};
use std::time::Instant;

pub(crate) use super::preparation::{best_order_key, cache_best_order};

// A four-second transition with an intentionally attenuated bass band. The
// fixture's low tones make compensation observable through the desktop path.
pub(super) fn compensated_plan(a: TrackId, b: TrackId) -> mixless_protocol::MixPlan {
    use mixless_protocol::*;
    let line = |nodes: &[(f32, f32)]| Polyline {
        nodes: nodes.to_vec(),
    };
    let eq = EqLane {
        low: Polyline::constant(-8.),
        mid: Polyline::constant(0.),
        high: Polyline::constant(0.),
    };
    let filter = FilterLane {
        lp_hz: Polyline::constant(20000.),
        hp_hz: Polyline::constant(20.),
    };
    MixPlan {
        summary: Some(MixPlanSummary {
            pair: (a, b),
            strategy: StrategyId::PhraseBlend,
            score: 0.8,
            used_fallback: false,
            length_bars: 2,
        }),
        t_in_a: 3.,
        t_out_a: 7.,
        t_in_b: 0.,
        t_end_b: 4.,
        clock: line(&[(0., 0.), (2., 4.)]),
        outgoing_source: line(&[(0., 3.), (2., 7.)]),
        incoming_source: line(&[(0., 0.), (2., 4.)]),
        master_bpm: Polyline::constant(120.),
        lanes: AutomationLanes {
            xfader: line(&[(0., -1.), (2., 1.)]),
            gain_a: line(&[(0., 0.), (1.99, 0.), (2., -96.)]),
            gain_b: Polyline::constant(0.),
            eq_a: eq.clone(),
            eq_b: eq,
            filter_a: filter.clone(),
            filter_b: filter,
            fx_send_a: Polyline::constant(0.),
            fx_send_b: Polyline::constant(0.),
            rate_a: Polyline::constant(1.),
            rate_b: Polyline::constant(1.),
            pitch_a: Polyline::constant(0.),
            pitch_b: Polyline::constant(0.),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(super) fn compensation_peak(core: &AppCore) -> f32 {
    let mut peak = 0f32;
    for _ in 0..80 {
        core.engine.render_offline(4800);
        for d in core.engine.snapshot().decks {
            peak = peak.max(d.automix_gain_db.abs());
            for db in d.automix_eq_db.into_iter().chain(d.automix_stem_db) {
                peak = peak.max(db.abs());
            }
        }
    }
    peak
}

pub(crate) fn fixture() -> (tempfile::TempDir, Arc<AppCore>, Vec<TrackId>) {
    let dir = tempfile::tempdir().unwrap();
    let library = mixless_library::Library::open(&dir.path().join("library.db")).unwrap();
    let engine = mixless_engine::Engine::new(mixless_engine::EngineConfig {
        offline: true,
        sample_rate: 48_000,
        block_frames: 256,
    })
    .unwrap();
    let core = Arc::new(AppCore {
        _data_session: None,
        analysis: Default::default(),
        mix_preparation: Default::default(),
        automix_commit: Mutex::new(()),
        settings: crate::settings::SettingsStore::load(dir.path().join("preferences.json")),
        midi_error: Mutex::new(None),
        controller_wake: Mutex::new(None),
        controller_effects: Mutex::new(Vec::new()),
        controller_loading: std::array::from_fn(|_| false.into()),
        controller_stop_automix: false.into(),
        controller_automix_epoch: Arc::new(AtomicU64::new(0)),
        settings_apply: Mutex::new(()),
        engine,
        library,
        analyzer: mixless_analyze::Analyzer::with_options(mixless_analyze::AnalysisOptions {
            native_vocals: false,
            ..Default::default()
        }),
        acquired_dir: dir.path().join("acquired"),
        stems: None,
        shutting_down: false.into(),
        midi: Mutex::new(None),
        deck_load: Mutex::new(()),
        library_notice: None,
        update: Mutex::new(None),
    });
    let mut tracks = vec![];
    for i in 0..3 {
        let path = dir.path().join(format!("track-{i}.wav"));
        let frames = 48_000 * 8;
        let size = (frames * 4) as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(size + 36).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&48_000u32.to_le_bytes());
        bytes.extend_from_slice(&192_000u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&size.to_le_bytes());
        for frame in 0..frames {
            let v = ((std::f32::consts::TAU * (110. + i as f32 * 33.) * frame as f32 / 48_000.)
                .sin()
                * 5000.) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let id = core.library.register_local_files(&[path]).unwrap()[0];
        crate::analysis::prepare(&core, id).unwrap();
        tracks.push(id);
    }
    (dir, core, tracks)
}

#[test]
fn cached_boundary_plans_compile_for_every_adjacent_pair() {
    let (_dir, core, tracks) = fixture();
    for i in 0..tracks.len() {
        let a = crate::analysis::prepare(&core, tracks[i]).unwrap();
        let b = crate::analysis::prepare(&core, tracks[(i + 1) % tracks.len()]).unwrap();
        load(&core, DeckId::A, a.track.id, &|| true).unwrap();
        load(&core, DeckId::B, b.track.id, &|| true).unwrap();
        let p =
            super::pair::pair(&core, &a, &b, 0., Default::default(), Default::default()).unwrap();
        let result = core.engine.prepare_plan_on(p.clone(), DeckId::A);
        assert!(result.is_ok(), "pair {i}: {:?}, plan={p:?}", result.err());
    }
}

#[test]
fn auto_repeats_playlist_and_can_resume_from_a_manual_overlap() {
    let (_dir, core, tracks) = fixture();
    let epoch = Arc::new(AtomicU64::new(1));
    let shuffle = Arc::new(AtomicBool::new(false));
    let spawn = |generation| {
        let (tx, rx) = channel();
        let (core, tracks, epoch, shuffle) =
            (core.clone(), tracks.clone(), epoch.clone(), shuffle.clone());
        let worker = std::thread::spawn(move || run(core, tracks, shuffle, epoch, generation, tx));
        (worker, rx)
    };
    let (worker, rx) = spawn(1);
    // The automation clock only advances inside render_offline while worker
    // staging runs on the wall clock, so bound the run by rendered audio and
    // keep a generous deadline purely as a hang backstop.
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut rendered = 0u64;
    let mut history = vec![];
    let mut last_pair = None;
    let mut disabled = false;
    while rendered < 300 * 48_000 && Instant::now() < deadline {
        let audio = core.engine.render_offline(480);
        rendered += (audio.len() / 2) as u64;
        assert!(audio.iter().all(|s| s.is_finite() && s.abs() <= 1.));
        let snapshot = core.engine.snapshot();
        if snapshot.automix_on {
            let pair = core.engine.automix_summary().unwrap().pair;
            if last_pair != Some(pair) {
                history.push(pair);
                last_pair = Some(pair);
            }
            if history.len() >= 5 && snapshot.automix_progress > 0.1 {
                let _commit = core.automix_commit.lock().unwrap();
                epoch.store(2, Ordering::Release);
                core.engine.dispatch(Command::StopAutomix).unwrap();
                let stopped = core.engine.snapshot();
                assert_eq!(
                    stopped.decks.each_ref().map(|d| d.playing),
                    snapshot.decks.each_ref().map(|d| d.playing)
                );
                assert_eq!(snapshot.xfader, stopped.xfader);
                disabled = true;
                break;
            }
        } else {
            // Between pairs the worker stages the next transition in real
            // time; pace the gap near realtime so fast rendering cannot run
            // the playing deck into EOF before the next plan is committed.
            std::thread::sleep(Duration::from_millis(15));
        }
        for msg in rx.try_iter() {
            match msg {
                AutomixMsg::Done(result) => {
                    panic!("AUTO ended early: {result:?}, pairs={history:?}")
                }

                _ => {}
            }
        }
    }
    epoch.store(2, Ordering::Release);
    worker.join().unwrap();
    assert!(disabled, "did not reach second playlist cycle: {history:?}");
    assert_eq!(history[0], (tracks[0], tracks[1]));
    assert_eq!(history[1], (tracks[1], tracks[2]));
    assert_eq!(history[2], (tracks[2], tracks[0]));
    // Reenable while the user is manually playing both decks. AUTO settles
    // the audible overlap, then uses the freed deck without restarting the song.
    for deck in [DeckId::A, DeckId::B] {
        let d = core.engine.snapshot().deck(deck).clone();
        if !d.playing {
            core.engine
                .cue_loaded_track(deck, d.track_id.unwrap(), 0)
                .unwrap();
            core.engine
                .dispatch(Command::SetChannelFader { deck, value: 0.8 })
                .unwrap();
            core.engine.dispatch(Command::PlayPause { deck }).unwrap();
        }
    }
    core.engine
        .dispatch(Command::SetCrossfader { value: 0. })
        .unwrap();
    epoch.store(3, Ordering::Release);
    let (worker, rx) = spawn(3);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut rendered = 0u64;
    let mut resumed = false;
    while rendered < 120 * 48_000 && Instant::now() < deadline {
        core.engine.render_offline(480);
        rendered += 480;
        if core.engine.snapshot().automix_on {
            resumed = true;
            break;
        }
        if let Ok(AutomixMsg::Done(result)) = rx.try_recv() {
            panic!("AUTO could not reenable: {result:?}");
        }
        // The replacement worker settles the manual overlap on the wall
        // clock; pace the render loop near realtime until AUTO returns.
        std::thread::sleep(Duration::from_millis(15));
    }
    epoch.store(4, Ordering::Release);
    worker.join().unwrap();
    assert!(resumed);
}

#[test]
fn cancelled_load_keeps_the_deck_and_cached_load_reuses_waveform() {
    let (_dir, core, tracks) = fixture();
    crate::analysis::load(&core, DeckId::A, tracks[0], || true).unwrap();
    let wave = core.engine.deck_waveform(DeckId::A).unwrap();
    assert!(!crate::analysis::load(&core, DeckId::A, tracks[1], || false).unwrap());
    assert_eq!(core.engine.snapshot().decks[0].track_id, Some(tracks[0]));
    crate::analysis::load(&core, DeckId::B, tracks[0], || true).unwrap();
    assert!(Arc::ptr_eq(
        &wave,
        &core.engine.deck_waveform(DeckId::B).unwrap()
    ));
}

#[test]
fn track_in_and_out_markers_apply_to_their_own_transition_side() {
    use mixless_protocol::CueKind;
    let (_dir, core, tracks) = fixture();
    let a = crate::analysis::prepare(&core, tracks[0]).unwrap();
    let b = crate::analysis::prepare(&core, tracks[1]).unwrap();
    for id in [tracks[0], tracks[1]] {
        core.library.set_cue(id, 0, 0, CueKind::In, true).unwrap();
        core.library
            .set_cue(id, 7, 7 * 48000, CueKind::Out, true)
            .unwrap();
    }
    let p = super::pair::pair(&core, &a, &b, 0., Default::default(), Default::default()).unwrap();
    assert!(p.t_in_a <= 7. + 1e-4 && p.t_out_a >= 7. - 1e-4);
    assert_eq!(p.t_in_b, 0.);
    assert!(
        p.t_end_b < 7.,
        "incoming OUT must not force its entire song into the entry mix"
    );
    let late =
        super::pair::pair(&core, &a, &b, 7.1, Default::default(), Default::default()).unwrap();
    assert!(late.t_in_a >= 7.1 && late.t_out_a <= a.analysis.duration_sec);
    assert_eq!(late.t_in_b, 0.);
}

#[test]
fn empty_decks_start_first_track_in_shuffle_with_a_cancellable_audio_clock_fade() {
    let (_dir, core, tracks) = fixture();
    core.engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    assert!(!core.engine.snapshot().decks[0].playing);
    let epoch = Arc::new(AtomicU64::new(1));
    let (tx, rx) = channel();
    let worker = {
        let core = core.clone();
        let tracks = tracks.clone();
        let epoch = epoch.clone();
        std::thread::spawn(move || run(core, tracks, Arc::new(AtomicBool::new(true)), epoch, 1, tx))
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut levels = vec![];
    let mut first = None;
    while Instant::now() < deadline {
        let s = core.engine.snapshot();
        if s.decks[0].playing {
            first.get_or_insert(s.decks[0].track_id);
            levels.push(s.decks[0].fader);
            if s.decks[0].fader > 0.35 {
                break;
            }
        }
        core.engine.render_offline(480);
        for msg in rx.try_iter() {
            if let AutomixMsg::Done(r) = msg {
                panic!("cold start failed: {r:?}");
            }
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    assert_eq!(first, Some(Some(tracks[0])));
    assert!(
        levels.iter().any(|v| *v < 0.05) && levels.iter().any(|v| *v > 0.3),
        "{levels:?}"
    );
    assert!(levels.windows(2).all(|v| v[1] >= v[0]));
    let before = {
        let _commit = core.automix_commit.lock().unwrap();
        epoch.store(2, Ordering::Release);
        core.engine.dispatch(Command::StopAutomix).unwrap();
        core.engine.snapshot()
    };
    worker.join().unwrap();
    core.engine.render_offline(4096);
    let after = core.engine.snapshot();
    assert_eq!(after.decks[0].fader, before.decks[0].fader);
    assert_eq!(after.decks[0].filter_amount, before.decks[0].filter_amount);
    assert!(after.decks[0].playing);
}

#[test]
fn cold_start_skips_a_missing_first_file_and_becomes_audible_without_manual_play() {
    let (_dir, core, tracks) = fixture();
    std::fs::remove_file(core.library.get_track(tracks[0]).unwrap().path).unwrap();
    let epoch = Arc::new(AtomicU64::new(1));
    let (tx, rx) = channel();
    let worker = {
        let core = core.clone();
        let tracks = tracks.clone();
        let epoch = epoch.clone();
        std::thread::spawn(move || {
            run(core, tracks, Arc::new(AtomicBool::new(false)), epoch, 1, tx)
        })
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut audible = false;
    while Instant::now() < deadline {
        let audio = core.engine.render_offline(480);
        let snap = core.engine.snapshot();
        if snap.decks[0].track_id == Some(tracks[1])
            && snap.decks[0].playing
            && audio.iter().any(|v| v.abs() > 0.01)
        {
            audible = true;
            break;
        }
        for msg in rx.try_iter() {
            if let AutomixMsg::Done(result) = msg {
                panic!("cold start ended: {result:?}");
            }
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    epoch.store(2, Ordering::Release);
    worker.join().unwrap();
    assert!(audible, "AUTO must load and play the next usable file");
}

#[test]
fn terminal_drop_handoff_launches_at_eof_on_the_render_clock() {
    let (_dir, core, tracks) = fixture();
    for (deck, id) in [(DeckId::A, tracks[0]), (DeckId::B, tracks[1])] {
        crate::analysis::load(&core, deck, id, || true).unwrap();
    }
    let mut a = (*crate::analysis::prepare(&core, tracks[0]).unwrap().analysis).clone();
    let b = crate::analysis::prepare(&core, tracks[1]).unwrap();
    a.sections = vec![
        mixless_protocol::Section {
            start_sec: 0.,
            end_sec: 2.,
            label: mixless_protocol::SectionLabel::Intro,
        },
        mixless_protocol::Section {
            start_sec: 2.,
            end_sec: 8.,
            label: mixless_protocol::SectionLabel::Drop,
        },
    ];
    // This exercises the render clock, not tempo detection from a sine wave.
    // Pin both the fallback tempo and measured bar durations: peak detection
    // correctly prefers local bars over the global BPM.
    a.tempo = mixless_protocol::TempoMap {
        global_bpm: 174.,
        meter_num: 4,
        meter_den: 4,
        ..Default::default()
    };
    let bar_seconds = 240. / a.tempo.global_bpm;
    let measured = a.bars[0].clone();
    a.bars = (0..(a.duration_sec / bar_seconds).ceil() as u32)
        .map(|index| mixless_protocol::BarFeature {
            bar_index: index,
            start_sec: index as f32 * bar_seconds,
            end_sec: ((index + 1) as f32 * bar_seconds).min(a.duration_sec),
            section: if index as f32 * bar_seconds < 2. {
                mixless_protocol::SectionLabel::Intro
            } else {
                mixless_protocol::SectionLabel::Drop
            },
            ..measured.clone()
        })
        .collect();
    assert_eq!(mixless_protocol::peak_ranges(&a), vec![(2., 8.)]);
    let plan = mixless_mixplan::short_handoff(
        &mixless_mixplan::PlanContext {
            outgoing: &a,
            incoming: &b.analysis,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        },
        0.,
    );
    assert_eq!(plan.t_out_a, 8.);
    assert_eq!(plan.incoming_start_bar, 1.);
    core.engine
        .dispatch(Command::SetCrossfader { value: -1. })
        .unwrap();
    core.engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    core.engine.load_plan(plan).unwrap();
    for _ in 0..799 {
        core.engine.render_offline(480);
        assert!(!core.engine.snapshot().decks[1].playing);
    }
    for _ in 0..100 {
        core.engine.render_offline(480);
    }
    let snapshot = core.engine.snapshot();
    assert!(snapshot.decks[1].playing && snapshot.decks[1].frame > 0);
    assert!(!snapshot.decks[0].playing);
    assert!(!snapshot.automix_on && snapshot.automix_progress >= 1.);
}

#[test]
fn waveform_aware_fade_in_preserves_quiet_intros_and_softens_hot_starts() {
    let (_dir, core, tracks) = fixture();
    let mut prepared = crate::analysis::prepare(&core, tracks[0]).unwrap();
    // Construct a 60-second waveform: 0..4s silent lead-in, 4..8s gentle soft
    // pad, 8..60s full-energy body.
    let cols = 600usize;
    let mut rms = vec![0u8; cols];
    let mut peak = vec![0u8; cols];
    for c in 0..cols {
        if c < 40 {
            rms[c] = 0;
            peak[c] = 2;
        } else if c < 80 {
            rms[c] = 22;
            peak[c] = 35;
        } else {
            rms[c] = 190;
            peak[c] = 240;
        }
    }
    let mut analysis = (*prepared.analysis).clone();
    analysis.duration_sec = 60.;
    analysis.tempo.global_bpm = 128.;
    analysis.tempo.segments = vec![mixless_protocol::TempoSegment {
        start_beat: 0.,
        end_beat: 200.,
        bpm: 128.,
        confidence: 1.,
    }];
    prepared.analysis = Arc::new(analysis);
    prepared.wave = Arc::new(mixless_protocol::Waveform {
        columns: cols as u32,
        duration_sec: 60.,
        peak: peak.clone(),
        peak_pos: peak.clone(),
        peak_neg: peak,
        rms,
        low: vec![0; cols],
        low_mid: vec![0; cols],
        mid: vec![0; cols],
        high: vec![0; cols],
        detail_pos: vec![],
        detail_neg: vec![],
        detail_rms: vec![],
    });

    let silent = super::start::fade_in_plan(&prepared, 0.0);
    assert_eq!(
        silent.duration_sec, 0.0,
        "silent lead-in should not be choked"
    );
    assert_eq!(silent.start_fader, 1.0);

    let soft = super::start::fade_in_plan(&prepared, 4.0);
    assert!(
        soft.start_fader > 0.2 && soft.duration_sec <= 0.6,
        "soft intro should stay audible with a brief lift: {soft:?}"
    );

    let hot = super::start::fade_in_plan(&prepared, 20.0);
    assert_eq!(hot.start_fader, 0.0);
    assert!(
        hot.duration_sec >= 1.6,
        "hot mid-track start should get a clear fade-in: {hot:?}"
    );
    assert!(hot.curve_power > 1.5);
}

#[test]
fn auto_resumes_paused_loaded_deck_from_current_position_with_fade_in() {
    let (_dir, core, tracks) = fixture();
    crate::analysis::load(&core, DeckId::A, tracks[0], || true).unwrap();
    let resume_frame = 48_000 * 2 + 24_000; // 2.5 seconds into an 8s hot track
    core.engine
        .dispatch(Command::Seek {
            deck: DeckId::A,
            frame: resume_frame,
        })
        .unwrap();
    // Apply the pending seek on the paused deck before pressing Auto.
    core.engine.render_offline(256);
    assert_eq!(core.engine.snapshot().decks[0].frame, resume_frame);
    assert!(!core.engine.snapshot().decks[0].playing);

    let epoch = Arc::new(AtomicU64::new(1));
    let (tx, rx) = channel();
    let worker = {
        let core = core.clone();
        let tracks = tracks.clone();
        let epoch = epoch.clone();
        std::thread::spawn(move || {
            run(core, tracks, Arc::new(AtomicBool::new(false)), epoch, 1, tx)
        })
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut levels = vec![];
    let mut min_frame = u64::MAX;
    while Instant::now() < deadline {
        let s = core.engine.snapshot();
        if s.decks[0].playing {
            min_frame = min_frame.min(s.decks[0].frame);
            levels.push(s.decks[0].fader);
            if s.decks[0].fader > 0.35 {
                break;
            }
        }
        core.engine.render_offline(480);
        for msg in rx.try_iter() {
            if let AutomixMsg::Done(r) = msg {
                panic!("resume start failed: {r:?}");
            }
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    epoch.store(2, Ordering::Release);
    worker.join().unwrap();

    assert!(
        min_frame >= resume_frame,
        "AUTO jumped back from {resume_frame} to {min_frame}"
    );
    assert!(
        levels.iter().any(|v| *v < 0.05) && levels.iter().any(|v| *v > 0.3),
        "paused mid-track hot start must fade in rather than slam full volume: {levels:?}"
    );
    assert!(levels.windows(2).all(|v| v[1] >= v[0]));
}

#[test]
fn live_offset_replan_triggers_on_manual_key_and_keylock_changes() {
    let (_dir, core, _tracks) = fixture();
    let armed = offset(core.engine.snapshot().deck(DeckId::A));
    assert_eq!(
        live_offset_changed(core.engine.snapshot().deck(DeckId::A), armed),
        (false, false)
    );

    // Manual KEY change (+1 semitone) without rate change triggers replan without BPM drift update.
    core.engine
        .dispatch(Command::SetPitchSemitones {
            deck: DeckId::A,
            semitones: 1.0,
        })
        .unwrap();
    assert_eq!(
        live_offset_changed(core.engine.snapshot().deck(DeckId::A), armed),
        (true, false)
    );

    // Reset KEY, shift rate slightly (+2% < 2.5% threshold) with Key Lock ON => no replan;
    // toggling Key Lock OFF shifts sounding pitch by ~0.34 semitones (>= 0.25) => triggers replan!
    core.engine
        .dispatch(Command::SetPitchSemitones {
            deck: DeckId::A,
            semitones: 0.0,
        })
        .unwrap();
    core.engine
        .dispatch(Command::SetRate {
            deck: DeckId::A,
            rate: 1.02,
        })
        .unwrap();
    assert_eq!(
        live_offset_changed(core.engine.snapshot().deck(DeckId::A), armed),
        (false, false)
    );
    core.engine
        .dispatch(Command::SetKeyLock {
            deck: DeckId::A,
            on: false,
        })
        .unwrap();
    assert_eq!(
        live_offset_changed(core.engine.snapshot().deck(DeckId::A), armed),
        (true, false)
    );
}
