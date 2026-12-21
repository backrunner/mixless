//! Called by load/model workers. No inference or file reads on the UI/audio thread.
use super::*;

pub(super) fn read(
    core: &AppCore,
    processor: &mixless_stems::Processor,
    hash: &str,
    source: &mixless_engine::AudioBuffer,
) -> mixless_stems::Result<Option<Arc<mixless_engine::StemBuffer>>> {
    // A portable cache can come from a larger Mac. Check its exact source
    // frame count even when background analysis is disabled.
    let selected = core.stem_model();
    let result = processor.playback(hash, source.frames, source.sample_rate);
    if let Err(mixless_stems::Error::Capacity(next)) = &result {
        core.lower_stem_model(selected, *next);
    }
    result
}

pub fn attach_stems(core: &Arc<AppCore>, deck: DeckId, id: TrackId, hash: &str) {
    let Some(processor) = core.stem_processor() else {
        return;
    };
    let processor = if processor.model().six() {
        let prepared = core.analysis.loaded.lock().expect("loaded analysis")[deck.index()].clone();
        let Some(reader) = prepared
            .filter(|p| p.track.id == id && p.track.content_hash == hash)
            .and_then(|p| p.stem_reader(core))
        else {
            return;
        };
        reader
    } else {
        processor
    };
    let Some(source) = core.engine.stem_source(deck, id) else {
        return;
    };
    let matches = core
        .analysis
        .playback_revision
        .lock()
        .expect("source revision")[deck.index()]
    .as_ref()
    .is_some_and(|(buffer, revision)| {
        revision == hash
            && buffer
                .upgrade()
                .is_some_and(|buffer| Arc::ptr_eq(&buffer, &source))
    });
    if !matches {
        return;
    }
    if core.engine.stems_ready(deck) {
        if !processor.model().six() {
            return;
        }
        let snap = core.engine.snapshot();
        let loaded = snap.deck(deck);
        if loaded.six_stem_model == Some(processor.model()) {
            return;
        }
        if loaded.playing || snap.automix_on {
            defer_repair(core, deck);
            return;
        }
    }
    let stem_hash = core
        .library
        .get_track(id)
        .and_then(|track| core.library.stem_hash(Path::new(&track.path)));
    let Ok(stem_hash) = stem_hash else {
        return;
    };
    match read(core, &processor, &stem_hash, &source) {
        Ok(Some(stems)) => {
            if let Err(error) = publish(core, deck, id, &source, stems) {
                tracing::warn!(%error,"Cannot attach stem playback");
            }
        }
        Ok(None) | Err(mixless_stems::Error::DamagedAudio) => deep::retry_for_playback(core, id),
        Err(error) => tracing::warn!(%error,"Stem playback unavailable; retaining original audio"),
    }
}

// A repair can change the measured checkpoint while another load is decoding
// the very same dry buffer. The source pointer cannot detect that race.
pub(super) fn publish(
    core: &AppCore,
    deck: DeckId,
    id: TrackId,
    source: &Arc<mixless_engine::AudioBuffer>,
    audio: Arc<mixless_engine::StemBuffer>,
) -> Result<(), mixless_engine::EngineError> {
    if !audio.has_six() {
        return core
            .engine
            .attach_stems(deck, id, source, audio)
            .map(|_| ());
    }
    let _commit = core.automix_commit.lock().expect("deck commit");
    if !core.six_stems()
        || !core.analysis.loaded.lock().expect("loaded analysis")[deck.index()]
            .as_ref()
            .is_some_and(|p| p.six && p.track.id == id && p.same_origin(audio.six_stem_model()))
    {
        return Ok(());
    }
    if !core.engine.attach_stems(deck, id, source, audio)? {
        defer_repair(core, deck);
    }
    Ok(())
}

fn defer_repair(core: &AppCore, deck: DeckId) {
    core.analysis
        .layout
        .repairs
        .fetch_or(1 << deck.index(), Ordering::Release);
}

// Retain only a deck bit while playing. At rest, read the current evidence
// and PCM again, even if the deck was ejected or reloaded in the meantime.
pub(super) fn retry_repairs(core: &Arc<AppCore>) {
    let mask = core.analysis.layout.repairs.swap(0, Ordering::AcqRel);
    for deck in [DeckId::A, DeckId::B] {
        if mask & (1 << deck.index()) != 0 && core.six_stems() {
            let loaded =
                core.analysis.loaded.lock().expect("loaded analysis")[deck.index()].clone();
            if let Some(p) = loaded {
                attach_stems(core, deck, p.track.id, &p.track.content_hash);
            }
        }
    }
}

