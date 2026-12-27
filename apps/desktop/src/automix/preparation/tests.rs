use super::*;

#[gpui::test]
fn best_order_invalidates_paused_library_and_keeps_markers_on_their_tracks(
    cx: &mut gpui::TestAppContext,
) {
    use crate::state::UiState;
    use gpui::{AppContext, IntoElement, Render, px};

    struct Library(gpui::Entity<UiState>);
    impl Render for Library {
        fn render(
            &mut self,
            window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            self.0
                .update(cx, |s, cx| s.render_library(window, cx, 160., false))
        }
    }

    let (_dir, core, tracks) = super::super::tests::fixture();
    let (sender, _requests) = std::sync::mpsc::channel();
    core.mix_preparation.sender.set(sender).unwrap();
    let state = cx.new(|cx| {
        let mut s = UiState::new(core.clone(), cx);
        s.tracks = Arc::new(
            tracks
                .iter()
                .map(|id| core.library.get_track(*id).unwrap())
                .collect(),
        );
        s.automix_active = true;
        for (i, id) in [tracks[1], tracks[2]].into_iter().enumerate() {
            s.snapshot.decks[i].track_id = Some(id);
            s.snapshot.decks[i].frames = 48_000 * 8;
            s.presentation_frames[i] = 48_000. * (i + 1) as f64;
        }
        s
    });
    let (library, cx) = cx.add_window_view(|_, _| Library(state.clone()));
    cx.simulate_resize(gpui::size(px(1440.), px(500.)));
    cx.run_until_parked();
    let before = state.read_with(cx, |s, _| s.library_render_key(1440., 2.));
    state.read_with(cx, |s, _| {
        assert_ne!(before, s.library_render_key(1920., 2.));
        assert_ne!(before, s.library_render_key(1440., 1.));
    });
    let reordered = vec![tracks[2], tracks[1], tracks[0]];
    core.mix_preparation.best.store(true, Ordering::Release);
    *core.mix_preparation.arranged.lock().unwrap() = Some(order_cache::Arranged {
        input: tracks.clone(),
        order: reordered.clone(),
        stamp: Some(order_cache::Stamp::current(&core)),
    });
    set_order_mode(&core, OrderMode::Best, tracks.clone());
    state.read_with(cx, |s, _| {
        assert_eq!(
            s.shown_tracks().iter().map(|t| t.id).collect::<Vec<_>>(),
            tracks
        )
    });
    core.mix_preparation.publish_queue_on(
        core.mix_preparation.queue_intent(),
        entries(&reordered),
        mixless_protocol::DeckId::B,
    );
    state.update(cx, |s, _| {
        s.automix_queue = core.mix_preparation.queue_view()
    });
    state.read_with(cx, |s, _| {
        assert_eq!(
            s.shown_tracks().iter().map(|t| t.id).collect::<Vec<_>>(),
            reordered
        );
        assert_ne!(
            before,
            s.library_render_key(1440., 2.),
            "same paused positions still need a new table"
        );
        assert_eq!(
            s.library_render_key(1440., 2.),
            s.library_render_key(1440., 2.)
        );
    });
    library.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    for (name, id) in [
        ("library-playhead-a", tracks[1]),
        ("library-playhead-b", tracks[2]),
    ] {
        let marker = cx.debug_bounds(name).expect("loaded deck marker");
        let row = cx
            .debug_bounds(Box::leak(format!("track-row-{}", id.0).into_boxed_str()))
            .expect("track row");
        assert!(
            row.contains(&marker.center()),
            "{name} must stay on track {}",
            id.0
        );
    }
    let best_key = state.read_with(cx, |s, _| s.library_render_key(1440., 2.));
    set_order_mode(&core, OrderMode::Order, tracks.clone());
    state.read_with(cx, |s, _| {
        assert_eq!(
            s.shown_tracks().iter().map(|t| t.id).collect::<Vec<_>>(),
            reordered
        )
    });
    core.mix_preparation
        .publish_queue(core.mix_preparation.queue_intent(), entries(&tracks));
    state.update(cx, |s, _| {
        s.automix_queue = core.mix_preparation.queue_view()
    });
    state.read_with(cx, |s, _| {
        assert_ne!(best_key, s.library_render_key(1440., 2.));
        assert_eq!(
            s.shown_tracks().iter().map(|t| t.id).collect::<Vec<_>>(),
            tracks
        );
    });
}

