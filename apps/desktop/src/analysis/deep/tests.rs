use super::*;

#[test]
fn queued_stem_workers_do_not_block_fresh_basic_analysis() {
    let (dir, mut core, tracks) = crate::automix::tests::fixture();
    core.settings.update(|s| s.deep_analysis = true).unwrap();
    let cache = dir.path().join("stems");
    std::fs::create_dir(&cache).unwrap();
    let lock = std::fs::File::create(cache.join(".analysis.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    Arc::get_mut(&mut core).unwrap().stems = Some(mixless_stems::Processor::new(
        dir.path().join("missing-models"),
        cache,
        false,
    ));
    let workers = core.stems.as_ref().unwrap().parallelism();
    let jobs = workers.min(tracks.len());
    for id in tracks.iter().take(jobs) {
        schedule(&core, *id);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let running = core
            .analysis
            .stem_statuses()
            .values()
            .filter(|status| matches!(status, StemStatus::Running(_)))
            .count();
        if running == jobs {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "independent stem workers did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let id = tracks[0];
    core.library.reset_analysis(id, false).unwrap();
    core.analysis
        .prepared
        .lock()
        .unwrap()
        .retain(|p| p.track.id != id);
    core.analysis.set(id, Status::Queued);
    let worker = core.clone();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(prepare(&worker, id));
    });
    let result = rx.recv_timeout(std::time::Duration::from_secs(5));
    // Release the fixture lock even if the regression times out.
    drop(lock);
    let prepared = result
        .expect("basic analysis waited for stem workers")
        .unwrap();
    assert!(prepared.track.analyzed);
    assert!(matches!(
        core.analysis.status(&prepared.track),
        Status::Ready(_)
    ));
    core.shutting_down.store(true, Ordering::Release);
}

#[test]
fn a_checkpoint_change_retries_the_recording_but_a_layout_change_pauses_the_queue() {
    use mixless_stems::StemModel::*;
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    core.force_six_for_test();
    let mut tried = vec![];
    let selected = with_checkpoint(&core, |model| {
        tried.push(model);
        if model == DeFormerM {
            assert!(core.lower_stem_model(model, DeFormerS));
        }
        model
    });
    assert_eq!(tried, [DeFormerM, DeFormerS]);
    assert_eq!(selected, DeFormerS);
    let jobs = &core.analysis.deep_jobs;
    let id = tracks[0];
    assert!(jobs.enqueue(id, false, || {}));
    assert!(!core.lower_stem_model(selected, Four));
    assert!(jobs.take_next(&core).is_none());
    assert_eq!(jobs.queued(), [id]);
}

