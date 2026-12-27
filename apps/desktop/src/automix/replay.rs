//! Shared fixtures and sample checks for opt-in desktop library replays.
//! Use an isolated SQLite backup and copies of the audio and stem cache.
use crate::{analysis, state::AppCore};
use mixless_engine::{Engine, EngineConfig};
use mixless_protocol::{Command, DeckId, MixPlan};
use std::sync::Arc;

pub(super) const RATE: u32 = 48_000;

pub(super) fn fixture() -> (tempfile::TempDir, Arc<AppCore>) {
    let db = std::env::var("MIXLESS_SET_AUDIT_DB").expect("SQLite backup path");
    let (dir, mut core, _) = super::tests::fixture();
    let mutable = Arc::get_mut(&mut core).unwrap();
    mutable.library = mixless_library::Library::open(
        &std::fs::canonicalize(&db).expect("existing SQLite backup"),
    )
    .unwrap();
    if let Ok(cache) = std::env::var("MIXLESS_SET_AUDIT_STEMS") {
        mutable.stems = Some(mixless_stems::Processor::new(
            dir.path().join("models"),
            cache.into(),
            false,
        ));
    }
    // Opt in on a clean copy to exercise the desktop classifier. By default
    // the fixture avoids hardware-dependent changes to the control.
    if std::env::var_os("MIXLESS_SET_AUDIT_NATIVE_VOCALS").is_some() {
        mutable.analyzer = mixless_analyze::Analyzer::new();
    }
    if let Some(prefer) = std::env::var_os("MIXLESS_SET_AUDIT_SIX") {
        assert!(prefer == "m" || prefer == "s", "Expected m or s");
        core.force_six_for_test();
        if prefer == "s" {
            use mixless_stems::StemModel::{DeFormerM, DeFormerS};
            assert!(core.lower_stem_model(DeFormerM, DeFormerS));
        }
        assert!(core.engine.try_select_stem_layout(true));
    }
    (dir, core)
}

pub(super) fn verify_audio() -> bool {
    std::env::var("MIXLESS_SET_AUDIT_RENDER").as_deref() == Ok("1")
}

/// Render a single playlist transition with a fresh engine.
pub(super) fn transition(core: &Arc<AppCore>, plan: &MixPlan) -> serde_json::Value {
    let (a, b) = plan.summary.as_ref().unwrap().pair;
    let engine = Engine::new(EngineConfig {
        offline: true,
        sample_rate: RATE,
        block_frames: 256,
    })
    .unwrap();
    assert!(engine.try_select_stem_layout(core.six_stems()));
    let mut checkpoints = Vec::new();
    for (deck, id) in [(DeckId::A, a), (DeckId::B, b)] {
        let ready = analysis::ready_load(core, id).unwrap();
        assert!(ready.plan_stems_ready(), "Missing aligned stems for {id:?}");
        let evidence = ready.prepared.analysis.stems.as_ref().unwrap();
        assert!(mixless_stems::is_current(evidence));
        checkpoints.push(evidence.separator_sha256.clone());
        let source = ready.buf;
        assert!(
            engine
                .load_buffer_if(
                    deck,
                    id,
                    source.clone(),
                    ready.prepared.wave,
                    String::new(),
                    String::new(),
                    || true
                )
                .unwrap()
        );
        engine
            .set_beat_grid(deck, id, ready.prepared.analysis.tempo.clone())
            .unwrap();
        assert!(
            engine
                .attach_stems(deck, id, &source, ready.stems.unwrap())
                .unwrap()
        );
        if deck == DeckId::A {
            let offset = plan.outgoing_offset;
            engine
                .dispatch(Command::SetRate {
                    deck,
                    rate: offset.rate,
                })
                .unwrap();
            engine
                .dispatch(Command::SetPitchSemitones {
                    deck,
                    semitones: offset.pitch_semitones,
                })
                .unwrap();
            // One wall-clock second of lead-in at the carried rate.
            let cue = (plan.t_in_a - offset.rate).max(0.) * source.sample_rate as f32;
            engine
                .cue_loaded_track(deck, id, cue.round() as u64)
                .unwrap();
        }
    }
    engine
        .dispatch(Command::SetCrossfader { value: -1. })
        .unwrap();
    engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    engine.load_plan_on(plan.clone(), DeckId::A).unwrap();
    let frames = ((plan.duration_sec() + 4.) * RATE as f32).ceil() as usize;
    let pcm = engine.render_offline(frames);
    assert_eq!(engine.snapshot().automix_progress, 1.);
    assert_eq!(pcm.len(), frames * 2);
    digest(&pcm, &checkpoints)
}

pub(super) fn digest(pcm: &[f32], checkpoints: &[String]) -> serde_json::Value {
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(pcm.len() % 2, 0);
    assert!(pcm.iter().any(|&x| x != 0.));
    let mut digest = blake3::Hasher::new();
    for sample in pcm {
        assert!(sample.is_finite() && sample.abs() <= 1.01);
        digest.update(&sample.to_le_bytes());
    }
    serde_json::json!({
        "checkpoints": checkpoints,
        "frames": pcm.len() / 2,
        "sample_rate": RATE,
        "stereo_f32_le_blake3": digest.finalize().to_hex().as_str()
    })
}