#[test]
fn sequence_carries_entries_and_offsets_and_reuses_the_published_decisions() {
    let (_dir, core, tracks) = super::super::tests::fixture();
    *core.mix_preparation.playlist.lock().unwrap() = tracks.clone();
    let pairs = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(pairs[..tracks.len() - 1].iter().all(Option::is_some));
    assert!(
        pairs.last().unwrap().is_none(),
        "a new lap is a separate occurrence"
    );
    for w in pairs[..tracks.len() - 1].windows(2) {
        let a = &w[0].as_ref().unwrap().plan;
        let b = &w[1].as_ref().unwrap().plan;
        assert!(b.t_in_a >= a.t_end_b + STAGING_SECONDS * a.incoming_offset_end.rate);
        assert_eq!(b.outgoing_offset, a.incoming_offset_end);
    }
    core.mix_preparation.sequence.lock().unwrap().pairs = pairs.clone();
    let again = plan_sequence(&core, &tracks, &|| true).unwrap();
    core.analysis
        .content_revision
        .fetch_add(1, Ordering::Release);
    let unchanged = plan_sequence(&core, &tracks, &|| true).unwrap();
    for (a, b) in pairs.iter().zip(&unchanged) {
        if let (Some(a), Some(b)) = (a, b) {
            assert!(Arc::ptr_eq(&a.plan, &b.plan));
        }
    }
    for (a, b) in pairs.iter().zip(&again) {
        if let (Some(a), Some(b)) = (a, b) {
            assert!(Arc::ptr_eq(&a.plan, &b.plan));
        }
    }
    assert!(core.mix_preparation.recent_strategies().is_empty());
    let anchor = pairs[0].as_ref().unwrap().plan.clone();
    let (tx, _rx) = std::sync::mpsc::channel();
    core.mix_preparation.sender.set(tx).unwrap();
    committed(&core, anchor.clone());
    assert_eq!(
        core.mix_preparation.recent_strategies(),
        vec![anchor.summary.as_ref().unwrap().strategy]
    );
    let anchored = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(Arc::ptr_eq(&anchored[0].as_ref().unwrap().plan, &anchor));
    assert!(Arc::ptr_eq(
        &anchored[1].as_ref().unwrap().plan,
        &pairs[1].as_ref().unwrap().plan
    ));
    assert!(plan_sequence(&core, &tracks, &|| false).is_none());
}

#[test]
fn repeated_recordings_forecast_from_the_committed_occurrence_until_the_actual_wrap() {
    let (_dir, core, ids) = super::super::tests::fixture();
    let (tx, _rx) = std::sync::mpsc::channel();
    core.mix_preparation.sender.set(tx).unwrap();
    let tracks = vec![ids[0], ids[1], ids[0], ids[2]];
    set_order_mode(&core, OrderMode::Order, tracks.clone());
    let initial = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(initial[..3].iter().all(Option::is_some));
    let anchor = initial[1].as_ref().unwrap().plan.clone();
    committed(&core, anchor.clone());
    assert!(
        plan_sequence(&core, &tracks, &|| true).is_none(),
        "do not guess the duplicate before acknowledgement"
    );
    let mut actual = entries(&tracks);
    actual.rotate_left(1); // B -> the second A, then C -> the first A.
    core.mix_preparation
        .publish_queue(core.mix_preparation.queue_intent(), actual);
    let forecast = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(Arc::ptr_eq(&forecast[1].as_ref().unwrap().plan, &anchor));
    assert!(
        forecast[0].is_none(),
        "the previous occurrence stays attached to the previous lap"
    );
    assert!(forecast[2].is_some() && forecast[3].is_some());
    assert_eq!(
        forecast[2].as_ref().unwrap().plan.outgoing_offset,
        anchor.incoming_offset_end
    );
    assert!(
        forecast[2].as_ref().unwrap().plan.t_in_a
            >= anchor.t_end_b + STAGING_SECONDS * anchor.incoming_offset_end.rate
    );
}

#[test]
fn changed_entrance_invalidates_the_suffix_and_wrap_is_a_new_pass() {
    let (_dir, core, tracks) = super::super::tests::fixture();
    *core.mix_preparation.playlist.lock().unwrap() = tracks.clone();
    let pairs = plan_sequence(&core, &tracks, &|| true).unwrap();
    let mut anchor = (*pairs[0].as_ref().unwrap().plan).clone();
    anchor.t_in_b = 5.;
    anchor.t_end_b = 5.5;
    {
        let mut sequence = core.mix_preparation.sequence.lock().unwrap();
        sequence.pairs = pairs.clone();
        sequence.anchor = Some(Arc::new(anchor));
    }
    let changed = plan_sequence(&core, &tracks, &|| true).unwrap();
    let next = &changed[1].as_ref().unwrap().plan;
    assert!(next.t_in_a >= 6.5);
    assert!(!Arc::ptr_eq(next, &pairs[1].as_ref().unwrap().plan));
    let mut wrap = (**next).clone();
    wrap.summary.as_mut().unwrap().pair = (tracks[2], tracks[0]);
    core.mix_preparation.sequence.lock().unwrap().anchor = Some(Arc::new(wrap));
    let wrapped = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(wrapped[2].is_some() && wrapped[0].is_some());
    assert!(
        wrapped[1].is_none(),
        "do not overlay next lap's entry on the current outgoing track"
    );
}

