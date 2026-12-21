use super::*;
use mixless_protocol::{EqBand, StemKind};

pub(super) fn stem_fixture(sr: u32, isolated: bool, attach: bool) -> Engine {
    fixture(sr, isolated, attach, false)
}
fn fixture(sr: u32, isolated: bool, attach: bool, six: bool) -> Engine {
    let engine = test_engine(48000);
    for deck in [DeckId::A, DeckId::B] {
        let frames = sr as usize * 12;
        let mut vocals = Vec::with_capacity(frames * 2);
        let mut drums = Vec::with_capacity(frames * 2);
        let mut keys = Vec::new();
        let mut sfx = Vec::new();
        let mut bass = Vec::with_capacity(frames * 2);
        let mut mix = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let v = 0.12 * (std::f32::consts::TAU * 440. * t).sin();
            let d = 0.08 * (std::f32::consts::TAU * 80. * t).sin();
            let b = 0.07 * (std::f32::consts::TAU * 55. * t).sin();
            bass.extend([b, b]);
            if six {
                let k = 0.04 * (std::f32::consts::TAU * 660. * t).sin();
                let h = 0.01 * (std::f32::consts::TAU * 7500. * t).sin();
                keys.extend([k, -k]);
                sfx.extend([h, h * 0.5]);
            }
            let instrument = 0.10 * (std::f32::consts::TAU * 880. * t).sin();
            vocals.extend([v, v * 0.8]);
            drums.extend([d, d]);
            mix.extend(if isolated {
                [v, v * 0.8]
            } else {
                [v + d + b + instrument, v * 0.8 + d + b + instrument]
            });
        }
        let source = Arc::new(AudioBuffer {
            samples: mix,
            frames: frames as u64,
            sample_rate: sr,
            loudness: Default::default(),
        });
        let wave = Arc::new(crate::compute_preview_waveform(&source, 32));
        engine
            .load_buffer_if(
                deck,
                TrackId(deck.index() as i64 + 1),
                source.clone(),
                wave,
                "fixture".into(),
                "".into(),
                || true,
            )
            .unwrap();
        if attach {
            engine
                .attach_stems(
                    deck,
                    TrackId(deck.index() as i64 + 1),
                    &source,
                    Arc::new(
                        if six {
                            crate::StemBuffer::six(sr, vocals, drums, bass, keys, sfx)
                        } else {
                            crate::StemBuffer::with_bass(sr, vocals, drums, bass)
                        }
                        .unwrap(),
                    ),
                )
                .unwrap();
        }
    }
    engine
        .dispatch(Command::SetCrossfader { value: -1. })
        .unwrap();
    engine
}

#[test]
fn unity_stems_are_the_original_with_resampling_pitch_and_tempo() {
    for sr in [44100, 48000] {
        let dry = stem_fixture(sr, false, false);
        let stems = stem_fixture(sr, false, true);
        for engine in [&dry, &stems] {
            engine
                .dispatch(Command::SetRate {
                    deck: DeckId::A,
                    rate: 1.12,
                })
                .unwrap();
            engine
                .dispatch(Command::SetPitchSemitones {
                    deck: DeckId::A,
                    semitones: 2.,
                })
                .unwrap();
            engine
                .dispatch(Command::PlayPause { deck: DeckId::A })
                .unwrap();
        }
        for _ in 0..400 {
            let a = dry.render_offline(128);
            let b = stems.render_offline(128);
            assert!(a.iter().zip(&b).all(|(a, b)| (a - b).abs() < 1e-6));
        }
        assert_eq!(
            dry.snapshot().decks[0].frame,
            stems.snapshot().decks[0].frame
        );
    }
}

