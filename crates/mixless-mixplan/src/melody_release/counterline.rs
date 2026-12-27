//! A compatible track key can still leave two competing lead lines. Measure
//! sounding notes on both source clocks, including the inherited pitch shift.
use super::{parts, MixPlan, PlanContext};
use mixless_protocol::{StemKind, StemNote};

fn strongest(notes: &[StemNote], sec: f32) -> Option<i32> {
    notes
        .iter()
        .filter(|n| n.start_sec <= sec && sec < n.end_sec)
        .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
        .map(|n| n.midi as i32)
}

type Pair = Option<[i32; 2]>;

// Require both lines to move, relative motion and repeated exposed seconds
// or tritones. A drone, parallel harmony or contrary motion alone is fine.
fn competing(window: &[Pair]) -> bool {
    let mut last = None;
    let (mut motion, mut exposed, mut count) = ([0; 3], 0, 0);
    for &[a, b] in window.iter().flatten() {
        count += 1;
        let delta = (a - b).rem_euclid(12);
        if matches!(delta, 1 | 2 | 6 | 10 | 11) {
            exposed += 1;
        }
        let now = [a.rem_euclid(12), b.rem_euclid(12), delta];
        if let Some(prev) = last.replace(now) {
            for i in 0..3 {
                motion[i] += usize::from(now[i] != prev[i]);
            }
        }
    }
    count >= 8 && exposed * 3 >= count && motion[0] >= 2 && motion[1] >= 2 && motion[2] >= 3
}