#[test]
fn forecast_does_not_ignore_a_manual_out_consumed_by_the_entry() {
    let (_dir, core, tracks) = super::super::tests::fixture();
    *core.mix_preparation.playlist.lock().unwrap() = tracks.clone();
    let pairs = plan_sequence(&core, &tracks, &|| true).unwrap();
    let mut anchor = (*pairs[0].as_ref().unwrap().plan).clone();
    anchor.t_in_b = 1.;
    anchor.t_end_b = 5.;
    core.mix_preparation.sequence.lock().unwrap().anchor = Some(Arc::new(anchor));
    core.library
        .set_cue(
            tracks[1],
            7,
            4 * 48000,
            mixless_protocol::CueKind::Out,
            true,
        )
        .unwrap();
    let forecast = plan_sequence(&core, &tracks, &|| true).unwrap();
    assert!(forecast[0].is_some() && forecast[1].is_none());
}

#[test]
fn reordered_queue_continues_from_the_armed_incoming_track() {
    let (_dir, core, tracks) = super::super::tests::fixture();
    *core.mix_preparation.playlist.lock().unwrap() = tracks.clone();
    let pairs = plan_sequence(&core, &tracks, &|| true).unwrap();
    let anchor = pairs[0].as_ref().unwrap().plan.clone();
    core.mix_preparation.sequence.lock().unwrap().anchor = Some(anchor.clone());
    // The already armed 1 -> 2 remains audible while the order becomes 3,1,2.
    let reordered = vec![tracks[2], tracks[0], tracks[1]];
    *core.mix_preparation.playlist.lock().unwrap() = reordered.clone();
    let updated = plan_sequence(&core, &reordered, &|| true).unwrap();
    assert!(Arc::ptr_eq(&updated[1].as_ref().unwrap().plan, &anchor));
    assert_eq!(
        updated[2]
            .as_ref()
            .unwrap()
            .plan
            .summary
            .as_ref()
            .unwrap()
            .pair,
        (tracks[1], tracks[2])
    );
    assert!(updated[0].is_none());
    // A committed pair outside the new adjacency is still the cursor.
    let reordered = vec![tracks[0], tracks[2], tracks[1]];
    *core.mix_preparation.playlist.lock().unwrap() = reordered.clone();
    let updated = plan_sequence(&core, &reordered, &|| true).unwrap();
    // 2's new successor is the playing 1: no false second occurrence of 1.
    assert!(updated.iter().all(Option::is_none));
}

