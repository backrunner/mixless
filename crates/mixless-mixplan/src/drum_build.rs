//! A fading outro can expose a hole even when B has a full authored build:
//! its instruments may be parked and the drum stem may already have stopped.
//! Inspect the routed last bar at the actual drop, never the pre-roll entry.
use crate::{energy, grid::Grid, level, smooth, PlanContext, PlannerOptions};
use mixless_protocol::{
    BarMap, DrumBuild, LiveMoves, MixPlan, MixStage, SectionLabel, TrackAnalysis, TransitionMode,
};

pub(crate) fn arrange(p: &mut MixPlan, ctx: &PlanContext<'_>, opts: &PlannerOptions) {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let Some(s) = p.summary.as_ref() else { return };
    let n = s.length_bars as f32;
    if !matches!(
        opts.strategy,
        None | Some(mixless_protocol::StrategyId::EnergyHold)
    ) || n < 2.
        || p.transition_mode != Some(TransitionMode::BeatBlend)
        || p.lanes.loop_a.is_some()
        || p.lanes.loop_b.is_some()
        || p.insert_a.is_some()
        || p.send_fx.is_some()
        || p.lanes.scratch_a.is_some()
        || p.lanes.scratch_b.is_some()
        || p.incoming_start_bar > n - 1.
        || p.incoming_source.nodes.is_empty()
        || p.outgoing_source.nodes.is_empty()
        || p.drum_build.is_some()
        || ctx.cues_in.iter().chain(ctx.cues_out).any(|c| c.user_set)
    {
        return;
    }
    let drop = p.incoming_source.sample(n);
    if !b
        .sections
        .iter()
        .any(|s| s.label == SectionLabel::Drop && (s.start_sec - drop).abs() <= 0.05)
    {
        return;
    }
    let (ga, gb) = (Grid(a), Grid(b));
    let out = p.outgoing_source.sample(n);
    let before = ga.sec((ga.beat(out) - ga.meter()).max(0.));
    let Some(base) = energy::reference(a) else {
        return;
    };
    // Require an actual release, including mislabelled tails. A still-driving
    // outro, or an authored build resolving on A, needs no extra gesture.
    if !crate::musical::average_rms(a, before, out).is_some_and(|v| v < base * 0.5)
        || !(out >= a.duration_sec * 0.92
            || a.sections.iter().any(|s| {
                s.label == SectionLabel::Outro
                    && s.start_sec <= before + 0.05
                    && s.end_sec >= out - 0.05
            }))
        || energy::resolves_into_climax(a, out)
    {
        return;
    }
    let Some(target) = energy::reference(b) else {
        return;
    };
    let Some(landing) = b.bars.iter().find(|v| (v.start_sec - drop).abs() < 0.05) else {
        return;
    };
    let after = gb.sec(gb.beat(drop) + gb.meter());
    if landing.kick_salience < 0.45 || landing.rms < 0.75 * target || after > b.duration_sec {
        return;
    }
    let (Some(ra), Some(rb)) = (level::reference_power(a), level::reference_power(b)) else {
        return;
    };
    // One local bar at sixteenth-note resolution. Leave the final beat free
    // for an intentional break. A steady or rising drum bed is its own build.
    let mut heard = [0.; 12];
    for (i, v) in heard.iter_mut().enumerate() {
        let [x, y] = level::deck_power(p, a, b, n - 1. + (i as f32 + 0.5) / 16.);
        *v = x / ra + y / rb;
    }
    let arrival = (0..16)
        .map(|i| {
            let sec = gb.sec(gb.beat(drop) + gb.meter() * (i as f32 + 0.5) / 16.);
            10f32.powf(level::unmixed(b, sec) / 10.) / rb
        })
        .sum::<f32>()
        / 16.;
    let bed = heard.iter().sum::<f32>() / 12.;
    // Same 6 dB budget as other foreground exchanges. A single hit must
    // neither justify a full bar nor turn an intentional rest into a build.
    if arrival < 0.5
        || bed >= arrival * 0.25
        || heard.iter().all(|v| *v > arrival * 0.125)
        || heard.iter().filter(|v| **v < arrival * 0.25).count() < 8
    {
        return;
    }
    let incoming = p.incoming_source.sample(n - 1.);
    let hit = (opts.stem_playback
        && opts.live_moves != LiveMoves::Off
        && p.requires_stems
        // A send may only be materialized later, when finishing this plan.
        && !p.lanes.fx_send_a.nodes.iter().chain(&p.lanes.fx_send_b.nodes).any(|&(_,gain)|gain>0.)
        && p.bar_map == BarMap::OneToOne
        && ga.meter() == 4.
        && gb.meter() == 4.
        && (gb.beat(drop) - gb.beat(incoming) - 4.).abs() < 0.08
        && smooth::grid_reliable(b, incoming, after)
        && smooth::grid_reliable(a, before, out)
        && (1.0..=3.0).contains(&(p.clock.sample(n) - p.clock.sample(n - 1.)))
        && clear(p, a, b, n - 1., 15. / 16.))
    .then(|| hit_before(b, p.t_in_b, incoming))
    .flatten();
    if let Some(hit_sec) = hit {
        // A longer hole can begin a bar earlier. Leave that bar's downbeat
        // and final beat to the record and only fill its two vacant pulses.
        let early = n - 1.75;
        let pickup = early >= p.incoming_start_bar
            && hit_sec + DrumBuild::CAPTURE_SEC <= p.incoming_source.sample(early)
            && smooth::grid_reliable(b, p.incoming_source.sample(early), incoming)
            && smooth::grid_reliable(a, p.outgoing_source.sample(early), before)
            && (gb.beat(incoming) - gb.beat(p.incoming_source.sample(early)) - 3.).abs() < 0.08
            && clear(p, a, b, early, 0.5)
            && (0..8).all(|i| {
                let [x, y] = level::deck_power(p, a, b, early + (i as f32 + 0.5) / 16.);
                x / ra + y / rb < arrival * 0.125
            });
        let build = DrumBuild { hit_sec, pickup };
        let start = n - build.lead_bars();
        p.drum_build = Some(build);
        p.stages.retain_mut(|stage| {
            if stage.start_bar >= n {
                return true;
            }
            stage.end_bar = stage.end_bar.min(start);
            stage.end_bar > stage.start_bar
        });
        let i = p.stages.partition_point(|s| s.start_bar < n);
        p.stages.insert(
            i,
            MixStage {
                start_bar: start,
                end_bar: n,
                label: "Drum build".into(),
            },
        );
    } else if let Some(s) = &mut p.summary {
        // No safe fill: rank a prepared landing ahead of a naked rise. No
        // positive bonus, so the candidate score remains an upper bound.
        let rise = 10. * (arrival / bed.max(1e-9)).log10();
        s.score = (s.score - 0.18 * ((rise - 6.) / 9.).clamp(0., 1.)).max(0.);
    }
}

