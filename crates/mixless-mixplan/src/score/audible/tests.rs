use super::*;
use mixless_protocol::{
    MixPlanSummary, Polyline, SectionLabel, StemKind, StemMix, StemNote, StrategyId, TonalFrame,
    TransitionMode,
};

fn exchange() -> (MixPlan, TrackAnalysis, TrackAnalysis) {
    let mut a = crate::stem_regressions::with_stems(crate::tests::track(
        1,
        120.,
        "8B",
        SectionLabel::Outro,
        4,
        0.8,
        0.2,
    ));
    let mut b = a.clone();
    b.track_id = mixless_protocol::TrackId(2);
    for (t, stem, midi) in [
        (&mut a, StemKind::Vocals, 60),
        (&mut b, StemKind::Instruments, 62),
    ] {
        t.stems.as_mut().unwrap().notes.push(StemNote {
            stem,
            start_sec: 0.,
            end_sec: 2.,
            midi,
            confidence: 0.9,
        });
        t.tonal_frames.push(TonalFrame {
            start_sec: 0.,
            end_sec: 2.,
            chroma: [0.; 12],
        });
    }
    a.tonal_frames[0].chroma[0] = 1.;
    // The mixes are almost tied (0.17 vs 0.18), but C against D becomes
    // C against C sharp if the incoming instrument is lowered.
    b.tonal_frames[0].chroma[1..=2].copy_from_slice(&[0.17, 0.18]);
    b.tonal_frames[0].chroma[4] = 0.65;
    let line = Polyline {
        nodes: vec![(0., 0.), (1., 2.)],
    };
    let mut p = MixPlan {
        summary: Some(MixPlanSummary {
            pair: (a.track_id, b.track_id),
            strategy: StrategyId::StemSwap,
            score: 0.5,
            length_bars: 1,
            used_fallback: false,
        }),
        clock: line.clone(),
        outgoing_source: line.clone(),
        incoming_source: line,
        transition_mode: Some(TransitionMode::BeatBlend),
        stem_mix: Some(StemMix {
            outgoing: [1., 1., 0., 0.].map(Polyline::constant),
            incoming: [0., 1., 1., 1.].map(Polyline::constant),
        }),
        ..Default::default()
    };
    p.lanes.pitch_b = Polyline::constant(-1.);
    p.incoming_offset_end.pitch_semitones = -1.;
    (p, a, b)
}

fn decision(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> Tuning {
    tuning(
        p,
        &crate::PlanContext {
            outgoing: a,
            incoming: b,
            cues_out: &[],
            cues_in: &[],
            offset_a: p.outgoing_offset,
            offset_b: Default::default(),
        },
    )
}

#[test]
fn exposed_notes_need_corroboration_at_the_same_source_times() {
    let (mut p, a, mut b) = exchange();
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    b.tonal_frames[0].chroma.swap(1, 2);
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    b.tonal_frames[0].chroma.swap(1, 2);
    b.stems.as_mut().unwrap().notes[0].end_sec = 0.12;
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    b.stems.as_mut().unwrap().notes[0].end_sec = 2.;
    p.lanes.pitch_a = Polyline::constant(0.25);
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    p.lanes.pitch_a = Polyline::constant(0.);
    p.incoming_varispeed = true;
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
}

#[test]
fn legacy_backing_cannot_vote_for_a_muted_lane() {
    let (mut p, a, mut b) = exchange();
    p.stem_mix.as_mut().unwrap().incoming[3] = Polyline::constant(0.);
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    for frame in &mut b.stems.as_mut().unwrap().frames {
        frame.bass_rms = Some(0.2);
    }
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    b.stems.as_mut().unwrap().notes[0].stem = StemKind::Bass;
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    p.stem_mix.as_mut().unwrap().incoming[3] = Polyline::constant(1.);
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    p.stem_mix.as_mut().unwrap().outgoing[2..].fill(Polyline::constant(1.));
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
}

#[test]
fn a_late_fade_can_remove_the_only_section_that_supported_a_shift() {
    let (mut p, mut a, mut b) = exchange();
    // A is the outgoing backing, B the incoming voice. A later attenuation
    // can put the second half below the audibility threshold.
    let mix = p.stem_mix.as_mut().unwrap();
    std::mem::swap(&mut mix.incoming, &mut mix.outgoing);
    a.stems.as_mut().unwrap().notes[0].stem = StemKind::Instruments;
    b.stems.as_mut().unwrap().notes[0].stem = StemKind::Vocals;
    b.tonal_frames[0].end_sec = 1.;
    let mut late = b.tonal_frames[0].clone();
    late.start_sec = 1.;
    late.end_sec = 2.;
    late.chroma = [0.; 12];
    late.chroma[1] = 1.;
    b.tonal_frames.push(late);
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    p.stem_mix.as_mut().unwrap().outgoing[2].nodes = vec![(0., 1.), (0.49, 1.), (0.5, 0.25)];
    p.stem_mix.as_mut().unwrap().outgoing[3] = Polyline::constant(0.);
    for frame in &mut a.stems.as_mut().unwrap().frames {
        frame.bass_rms = Some(0.);
    }
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    // Without a reliable vocal, the quiet backing alone cannot override the key.
    b.stems.as_mut().unwrap().notes[0].confidence = 0.2;
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
}

#[test]
fn keys_guard_the_planned_pitch_only_when_a_second_backing_is_audible() {
    let (mut p, mut a, mut b) = exchange();
    p.stem_mix = None;
    let mut mix = crate::six::unity();
    mix.incoming[0] = Polyline::constant(0.);
    p.six_stem_mix = Some(Box::new(mix));
    for (track, rms) in [
        (&mut a, [0.1, 0.1, 0., 0., 0.2, 0.1]),
        (&mut b, [0., 0.1, 0.2, 0., 0., 0.1]),
    ] {
        let s = track.stems.as_mut().unwrap();
        s.version = mixless_protocol::StemAnalysis::SIX_VERSION;
        for f in &mut s.frames {
            f.power = Some(Box::new(mixless_protocol::StemPower {
                rms,
                ..Default::default()
            }));
        }
    }
    // A has Keys under its vocal, even without a transcribed keyboard note.
    // Its vocal alone cannot override the tuning of both backing tracks.
    let keys = StemKind::Keys.index();
    assert_eq!(decision(&p, &a, &b), Tuning::Planned);
    p.six_stem_mix.as_mut().unwrap().outgoing[keys] = Polyline::constant(0.);
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    p.six_stem_mix.as_mut().unwrap().outgoing[keys] = Polyline::constant(1.);
    for f in &mut a.stems.as_mut().unwrap().frames {
        f.power.as_mut().unwrap().rms[keys] = 0.;
    }
    // An open, silent keyboard and sounding SFX do not count as accompaniment.
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
    let s = b.stems.as_mut().unwrap();
    s.notes[0].stem = StemKind::Keys;
    for f in &mut s.frames {
        f.power
            .as_mut()
            .unwrap()
            .rms
            .swap(keys, StemKind::Instruments.index());
    }
    assert_eq!(decision(&p, &a, &b), Tuning::Original);
}