/// Opt-in audit uses the same desktop preparation and cache reuse as AUTO.
/// MIXLESS_SET_AUDIT_DB must be a SQLite backup, never the live library.
#[test]
#[ignore]
fn audit_real_set_sequence() {
    let output = std::path::PathBuf::from(std::env::var("MIXLESS_SET_AUDIT_OUTPUT").unwrap());
    let playlist = std::env::var("MIXLESS_SET_AUDIT_PLAYLIST")
        .unwrap()
        .parse()
        .unwrap();
    let (_dir, core) = replay::fixture();
    let tracks = core
        .library
        .playlist_tracks(mixless_protocol::PlaylistId(playlist))
        .unwrap();
    assert!(tracks.len() >= 2, "playlist missing or empty");
    let ids: Vec<_> = tracks.iter().map(|t| t.id).collect();
    *core.mix_preparation.playlist.lock().unwrap() = ids.clone();
    let pairs = plan_sequence(&core, &ids, &|| true).unwrap();
    assert!(
        pairs[..ids.len() - 1].iter().all(Option::is_some),
        "incomplete set; missing edges {:?}",
        pairs
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_none())
            .map(|(i, _)| (i, &tracks[i].title))
            .collect::<Vec<_>>()
    );
    let plans: Vec<_> = pairs.iter().flatten().map(|p| &*p.plan).collect();
    for (i, p) in plans.iter().enumerate() {
        if i > 0 {
            assert!(
                p.t_in_a
                    >= plans[i - 1].t_end_b
                        + STAGING_SECONDS * plans[i - 1].incoming_offset_end.rate
            );
            assert_eq!(p.outgoing_offset, plans[i - 1].incoming_offset_end);
        }
        println!(
            "{} -> {}: {:?}, A {:.3}..{:.3}, B {:.3}..{:.3}, offset {:?}",
            tracks[i].title,
            tracks[i + 1].title,
            p.summary.as_ref().unwrap().strategy,
            p.t_in_a,
            p.t_out_a,
            p.t_in_b,
            p.t_end_b,
            p.incoming_offset_end
        );
    }
    core.mix_preparation.sequence.lock().unwrap().pairs = pairs.clone();
    // Background refresh and runtime staging must consume these exact plans.
    for _ in 0..2 {
        let again = plan_sequence(&core, &ids, &|| true).unwrap();
        for (a, b) in pairs.iter().flatten().zip(again.iter().flatten()) {
            assert!(
                Arc::ptr_eq(&a.plan, &b.plan),
                "forecast changed without new input"
            );
        }
    }
    for i in 0..plans.len() {
        let a = crate::analysis::prepare(&core, ids[i]).unwrap();
        let b = crate::analysis::prepare(&core, ids[i + 1]).unwrap();
        let (entry, ready, offset) = if i == 0 {
            let entry = cue_frame(&core, &a).unwrap() as f32 / a.analysis.sample_rate as f32;
            (entry, entry, PerformanceOffset::identity())
        } else {
            (
                mixless_mixplan::established_entry(plans[i - 1], &a.analysis),
                plans[i - 1].t_end_b,
                plans[i - 1].incoming_offset_end,
            )
        };
        let start = std::time::Instant::now();
        let stems = stem_playback_ready(&core, &a) && stem_playback_ready(&core, &b);
        let lookup = std::time::Instant::now();
        let staged = super::super::pair::scheduled_pair(
            &core,
            &a,
            &b,
            ready + 0.75 * offset.rate,
            entry,
            offset,
            PerformanceOffset::identity(),
            Some(ids[(i + 2) % ids.len()]),
            stems,
        )
        .unwrap();
        assert!(
            Arc::ptr_eq(&staged.plan, &pairs[i].as_ref().unwrap().plan),
            "runtime replaced forecast for pair {i}"
        );
        println!(
            "Reused pair {i} in {:.3} ms (plan lookup {:.3} ms)",
            start.elapsed().as_secs_f64() * 1000.,
            lookup.elapsed().as_secs_f64() * 1000.
        );
        advance_history(
            &mut core.mix_preparation.recent_strategies.lock().unwrap(),
            &staged.plan,
        );
    }
    println!(
        "All {} runtime stages reused the published set plans",
        plans.len()
    );
    let analyses: Vec<_> = ids
        .iter()
        .map(|id| crate::analysis::prepare(&core, *id).unwrap())
        .collect();
    let moves: Vec<_> = analyses
        .iter()
        .zip(&plans)
        .enumerate()
        .map(|(i, (track, p))| {
            let from = if i == 0 { 0. } else { plans[i - 1].t_end_b };
            let stems = if track.six {
                stem_playback_ready(&core, track)
            } else {
                // Preserve the original four-stem audit fixture.
                core.stems.is_some()
            };
            let moves = mixless_mixplan::performance_moves(
                &track.analysis,
                from,
                p.t_in_a,
                stems,
                mixless_protocol::LiveMoves::Subtle,
            );
            let points = moves
                .iter()
                .map(|m| serde_json::json!({
                    "label": m.label, "start": m.start_sec, "end": m.end_sec, "nodes": m.curve.nodes
                }))
                .collect::<Vec<_>>();
            serde_json::json!({"track": tracks[i].title, "moves": points})
        })
        .collect();
    std::fs::create_dir_all(&output).unwrap();
    for (name, value) in [
        ("plans.json", serde_json::to_value(&plans).unwrap()),
        (
            "analyses.json",
            serde_json::to_value(
                analyses
                    .iter()
                    .map(|a| a.analysis.as_ref())
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        ),
        (
            "paths.json",
            serde_json::to_value(tracks.iter().map(|t| &t.path).collect::<Vec<_>>()).unwrap(),
        ),
        ("moves.json", serde_json::to_value(moves).unwrap()),
    ] {
        std::fs::write(
            output.join(name),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }
    if replay::verify_audio() {
        let renders: Vec<_> = plans
            .iter()
            .enumerate()
            .map(|(i, plan)| {
                let result = replay::transition(&core, plan);
                println!("Rendered transition {} of {}", i + 1, plans.len());
                result
            })
            .collect();
        std::fs::write(
            output.join("renders.json"),
            serde_json::to_vec_pretty(&renders).unwrap(),
        )
        .unwrap();
    }
}
