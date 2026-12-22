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

#[derive(Clone, Copy)]
struct RestSpan {
    start: usize,
    end: usize,
    first_start: f32,
    last_start: f32,
    last_first_idx: usize,
}

struct RestGroups {
    spans: Vec<RestSpan>,
}

impl RestGroups {
    fn new() -> Self {
        Self { spans: Vec::new() }
    }

    fn rebuild(&mut self, windows: &[Fade]) {
        self.spans.clear();
        let mut group_end = f32::NEG_INFINITY;
        for (i, &fade) in windows.iter().enumerate() {
            if let Some(span) = self
                .spans
                .last_mut()
                .filter(|_| fade.start <= group_end + 1e-4)
            {
                group_end = group_end.max(fade.end);
                if fade.start != span.last_start {
                    span.last_start = fade.start;
                    span.last_first_idx = i;
                }
                span.end = i + 1;
            } else {
                group_end = fade.end;
                self.spans.push(RestSpan {
                    start: i,
                    end: i + 1,
                    first_start: fade.start,
                    last_start: fade.start,
                    last_first_idx: i,
                });
            }
        }
    }

    fn select_into(&self, windows: &[Fade], target: f32, out: &mut [Fade; 4]) -> usize {
        let mut dists = [f32::INFINITY; 4];
        let mut len = 0usize;
        // Distinct non-overlapping groups are strictly ordered by `start`, so
        // only the 4 groups left of `target`, the straddling group, and the 4
        // groups right of `target` can ever enter the top 4.
        let n_spans = self.spans.len();
        let (lo, hi) = if n_spans <= 9 {
            (0, n_spans)
        } else {
            let mid = self.spans.partition_point(|s| s.last_start < target);
            (mid.saturating_sub(4), (mid + 5).min(n_spans))
        };
        for s in &self.spans[lo..hi] {
            let picked = if target <= s.first_start {
                windows[s.start]
            } else if target >= s.last_start {
                windows[s.last_first_idx]
            } else {
                let slice = &windows[s.start..s.end];
                // `windows` is sorted by `start`. Find the earliest element
                // minimizing `|start - target|`, matching strict `<` tie order.
                let i = slice.partition_point(|f| f.start < target);
                let left = (i > 0).then(|| {
                    let st = slice[i - 1].start;
                    let first = slice[..i].partition_point(|f| f.start < st);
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
            };
            let d = (picked.start - target).abs();
            if len == 4 && d.total_cmp(&dists[3]).is_ge() {
                continue;
            }
            let mut pos = len.min(3);
            if len < 4 {
                len += 1;
            }
            while pos > 0 && d.total_cmp(&dists[pos - 1]).is_lt() {
                dists[pos] = dists[pos - 1];
                out[pos] = out[pos - 1];
                pos -= 1;
            }
            dists[pos] = d;
            out[pos] = picked;
        }
        len
    }
}

pub(super) fn for_each_shape(
    windows: &mut crate::melody::Search<'_>,
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    voices: &[&[Fade]; 2],
    tonality: Tonality,
    n: f32,
    mut visit: impl FnMut([Shape; 3]),
) {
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
    // Exact duplicate `(start, end)` entries from phrase + note windows emit
    // bit-identical shape groups that `seen` later discards. Keep first-seen order.
    let mut out_write = 0usize;
    for i in 0..outgoing.len() {
        let f = outgoing[i];
        let bits = (f.0.to_bits(), f.1.to_bits());
        if !outgoing[..out_write]
            .iter()
            .any(|g| (g.0.to_bits(), g.1.to_bits()) == bits)
        {
            outgoing[out_write] = f;
            out_write += 1;
        }
    }
    outgoing.truncate(out_write);
    if outgoing.is_empty() {
        return;
    }
    let mut outgoing_groups = RestGroups::new();
    outgoing_groups.rebuild(voices[0]);
    // Pre-filter incoming voice windows once; `voices[1]` is sorted by `start`.
    let eligible_all: Vec<Fade> = voices[1]
        .iter()
        .copied()
        .filter(|f| f.end <= n + 0.01)
        .collect();
    // Arrival melody windows depend only on `arrival`, never on `(start, end, voice_out)`.
    let arrival_windows: Vec<(f32, f32)> = if arrival < n {
        let bp_w = windows.windows(false, (arrival - 2., arrival));
        let bp_n = windows.note_windows(false, (arrival - 2., arrival));
        let mut all = Vec::with_capacity(bp_w.len() + bp_n.len());
        all.extend(
            bp_w.iter()
                .chain(bp_n.iter())
                .copied()
                .filter(|f| f.0 >= p.incoming_start_bar - 0.001 && f.1 <= arrival + 0.001),
        );
        all
    } else {
        Vec::new()
    };
    let mut incoming_groups = RestGroups::new();
    let mut prev_first: Option<usize> = None;
    let mut incoming: Vec<(f32, f32)> = Vec::with_capacity(16);
    let mut starts: Vec<f32> = Vec::with_capacity(4);
    let mut cached_out_end: Option<u32> = None;
    let mut cached_gate: Option<u32> = None;
    let mut cached_in_voice: Option<(usize, u32)> = None;
    let mut out_voice_buf = [Fade { start: 0., end: 0. }; 4];
    let mut out_voice_len = 0usize;
    let mut in_voice_buf = [Fade { start: 0., end: 0. }; 4];
    let mut in_len = 0usize;
    for (start, end) in outgoing {
        let end_bits = end.to_bits();
        if cached_out_end != Some(end_bits) {
            out_voice_len = outgoing_groups.select_into(voices[0], end - 1., &mut out_voice_buf);
            cached_out_end = Some(end_bits);
        }
        for &voice_out in &out_voice_buf[..out_voice_len] {
            let gate = if harmonic {
                start
            } else {
                end.max(voice_out.end)
            };
            let gate_bits = gate.to_bits();
            if cached_gate != Some(gate_bits) {
                let in_w = windows.windows(false, (gate - 1., gate + 1.));
                let in_n = windows.note_windows(false, (gate - 1., gate + 1.));
                incoming.clear();
                incoming.extend(
                    in_w.iter()
                        .chain(in_n.iter())
                        .copied()
                        .filter(|f| {
                            f.0 >= p.incoming_start_bar - 0.001
                                && f.1 <= n + 0.01
                                && (harmonic || f.0 >= gate - 1.5)
                        })
                        .take(8),
                );
                // A foreground opening can precede the nearest exchange rest.
                // Preserve distinct entrances that finish before B's first peak,
                // instead of considering only fades centred on A's melodic gate.
                if !arrival_windows.is_empty() {
                    starts.clear();
                    for &f in &arrival_windows {
                        if (!harmonic && f.0 < gate - 1.5)
                            || incoming.iter().any(|old| {
                                (old.0 - f.0).abs() < 0.001 && (old.1 - f.1).abs() < 0.001
                            })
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
                let mut in_write = 0usize;
                for i in 0..incoming.len() {
                    let f = incoming[i];
                    let bits = (f.0.to_bits(), f.1.to_bits());
                    if !incoming[..in_write]
                        .iter()
                        .any(|g| (g.0.to_bits(), g.1.to_bits()) == bits)
                    {
                        incoming[in_write] = f;
                        in_write += 1;
                    }
                }
                incoming.truncate(in_write);
                cached_gate = Some(gate_bits);
            }
            if incoming.is_empty() {
                continue;
            }
            let voice_gate = if harmonic {
                voice_out.end
            } else {
                end.max(voice_out.end)
            };
            let first = eligible_all.partition_point(|f| f.start < voice_gate - 0.001);
            let eligible = &eligible_all[first..];
            if prev_first != Some(first) {
                incoming_groups.rebuild(eligible);
                prev_first = Some(first);
                cached_in_voice = None;
            }
            let landed_voice = (arrival >= voice_gate && arrival_safe).then_some(Fade {
                start: arrival,
                end: arrival,
            });
            for &(input_start, input_end) in &incoming {
                let in_voice_key = (first, input_end.to_bits());
                if cached_in_voice != Some(in_voice_key) {
                    in_len = incoming_groups.select_into(eligible, input_end, &mut in_voice_buf);
                    cached_in_voice = Some(in_voice_key);
                }
                let mut voice_iter_buf = [Fade { start: 0., end: 0. }; 5];
                voice_iter_buf[..in_len].copy_from_slice(&in_voice_buf[..in_len]);
                let total_in = if let Some(landed) = landed_voice {
                    let landed_bits = (landed.start.to_bits(), landed.end.to_bits());
                    if voice_iter_buf[..in_len]
                        .iter()
                        .any(|v| (v.start.to_bits(), v.end.to_bits()) == landed_bits)
                    {
                        in_len
                    } else {
                        voice_iter_buf[in_len] = landed;
                        in_len + 1
                    }
                } else {
                    in_len
                };
                let bass = ((end + input_start) * 0.5)
                    .min(arrival - 0.25)
                    .max(p.incoming_start_bar + 0.25);
                let out_mel = Fade { start, end };
                let out_bass = Fade {
                    start: bass - 0.25,
                    end: bass,
                };
                let in_mel = Fade {
                    start: input_start,
                    end: input_end,
                };
                let in_bass = Fade {
                    start: bass,
                    end: (bass + 0.25).min(n),
                };
                let d0_a = Fade {
                    start,
                    end: (start + 1.).min(n),
                };
                let d0_b = Fade {
                    start: input_start,
                    end: (input_start + 1.).min(n),
                };
                let d1_0 = Fade {
                    start: p.incoming_start_bar,
                    end: (p.incoming_start_bar + 1.).min(n),
                };
                let r1 = (start - 4.).max(p.incoming_start_bar);
                let d1_1 = Fade {
                    start: r1,
                    end: (r1 + 1.).min(n),
                };
                let d1_2 = d0_b;
                for &voice_in in &voice_iter_buf[..total_in] {
                    // Rhythm may arrive before the foreground. A peak deadline
                    // is one useful anchor; the final energy check is decisive.
                    visit([
                        [
                            [voice_out, d0_a, out_mel, out_bass],
                            [voice_in, d1_0, in_mel, in_bass],
                        ],
                        [
                            [voice_out, d0_b, out_mel, out_bass],
                            [voice_in, d1_1, in_mel, in_bass],
                        ],
                        [
                            [voice_out, d0_b, out_mel, out_bass],
                            [voice_in, d1_2, in_mel, in_bass],
                        ],
                    ]);
                }
            }
        }
    }
}
