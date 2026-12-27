//! Read-only comparison of the same tracks from three desktop audit exports.
//! No source paths, titles, audio or track IDs are printed. See DEFORMER.md.
use super::{KEYS, OTHER, SFX};
use crate::{score::alignment, with_evidence, PlanContext, Planner, PlannerOptions};
use mixless_protocol::{MixPlan, SixStemMix, StemAnalysis, StemModel, TrackAnalysis};
use serde_json::{json, Value};

fn read(key: &str, model: StemModel) -> Vec<TrackAnalysis> {
    let path = std::env::var_os(key).expect(key);
    let tracks: Vec<TrackAnalysis> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(tracks.len() >= 2);
    for (i, track) in tracks.iter().enumerate() {
        let stems = track.stems.as_ref().expect("Missing stem evidence");
        assert_eq!(
            stems.separator_sha256,
            model.artifact().sha256,
            "{key} at {i}"
        );
        assert_eq!(stems.notes_sha256, mixless_protocol::STEM_NOTES.sha256);
        let version = if model.six() {
            StemAnalysis::SIX_VERSION
        } else {
            2
        };
        assert_eq!(stems.version, version);
        assert!(stems.valid(track.duration_sec));
        assert!(
            !tracks[..i].iter().any(|t| t.track_id == track.track_id),
            "Repeated recording at {i}"
        );
    }
    tracks
}

fn assess(ctx: &PlanContext<'_>, plan: &MixPlan) -> Value {
    with_evidence(ctx, plan.stem_lines(false).is_some(), || {
        json!({
            "key": format!("{:?}", alignment(plan,ctx)),
            "continuity": crate::experience::needs_repair(plan,ctx.outgoing,ctx.incoming),
            "vocal": crate::experience::vocal_fragment(plan,ctx.incoming),
        })
    })
}

// Replay the four-stem timing, pitch and envelopes against six-stem evidence.
fn expand(mut plan: MixPlan) -> MixPlan {
    if let Some(lines) = plan.stem_mix.take() {
        let extend =
            |[v, d, o, b]: [mixless_protocol::Polyline; 4]| [v, d, o.clone(), b, o.clone(), o];
        plan.six_stem_mix = Some(Box::new(SixStemMix {
            outgoing: extend(lines.outgoing),
            incoming: extend(lines.incoming),
        }));
    }
    plan
}

#[test]
#[ignore = "requires matching MIXLESS_PAIRS_FOUR, MIXLESS_PAIRS_M and MIXLESS_PAIRS_S analysis exports"]
fn audit_six_stem_pairs() {
    let four = read("MIXLESS_PAIRS_FOUR", StemModel::Four);
    let m = read("MIXLESS_PAIRS_M", StemModel::DeFormerM);
    let s = read("MIXLESS_PAIRS_S", StemModel::DeFormerS);
    for tracks in [&m, &s] {
        assert_eq!(tracks.len(), four.len());
        for (a, b) in four.iter().zip(tracks) {
            assert_eq!(a.track_id, b.track_id, "Check the playlist order");
            assert_eq!(a.duration_sec, b.duration_sec);
            assert_eq!(a.sample_rate, b.sample_rate);
        }
    }
    let planner = |six_stems| {
        Planner::with_options(PlannerOptions {
            harmonic_key_shift: true,
            stem_playback: true,
            six_stems,
            ..Default::default()
        })
    };
    let baseline = planner(false);
    let six = planner(true);
    let mut failed = 0;
    for i in 0..four.len() {
        for j in (0..four.len()).filter(|&j| j != i) {
            let reference = baseline.plan_pair(
                &four[i],
                &four[j],
                &[],
                &[],
                Default::default(),
                Default::default(),
            );
            let expanded = expand(reference.clone());
            for (mode, a, b) in [
                ("four", &four, &four),
                ("MM", &m, &m),
                ("SS", &s, &s),
                ("MS", &m, &s),
                ("SM", &s, &m),
            ] {
                let ctx = PlanContext {
                    outgoing: &a[i],
                    incoming: &b[j],
                    cues_out: &[],
                    cues_in: &[],
                    offset_a: Default::default(),
                    offset_b: Default::default(),
                };
                let plan = if mode == "four" {
                    reference.clone()
                } else {
                    six.plan_next(&ctx)
                };
                let session = crate::memo::Session::new(&[ctx.outgoing, ctx.incoming]);
                let _scope = session.enter();
                let actual = assess(&ctx, &plan);
                let control = if mode == "four" {
                    actual.clone()
                } else {
                    assess(&ctx, &expanded)
                };
                let mut linked = plan.clone();
                let mut independent = false;
                if let Some(mix) = &mut linked.six_stem_mix {
                    for deck in [&mut mix.outgoing, &mut mix.incoming] {
                        independent |= deck[KEYS] != deck[OTHER] || deck[SFX] != deck[OTHER];
                        deck[KEYS] = deck[OTHER].clone();
                        deck[SFX] = deck[OTHER].clone();
                    }
                }
                let invalid = plan.failure_reason.is_some() || plan.summary.is_none();
                failed += usize::from(invalid);
                eprintln!(
                    "STEM_PAIR {}",
                    json!({
                        "from": i, "to": j, "mode": mode,
                        "actual": actual, "four_controls": control, "linked": assess(&ctx,&linked),
                        "independent": independent, "failed": invalid,
                        "fallback": plan.summary.as_ref().is_some_and(|s|s.used_fallback),
                    })
                );
            }
        }
    }
    assert_eq!(failed, 0, "One or more transitions failed");
}
