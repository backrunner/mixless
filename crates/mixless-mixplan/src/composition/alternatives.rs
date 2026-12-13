//! Joint phrase exchanges. A dense set of samples in one breath must not hide
//! another breath, and the percussion clock need not own the melodic exchange.
use super::{bar_at, Fade, Shape};
use crate::{score::Tonality, PlanContext};
use mixless_protocol::MixPlan;

/// Closest placement in each distinct rest, keeping the rest's exact measured
/// boundaries. Overlapping placements are one opportunity, not many votes.
#[cfg(test)]
pub(super) fn rests(windows: &[Fade], target: f32) -> Vec<Fade> {
    let mut groups: Vec<(f32, Fade)> = Vec::new();
    for &fade in windows {
        if let Some((end, selected)) = groups.last_mut().filter(|g| fade.start <= g.0 + 1e-4) {
            *end = end.max(fade.end);
            if (fade.start - target).abs() < (selected.start - target).abs() {
                *selected = fade;
            }
        } else {
            groups.push((fade.end, fade));
        }
    }
    let mut choices: Vec<_> = groups.into_iter().map(|g| g.1).collect();
    choices.sort_by(|a, b| {
        (a.start - target)
            .abs()
            .total_cmp(&(b.start - target).abs())
    });
    choices.truncate(4);
    choices
}

struct RestGroups<'a> {
    windows: &'a [Fade],
    spans: Vec<std::ops::Range<usize>>,
}

impl<'a> RestGroups<'a> {
    fn new(windows: &'a [Fade]) -> Self {
        let mut spans: Vec<(f32, std::ops::Range<usize>)> = Vec::new();
        for (i, &fade) in windows.iter().enumerate() {
            if let Some((end, range)) = spans.last_mut().filter(|g| fade.start <= g.0 + 1e-4) {
                *end = end.max(fade.end);
                range.end = i + 1;
            } else {
                spans.push((fade.end, i..i + 1));
            }
        }
        Self {
            windows,
            spans: spans.into_iter().map(|(_, r)| r).collect(),
        }
    }

    fn select(&self, target: f32) -> Vec<Fade> {
        let mut choices: Vec<Fade> = self
            .spans
            .iter()
            .map(|r| {
                let slice = &self.windows[r.clone()];
                // `windows` is sorted by `start`. Find the earliest element
                // minimizing `|start - target|`, matching strict `<` tie order.
                let i = slice.partition_point(|f| f.start < target);
                let left = (i > 0).then(|| {
                    let s = slice[i - 1].start;
                    let first = slice[..i].partition_point(|f| f.start < s);
                    slice[first]
                });
                let right = slice.get(i).copied();
                match (left, right) {
                    (Some(l), Some(r)) => {
                        if (r.start - target).abs() < (l.start - target).abs() {
                            r
                        } else {
                            l
                        }
                    }
                    (Some(l), None) => l,
                    (None, Some(r)) => r,
                    (None, None) => unreachable!(),
                }
            })
            .collect();
        choices.sort_by(|a, b| {
            (a.start - target)
                .abs()
                .total_cmp(&(b.start - target).abs())
        });
        choices.truncate(4);
        choices
    }
}