#[test]
fn isolated_voice_shares_cues_loops_reverse_and_keylock_clock() {
    let reference = stem_fixture(48000, true, false);
    let stems = stem_fixture(48000, false, true);
    for stem in [StemKind::Drums, StemKind::Instruments, StemKind::Bass] {
        stems
            .dispatch(Command::SetStemGain {
                deck: DeckId::A,
                stem,
                value: 0.,
            })
            .unwrap();
    }
    for e in [&reference, &stems] {
        e.dispatch(Command::SetRate {
            deck: DeckId::A,
            rate: 1.08,
        })
        .unwrap();
        e.dispatch(Command::SetPitchSemitones {
            deck: DeckId::A,
            semitones: -2.,
        })
        .unwrap();
        e.dispatch(Command::SetCue {
            deck: DeckId::A,
            index: 0,
            frame: 96000,
        })
        .unwrap();
        e.dispatch(Command::PlayPause { deck: DeckId::A }).unwrap();
        e.render_offline(48000);
    }
    for command in [
        Command::JumpCue {
            deck: DeckId::A,
            index: 0,
        },
        Command::SetLoopBeats {
            deck: DeckId::A,
            beats: 2.,
            on: true,
        },
        Command::SetReverse {
            deck: DeckId::A,
            on: true,
        },
    ] {
        for e in [&reference, &stems] {
            e.dispatch(command.clone()).unwrap();
        }
        // Ignore transition history, then compare the actual stem against the
        // same source rendered through the original engine path.
        reference.render_offline(12000);
        stems.render_offline(12000);
        let a = reference.render_offline(24000);
        let b = stems.render_offline(24000);
        let error = a.iter().zip(&b).map(|(a, b)| (a - b).powi(2)).sum::<f32>() / a.len() as f32;
        assert!(error < 1e-8, "isolated source RMS error {}", error.sqrt());
        assert_eq!(
            reference.snapshot().decks[0].frame,
            stems.snapshot().decks[0].frame
        );
    }
}

#[test]
fn missing_stale_or_contended_stems_keep_transport_safe_and_all_mute_is_silent() {
    let engine = stem_fixture(48000, false, true);
    let source = engine.stem_source(DeckId::A, TrackId(1)).unwrap();
    let stems = Arc::new(
        crate::StemBuffer::new(
            48000,
            vec![0.; source.samples.len()],
            vec![0.; source.samples.len()],
        )
        .unwrap(),
    );
    assert!(!engine
        .attach_stems(DeckId::A, TrackId(99), &source, stems.clone())
        .unwrap());
    engine
        .dispatch(Command::PlayPause { deck: DeckId::A })
        .unwrap();
    engine.render_offline(1000);
    let before = engine.snapshot().decks[0].frame;
    {
        let _guard = engine.shared.decks[0].stems.lock().unwrap();
        let audio = engine.render_offline(1000);
        assert!(energy(&audio) > 0.001);
    }
    assert!(engine.snapshot().decks[0].frame > before);
    for stem in [
        StemKind::Vocals,
        StemKind::Drums,
        StemKind::Instruments,
        StemKind::Bass,
    ] {
        engine
            .dispatch(Command::SetStemGain {
                deck: DeckId::A,
                stem,
                value: 0.,
            })
            .unwrap();
    }
    engine.render_offline(24000);
    assert!(energy(&engine.render_offline(24000)) < 1e-12);
    engine.eject(DeckId::A);
    assert!(!engine.stems_ready(DeckId::A));
    assert!(!engine
        .attach_stems(DeckId::A, TrackId(1), &source, stems)
        .unwrap());
    assert!(engine
        .dispatch(Command::SetStemGain {
            deck: DeckId::A,
            stem: StemKind::Vocals,
            value: f32::NAN
        })
        .is_err());
}

#[test]
fn mute_preserves_mix_and_eq_for_one_lane_and_eject_resets_the_rack() {
    let e = fixture(48000, false, true, true);
    let deck = DeckId::A;
    let stem = StemKind::Keys;
    assert!(e.six_stems_ready(deck));
    e.dispatch(Command::SetStemGain {
        deck,
        stem,
        value: 0.64,
    })
    .unwrap();
    for (band, db) in [
        (EqBand::High, 12.),
        (EqBand::Low, -60.),
        (EqBand::Mid, 1.75),
    ] {
        e.dispatch(Command::SetStemEq {
            deck,
            stem,
            band,
            db,
        })
        .unwrap();
    }
    assert!(e
        .dispatch(Command::SetStemEq {
            deck,
            stem,
            band: EqBand::Low,
            db: f32::NAN
        })
        .is_err());
    for muted in [true, false, true] {
        e.dispatch(Command::SetStemMuted { deck, stem, muted })
            .unwrap();
        let [a, b] = e.snapshot().decks;
        assert_eq!(a.stem_levels(), [1., 1., 1., 1., 0.64, 1.]);
        assert_eq!(a.stem_muted, [false, false, false, false, muted, false]);
        assert_eq!(a.stem_eq_db[4], [-12., 1.75, 3.]);
        assert_eq!(a.stem_eq_db[2], [0.; 3]);
        assert_eq!(b.stem_eq_db, [[0.; 3]; 6]);
        assert_eq!(b.stem_levels(), [1.; 6]);
        assert_eq!(b.stem_muted, [false; 6]);
    }
    e.eject(deck);
    let [a, b] = e.snapshot().decks;
    assert!(!a.six_stems_ready && b.six_stems_ready);
    assert_eq!(a.stem_levels(), [1.; 6]);
    assert_eq!(a.stem_muted, [false; 6]);
    assert_eq!(a.stem_eq_db, [[0.; 3]; 6]);
}