fn clear(p: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis, start: f32, bars: f32) -> bool {
    let (Some(outgoing), Some(incoming), Some(sa), Some(sb)) =
        (p.stem_lines(false), p.stem_lines(true), &a.stems, &b.stems)
    else {
        return false;
    };
    for j in 0..(bars * 32.) as usize {
        let u = start + (j as f32 + 0.5) / 32.;
        let Some(x) = sa.frame_at(p.outgoing_source.sample(u)) else {
            return false;
        };
        let Some(y) = sb.frame_at(p.incoming_source.sample(u)) else {
            return false;
        };
        if p.lanes.xfader.sample(u) < -0.5
            || incoming[1].sample(u) < 0.5
            || x.vocal_activity * outgoing[0].sample(u) > 0.25
            || y.vocal_activity * incoming[0].sample(u) > 0.25
        {
            return false;
        }
        if x.onset[1] * outgoing[1].sample(u) > 0.35 || y.onset[1] * incoming[1].sample(u) > 0.35 {
            return false;
        }
    }
    true
}

fn hit_before(b: &TrackAnalysis, entry: f32, end: f32) -> Option<f32> {
    let stems = b.stems.as_ref()?;
    let g = Grid(b);
    let start = entry.max(g.sec((g.beat(end) - 8. * g.meter()).max(0.)));
    let reference = energy::reference(b)?;
    let frames = &stems.frames;
    let i = frames.partition_point(|f| f.start_sec < start);
    frames[i..]
        .iter()
        .take_while(|f| f.start_sec + DrumBuild::CAPTURE_SEC <= end)
        .filter(|f| f.onset[1] >= 0.5 && f.rms[1] >= reference * 0.25)
        .filter(|f| {
            let i = frames.partition_point(|x| x.end_sec <= f.start_sec);
            frames[i..]
                .iter()
                .take_while(|x| x.start_sec < f.start_sec + DrumBuild::CAPTURE_SEC)
                .all(|x| x.vocal_activity < 0.25 && x.rms[0] < reference * 0.1)
        })
        .max_by(|x, y| {
            let merit = |f: &mixless_protocol::StemFrame| {
                f.band_db[1][1].max(f.band_db[1][2]) + 10. * f.onset[1].log10()
            };
            merit(x).total_cmp(&merit(y))
        })
        .map(|f| f.start_sec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, Polyline, Section, StemMix, StrategyId};

    fn fixture(scale: f32) -> (TrackAnalysis, TrackAnalysis, MixPlan) {
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            SectionLabel::Outro,
            32,
            0.9,
            0.2,
        ));
        let mut b = a.clone();
        b.track_id = mixless_protocol::TrackId(2);
        b.sections = vec![
            Section {
                label: SectionLabel::Intro,
                start_sec: 0.,
                end_sec: 16.,
            },
            Section {
                label: SectionLabel::Drop,
                start_sec: 16.,
                end_sec: 64.,
            },
        ];
        for t in [&mut a, &mut b] {
            for f in &mut t.stems.as_mut().unwrap().frames {
                f.vocal_activity = 0.;
                f.rms = [0., 0.2 * scale, 0.2 * scale];
                f.band_db = [[-100.; 3], [-20.; 3], [-20.; 3]];
                for v in f.band_db.iter_mut().flatten() {
                    *v += 20. * scale.log10();
                }
            }
            for bar in &mut t.bars {
                bar.rms *= scale;
            }
        }
        for bar in &mut a.bars[6..12] {
            bar.rms *= 0.05;
        }
        let frames = &mut b.stems.as_mut().unwrap().frames;
        frames[200].onset[1] = 0.9;
        for f in &mut frames[240..320] {
            f.band_db = [[-100.; 3]; 3];
            f.rms = [0.; 3];
        }
        let time = Polyline {
            nodes: vec![(0., 0.), (8., 16.)],
        };
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::StemSwap,
                score: 0.7,
                used_fallback: false,
                length_bars: 8,
            }),
            requires_stems: true,
            transition_mode: Some(TransitionMode::BeatBlend),
            t_out_a: 16.,
            t_end_b: 16.,
            clock: time.clone(),
            incoming_source: time.clone(),
            outgoing_source: time,
            stem_mix: Some(StemMix {
                outgoing: std::array::from_fn(|_| Polyline::constant(0.)),
                incoming: std::array::from_fn(|_| Polyline::constant(1.)),
            }),
            ..Default::default()
        };
        p.lanes.xfader = Polyline::constant(1.);
        p.lanes.filter_b.lp_hz = Polyline::constant(20000.);
        p.lanes.filter_b.hp_hz = Polyline::constant(20.);
        (a, b, p)
    }

    fn run(a: &TrackAnalysis, b: &TrackAnalysis, mut p: MixPlan, moves: LiveMoves) -> MixPlan {
        arrange(
            &mut p,
            &PlanContext {
                outgoing: a,
                incoming: b,
                cues_in: &[],
                cues_out: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            },
            &PlannerOptions {
                stem_playback: true,
                live_moves: moves,
                ..Default::default()
            },
        );
        p
    }

    #[test]
    fn six_drum_fill_checks_the_active_vocal_and_drum_envelopes() {
        let (a, mut b, mut p) = fixture(1.);
        p.stem_mix = None;
        p.six_stem_mix = Some(Box::new(crate::six::unity()));
        assert!(clear(&p, &a, &b, 7., 0.5));
        let m = p.six_stem_mix.as_mut().unwrap();
        m.incoming[1] = Polyline::constant(0.);
        assert!(!clear(&p, &a, &b, 7., 0.5));
        p.six_stem_mix.as_mut().unwrap().incoming[1] = Polyline::constant(1.);
        for f in &mut b.stems.as_mut().unwrap().frames {
            f.vocal_activity = 1.;
        }
        assert!(!clear(&p, &a, &b, 7., 0.5));
        p.six_stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(0.);
        assert!(clear(&p, &a, &b, 7., 0.5));
    }

    #[test]
    fn a_routed_hole_before_a_drop_gets_a_clean_beat_repeat_without_moving_transport() {
        for scale in [0.2, 1., 3.] {
            let (a, mut b, p) = fixture(scale);
            let q = run(&a, &b, p.clone(), LiveMoves::Subtle);
            assert_eq!(
                q.drum_build,
                Some(DrumBuild {
                    hit_sec: 10.,
                    pickup: true
                })
            );
            assert_eq!(q.clock, p.clock);
            assert_eq!(q.incoming_source, p.incoming_source);
            assert_eq!(q.outgoing_source, p.outgoing_source);
            assert_eq!(q.stages.last().unwrap().end_bar, 8.);
            let mut wet = p.clone();
            wet.lanes.fx_send_b = Polyline::constant(0.5);
            assert!(run(&a, &b, wet, LiveMoves::Subtle).drum_build.is_none());
            let disabled = run(&a, &b, p.clone(), LiveMoves::Off);
            assert!(disabled.drum_build.is_none());
            assert!(disabled.summary.unwrap().score < 0.7);
            b.stems.as_mut().unwrap().frames[201].vocal_activity = 1.;
            assert!(run(&a, &b, p.clone(), LiveMoves::Subtle)
                .drum_build
                .is_none());
            b.stems.as_mut().unwrap().frames[201].vocal_activity = 0.;
            b.stems.as_mut().unwrap().frames[301].onset[1] = 0.9;
            assert!(run(&a, &b, p, LiveMoves::Subtle).drum_build.is_none());
        }
    }

    #[test]
    fn an_existing_build_or_an_ordinary_entrance_is_left_alone() {
        let (a, mut b, p) = fixture(1.);
        b.sections[1].label = SectionLabel::Verse;
        let ordinary = run(&a, &b, p.clone(), LiveMoves::Subtle);
        assert!(ordinary.drum_build.is_none());
        assert_eq!(ordinary.summary.unwrap().score, 0.7);
        b.sections[1].label = SectionLabel::Drop;
        for f in &mut b.stems.as_mut().unwrap().frames[280..310] {
            f.band_db[1] = [-20.; 3];
            f.rms[1] = 0.2;
        }
        let active = run(&a, &b, p, LiveMoves::Subtle);
        assert!(active.drum_build.is_none());
        assert_eq!(active.summary.unwrap().score, 0.7);
    }
}