// A forced-checkpoint test has no UI poll to apply a requested fallback.
// Report the actual switch immediately instead of waiting ten minutes for a
// queue that cannot resume on this checkpoint.
#[cfg(test)]
pub(super) fn check_native_job(
    core: &AppCore,
    id: TrackId,
    expected: mixless_stems::StemModel,
    started: std::time::Instant,
    phase: &str,
) {
    let current = core.stem_model();
    let pending = core.pending_stem_model();
    let elapsed = started.elapsed();
    assert!(
        current == expected && pending.is_none() && elapsed.as_secs() < 600,
        "{phase} on {expected:?} stopped or timed out after {elapsed:?}, active {current:?}, pending {pending:?}, job {:?}",
        core.analysis.stem_status(id)
    );
}

#[cfg(test)]
pub(super) fn verify_native_cache_repair(core: &Arc<AppCore>, prepared: &PreparedTrack) {
    let id = prepared.track.id;
    let hash = core
        .library
        .stem_hash(Path::new(&prepared.track.path))
        .unwrap();
    let processor = prepared.stem_reader(core).unwrap();
    let dir = processor.cache_path(&hash);
    let filename = mixless_stems::Processor::portable_files(&dir)
        .unwrap()
        .into_iter()
        .find(|name| name.starts_with("keys."))
        .unwrap();
    let keys = dir.join(filename);
    let mut damaged = std::fs::read(&keys).unwrap();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 1;
    std::fs::write(&keys, &damaged).unwrap();

    let ready = ready_load(core, id).unwrap();
    assert!(ready.stems.is_none());
    assert!(
        processor
            .cached(&hash, prepared.analysis.duration_sec)
            .unwrap()
            .is_none()
    );
    assert!(publish_load(core, DeckId::B, ready, || true).unwrap());
    let began = std::time::Instant::now();
    while core
        .analysis
        .deep_jobs
        .pending
        .lock()
        .unwrap()
        .contains(&id)
    {
        check_native_job(core, id, processor.model(), began, "Cache repair");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(core.analysis.stem_status(id), Some(StemStatus::Ready));
    assert!(prepared.deck_stems_ready(core.engine.snapshot().deck(DeckId::B)));
    assert!(ready_load(core, id).unwrap().plan_stems_ready());
    assert!(std::fs::read(&keys).unwrap() != damaged);
    // Model a previously loaded deck whose checkpoint no longer matches
    // the repaired cache. Reuse the fixture's PCM with a synthetic old tag.
    use mixless_protocol::{
        Command,
        StemModel::{DeFormerM, DeFormerS},
    };
    let deck = DeckId::B;
    let source = core.engine.stem_source(deck, id).unwrap();
    let previous = if processor.model() == DeFormerM {
        DeFormerS
    } else {
        DeFormerM
    };
    let old = Arc::try_unwrap(ready_load(core, id).unwrap().stems.unwrap())
        .expect("independent cache reader")
        .with_origin(previous);
    assert!(
        core.engine
            .attach_stems(deck, id, &source, Arc::new(old))
            .unwrap()
    );
    core.engine.dispatch(Command::PlayPause { deck }).unwrap();
    attach_stems(core, deck, id, &prepared.track.content_hash);
    assert_eq!(
        core.engine.snapshot().deck(deck).six_stem_model,
        Some(previous)
    );
    assert_ne!(core.analysis.layout.repairs.load(Ordering::Acquire), 0);
    core.engine.dispatch(Command::PlayPause { deck }).unwrap();
    retry_repairs(core);
    assert_eq!(core.analysis.layout.repairs.load(Ordering::Acquire), 0);
    assert!(prepared.deck_stems_ready(core.engine.snapshot().deck(deck)));
    assert!(Arc::ptr_eq(
        &source,
        &core.engine.stem_source(deck, id).unwrap()
    ));
    eprintln!(
        "Repaired and reattached the damaged Keys lane on {:?}",
        processor.model()
    );
}

#[cfg(test)]
pub(super) fn verify_native_stem_playback_under_inference(core: &Arc<AppCore>, id: TrackId) {
    use mixless_protocol::{Command, StemKind};
    load(core, DeckId::B, id, || true).unwrap();
    assert!(core.engine.stems_ready(DeckId::A) && core.engine.stems_ready(DeckId::B));
    core.engine
        .dispatch(Command::SetCrossfader { value: 0. })
        .unwrap();
    for deck in [DeckId::A, DeckId::B] {
        core.engine
            .dispatch(Command::SetStemGain {
                deck,
                stem: StemKind::Vocals,
                value: 0.3,
            })
            .unwrap();
        core.engine
            .dispatch(Command::SetStemGain {
                deck,
                stem: StemKind::Drums,
                value: 0.65,
            })
            .unwrap();
        core.engine
            .dispatch(Command::SetRate { deck, rate: 1.06 })
            .unwrap();
        core.engine
            .dispatch(Command::SetPitchSemitones {
                deck,
                semitones: if deck == DeckId::A { 1. } else { -1. },
            })
            .unwrap();
        core.engine
            .dispatch(Command::SetChannelFader { deck, value: 0.8 })
            .unwrap();
        core.engine
            .dispatch(Command::SetCue {
                deck,
                index: 0,
                frame: 44100,
            })
            .unwrap();
        core.engine
            .dispatch(Command::JumpCue { deck, index: 0 })
            .unwrap();
        core.engine
            .dispatch(Command::SetLoopBeats {
                deck,
                beats: 4.,
                on: true,
            })
            .unwrap();
        if !core.engine.snapshot().deck(deck).playing {
            core.engine.dispatch(Command::PlayPause { deck }).unwrap();
        }
    }
    let source = core.engine.stem_source(DeckId::A, id).unwrap();
    let worker_core = core.clone();
    let worker = std::thread::spawn(move || {
        worker_core.stem_processor().unwrap().analyze(
            "concurrent-native-probe",
            source.frames as f32 / source.sample_rate as f32,
            || Ok(source),
            &mut |_| {},
            &|| true,
        )
    });
    let mut timings = Vec::new();
    let began = std::time::Instant::now();
    let mut peak = 0f32;
    while !worker.is_finished() {
        let at = std::time::Instant::now();
        let audio = core.engine.render_offline(128);
        timings.push(at.elapsed().as_secs_f64() * 1000.);
        for sample in audio {
            assert!(sample.is_finite() && sample.abs() <= 1.);
            peak = peak.max(sample.abs());
        }
        assert!(began.elapsed().as_secs() < 600);
        std::thread::sleep(std::time::Duration::from_micros(2667));
    }
    worker
        .join()
        .unwrap()
        .expect("Fresh inference failed during playback");
    assert!(peak > 0.001);
    timings.sort_by(f64::total_cmp);
    let p99 = timings[timings.len() * 99 / 100];
    eprintln!(
        "Two native stem decks + keylock/pitch during fresh inference: {} blocks, p99 {p99:.3} ms / 2.667 ms",
        timings.len()
    );
    assert!(p99 < 2.667 * 0.5);
}

#[cfg(test)]
#[test]
fn a_late_decode_cannot_undo_a_checkpoint_repair_on_the_same_source() {
    use mixless_protocol::{
        Command, StemAnalysis,
        StemModel::{DeFormerM, DeFormerS},
    };
    let (_dir, core, tracks) = crate::automix::tests::fixture();
    let deck = DeckId::A;
    let id = tracks[0];
    core.force_six_for_test();
    load(&core, deck, id, || true).unwrap();
    let source = core.engine.stem_source(deck, id).unwrap();
    let zero = || vec![0.; source.samples.len()];
    let audio = |model| {
        Arc::new(
            mixless_engine::StemBuffer::six(
                source.sample_rate,
                zero(),
                zero(),
                zero(),
                zero(),
                zero(),
            )
            .unwrap()
            .with_origin(model),
        )
    };
    let old = audio(DeFormerM);
    let fixed = audio(DeFormerS);
    let mut p = prepare(&core, id).unwrap();
    let a = Arc::make_mut(&mut p.analysis);
    a.stems = Some(StemAnalysis {
        version: StemAnalysis::SIX_VERSION,
        separator_sha256: DeFormerS.artifact().sha256.into(),
        notes_sha256: mixless_protocol::STEM_NOTES.sha256.into(),
        duration_sec: a.duration_sec,
        residual_rms: 0.,
        frames: Vec::new(),
        notes: Vec::new(),
    });
    assert!(
        core.engine
            .attach_stems(deck, id, &source, old.clone())
            .unwrap()
    );
    core.engine.dispatch(Command::PlayPause { deck }).unwrap();
    reanalysis::update_loaded(&core, &p, false).unwrap();
    publish(&core, deck, id, &source, fixed.clone()).unwrap();
    assert_eq!(
        core.engine.snapshot().deck(deck).six_stem_model,
        Some(DeFormerM)
    );
    assert!(!p.deck_stems_ready(core.engine.snapshot().deck(deck)));
    assert_eq!(core.analysis.layout.repairs.load(Ordering::Acquire), 1);
    core.engine.dispatch(Command::PlayPause { deck }).unwrap();
    publish(&core, deck, id, &source, fixed).unwrap();
    assert!(p.deck_stems_ready(core.engine.snapshot().deck(deck)));
    publish(&core, deck, id, &source, old).unwrap();
    assert!(p.deck_stems_ready(core.engine.snapshot().deck(deck)));
    assert!(Arc::ptr_eq(
        &source,
        &core.engine.stem_source(deck, id).unwrap()
    ));
}