#[test]
#[ignore = "Serial release budget: two decks, active stems, keylock/pitch, loops, FX, recording and retriggered cues"]
fn stems_callback_budget() {
    measure_stems(false, 48000, 64);
}

#[test]
#[ignore = "Serial release budget with twelve active stem EQs"]
fn six_stems_callback_budget() {
    measure_stems(true, 48000, 64);
}

#[test]
#[ignore = "Source rate conversion with twelve active stem EQs and two pitch shifters"]
fn six_stems_44100_callback_budget() {
    measure_stems(true, 44100, 64);
}

#[test]
#[ignore = "Dual jumps after both decks have left the cached EQ pages"]
fn six_stems_cold_cue_callback_budget() {
    // A jump every 512 blocks is rare enough to disappear from the overall
    // p99. Check the cost of the jump blocks themselves at both source rates.
    for rate in [44100, 48000] {
        measure_stems(true, rate, 512);
    }
}

#[test]
#[ignore = "Fractional and integer downsampling to 48 kHz with twelve active stem EQs"]
fn six_stems_downsample_callback_budget() {
    // Exercise both interpolation and the exact 2:1 and 4:1 strides.
    // A cold jump can exceed the deadline without affecting the p99.
    for interval in [512, 64] {
        for rate in [88200, 96000, 192000] {
            measure_stems(true, rate, interval);
        }
    }
}

