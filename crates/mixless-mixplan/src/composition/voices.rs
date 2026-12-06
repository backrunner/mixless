//! Search independent vocal rests without losing the sequential alternative.
use super::Fade;

pub(super) fn pairs(
    voices: &[Vec<Fade>; 2],
    tonal: f32,
    handoff: f32,
    harmonic: bool,
    manual: bool,
) -> Vec<(Fade, Fade)> {
    let mut selected: Vec<(Fade, Fade)> = Vec::new();
    let v1 = &voices[1];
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
        let fixed_in = if !harmonic && !manual {
            Some(v1.first().copied().unwrap_or(held))
        } else if interleaved {
            best_from_zero
        } else {
            None
        };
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
        if !harmonic && !manual {
            let input = fixed_in.unwrap();
            for &out in &voices[0] {
                push((out, input));
            }
        } else if interleaved {
            if let Some(input) = fixed_in {
                for &out in &voices[0] {
                    push((out, input));
                }
            }
        } else {
            let mut first_hint = 0usize;
            for &out in &voices[0] {
                let threshold = if harmonic {
                    out.end
                } else {
                    out.end.max(tonal).max(handoff)
                };
                let limit = threshold - 0.001;
                if first_hint > 0 && !(v1[first_hint - 1].start < limit) {
                    first_hint = v1.partition_point(|f| f.start < limit);
                } else {
                    while first_hint < v1.len() && v1[first_hint].start < limit {
                        first_hint += 1;
                    }
                }
                if let Some(input) = pick_from(first_hint) {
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
