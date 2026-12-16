//! Path-enhanced bar recurrence and mastered fade-out detection for pop,
//! K-pop, rock, country, and ambient forms whose drum/bass energy stays flat
//! across verse, chorus, and bridge changes.
use super::{quantile, Descriptor};
use mixless_protocol::BarFeature;

fn chroma_cosine(a: &[f32; 12], b: &[f32; 12]) -> Option<f32> {
    let na = a.iter().map(|v| v * v).sum::<f32>().sqrt();
    let nb = b.iter().map(|v| v * v).sum::<f32>().sqrt();
    if na < 1e-4 || nb < 1e-4 {
        return None;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    Some((dot / (na * nb)).clamp(0., 1.))
}

pub(super) struct RecurrenceSummary {
    /// Structural block-change novelty per bar index, derived from lag-diagonal
    /// recurrence transitions. Zero when pitched chroma is absent.
    pub novelty: Vec<f32>,
    /// Mean 4-bar diagonal recurrence strength per bar index (`0..=1`).
    pub strength: Vec<f32>,
}

pub(super) fn analyze(bars: &[BarFeature], data: &[Descriptor]) -> RecurrenceSummary {
    let n = bars.len();
    if n < 16
        || bars
            .iter()
            .filter(|b| b.chroma.iter().sum::<f32>() > 1e-3)
            .count()
            < 12
    {
        return RecurrenceSummary {
            novelty: vec![0.; n],
            strength: vec![0.; n],
        };
    }
    // Cap quadratic work on extreme recordings while keeping exact bar resolution
    // across normal songs (up to 320 bars ~ 10+ minutes).
    if n > 360 {
        return RecurrenceSummary {
            novelty: vec![0.; n],
            strength: vec![0.; n],
        };
    }
    // Pre-normalize bar chroma once to avoid O(n^2) repeated norm sqrt calls.
    let normed: Vec<Option<[f32; 12]>> = bars
        .iter()
        .map(|b| {
            let norm = b.chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm < 1e-4 {
                None
            } else {
                let inv = 1. / norm;
                Some(std::array::from_fn(|k| b.chroma[k] * inv))
            }
        })
        .collect();
    let pair_sim = |i: usize, j: usize| -> f32 {
        let (Some(ca), Some(cb)) = (&normed[i], &normed[j]) else {
            return 0.;
        };
        let mut dot = 0f32;
        for k in 0..12 {
            dot += ca[k] * cb[k];
        }
        let c_sim = dot.clamp(0., 1.);
        let da = &data[i];
        let db = &data[j];
        let mut sq = 0f32;
        for k in 0..7 {
            let diff = da[k] - db[k];
            sq += diff * diff;
        }
        let t_sim = (-1.8 * sq.sqrt()).exp();
        0.65 * c_sim + 0.35 * t_sim
    };

    // Process one repetition lag (>= 8) at a time in L1-resident O(n) buffers,
    // exploiting matrix symmetry (`path[i, j] == path[j, i]`) and 4-bar sliding
    // sums without allocating quadratic `sim` or `path` matrices.
    let mut strength = vec![0f32; n];
    let mut lag_diff = vec![0f32; n];
    let mut lag_norm = vec![0f32; n];
    let mut diag_sim = vec![0f32; n];
    let mut diag_path = vec![0f32; n];
    let mut row = vec![0f32; n];
    let mut win_sum = vec![0f32; n];

    for lag in 8..n {
        let len = n - lag;
        for i in 0..len {
            diag_sim[i] = pair_sim(i, i + lag);
        }
        // 4-bar diagonal path enhancement (requires at least 3 valid diagonal steps).
        for i in 0..len {
            let cnt = (len - i).min(4);
            let p = if cnt >= 3 {
                let mut sum = diag_sim[i] + diag_sim[i + 1] + diag_sim[i + 2];
                if cnt == 4 {
                    sum += diag_sim[i + 3];
                }
                sum / cnt as f32
            } else {
                0.
            };
            diag_path[i] = p;
            if p > strength[i] {
                strength[i] = p;
            }
            if p > strength[i + lag] {
                strength[i + lag] = p;
            }
        }
        // For each bar `i`, combine forward (`i + lag`) and backward (`i - lag`)
        // recurrence at this lag.
        for i in 0..n {
            let mut best = 0f32;
            if i < len {
                best = diag_path[i];
            }
            if i >= lag {
                best = best.max(diag_path[i - lag]);
            }
            row[i] = best;
        }
        // 4-bar window means `win_sum[s] = mean(row[s..s+4])`.
        if n >= 8 {
            let mut s = row[0] + row[1] + row[2] + row[3];
            win_sum[0] = s * 0.25;
            for start in 1..=n - 4 {
                s += row[start + 3] - row[start - 1];
                win_sum[start] = s * 0.25;
            }
            for at in 4..n - 4 {
                let left = win_sum[at - 4];
                let right = win_sum[at];
                if left > 0.35 || right > 0.35 {
                    lag_diff[at] += (right - left).abs();
                    lag_norm[at] += left.max(right);
                }
            }
        }
    }

    let mut novelty = vec![0f32; n];
    for at in 4..n.saturating_sub(4) {
        let mut c_left = [0f32; 12];
        let mut c_right = [0f32; 12];
        for k in 0..4 {
            for pc in 0..12 {
                c_left[pc] += bars[at - 4 + k].chroma[pc];
                c_right[pc] += bars[at + k].chroma[pc];
            }
        }
        let harm_shift = chroma_cosine(&c_left, &c_right).map_or(0., |c| (1. - c).clamp(0., 1.));
        let rec_shift = if lag_norm[at] > 1e-3 {
            (lag_diff[at] / lag_norm[at]).clamp(0., 1.)
        } else {
            0.
        };
        novelty[at] = (0.55 * rec_shift + 0.45 * (harm_shift * 1.6).min(1.))
            * (0.4 + 0.6 * harm_shift.max(rec_shift));
    }
    RecurrenceSummary { novelty, strength }
}

/// Split overly long unsegmented spans (>= 20 bars) in pop/rock/country/ambient
/// tracks using recurrence + harmonic block peaks on the 4-bar phrase grid,
/// without fragmenting an already-detected continuous driving Drop/Chorus run.
pub(super) fn supplemental_cuts(
    existing_cuts: &[usize],
    rec: &RecurrenceSummary,
    silent: &[bool],
    driving: &[bool],
    phase: usize,
) -> Vec<usize> {
    let n = rec.novelty.len();
    if n < 24 {
        return vec![];
    }
    let med = quantile(rec.novelty.iter().copied().filter(|v| *v > 0.), 0.5);
    let mad = quantile(
        rec.novelty
            .iter()
            .copied()
            .filter(|v| *v > 0.)
            .map(|v| (v - med).abs()),
        0.5,
    );
    let thresh = (med + 2.2 * mad).max(0.24);
    let mut added = Vec::new();
    for span in existing_cuts.windows(2) {
        let (lo, hi) = (span[0], span[1]);
        let len = hi.saturating_sub(lo);
        if len < 20
            || silent[lo..hi].iter().any(|s| *s)
            || driving[lo..hi].iter().filter(|v| **v).count() * 4 >= len * 3
        {
            continue;
        }
        let mut cands: Vec<usize> = (lo + 8..=hi.saturating_sub(8))
            .filter(|&i| {
                rec.novelty[i] >= thresh
                    && rec.novelty[i] >= rec.novelty[i - 1]
                    && rec.novelty[i] > rec.novelty[i + 1]
            })
            .collect();
        cands.sort_by(|&a, &b| rec.novelty[b].total_cmp(&rec.novelty[a]));
        for raw in cands {
            // Snap within ±1 bar onto the global 4-bar phrase consensus.
            let snapped = match (raw + 4 - (phase % 4)) % 4 {
                1 if raw > lo + 6 => raw - 1,
                3 if raw + 1 + 6 < hi => raw + 1,
                _ => raw,
            };
            if snapped >= lo + 8
                && snapped + 8 <= hi
                && added.iter().all(|&p: &usize| p.abs_diff(snapped) >= 8)
            {
                added.push(snapped);
            }
        }
    }
    added
}

/// Detect the start bar of a mastered fade-out outro in the final 6..=20 audible
/// bars so pop/rock/country fade-outs expose a clean multi-bar mixing exit.
pub(super) fn fade_out_start(bars: &[BarFeature], silent: &[bool], level: f32) -> Option<usize> {
    let last_audible = (0..bars.len())
        .rev()
        .find(|&i| !silent[i] && bars[i].rms >= 0.002)?;
    if last_audible < 16 || bars[last_audible].rms > level * 0.38 {
        return None;
    }
    let search_lo = last_audible.saturating_sub(18).max(8);
    let mut onset = None;
    for start in search_lo..=last_audible.saturating_sub(5) {
        let len = last_audible - start + 1;
        if !(6..=18).contains(&len) {
            continue;
        }
        let head = 0.5 * (bars[start].rms + bars[start + 1].rms);
        let tail = 0.5 * (bars[last_audible - 1].rms + bars[last_audible].rms);
        if head < level * 0.52 || tail > head * 0.48 {
            continue;
        }
        let non_increasing = bars[start..=last_audible]
            .windows(2)
            .filter(|w| w[1].rms <= w[0].rms * 1.06)
            .count();
        if non_increasing * 5 >= (len - 1) * 4 {
            onset = Some(start);
            break;
        }
    }
    onset
}