#[test]
fn cancelling_a_pending_switch_rearms_the_unstarted_queue() {
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    let jobs = &core.analysis.deep_jobs;
    let (tx, rx) = channel();
    jobs.sender.set(tx).unwrap();
    core.force_six_for_test();
    core.request_stem_mode(false);
    for &id in &tracks[..2] {
        assert!(jobs.enqueue(id, false, || {}));
        assert!(jobs.take_next(&core).is_none());
    }
    core.request_stem_model(mixless_stems::StemModel::DeFormerM);
    for &id in &tracks[..2] {
        rx.try_recv().expect("lost wakeup");
        assert_eq!(jobs.take_next(&core).unwrap().id, id);
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
#[test]
fn cancelling_a_capacity_fallback_retries_the_interrupted_song() {
    use mixless_stems::StemModel::*;
    let (dir, mut core, tracks) = crate::automix::tests::fixture();
    Arc::get_mut(&mut core).unwrap().stems = Some(mixless_stems::Processor::new(
        dir.path().join("models"),
        dir.path().join("stems"),
        false,
    ));
    core.settings.update(|s| s.deep_analysis = true).unwrap();
    core.analysis.layout.set_for_test(DeFormerS);
    let jobs = &core.analysis.deep_jobs;
    let (tx, rx) = channel();
    jobs.sender.set(tx).unwrap();
    let id = tracks[0];
    schedule(&core, id);
    rx.try_recv().unwrap();
    let claim = jobs.take_next(&core).unwrap();
    core.analysis
        .set_stems(id, StemStatus::Running("Separating".into()));
    assert!(!core.lower_stem_model(DeFormerS, Four));
    finish_job(&core, id, claim.generation, Ok(None));
    drop(claim);
    rx.try_recv().unwrap();
    assert!(jobs.take_next(&core).is_none());
    assert_eq!(jobs.queued(), [id]);
    assert!(!jobs.completed.lock().unwrap().contains_key(&id));
    assert_eq!(core.analysis.stem_statuses()[&id], StemStatus::Queued);

    // The user reselects six before playback stops. There is no family
    // change to invalidate the old generation and reschedule the track.
    core.request_stem_model(DeFormerS);
    rx.try_recv().unwrap();
    let retry = jobs.take_next(&core).unwrap();
    assert_eq!(retry.id, id);
    assert!(jobs.queued().is_empty());
    finish_job(&core, id, retry.generation, Err("Download failed".into()));
    assert!(matches!(
        core.analysis.stem_statuses()[&id],
        StemStatus::Failed(_)
    ));
    assert!(jobs.queued().is_empty());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_six_stem_claim_owns_the_permit_and_queued_only_tracks_survive_a_switch() {
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    let jobs = &core.analysis.deep_jobs;
    core.force_six_for_test();
    for &id in &tracks[..2] {
        assert!(jobs.enqueue(id, false, || {}));
    }
    let claim = jobs.take_next(&core).unwrap();
    assert!(jobs.six.try_lock().is_err());
    assert_eq!(claim.id, tracks[0]);
    core.analysis.forget(claim.id);
    assert_ne!(
        claim.generation,
        core.analysis.epoch(claim.id).load(Ordering::Acquire)
    );
    assert_eq!(jobs.clear_queued(), HashSet::from([tracks[1]]));
    assert_eq!(*jobs.pending.lock().unwrap(), HashSet::from([claim.id]));
    drop(claim);
    assert!(jobs.six.try_lock().is_ok());
}

#[test]
fn obsolete_stem_job_cannot_restore_status_after_reanalysis() {
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    let id = tracks[0];
    let generation = core.analysis.epoch(id).load(Ordering::Acquire);
    core.analysis.forget(id);
    assert!(run(&core, id, generation).is_err());
    assert!(!core.analysis.stem_statuses().contains_key(&id));
}

#[test]
fn unplayable_source_is_rejected_before_model_work_without_switching_the_set() {
    let (dir, mut core, tracks) = crate::automix::tests::fixture();
    let models = dir.path().join("absent");
    let cache = dir.path().join("stems");
    Arc::get_mut(&mut core).unwrap().stems = Some(mixless_stems::Processor::new(
        models.clone(),
        cache.clone(),
        false,
    ));
    let id = tracks[0];
    let mut prepared = prepare(&core, id).unwrap();
    core.force_six_for_test();
    prepared.six = true;
    let source = Arc::make_mut(&mut prepared.analysis);
    source.duration_sec = 240.;
    source.sample_rate = 192_000;
    replace_cached(&core, &prepared);
    core.settings.update(|s| s.deep_analysis = true).unwrap();
    let epoch = core.analysis.epoch(id).load(Ordering::Acquire);
    let result = run(&core, id, epoch);
    assert!(matches!(result, Err(message) if message.contains("playback limit")));
    assert!(core.six_stems() && core.pending_stem_model().is_none());
    assert!(!models.join("six").exists() && !cache.join("six").exists());
}

#[test]
fn absent_models_keep_manual_audio_and_basic_analysis_usable() {
    let (dir, mut core, tracks) = crate::automix::tests::fixture();
    core.settings.update(|s| s.deep_analysis = true).unwrap();
    Arc::get_mut(&mut core).unwrap().stems = Some(mixless_stems::Processor::new(
        dir.path().join("missing-models"),
        dir.path().join("stems"),
        false,
    ));
    let id = tracks[0];
    core.analysis.forget(id);
    let worker_core = core.clone();
    let (tx, rx) = channel();
    let worker = std::thread::spawn(move || {
        let generation = worker_core.analysis.epoch(id).load(Ordering::Acquire);
        job(&worker_core, id, generation);
        let _ = tx.send(());
    });
    let completed = rx.recv_timeout(std::time::Duration::from_secs(10));
    if completed.is_err() {
        // A regression must not leave the whole CI process waiting for
        // host memory that cannot make absent offline weights available.
        core.shutting_down.store(true, Ordering::Release);
    }
    worker.join().unwrap();
    completed.expect("missing offline models waited for inference resources");
    let prepared = prepare(&core, id).unwrap();
    assert!(prepared.analysis.stems.is_none());
    assert!(matches!(
        core.analysis.status(&prepared.track),
        Status::Ready(_)
    ));
    assert!(matches!(
        core.analysis.stem_statuses().get(&id),
        Some(StemStatus::Failed(error))
            if !mixless_stems::inference_supported()
                || error.contains("Missing or damaged model")
    ));
    load_manual(&core, DeckId::A, id, || true).unwrap();
    assert_eq!(core.engine.snapshot().decks[0].track_id, Some(id));
}
#[test]
#[ignore = "Requires pinned local ONNX models and MIXLESS_STEM_TEST_AUDIO; actual native inference"]
fn native_models_reach_default_preparation_sql_cache_and_planner() {
    native_stem_roundtrip(mixless_stems::StemModel::Four);
}

#[test]
#[ignore = "Requires pinned DeFormer-M and Basic Pitch under MIXLESS_MODEL_DIR/six and MIXLESS_STEM_TEST_AUDIO"]
fn native_deformer_m_reaches_six_stem_decks_and_planner() {
    native_stem_roundtrip(mixless_stems::StemModel::DeFormerM);
}

#[test]
#[ignore = "Requires pinned DeFormer-S and Basic Pitch under MIXLESS_MODEL_DIR/six and MIXLESS_STEM_TEST_AUDIO"]
fn native_deformer_s_reaches_six_stem_decks_and_planner() {
    native_stem_roundtrip(mixless_stems::StemModel::DeFormerS);
}

fn native_stem_roundtrip(model: mixless_stems::StemModel) {
    let (dir, mut core, _) = crate::automix::tests::fixture();
    let six = model.six();
    core.settings
        .update(|s| {
            s.deep_analysis = true;
            s.six_stems = six;
        })
        .unwrap();
    let models = std::env::var_os("MIXLESS_MODEL_DIR").expect("MIXLESS_MODEL_DIR");
    let audio = std::env::var_os("MIXLESS_STEM_TEST_AUDIO").expect("MIXLESS_STEM_TEST_AUDIO");
    Arc::get_mut(&mut core).unwrap().stems = Some(mixless_stems::Processor::new(
        models.into(),
        dir.path().join("stems"),
        false,
    ));
    if six {
        core.analysis.layout.set_for_test(model);
        assert!(core.engine.try_select_stem_layout(true));
    }
    let id = core.library.import_file(Path::new(&audio)).unwrap();
    // Render the manual deck while the same track is being separated. This
    // exercises contention with real inference, not a sleeping mock worker.
    load_manual(&core, DeckId::A, id, || true).unwrap();
    core.engine
        .dispatch(mixless_protocol::Command::SetChannelFader {
            deck: DeckId::A,
            value: 1.,
        })
        .unwrap();
    core.engine
        .dispatch(mixless_protocol::Command::SetCrossfader { value: -1. })
        .unwrap();
    core.engine
        .dispatch(mixless_protocol::Command::PlayPause { deck: DeckId::A })
        .unwrap();
    prepare(&core, id).unwrap();
    schedule(&core, id);
    let mut timings = Vec::new();
    let began = std::time::Instant::now();
    while core
        .analysis
        .deep_jobs
        .pending
        .lock()
        .unwrap()
        .contains(&id)
    {
        let start = std::time::Instant::now();
        let output = core.engine.render_offline(128);
        timings.push(start.elapsed().as_secs_f64() * 1000.);
        assert!(output.iter().all(|v| v.is_finite()));
        if six && core.analysis.stem_status(id) == Some(StemStatus::Ready) {
            assert_eq!(
                core.engine.snapshot().deck(DeckId::A).six_stem_model,
                Some(model)
            );
        }
        super::stems::check_native_job(&core, id, model, began, "Initial inference");
        if timings.len() == 100 {
            let fast = std::time::Instant::now();
            assert!(prepare(&core, id).is_ok());
            assert!(
                fast.elapsed().as_millis() < 200,
                "AutoMix preparation waited for the model"
            );
        }
        std::thread::sleep(std::time::Duration::from_micros(2667));
    }
    let prepared = prepare(&core, id).unwrap();
    timings.sort_by(f64::total_cmp);
    let p99 = timings[timings.len() * 99 / 100];
    eprintln!(
        "Native model concurrency: {} blocks, p99 {p99:.3} ms / 2.667 ms",
        timings.len()
    );
    assert!(p99 < 2.667);
    assert_eq!(
        core.analysis.stem_statuses().get(&id),
        Some(&StemStatus::Ready)
    );
    assert!(
        core.engine.stems_ready(DeckId::A),
        "Default model queue must attach playable stems"
    );
    let stems = prepared
        .analysis
        .stems
        .as_ref()
        .expect("native evidence published");
    assert_eq!(core.stem_model(), model);
    assert_eq!(stems.separator_sha256, model.artifact().sha256);
    assert_eq!(
        core.engine.snapshot().decks[0].six_stem_model,
        six.then_some(model)
    );
    assert!(!stems.notes.is_empty());
    assert!(stems.valid(prepared.analysis.duration_sec));
    let saved = core
        .library
        .load_analysis_for(id, mixless_analyze::ANALYSIS_VERSION, six)
        .unwrap()
        .unwrap();
    assert_eq!(saved.stems.as_ref().unwrap().notes.len(), stems.notes.len());
    assert!(
        core.library
            .load_analysis_for(id, mixless_analyze::ANALYSIS_VERSION, !six)
            .unwrap()
            .is_none()
    );
    for cue in core.library.cues_for(id, six).unwrap() {
        assert_eq!(
            core.engine.snapshot().decks[0].cues[cue.index as usize],
            Some(cue.frame)
        );
    }
    core.analysis.forget(id);
    let start = std::time::Instant::now();
    let again = prepare(&core, id).unwrap();
    assert!(again.analysis.stems.is_some());
    assert!(
        start.elapsed().as_secs_f32() < 2.,
        "SQL cache should not repeat inference"
    );
    let plan = mixless_mixplan::Planner::with_options(mixless_mixplan::PlannerOptions {
        six_stems: six,
        stem_playback: true,
        ..Default::default()
    })
    .plan_pair(
        &prepared.analysis,
        &again.analysis,
        &[],
        &[],
        Default::default(),
        Default::default(),
    );
    assert!(
        !plan
            .failure_reason
            .as_deref()
            .is_some_and(|e| e.contains("Invalid")),
        "{:?}",
        plan.failure_reason
    );
    assert!(if six {
        plan.stem_mix.is_none()
    } else {
        plan.six_stem_mix.is_none()
    });
    if six {
        super::stems::verify_native_cache_repair(&core, &again);
    }
    super::stems::verify_native_stem_playback_under_inference(&core, id);
}

#[test]
fn manual_load_is_audible_without_stem_analysis() {
    use mixless_protocol::Command;
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    let id = tracks[0];
    load_manual(&core, DeckId::A, id, || true).unwrap();
    core.engine
        .dispatch(Command::SetChannelFader {
            deck: DeckId::A,
            value: 1.,
        })
        .unwrap();
    core.engine
        .dispatch(Command::SetCrossfader { value: -1. })
        .unwrap();
    core.engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    let mut peak = 0f32;
    for _ in 0..375 {
        let output = core.engine.render_offline(128);
        for sample in &output {
            peak = peak.max(sample.abs());
        }
    }
    let snap = core.engine.snapshot();
    eprintln!(
        "no-stems sanity: peak={peak:.5} playing={} frame={} stems_ready={}",
        snap.decks[0].playing, snap.decks[0].frame, snap.decks[0].stems_ready
    );
    assert!(peak > 0.01, "peak {peak}");
}

#[test]
fn promote_moves_queued_tracks_to_the_front() {
    let jobs = Jobs::default();
    for i in [1, 2, 3] {
        assert!(jobs.enqueue(TrackId(i), false, || {}));
    }
    assert_eq!(jobs.queued(), [TrackId(1), TrackId(2), TrackId(3)]);
    assert!(jobs.enqueue(TrackId(3), true, || {}));
    assert_eq!(jobs.queued(), [TrackId(3), TrackId(1), TrackId(2)]);
    // A duplicate schedule does not reorder or duplicate the entry.
    assert!(jobs.enqueue(TrackId(1), false, || {}));
    assert_eq!(jobs.queued(), [TrackId(3), TrackId(1), TrackId(2)]);
    // The job the worker popped is still pending but no longer queued;
    // promoting it must not requeue it.
    let running = jobs.queue.lock().unwrap().pop_front().unwrap();
    assert_eq!(running, TrackId(3));
    assert!(!jobs.enqueue(TrackId(3), true, || {}));
    assert_eq!(jobs.queued(), [TrackId(1), TrackId(2)]);
}
