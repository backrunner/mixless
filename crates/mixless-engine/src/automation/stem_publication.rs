//! A published plan must match the sources currently attached to the decks.
use super::{
    tests::{attach_silent_stems, setup},
    *,
};

fn marked_stems(engine: &Engine, deck: DeckId, model: mixless_protocol::StemModel) {
    let id = engine.snapshot().deck(deck).track_id.unwrap();
    let source = engine.stem_source(deck, id).unwrap();
    let lane = || vec![0.; source.samples.len()];
    let audio = crate::StemBuffer::six(source.sample_rate, lane(), lane(), lane(), lane(), lane())
        .unwrap()
        .with_origin(model);
    assert!(engine
        .attach_stems(deck, id, &source, Arc::new(audio))
        .unwrap());
}

fn six_plan(mut plan: MixPlan) -> MixPlan {
    plan.six_stem_mix = Some(Box::new(mixless_protocol::SixStemMix {
        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
        incoming: std::array::from_fn(|_| Polyline::constant(1.)),
    }));
    plan.requires_stems = true;
    plan
}

#[test]
fn published_stem_identity_survives_both_busy_audio_locks() {
    use mixless_protocol::StemModel::{DeFormerM, DeFormerS};
    let (engine, _) = setup(DeckId::A);
    for (deck, model) in [(DeckId::A, DeFormerS), (DeckId::B, DeFormerM)] {
        marked_stems(&engine, deck, model);
        let slot = &engine.shared.decks[deck.index()];
        for audio in [true, false] {
            let _buffer = audio.then(|| slot.buffer.lock().unwrap());
            let _stems = (!audio).then(|| slot.stems.lock().unwrap());
            assert_eq!(slot.stem_lanes(), 6);
            assert!(engine.six_stems_ready(deck));
            let snap = engine.snapshot();
            assert_eq!(snap.deck(deck).six_stem_model, Some(model));
            assert!(snap.deck(deck).six_stems_ready);
        }
    }
    engine.eject(DeckId::B);
    let snap = engine.snapshot();
    assert_eq!(snap.deck(DeckId::B).six_stem_model, None);
    assert!(!snap.deck(DeckId::B).stems_ready);
}

#[test]
fn checkpoint_repair_can_only_replace_an_idle_deck_and_invalidates_staged_audio() {
    use mixless_protocol::StemModel::{DeFormerM, DeFormerS};
    let (engine, plan) = setup(DeckId::A);
    let deck = DeckId::B;
    let id = TrackId(2);
    let source = engine.stem_source(deck, id).unwrap();
    let lane = || vec![0.; source.samples.len()];
    let small = Arc::new(
        crate::StemBuffer::six(source.sample_rate, lane(), lane(), lane(), lane(), lane())
            .unwrap()
            .with_origin(DeFormerS),
    );
    for side in [DeckId::A, deck] {
        marked_stems(&engine, side, DeFormerM);
    }
    let replace = || {
        engine
            .attach_stems(deck, id, &source, small.clone())
            .unwrap()
    };
    let model = || engine.snapshot().deck(deck).six_stem_model.unwrap();
    engine.dispatch(Command::PlayPause { deck }).unwrap();
    assert!(!replace());
    assert_eq!(model(), DeFormerM);
    engine.dispatch(Command::PlayPause { deck }).unwrap();
    let plan = six_plan(plan);
    engine.load_plan_on(plan.clone(), DeckId::A).unwrap();
    assert!(!replace());
    assert_eq!(model(), DeFormerM);
    assert!(engine.snapshot().automix_on);
    engine.dispatch(Command::StopAutomix).unwrap();
    let staged = engine.prepare_plan_on(plan, DeckId::A).unwrap();
    assert!(replace());
    assert_eq!(model(), DeFormerS);
    assert!(engine.commit_plan(staged).is_err());
    assert!(Arc::ptr_eq(&source, &engine.stem_source(deck, id).unwrap()));
}

#[test]
fn published_stem_plan_cannot_cross_a_new_attachment_for_the_same_track() {
    use mixless_protocol::StemModel::{DeFormerM, DeFormerS};
    let (engine, plan) = setup(DeckId::B);
    marked_stems(&engine, DeckId::B, DeFormerM);
    marked_stems(&engine, DeckId::A, DeFormerS);
    let plan = six_plan(plan);
    let prepared = engine.prepare_plan_on(plan.clone(), DeckId::B).unwrap();
    engine.clear_stems(DeckId::A);
    assert!(engine.commit_plan(prepared.clone()).is_err());
    assert!(!engine.snapshot().automix_on);
    for model in [DeFormerM, DeFormerS] {
        engine.clear_stems(DeckId::A);
        marked_stems(&engine, DeckId::A, model);
        assert!(engine.commit_plan(prepared.clone()).is_err());
        assert!(!engine.snapshot().automix_on);
    }
    engine.load_plan_on(plan, DeckId::B).unwrap();
    assert!(engine.snapshot().automix_on);
}