fn collision(p: &MixPlan, ctx: &PlanContext<'_>, n: f32) -> Option<f32> {
    let a = ctx.outgoing.stems.as_ref()?;
    let b = ctx.incoming.stems.as_ref()?;
    let line = |notes: &[StemNote], kind, start, end| {
        notes
            .iter()
            .filter(|note| {
                note.stem.tonal_part() == kind
                    && note.confidence >= 0.42
                    && (kind != StemKind::Instruments || note.midi >= 60)
                    && note.start_sec < end
                    && note.end_sec > start
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let vocal = line(&b.notes, StemKind::Vocals, p.t_in_b, p.t_end_b);
    if vocal.len() < 3 {
        return None;
    }
    let lead = line(&a.notes, StemKind::Instruments, p.t_in_a, p.t_out_a);
    if lead.len() < 3 {
        return None;
    }
    let sample = |u: f32| -> Pair {
        if u < p.incoming_start_bar {
            return None;
        }
        let ta = p.outgoing_source.sample(u);
        let tb = p.incoming_source.sample(u);
        let relative = (p.incoming_pitch_at(u) - p.lanes.pitch_a.sample(u)).round() as i32;
        let v = strongest(&vocal, tb)? + relative;
        let m = strongest(&lead, ta)?;
        let [x, y] = parts(p, u);
        let (fa, fb) = (a.frame_at(ta)?, b.frame_at(tb)?);
        if fb.vocal_activity < 0.4 || y[0] < 0.1 || x[2] < 0.1 || y[2] < 0.1 {
            return None;
        }
        let power = |db: [f32; 3], gain: f32, mid: f32, high: f32| {
            gain * gain * (10f32.powf((db[1] + mid) / 10.) + 10f32.powf((db[2] + high) / 10.))
        };
        let (ea, eb) = (&p.lanes.eq_a, &p.lanes.eq_b);
        let lead = power(fa.band_db[2], x[2], ea.mid.sample(u), ea.high.sample(u));
        let voice = power(fb.band_db[0], y[0], eb.mid.sample(u), eb.high.sample(u));
        let bed = power(fb.band_db[2], y[2], eb.mid.sample(u), eb.high.sample(u));
        (lead > voice / 16. && voice > lead / 16. && bed > lead / 16.).then_some([m, v])
    };
    let samples: Vec<_> = (0..(8. * n) as usize)
        .map(|i| sample((i as f32 + 0.5) / 8.))
        .collect();
    samples
        .windows(16)
        .enumerate()
        .find_map(|(i, w)| (w[0].is_some() && competing(w)).then_some(i as f32 / 8.))
}

pub(super) fn arrange(p: &mut MixPlan, ctx: &PlanContext<'_>) -> bool {
    let n = p.summary.as_ref().unwrap().length_bars as f32;
    let Some(at) = collision(p, ctx, n) else {
        return false;
    };
    if at < 0.75 {
        return false;
    }
    // Ease into the first sung note. Never reopen A in the pauses between
    // words. B's backing, both rhythm sections and both vocals are unchanged.
    // Keep the old bed under the pickup until the singer actually arrives.
    let start = (at - 0.125).max(p.incoming_start_bar);
    let end = at + 0.25;
    let mut trial = p.clone();
    let old = &p.stem_mix.as_ref().unwrap().outgoing[2];
    let line = &mut trial.stem_mix.as_mut().unwrap().outgoing[2];
    for i in 0..=24 {
        let u = start + (end - start) * i as f32 / 24.;
        line.nodes.push((u, old.sample(u)));
    }
    line.nodes.sort_by(|a, b| a.0.total_cmp(&b.0));
    line.nodes.dedup_by(|a, b| a.0 == b.0);
    for (u, g) in &mut line.nodes {
        let t = ((*u - start) / (end - start)).clamp(0., 1.);
        *g *= 1. - 0.75 * t * t * (3. - 2. * t);
    }
    // Reject a hollow handoff, e.g. if the new backing also disappears
    // between words. Compare routed half bars against the unchanged plan.
    let power = |plan: &MixPlan, u| {
        crate::level::deck_power(plan, ctx.outgoing, ctx.incoming, u)
            .iter()
            .sum::<f32>()
    };
    for i in (start * 2.) as usize..(n * 2.) as usize {
        let at = |plan: &MixPlan| {
            (0..8)
                .map(|j| power(plan, i as f32 / 2. + (j as f32 + 0.5) / 16.))
                .sum::<f32>()
        };
        if at(&trial) < 0.40 * at(p) {
            return false;
        }
    }
    if crate::foreground::preserved(&trial, ctx) {
        *p = trial;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_independent_notes_and_persistent_tension() {
        let pairs = |a: [i32; 4], b: [i32; 4]| {
            (0..16)
                .map(|i| Some([a[i % 4], b[i % 4]]))
                .collect::<Vec<_>>()
        };
        let v = [62, 63, 58, 62];
        assert!(competing(&pairs([80, 79, 80, 75], v)));
        assert!(!competing(&pairs([80; 4], v)));
        assert!(!competing(&pairs(v.map(|n| n + 14), v)));
        assert!(!competing(&pairs([69, 67, 65, 65], v)));
        assert!(!competing(&[None; 16]));
    }

    #[test]
    fn follows_the_two_source_clocks_pitch_and_audible_stems() {
        use mixless_protocol::{Polyline, SectionLabel, StemMix};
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
        let notes = |stem, origin: f32, step: f32, midi: [u8; 4]| {
            (0..16)
                .map(|i| StemNote {
                    stem,
                    start_sec: origin + step * i as f32,
                    end_sec: origin + step * (i + 1) as f32,
                    midi: midi[i % 4],
                    confidence: 0.8,
                })
                .collect()
        };
        a.stems.as_mut().unwrap().notes = notes(StemKind::Instruments, 20., 0.25, [66, 70, 62, 65]);
        b.stems.as_mut().unwrap().notes = notes(StemKind::Vocals, 11., 0.1875, [62, 63, 58, 62]);
        let mut p = MixPlan {
            t_in_a: 16.,
            t_out_a: 32.,
            t_in_b: 8.,
            t_end_b: 20.,
            outgoing_source: Polyline {
                nodes: vec![(0., 16.), (8., 32.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 8.), (8., 20.)],
            },
            stem_mix: Some(StemMix {
                outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
                incoming: std::array::from_fn(|_| Polyline::constant(1.)),
            }),
            ..Default::default()
        };
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        assert_eq!(collision(&p, &ctx, 8.), None);
        p.lanes.pitch_a = Polyline::constant(2.);
        assert_eq!(collision(&p, &ctx, 8.), Some(2.));
        p.stem_mix.as_mut().unwrap().incoming[0] = Polyline::constant(0.);
        assert_eq!(collision(&p, &ctx, 8.), None);
    }
}
