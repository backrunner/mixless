//! Opt-in real-library replay, including the preceding handoff's carried state.
use super::*;
use crate::analysis::PreparedTrack;
use mixless_protocol::{EngineSnapshot, MixPlan};

fn render_frames(plan: &MixPlan, now: f32) -> usize {
    // The plan clock already contains the overlap and any recovery tail.
    // Count only the lead to the entrance, then two seconds after the plan.
    let lead = (plan.t_in_a - now).max(0.) / plan.outgoing_offset.rate;
    ((lead + plan.duration_sec() + 2.) * replay::RATE as f32).ceil() as usize
}

#[test]
fn replay_counts_the_overlap_once_at_the_carried_rate() {
    let mut plan = super::super::tests::compensated_plan(TrackId(1), TrackId(2));
    plan.outgoing_offset.rate = 1.05;
    // Two wall seconds until the entrance, four in the mix and two after.
    assert_eq!(render_frames(&plan, 0.9), 8 * replay::RATE as usize);
    assert_eq!(render_frames(&plan, plan.t_in_a), 6 * replay::RATE as usize);
}

fn capture(
    snapshot: &EngineSnapshot,
    tracks: [(&PreparedTrack, DeckId); 2],
    pcm: &[f32],
) -> serde_json::Value {
    let checkpoints = tracks.map(|(track, deck)| {
        assert!(track.deck_stems_ready(snapshot.deck(deck)));
        let evidence = track.analysis.stems.as_ref().unwrap();
        assert!(mixless_stems::is_current(evidence));
        evidence.separator_sha256.clone()
    });
    replay::digest(pcm, &checkpoints)
}

#[test]
#[ignore = "uses an explicit real-library backup and local audio"]
fn audit_chained_playback() {
    let ids: Vec<TrackId> = std::env::var("MIXLESS_SET_AUDIT_TRACKS")
        .expect("previous,outgoing,incoming,following track IDs")
        .split(',')
        .map(|s| TrackId(s.trim().parse().unwrap()))
        .collect();
    assert_eq!(ids.len(), 4);
    let (_dir, core) = replay::fixture();
    let verify = replay::verify_audio();
    load(&core, DeckId::A, ids[0], || true).unwrap();
    load(&core, DeckId::B, ids[1], || true).unwrap();
    let previous = crate::analysis::prepare(&core, ids[0]).unwrap();
    let outgoing = crate::analysis::prepare(&core, ids[1]).unwrap();
    let decks = core.engine.snapshot();
    let prior = pair::scheduled_pair(
        &core,
        &previous,
        &outgoing,
        1.,
        0.,
        PerformanceOffset::identity(),
        PerformanceOffset::identity(),
        Some(ids[2]),
        previous.deck_stems_ready(decks.deck(DeckId::A))
            && outgoing.deck_stems_ready(decks.deck(DeckId::B)),
    )
    .unwrap()
    .plan;
    core.engine
        .cue_loaded_track(
            DeckId::A,
            ids[0],
            ((prior.t_in_a - 1.).max(0.) * previous.analysis.sample_rate as f32).round() as u64,
        )
        .unwrap();
    command(&core, Command::SetCrossfader { value: -1. }).unwrap();
    command(&core, Command::PlayPause { deck: DeckId::A }).unwrap();
    core.engine
        .load_plan_on((*prior).clone(), DeckId::A)
        .unwrap();
    let first = core
        .engine
        .render_offline(((prior.duration_sec() + 3.) * replay::RATE as f32) as usize);
    let before = core.engine.snapshot();
    assert_eq!(before.automix_progress, 1.);
    assert!(before.decks[1].playing);
    let previous_audio = verify.then(|| {
        capture(
            &before,
            [(&previous, DeckId::A), (&outgoing, DeckId::B)],
            &first,
        )
    });
    drop(first);
    let mut order = order::TrackOrder::new(ids.clone(), Some(ids[1]), 1);
    let (tx, _rx) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    let next = stage(
        &core,
        DeckId::B,
        mixless_mixplan::established_entry(&prior, &outgoing.analysis),
        &mut order,
        ids.len(),
        false,
        || true,
        &tx,
    )
    .unwrap()
    .unwrap();
    let plan = next.transition.unwrap();
    assert_eq!(plan.summary.as_ref().unwrap().pair, (ids[1], ids[2]));
    let now = before.decks[1].frame as f32 / before.decks[1].src_sample_rate as f32;
    let samples = core.engine.render_offline(render_frames(&plan, now));
    assert!(samples.iter().all(|s| s.is_finite() && s.abs() <= 1.));
    let done = core.engine.snapshot();
    assert_eq!(done.automix_progress, 1.);
    assert!(done.decks[0].playing);
    assert_eq!(done.decks[0].track_id, Some(ids[2]));
    if let Some(previous_audio) = previous_audio {
        let current_audio = capture(
            &done,
            [(&next.outgoing, DeckId::B), (&next.incoming, DeckId::A)],
            &samples,
        );
        let state = |d: &mixless_protocol::DeckSnapshot| {
            serde_json::json!({
                "frame": d.frame, "sample_rate": d.src_sample_rate,
                "rate": d.rate, "pitch_semitones": d.pitch_semitones
            })
        };
        let report = serde_json::json!({
            "renders": [previous_audio, current_audio],
            "carried": state(before.deck(DeckId::B)),
            "arrival": state(done.deck(DeckId::A)),
        });
        let output = std::path::PathBuf::from(std::env::var("MIXLESS_SET_AUDIT_OUTPUT").unwrap());
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(
            output.join("chain.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }
    println!(
        "Staged and rendered {:?} in {:?}: A {:.3}..{:.3}, B {:.3}..{:.3}, finite PCM",
        plan.summary,
        started.elapsed(),
        plan.t_in_a,
        plan.t_out_a,
        plan.t_in_b,
        plan.t_end_b
    );
    if let Ok(path) = std::env::var("MIXLESS_SET_AUDIT_PLANS") {
        std::fs::write(path, serde_json::to_vec_pretty(&[prior, plan]).unwrap()).unwrap();
    }
}