#[test]
fn independent_sfx_requires_the_matching_deck_and_legacy_group_controls_all_children() {
    use mixless_protocol::{SixStemMix, StemKind};
    let (engine, mut plan) = setup(DeckId::A);
    attach_silent_stems(&engine, DeckId::A, true);
    attach_silent_stems(&engine, DeckId::B, false);
    let mut mix = SixStemMix {
        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
        incoming: std::array::from_fn(|_| Polyline::constant(1.)),
    };
    mix.incoming[5] = Polyline::constant(0.18);
    plan.six_stem_mix = Some(Box::new(mix));
    plan.requires_stems = true;
    assert!(engine.prepare_plan_on(plan.clone(), DeckId::A).is_err());
    attach_silent_stems(&engine, DeckId::B, true);
    engine.load_plan(plan).unwrap();
    engine.render_offline(30000);
    assert_eq!(engine.snapshot().decks[1].stem_levels()[5], 0.18);
    engine
        .dispatch(Command::SetStemBacking {
            deck: DeckId::B,
            value: 0.37,
        })
        .unwrap();
    engine.render_offline(3000);
    assert_eq!(
        engine.snapshot().decks[1].stem_levels(),
        [1., 1., 0.37, 1., 0.37, 0.37]
    );
    engine
        .dispatch(Command::SetStemGain {
            deck: DeckId::B,
            stem: StemKind::Instruments,
            value: 0.63,
        })
        .unwrap();
    assert_eq!(
        engine.snapshot().decks[1].stem_levels(),
        [1., 1., 0.63, 1., 0.37, 0.37]
    );
}

#[test]
fn published_stem_replacement_checks_the_dry_audio_as_well_as_the_stem_buffer() {
    use mixless_protocol::StemModel::{DeFormerM, DeFormerS};
    let (engine, plan) = setup(DeckId::A);
    marked_stems(&engine, DeckId::A, DeFormerM);
    marked_stems(&engine, DeckId::B, DeFormerS);
    let incoming = &engine.shared.decks[1];
    let audio = incoming.buffer.lock().unwrap().clone().unwrap();
    let stems = incoming
        .stems
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .audio
        .clone();
    let prepared = engine
        .prepare_replacement(
            six_plan(plan),
            DeckId::A,
            audio.clone(),
            Some(stems.clone()),
            &Default::default(),
        )
        .unwrap();
    let other = Arc::new(crate::AudioBuffer {
        frames: audio.frames,
        sample_rate: audio.sample_rate,
        samples: vec![0.; audio.samples.len()],
        loudness: Default::default(),
    });
    for buf in [other, audio.clone()] {
        let wave = Arc::new(crate::compute_preview_waveform(&buf, 32));
        assert!(engine
            .load_buffer_if(
                DeckId::B,
                TrackId(2),
                buf.clone(),
                wave,
                String::new(),
                String::new(),
                || true
            )
            .unwrap());
        assert!(!engine.stems_ready(DeckId::B));
        assert!(engine
            .attach_stems(DeckId::B, TrackId(2), &buf, stems.clone())
            .unwrap());
        let exact = Arc::ptr_eq(&buf, &audio);
        assert_eq!(engine.commit_plan(prepared.clone()).is_ok(), exact);
        assert_eq!(engine.snapshot().automix_on, exact);
    }
}

#[test]
fn published_stem_mix_cannot_change_from_four_to_six_between_prepare_and_commit() {
    let (engine, mut plan) = setup(DeckId::A);
    for deck in [DeckId::A, DeckId::B] {
        attach_silent_stems(&engine, deck, false);
    }
    plan.stem_mix = Some(mixless_protocol::StemMix {
        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
        incoming: std::array::from_fn(|_| Polyline::constant(1.)),
    });
    plan.requires_stems = true;
    let prepared = engine.prepare_plan_on(plan, DeckId::A).unwrap();
    {
        let _held = engine.shared.decks[1].stems.lock().unwrap();
        assert!(engine.four_stems_ready(DeckId::B));
        assert!(!engine.six_stems_ready(DeckId::B));
    }
    // The deck has stopped and switched mixers, but the new PCM is still
    // loading. Neither this gap nor its completion may accept the old plan.
    engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    assert!(engine.try_select_stem_layout(true));
    assert!(engine.commit_plan(prepared.clone()).is_err());
    attach_silent_stems(&engine, DeckId::B, true);
    assert!(engine.commit_plan(prepared).is_err());
    assert!(!engine.snapshot().automix_on);
}
