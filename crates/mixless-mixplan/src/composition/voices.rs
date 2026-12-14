//! Search independent vocal rests without losing the sequential alternative.
use super::Fade;

pub(super) fn pairs(
    voices: &[&[Fade]; 2],
    tonal: f32,
    _handoff: f32,
    harmonic: bool,
) -> Vec<(Fade, Fade)> {
    search(voices, tonal, harmonic, !cfg!(feature = "trace"))
}

fn search(voices: &[&[Fade]; 2], tonal: f32, harmonic: bool, bounded: bool) -> Vec<(Fade, Fade)> {
    let mut selected: Vec<(Fade, Fade)> = Vec::new();
    let v1 = voices[1];
    let global_closest = v1.partition_point(|f| f.start < tonal);
    let pick_from = |first: usize| -> Option<Fade> {
        let closest = global_closest.max(first);
        let mut best: Option<(f32, Fade)> = None;
        for idx in [first, closest.saturating_sub(1).max(first), closest] {
            if let Some(&f) = v1.get(idx) {
                let d = (f.start - tonal).abs();
                if best.is_none_or(|(bd, _)| d.total_cmp(&bd) == std::cmp::Ordering::Less) {
                    best = Some((d, f));
                }
            }
        }
        best.map(|(_, f)| f)
    };
    let best_from_zero = pick_from(0);
    // For long rests there can be thousands of frame-aligned placements.
    // Four legal sequential proposals bound the fourth-best distance.
    // The interleaved pass cannot be worse on those same four exits,
    // since its incoming rest is unconstrained. Keep every possible tie.
    let outgoing = voices[0];
    let outgoing = if bounded && outgoing.len() >= 32 {
        let mid = outgoing.partition_point(|f| f.start < tonal);
        let from = mid.saturating_sub(4);
        let mut limit = 0f32;
        for out in &outgoing[from..from + 4] {
            let first = v1.partition_point(|f| f.start < out.end - 0.001);
            let Some(input) = pick_from(first) else {
                limit = f32::INFINITY;
                break;
            };
            limit = limit.max((out.start - tonal).abs() + (input.start - tonal).abs());
        }
        let nearest = best_from_zero.map_or(0., |f| (f.start - tonal).abs());
        let lower = |f: &Fade| (f.start - tonal).abs() + nearest;
        let begin = outgoing[..mid].partition_point(|f| lower(f) > limit);
        let end = mid + outgoing[mid..].partition_point(|f| lower(f) <= limit);
        &outgoing[begin..end]
    } else {
        outgoing
    };
    // Preserve the ordinary sequential fit, then consider naturally
    // interleaved singers. Actual simultaneous voice power is checked by cost.
    for interleaved in [false, true] {
        if interleaved && !harmonic {
            continue;
        }
        // Keep the 4 smallest-distance pairs in exact stable order without
        // allocating or sorting all `voices[0].len()` candidates.
        let mut top: [(f32, (Fade, Fade)); 4] = [(
            f32::INFINITY,
            (Fade { start: 0., end: 0. }, Fade { start: 0., end: 0. }),
        ); 4];
        let mut len = 0usize;
        let held = Fade {
            start: f32::INFINITY,
            end: f32::INFINITY,
        };
        let fixed_in = if interleaved { best_from_zero } else { None };
        let mut push = |pair: (Fade, Fade)| {
            let d = (pair.0.start - tonal).abs() + (pair.1.start - tonal).abs();
            // Insert into sorted top-4 array preserving original order on ties
            // (stable sort semantics: only shift strictly greater distances).
            if len == 4 && d.total_cmp(&top[3].0) != std::cmp::Ordering::Less {
                return;
            }
            let mut pos = len.min(3);
            if len < 4 {
                len += 1;
            }
            while pos > 0 && d.total_cmp(&top[pos - 1].0) == std::cmp::Ordering::Less {
                top[pos] = top[pos - 1];
                pos -= 1;
            }
            top[pos] = (d, pair);
        };
        if interleaved {
            if let Some(input) = fixed_in {
                for &out in outgoing {
                    push((out, input));
                }
            }
        } else {
            for tonal_gated in [false, true] {
                if tonal_gated && harmonic {
                    continue;
                }
                let mut first_hint = usize::MAX;
                for &out in outgoing {
                    let threshold = if tonal_gated {
                        out.end.max(tonal)
                    } else {
                        out.end
                    };
                    let limit = threshold - 0.001;
                    if first_hint == usize::MAX
                        || first_hint > 0 && v1[first_hint - 1].start >= limit
                    {
                        first_hint = v1.partition_point(|f| f.start < limit);
                    } else {
                        while first_hint < v1.len() && v1[first_hint].start < limit {
                            first_hint += 1;
                        }
                    }
                    let input = pick_from(first_hint).unwrap_or(held);
                    push((out, input));
                }
            }
        }
        for &(_, pair) in &top[..len] {
            if !selected
                .iter()
                .any(|s| s.0.start == pair.0.start && s.1.start == pair.1.start)
            {
                selected.push(pair);
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_bound_keeps_the_full_scan_order_at_ties_and_missing_breaths() {
        let mut seed = 71u32;
        let mut generate = |count: usize| {
            let mut start = 0.;
            (0..count)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    start += ((seed >> 24) % 5) as f32 * 0.03125;
                    Fade {
                        start,
                        end: start + ((seed >> 15) % 13) as f32 * 0.0625,
                    }
                })
                .collect::<Vec<_>>()
        };
        for size in [31, 32, 33, 64, 257, 1024] {
            for count in [0, 1, 17, size, size * 2] {
                let voices: [&[Fade]; 2] = [&generate(size), &generate(count)];
                for tonal in (0..60).map(|i| i as f32 * 0.5) {
                    for harmonic in [true, false] {
                        let bits = |pairs: Vec<(Fade, Fade)>| {
                            pairs
                                .into_iter()
                                .map(|(a, b)| [a.start, a.end, b.start, b.end].map(f32::to_bits))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(
                            bits(search(&voices, tonal, harmonic, true)),
                            bits(search(&voices, tonal, harmonic, false))
                        );
                    }
                }
            }
        }
    }
}