fn measure_stems(six: bool, source_rate: u32, cue_interval: usize) {
    let engine = fixture(source_rate, false, true, six);
    engine
        .dispatch(Command::SetCrossfader { value: 0. })
        .unwrap();
    for deck in [DeckId::A, DeckId::B] {
        if !six {
            engine
                .dispatch(Command::SetStemGain {
                    deck,
                    stem: StemKind::Vocals,
                    value: 0.3,
                })
                .unwrap();
            engine
                .dispatch(Command::SetStemGain {
                    deck,
                    stem: StemKind::Drums,
                    value: 0.6,
                })
                .unwrap();
        } else {
            for stem in StemKind::MIXER {
                for (band, db) in [(EqBand::Low, -7.), (EqBand::Mid, -4.), (EqBand::High, 1.)] {
                    engine
                        .dispatch(Command::SetStemEq {
                            deck,
                            stem,
                            band,
                            db: db + 0.3 * stem.index() as f32,
                        })
                        .unwrap();
                }
                engine
                    .dispatch(Command::SetStemGain {
                        deck,
                        stem,
                        value: 0.95 - 0.05 * stem.index() as f32,
                    })
                    .unwrap();
            }
        }
        engine
            .dispatch(Command::SetRate {
                deck,
                rate: if deck == DeckId::A { 1.08 } else { 0.96 },
            })
            .unwrap();
        engine
            .dispatch(Command::SetPitchSemitones {
                deck,
                semitones: if deck == DeckId::A { 2. } else { -1. },
            })
            .unwrap();
        engine
            .dispatch(Command::SetCue {
                deck,
                index: 0,
                frame: 96000,
            })
            .unwrap();
        engine
            .dispatch(Command::SetLoopBeats {
                deck,
                beats: 8.,
                on: true,
            })
            .unwrap();
        let mut params = mixless_protocol::FxParams::default();
        params.kind = Some("reverb".into());
        params.mix = 0.25;
        engine
            .dispatch(Command::SetFx {
                deck: Some(deck),
                slot: FxSlot::INSERTS[0],
                params,
            })
            .unwrap();
        engine.dispatch(Command::PlayPause { deck }).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    engine
        .start_recording(&dir.path().join("stems.wav"))
        .unwrap();
    let mut rt = engine.rt.lock().unwrap();
    let mut output = [0f32; 256];
    for _ in 0..1000 {
        engine.shared.process_block(&mut rt, &mut output, 2);
    }
    let mut timings = Vec::with_capacity(4000);
    for i in 0..4000 {
        if i % cue_interval == 0 {
            for deck in [DeckId::A, DeckId::B] {
                engine
                    .dispatch(Command::JumpCue { deck, index: 0 })
                    .unwrap();
            }
        }
        let start = std::time::Instant::now();
        engine.shared.process_block(&mut rt, &mut output, 2);
        timings.push(start.elapsed().as_secs_f64() * 1000.);
        assert!(output.iter().all(|v| v.is_finite() && v.abs() <= 1.));
    }
    drop(rt);
    engine.stop_recording().unwrap();
    if six {
        let mut jumps: Vec<_> = timings.iter().copied().step_by(cue_interval).collect();
        jumps.sort_by(f64::total_cmp);
        let median = jumps[jumps.len() / 2];
        let max = jumps.last().unwrap();
        eprintln!("Dual cues every {cue_interval} blocks at {source_rate} Hz: p50={median:.3} ms max={max:.3} ms");
        assert!(
            median < 2.667,
            "Dual jump routinely exceeds the block duration"
        );
    }
    timings.sort_by(f64::total_cmp);
    let p99 = timings[3960];
    let max = timings[3999];
    let over = timings.iter().filter(|&&t| t > 128000. / 48000.).count();
    let profile = if six {
        "six stems + all EQs"
    } else {
        "four stems"
    };
    eprintln!(
        "{profile} {source_rate} Hz dual decks + pitch + FX + recording + cues: p99={p99:.3} ms max={max:.3} ms / 2.667 ms, overruns={over}"
    );
    assert!(p99 < 2.667 * 0.5, "Insufficient 128-frame callback margin");
}

#[test]
fn changing_layout_keeps_dry_transport_and_refuses_late_publications() {
    let engine = fixture(48000, false, false, false);
    let deck = DeckId::A;
    let id = TrackId(1);
    let dry = engine.stem_source(deck, id).unwrap();
    let zero = || vec![0.; dry.samples.len()];
    let four = Arc::new(crate::StemBuffer::with_bass(48000, zero(), zero(), zero()).unwrap());
    let six =
        Arc::new(crate::StemBuffer::six(48000, zero(), zero(), zero(), zero(), zero()).unwrap());
    assert!(engine.try_select_stem_layout(false));
    assert!(engine.attach_stems(deck, id, &dry, four.clone()).unwrap());
    engine
        .dispatch(Command::SetStemGain {
            deck,
            stem: StemKind::Instruments,
            value: 0.42,
        })
        .unwrap();
    engine.dispatch(Command::PlayPause { deck }).unwrap();
    engine.render_offline(2048);
    assert!(!engine.try_select_stem_layout(true));
    assert_eq!(engine.snapshot().deck(deck).stem_gain[2], 0.42);
    assert!(engine.four_stems_ready(deck));
    engine.dispatch(Command::PlayPause { deck }).unwrap();
    let frame = engine.snapshot().deck(deck).frame;
    assert!(frame > 0);
    assert!(engine.try_select_stem_layout(true));
    assert!(!engine.stems_ready(deck));
    assert!(!engine.attach_stems(deck, id, &dry, four.clone()).unwrap());
    assert!(engine.attach_stems(deck, id, &dry, six.clone()).unwrap());
    assert_eq!(engine.snapshot().deck(deck).stem_levels(), [1.; 6]);
    assert!(engine.try_select_stem_layout(false));
    assert!(!engine.attach_stems(deck, id, &dry, six).unwrap());
    assert!(engine.attach_stems(deck, id, &dry, four).unwrap());
    engine
        .dispatch(Command::SetStemEq {
            deck,
            stem: StemKind::Vocals,
            band: EqBand::Low,
            db: -8.,
        })
        .unwrap();
    engine
        .dispatch(Command::SetStemMuted {
            deck,
            stem: StemKind::Drums,
            muted: true,
        })
        .unwrap();
    engine
        .dispatch(Command::SetStemBacking { deck, value: 0.1 })
        .unwrap();
    let snapshot = engine.snapshot();
    let d = snapshot.deck(deck);
    assert_eq!(d.stem_levels(), [1.; 6]);
    assert_eq!(d.stem_eq_db, [[0.; 3]; 6]);
    assert_eq!(d.stem_muted, [false; 6]);
    assert_eq!(d.frame, frame);
    assert!(Arc::ptr_eq(&engine.stem_source(deck, id).unwrap(), &dry));
}
