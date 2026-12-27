use super::*;

// The backing probe measures the actual combined signal. In a six-stem
// mix the same dB trim reaches Other, Keys and SFX. Bound the trim by
// the hottest fader so none clips independently and changes their ratios.
const BACKING: usize = 5;
const CHILDREN: [usize; 3] = [2, 4, 5];

fn stem_level(value: u32) -> f32 {
    20. * (value as f32 / 1000.).max(1e-5).log10()
}

fn fader(s: [u32; 6], lane: usize, six: bool) -> u32 {
    if six && lane == BACKING {
        s[2].max(s[4]).max(s[5])
    } else {
        s[lane - 3]
    }
}

fn limit_motion(limit: f32, delta: f32) -> f32 {
    if delta > 1e-6 {
        limit.min(delta)
    } else {
        limit
    }
}

fn backing_slew(prev: [u32; 6], next: [u32; 6], limit: f32) -> f32 {
    CHILDREN.into_iter().fold(limit, |bound, i| {
        limit_motion(bound, (stem_level(prev[i]) - stem_level(next[i])).abs())
    })
}

pub(super) fn level(point: &DeckPoint, lane: usize) -> f32 {
    if lane < 3 {
        point.eq[lane] as f32 / 100. - 96.
    } else {
        point
            .stems
            .map_or(-96., |s| stem_level(fader(s, lane, point.six)))
    }
}

pub(super) fn apply(
    original: &DensePlan,
    candidate: &mut DensePlan,
    curves: &[[[f32; 8]; 2]],
    dt: f32,
    slew: f32,
) {
    let duration = original.overlap_frames as f32 / original.sample_rate as f32;
    let step = STEP as f32 / original.sample_rate as f32;
    for d in 0..2 {
        for k in 0..8 {
            let slew = if k == 0 { slew } else { slew.min(1.) };
            let mut values: Vec<f32> = original
                .points
                .iter()
                .enumerate()
                .map(|(j, p)| {
                    let sec = j as f32 * step;
                    if sec >= duration {
                        return 0.;
                    }
                    let position = sec / dt;
                    let i = (position.floor() as usize).min(curves.len() - 2);
                    let db = curves[i][d][k]
                        + (curves[i + 1][d][k] - curves[i][d][k])
                            * (position - i as f32).clamp(0., 1.);
                    let edge = slew * sec.min(duration - sec).max(0.);
                    if k == 0 {
                        return db.clamp(-edge, edge);
                    }
                    let base = level(&p.decks[d], k - 1);
                    if base <= -40. {
                        return 0.;
                    }
                    let max = if k <= 3 { 12. - base } else { -base };
                    db.clamp(-edge.min(2.), edge.min(2.).min(max.max(0.)))
                })
                .collect();
            // Shrinking magnitudes preserves neutral gaps. Where a base lane
            // moves, limit the offset's slope to the base slope as well: the
            // composed fade cannot reverse direction or create a second entry.
            limit_signed_slope(&mut values, |i: usize| {
                if k == 0 {
                    return slew * step;
                }
                let prev = &original.points[i - 1].decks[d];
                let next = &original.points[i].decks[d];
                // A secondary fade can move while the dominant fader holds.
                if next.six && k - 1 == BACKING {
                    if let (Some(a), Some(b)) = (prev.stems, next.stems) {
                        return backing_slew(a, b, slew * step);
                    }
                }
                limit_motion(slew * step, (level(next, k - 1) - level(prev, k - 1)).abs())
            });
            for (point, value) in candidate.points.iter_mut().zip(values) {
                if k == 0 {
                    point.decks[d].compensation = (value * 100.).round() as i32;
                } else {
                    point.decks[d].tone_compensation[k - 1] = (value * 100.).round() as i32;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_trim_respects_each_faders_headroom_and_motion() {
        let mut prev = [1000, 1000, 400, 1000, 800, 0];
        assert_eq!(fader(prev, BACKING, false), 400);
        assert_eq!(fader(prev, BACKING, true), 800);
        for i in CHILDREN {
            prev[i] = 1000;
            let mut next = prev;
            next[i] -= 1;
            assert_eq!(stem_level(fader(prev, BACKING, true)), 0.);
            assert!(backing_slew(prev, next, 1.) < 0.01);
        }
        assert_eq!(backing_slew(prev, prev, 1.), 1.);
    }
}