pub(super) fn shapes(
    windows: &mut crate::melody::Search<'_>,
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    voices: &[Vec<Fade>; 2],
    tonality: Tonality,
    n: f32,
) -> Vec<Shape> {
    let harmonic = tonality == Tonality::Compatible;
    let arrival = crate::drops::peaks(ctx.incoming)
        .iter()
        .filter(|peak| peak.0 >= p.t_in_b - 0.05 && peak.0 < p.t_end_b - 0.05)
        .map(|peak| bar_at(&p.incoming_source, peak.0))
        .fold(n, f32::min);
    let arrival_safe = crate::vocals::safe_entry(ctx.incoming, p.incoming_source.sample(arrival));
    let target = p.handoff_bar.unwrap_or(n * 0.5);
    let out_w = windows.windows(true, (target - 2., target));
    let out_n = windows.note_windows(true, (target - 2., target));
    let mut outgoing: Vec<(f32, f32)> = Vec::with_capacity(out_w.len() + out_n.len());
    outgoing.extend_from_slice(&out_w);
    outgoing.extend_from_slice(&out_n);
    // Retain different phrase endings; the final routed peak and phrase guards
    // decide whether one can exchange before a coarse section has finished.
    let mut ends: Vec<f32> = Vec::new();
    outgoing.retain(|f| {
        if ends.iter().any(|end| (*end - f.1).abs() < 0.01) {
            true
        } else if ends.len() < 6 {
            ends.push(f.1);
            true
        } else {
            false
        }
    });
    let outgoing_groups = RestGroups::new(&voices[0]);
    let mut result = Vec::new();
    for (start, end) in outgoing {
        let outgoing_voices = outgoing_groups.select(end - 1.);
        for voice_out in outgoing_voices {
            let gate = if harmonic {
                start
            } else {
                end.max(voice_out.end)
            };
            let in_w = windows.windows(false, (gate - 1., gate + 1.));
            let in_n = windows.note_windows(false, (gate - 1., gate + 1.));
            let mut incoming: Vec<(f32, f32)> = in_w
                .iter()
                .chain(in_n.iter())
                .copied()
                .filter(|f| {
                    f.0 >= p.incoming_start_bar - 0.001
                        && f.1 <= n + 0.01
                        && (harmonic || f.0 >= gate - 1.5)
                })
                .take(8)
                .collect();
            // A foreground opening can precede the nearest exchange rest.
            // Preserve distinct entrances that finish before B's first peak,
            // instead of considering only fades centred on A's melodic gate.
            if arrival < n {
                let bp_w = windows.windows(false, (arrival - 2., arrival));
                let bp_n = windows.note_windows(false, (arrival - 2., arrival));
                let mut starts = Vec::<f32>::new();
                for f in bp_w.iter().chain(bp_n.iter()).copied() {
                    if f.0 < p.incoming_start_bar - 0.001
                        || f.1 > arrival + 0.001
                        || (!harmonic && f.0 < gate - 1.5)
                        || incoming
                            .iter()
                            .any(|old| (old.0 - f.0).abs() < 0.001 && (old.1 - f.1).abs() < 0.001)
                    {
                        continue;
                    }
                    if !starts.iter().any(|s| (*s - f.0).abs() < 0.001) {
                        if starts.len() == 4 {
                            continue;
                        }
                        starts.push(f.0);
                    }
                    incoming.push(f);
                }
            }
            if !harmonic && arrival >= gate && arrival_safe {
                incoming.push((arrival, arrival));
            }
            if incoming.is_empty() {
                continue;
            }
            let voice_gate = if harmonic {
                voice_out.end
            } else {
                end.max(voice_out.end)
            };
            let first = voices[1].partition_point(|f| f.start < voice_gate - 0.001);
            let eligible: Vec<Fade> = voices[1][first..]
                .iter()
                .copied()
                .filter(|f| f.end <= n + 0.01)
                .collect();
            let incoming_groups = RestGroups::new(&eligible);
            let landed_voice = (arrival >= voice_gate && arrival_safe).then_some(Fade {
                start: arrival,
                end: arrival,
            });
            for (input_start, input_end) in incoming {
                let mut incoming_voices = incoming_groups.select(input_end);
                if let Some(landed) = landed_voice {
                    incoming_voices.push(landed);
                }
                for voice_in in incoming_voices {
                    // Rhythm may arrive before the foreground. A peak deadline
                    // is one useful anchor; the final energy check is decisive.
                    for (rhythm_out, rhythm_in) in [
                        (start, p.incoming_start_bar),
                        (input_start, (start - 4.).max(p.incoming_start_bar)),
                        (input_start, input_start),
                    ] {
                        let bass = ((end + input_start) * 0.5)
                            .min(arrival - 0.25)
                            .max(p.incoming_start_bar + 0.25);
                        result.push([
                            [
                                voice_out,
                                Fade {
                                    start: rhythm_out,
                                    end: (rhythm_out + 1.).min(n),
                                },
                                Fade { start, end },
                                Fade {
                                    start: bass - 0.25,
                                    end: bass,
                                },
                            ],
                            [
                                voice_in,
                                Fade {
                                    start: rhythm_in,
                                    end: (rhythm_in + 1.).min(n),
                                },
                                Fade {
                                    start: input_start,
                                    end: input_end,
                                },
                                Fade {
                                    start: bass,
                                    end: (bass + 0.25).min(n),
                                },
                            ],
                        ]);
                    }
                }
            }
        }
    }
    result
}
