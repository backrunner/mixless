//! Per-bar perceptual masking budgets and smooth C1 curves for tempo changes.
//! Concentrates BPM movement into beatless/breakdown spans while holding
//! steady-pulse drops and exposed vocals at a constant rate whenever possible.
use crate::{
    grid::Grid,
    smooth::{MAX_LOG_TEMPO_BEATLESS, MAX_LOG_TEMPO_PER_SEC},
};
use mixless_protocol::{SectionLabel as S, StemKind, TrackAnalysis};
use std::sync::{Arc, OnceLock};

/// Sampled solo recovery trajectory after `end_bar`.
pub(crate) struct SoloGlide {
    /// `(u, rate)` nodes strictly after `end_bar`.
    pub rates: Vec<(f32, f32)>,
    /// `(u, wall_sec)` nodes strictly after `end_bar`.
    pub clock: Vec<(f32, f32)>,
    /// `(u, source_delta_sec)` nodes strictly after `end_bar`.
    pub sources: Vec<(f32, f32)>,
    /// `(u, master_bpm)` nodes strictly after `end_bar`.
    pub tempo: Vec<(f32, f32)>,
    /// Bar where the active tempo movement begins (`>= end_bar`).
    pub active_start_bar: f32,
    /// Total source seconds consumed on the incoming track.
    pub source_consumed: f32,
    /// Final rate reached.
    pub final_rate: f32,
}

#[derive(Clone, Copy)]
struct BarBudget {
    start_sec: f32,
    end_sec: f32,
    max_slope: f32,
    tier: u8,
    weight: f32,
}

pub(crate) struct TrackMasking {
    bars: Vec<BarBudget>,
    fallback_slope: f32,
}

impl TrackMasking {
    pub(crate) fn cached(
        t: &TrackAnalysis,
        varispeed: bool,
        decelerating: bool,
        allow_elevated_on_quiet_groove: bool,
    ) -> Arc<Self> {
        crate::memo::tempo_masking(
            t,
            varispeed,
            decelerating,
            allow_elevated_on_quiet_groove,
            |track| {
                Self::new(
                    track,
                    varispeed,
                    decelerating,
                    allow_elevated_on_quiet_groove,
                )
            },
        )
    }

    pub(crate) fn new(
        t: &TrackAnalysis,
        varispeed: bool,
        decelerating: bool,
        allow_elevated_on_quiet_groove: bool,
    ) -> Self {
        if t.bars.is_empty() {
            return Self {
                bars: Vec::new(),
                fallback_slope: MAX_LOG_TEMPO_PER_SEC,
            };
        }
        let mut non_silent: Vec<f32> = t
            .bars
            .iter()
            .map(|b| b.rms)
            .filter(|r| r.is_finite() && *r > 0.005)
            .collect();
        let ref_rms = if non_silent.is_empty() {
            0.1
        } else {
            let idx = (non_silent.len() - 1) * 3 / 4;
            (*non_silent.select_nth_unstable_by(idx, f32::total_cmp).1).max(1e-4)
        };

        let kit_ref = t.stems.as_ref().map(|_| {
            crate::memo::kit_level(t, |track| {
                let Some(stems) = &track.stems else {
                    return 0.;
                };
                let mut levels: Vec<f32> = stems.frames.iter().map(|f| f.rms[1]).collect();
                if levels.is_empty() {
                    return 0.;
                }
                let idx = (levels.len() - 1) * 4 / 5;
                *levels.select_nth_unstable_by(idx, f32::total_cmp).1
            })
        });

        let bar_sec_est =
            t.tempo.meter_num.max(1) as f32 * 60. / t.tempo.global_bpm.clamp(20., 400.);
        let two_beats = 0.5 * bar_sec_est;
        let drop_starts: Vec<f32> = t
            .sections
            .iter()
            .filter(|s| s.label == S::Drop)
            .map(|s| s.start_sec)
            .collect();

        // Pre-merge qualifying sustained stem notes once into disjoint sorted
        // intervals so per-bar overlap checks are O(bars + notes) instead of O(bars * notes).
        let merged_held_notes: Vec<(f32, f32)> = if varispeed {
            if let Some(stems) = &t.stems {
                let mut raw: Vec<(f32, f32)> = stems
                    .notes
                    .iter()
                    .filter(|n| {
                        matches!(
                            n.stem,
                            StemKind::Vocals
                                | StemKind::Instruments
                                | StemKind::Bass
                                | StemKind::Keys
                        ) && n.confidence >= 0.6
                            && n.end_sec - n.start_sec >= two_beats
                    })
                    .map(|n| (n.start_sec, n.end_sec))
                    .collect();
                raw.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
                let mut merged: Vec<(f32, f32)> = Vec::with_capacity(raw.len());
                for (ns, ne) in raw {
                    if let Some(last) = merged.last_mut() {
                        if ns <= last.1 {
                            last.1 = last.1.max(ne);
                            continue;
                        }
                    }
                    merged.push((ns, ne));
                }
                merged
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let mut stem_cursor = 0usize;
        let mut moment_cursor = 0usize;
        let mut note_cursor = 0usize;
        let mut bars = Vec::with_capacity(t.bars.len());

        for b in &t.bars {
            let (start, end) = (b.start_sec, b.end_sec);
            if !start.is_finite() || !end.is_finite() || end <= start {
                continue;
            }
            let quiet_3db = b.rms <= ref_rms * std::f32::consts::FRAC_1_SQRT_2;
            let quiet_6db = b.rms <= ref_rms * 0.5;
            let mut vocal_risk = crate::vocals::risk(b);

            let (beatless, light_kit) = match (&t.stems, kit_ref) {
                (Some(stems), Some(kit)) if kit > 0.001 && !stems.frames.is_empty() => {
                    if stem_cursor > 0
                        && stems
                            .frames
                            .get(stem_cursor)
                            .is_some_and(|f| f.start_sec > start)
                    {
                        stem_cursor = stems.frames.partition_point(|f| f.end_sec <= start);
                    }
                    while stem_cursor < stems.frames.len()
                        && stems.frames[stem_cursor].end_sec <= start
                    {
                        stem_cursor += 1;
                    }
                    let mut idx = stem_cursor;
                    let (mut kit_sum, mut vox_max, mut count) = (0f32, 0f32, 0usize);
                    while idx < stems.frames.len() && stems.frames[idx].start_sec < end {
                        kit_sum += stems.frames[idx].rms[1];
                        vox_max = vox_max.max(stems.frames[idx].vocal_activity);
                        count += 1;
                        idx += 1;
                    }
                    if count > 0 {
                        let mean_kit = kit_sum / count as f32;
                        vocal_risk = vocal_risk.max(vox_max * 0.85);
                        (mean_kit < kit * 0.20, mean_kit < kit * 0.45)
                    } else {
                        (
                            b.kick_salience < 0.30 && b.hat_salience < 0.50,
                            b.kick_salience < 0.45,
                        )
                    }
                }
                _ => (
                    b.kick_salience < 0.30 && b.hat_salience < 0.50,
                    b.kick_salience < 0.45,
                ),
            };

            let vocal_clear = vocal_risk < 0.32;
            let vocal_heavy = vocal_risk >= 0.55;

            let held_pitched = if varispeed {
                if moment_cursor > 0
                    && t.moments
                        .get(moment_cursor)
                        .is_some_and(|m| m.start_sec > start)
                {
                    moment_cursor = t.moments.partition_point(|m| m.end_sec <= start);
                }
                while moment_cursor < t.moments.len() && t.moments[moment_cursor].end_sec <= start {
                    moment_cursor += 1;
                }
                let mut m_idx = moment_cursor;
                let mut sustained = 0f32;
                let mut moment_held = false;
                while m_idx < t.moments.len() && t.moments[m_idx].start_sec < end {
                    let m = &t.moments[m_idx];
                    if m.pitch_midi.is_some() && m.sustain >= 0.7 {
                        sustained += m.end_sec.min(end) - m.start_sec.max(start);
                        if sustained >= two_beats {
                            moment_held = true;
                            break;
                        }
                    } else {
                        sustained = 0.;
                    }
                    m_idx += 1;
                }
                let stem_held = if merged_held_notes.is_empty() {
                    false
                } else {
                    if note_cursor > 0
                        && merged_held_notes
                            .get(note_cursor)
                            .is_some_and(|&(ns, _)| ns > start)
                    {
                        note_cursor = merged_held_notes.partition_point(|&(_, ne)| ne <= start);
                    }
                    while note_cursor < merged_held_notes.len()
                        && merged_held_notes[note_cursor].1 <= start
                    {
                        note_cursor += 1;
                    }
                    merged_held_notes
                        .get(note_cursor)
                        .is_some_and(|&(ns, _)| ns < end)
                };
                moment_held || stem_held
            } else {
                false
            };

            let pre_drop_decel = decelerating
                && matches!(b.section, S::BuildUp | S::Break | S::Breakdown)
                && drop_starts
                    .iter()
                    .any(|&ds| end > ds - 2.1 * bar_sec_est && start < ds - 0.02);

            let is_break_label = matches!(
                b.section,
                S::Break | S::Breakdown | S::Bridge | S::Intro | S::Outro
            );

            let (max_slope, tier, weight) = if varispeed {
                if pre_drop_decel || !vocal_clear || held_pitched {
                    (
                        MAX_LOG_TEMPO_PER_SEC,
                        4,
                        if vocal_heavy { 0.04 } else { 0.12 },
                    )
                } else if beatless {
                    // Unlocked tempo changes are pitch bends even without
                    // drums. Prefer these windows without raising the ceiling.
                    (MAX_LOG_TEMPO_PER_SEC, 1, 16.0)
                } else if is_break_label && (light_kit || quiet_3db) {
                    (MAX_LOG_TEMPO_PER_SEC, 2, 6.0)
                } else {
                    (MAX_LOG_TEMPO_PER_SEC, 4, 0.25)
                }
            } else if pre_drop_decel {
                (0.0025, 4, 0.04)
            } else if beatless && vocal_clear {
                let slope = if allow_elevated_on_quiet_groove {
                    0.0125
                } else {
                    MAX_LOG_TEMPO_BEATLESS
                };
                (
                    slope,
                    1,
                    if quiet_3db || is_break_label {
                        24.0
                    } else {
                        18.0
                    },
                )
            } else if (beatless && !vocal_heavy)
                || (light_kit && vocal_clear && (is_break_label || quiet_3db))
            {
                let slope = if allow_elevated_on_quiet_groove {
                    0.0090
                } else {
                    MAX_LOG_TEMPO_PER_SEC
                };
                (slope, 2, 14.0)
            } else if is_break_label && quiet_3db && !vocal_heavy {
                let slope = if allow_elevated_on_quiet_groove {
                    if quiet_6db {
                        0.0075
                    } else {
                        MAX_LOG_TEMPO_BEATLESS
                    }
                } else {
                    MAX_LOG_TEMPO_PER_SEC
                };
                (slope, 2, 9.0)
            } else if is_break_label && !vocal_heavy {
                // Driving beat inside an Intro/Outro/Break keeps the conservative
                // drum slope ceiling, while still outranking an active Drop/Chorus
                // for scheduling priority.
                (MAX_LOG_TEMPO_PER_SEC, 2, 5.0)
            } else if b.section == S::BuildUp || (quiet_3db && !vocal_heavy) {
                let slope = if allow_elevated_on_quiet_groove && light_kit && vocal_clear {
                    0.0050
                } else {
                    MAX_LOG_TEMPO_PER_SEC
                };
                (slope, 3, if vocal_clear { 2.5 } else { 1.4 })
            } else {
                (
                    MAX_LOG_TEMPO_PER_SEC,
                    4,
                    if vocal_heavy { 0.04 } else { 0.08 },
                )
            };

            bars.push(BarBudget {
                start_sec: start,
                end_sec: end,
                max_slope,
                tier,
                weight,
            });
        }

        Self {
            bars,
            fallback_slope: MAX_LOG_TEMPO_PER_SEC,
        }
    }

    #[inline]
    pub(crate) fn at_hint(&self, hint: &mut usize, sec: f32) -> (f32, u8, f32) {
        if self.bars.is_empty() {
            return (self.fallback_slope, 4, 1.0);
        }
        let mut i = (*hint).min(self.bars.len() - 1);
        if sec < self.bars[i].start_sec {
            i = self.bars.partition_point(|b| b.end_sec <= sec);
        } else {
            while i < self.bars.len() && self.bars[i].end_sec <= sec {
                i += 1;
            }
        }
        let clamped = i.min(self.bars.len() - 1);
        *hint = clamped;
        let b = &self.bars[clamped];
        (b.max_slope, b.tier, b.weight)
    }
}

/// Smooth a discrete cell allocation with a normalized Hann kernel of half-width `radius`.
/// Preserves exact total sum and guarantees zero endpoints when `alloc` has `radius` zero
/// padding at its ends.
fn smooth_hann(alloc: &[f32], radius: usize) -> Vec<f32> {
    let n = alloc.len();
    if n == 0 || radius == 0 {
        return alloc.to_vec();
    }
    let build_kernel = |r: usize| -> Vec<f32> {
        let mut kernel = Vec::with_capacity(2 * r + 1);
        let denom = (r + 1) as f32;
        let mut ksum = 0f32;
        for d in -(r as isize)..=(r as isize) {
            let w = 0.5 * (1. + (std::f32::consts::PI * d as f32 / denom).cos());
            kernel.push(w);
            ksum += w;
        }
        for w in &mut kernel {
            *w /= ksum;
        }
        kernel
    };
    static SMALL_KERNELS: OnceLock<[[f32; 9]; 4]> = OnceLock::new();
    let owned_kernel;
    let kernel: &[f32] = if radius <= 4 {
        let table = SMALL_KERNELS.get_or_init(|| {
            let mut out = [[0f32; 9]; 4];
            for r in 1..=4 {
                let k = build_kernel(r);
                out[r - 1][..k.len()].copy_from_slice(&k);
            }
            out
        });
        &table[radius - 1][..2 * radius + 1]
    } else {
        owned_kernel = build_kernel(radius);
        &owned_kernel
    };
    let mut out = vec![0f32; n];
    for (idx, &val) in alloc.iter().enumerate() {
        if val <= 0. {
            continue;
        }
        for (ki, &kw) in kernel.iter().enumerate() {
            let target = idx as isize + ki as isize - radius as isize;
            if target >= 0 && (target as usize) < n {
                out[target as usize] += val * kw;
            }
        }
    }
    let raw_sum: f32 = alloc.iter().sum();
    let out_sum: f32 = out.iter().sum();
    if raw_sum > 1e-8 && out_sum > 1e-8 {
        let scale = raw_sum / out_sum;
        for v in &mut out {
            *v *= scale;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AllocMode {
    /// Solo tempo recovery after overlap ends: penalize long silent deferrals across
    /// active sections, allow immediate pre-Drop `Tier <= 3` builds, and finish within
    /// the earliest sufficient prefix instead of scattering across multiple drops.
    SoloRecovery { cells_per_bar_x10: u16 },
    /// Joint two-deck overlap curve over a fixed `n`-bar blend window.
    Overlap,
    /// Outgoing solo preparation immediately preceding `join_beat`.
    OutgoingPrep,
}

/// Allocate `needed_change` across cells `(cap, tier, weight)` with `pad` zero-margin
/// cells on both ends of every active window so Hann smoothing never leaks outside
/// the window or exceeds local slope ceilings.
fn allocate_cells(
    caps: &[f32],
    tiers: &[u8],
    weights: &[f32],
    needed_change: f32,
    pad: usize,
    mode: AllocMode,
) -> Vec<f32> {
    let prefer_late = matches!(mode, AllocMode::OutgoingPrep);
    let solo_cpb = match mode {
        AllocMode::SoloRecovery { cells_per_bar_x10 } => {
            Some((cells_per_bar_x10 as f32 * 0.1).max(1.))
        }
        _ => None,
    };
    let n = caps.len();
    let mut alloc = vec![0f32; n];
    if n <= 2 * pad || needed_change <= 1e-7 {
        return alloc;
    }
    // Bound each cell by the minimum capacity across its `[k - pad, k + pad]`
    // Hann kernel support so smoothing never spills high Breakdown slope into an
    // adjacent Drop or pre-drop deceleration guard.
    let mut stack_caps = [0f32; 256];
    let mut heap_caps = Vec::new();
    let safe_caps: &mut [f32] = if n <= stack_caps.len() {
        &mut stack_caps[..n]
    } else {
        heap_caps.resize(n, 0.);
        &mut heap_caps
    };
    for k in 0..n {
        let lo = k.saturating_sub(pad);
        let hi = (k + pad).min(n - 1);
        let mut m = f32::INFINITY;
        for &c in &caps[lo..=hi] {
            if c < m {
                m = c;
            }
        }
        safe_caps[k] = m;
    }
    let caps: &[f32] = safe_caps;
    let min_run = (2 * pad + 2).max(4);

    // First try a single compact contiguous Tier <= 2 window that holds the entire move.
    let mut best_window: Option<(f32, usize, usize)> = None;
    // In solo recovery, if the incoming deck is already inside a masked `Tier <= 3`
    // build/groove right as the overlap ends, allow finishing there immediately
    // before the upcoming `Tier 4` Drop rather than waiting across the entire Drop.
    if let Some(_cpb) = solo_cpb {
        if tiers[0] <= 3 {
            let run_end = tiers.iter().position(|&t| t > 3).unwrap_or(n);
            if run_end >= min_run {
                let mut sum = 0f32;
                let mut chosen_hi = None;
                for k in pad..run_end - pad {
                    sum += caps[k];
                    if sum >= needed_change && (k + 1 + pad) >= min_run {
                        chosen_hi = Some(k + 1 + pad);
                        break;
                    }
                }
                if let Some(w_hi) = chosen_hi {
                    let tier_mean =
                        tiers[..w_hi].iter().map(|&t| t as f32).sum::<f32>() / w_hi as f32;
                    best_window = Some((tier_mean, 0, w_hi));
                }
            }
        }
    }
    let mut i = 0;
    while i < n {
        if tiers[i] <= 2 {
            let run_start = i;
            while i < n && tiers[i] <= 2 {
                i += 1;
            }
            let run_end = i;
            if run_end - run_start >= min_run {
                // Find shortest sufficient sub-window inside `[run_start, run_end]`.
                if prefer_late {
                    let mut sum = 0f32;
                    let inner_hi = run_end - pad;
                    let mut chosen_lo = None;
                    for k in (run_start + pad..inner_hi).rev() {
                        sum += caps[k];
                        if sum >= needed_change && run_end - (k - pad) >= min_run {
                            chosen_lo = Some(k - pad);
                            break;
                        }
                    }
                    if let Some(w_lo) = chosen_lo {
                        let tier_mean = tiers[w_lo..run_end].iter().map(|&t| t as f32).sum::<f32>()
                            / (run_end - w_lo) as f32;
                        let delay_cells = (n - run_end) as f32;
                        let score = tier_mean + 0.003 * delay_cells;
                        if best_window.is_none_or(|(b, _, _)| score < b) {
                            best_window = Some((score, w_lo, run_end));
                        }
                    }
                } else {
                    let mut sum = 0f32;
                    let inner_lo = run_start + pad;
                    let mut chosen_hi = None;
                    for k in inner_lo..run_end - pad {
                        sum += caps[k];
                        if sum >= needed_change && (k + 1 + pad) - run_start >= min_run {
                            chosen_hi = Some(k + 1 + pad);
                            break;
                        }
                    }
                    if let Some(w_hi) = chosen_hi {
                        let tier_mean = tiers[run_start..w_hi]
                            .iter()
                            .map(|&t| t as f32)
                            .sum::<f32>()
                            / (w_hi - run_start) as f32;
                        let score = if let Some(cpb) = solo_cpb {
                            tier_mean + 0.08 * (run_start as f32 / cpb)
                        } else {
                            tier_mean + 0.003 * (run_start as f32)
                        };
                        if best_window.is_none_or(|(b, _, _)| score < b) {
                            best_window = Some((score, run_start, w_hi));
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }

    if let Some((_, w_lo, w_hi)) = best_window {
        let inner = w_lo + pad..w_hi - pad;
        let total_cap: f32 = inner.clone().map(|k| caps[k]).sum();
        if total_cap >= needed_change && total_cap > 1e-8 {
            let ratio = (needed_change / total_cap).min(1.0);
            for k in inner {
                alloc[k] = caps[k] * ratio;
            }
            return smooth_hann(&alloc, pad);
        }
    }

    // In solo recovery, bound multi-tier allocation to the earliest prefix whose
    // `Tier <= 3` runs already cover `needed_change` so a partial glide never leaks
    // across an intermediate Drop/Chorus into a second Breakdown far downstream.
    let active_n = if solo_cpb.is_some() {
        let mut acc = 0f32;
        let mut bound = n;
        let mut j = 0;
        while j < n {
            if tiers[j] <= 3 {
                let s = j;
                while j < n && tiers[j] <= 3 {
                    j += 1;
                }
                let e = j;
                if e - s >= min_run {
                    for k in s + pad..e - pad {
                        acc += caps[k];
                        if acc >= needed_change {
                            bound = (k + 1 + pad).min(n);
                            break;
                        }
                    }
                }
                if acc >= needed_change {
                    break;
                }
            } else {
                j += 1;
            }
        }
        bound
    } else {
        n
    };

    // Multi-tier bounded water-filling across Tier 1 -> 2 -> 3 -> 4.
    let mut rem = needed_change;
    let mut eligible = Vec::with_capacity(active_n);
    for target_tier in 1..=4u8 {
        if rem <= 1e-7 {
            break;
        }
        // Eligible inner indices: must have `pad` neighbours of `tier <= target_tier`
        // (or for fallback tier 4, simply within `[pad, active_n - pad)`).
        eligible.clear();
        if target_tier == 4 {
            for k in pad..active_n.saturating_sub(pad) {
                if caps[k] > alloc[k] + 1e-8 {
                    eligible.push(k);
                }
            }
        } else {
            let mut j = 0;
            while j < active_n {
                if tiers[j] <= target_tier {
                    let s = j;
                    while j < active_n && tiers[j] <= target_tier {
                        j += 1;
                    }
                    let e = j;
                    if e - s >= min_run {
                        for k in s + pad..e - pad {
                            if tiers[k] == target_tier && caps[k] > alloc[k] + 1e-8 {
                                eligible.push(k);
                            }
                        }
                    }
                } else {
                    j += 1;
                }
            }
        }
        if eligible.is_empty() {
            continue;
        }
        let avail: f32 = eligible.iter().map(|&k| (caps[k] - alloc[k]).max(0.)).sum();
        if avail <= rem + 1e-7 {
            for &k in &eligible {
                let add = (caps[k] - alloc[k]).max(0.);
                alloc[k] += add;
                rem = (rem - add).max(0.);
            }
        } else if target_tier == 4 || solo_cpb.is_some() {
            // In fallback Tier 4, consume greedily from start (or end if `prefer_late`)
            // so the unmasked glide finishes as early as allowed instead of stretching
            // across the entire remaining song.
            if prefer_late {
                for &k in eligible.iter().rev() {
                    if rem <= 1e-7 {
                        break;
                    }
                    let add = (caps[k] - alloc[k]).max(0.).min(rem);
                    alloc[k] += add;
                    rem -= add;
                }
            } else {
                for &k in &eligible {
                    if rem <= 1e-7 {
                        break;
                    }
                    let add = (caps[k] - alloc[k]).max(0.).min(rem);
                    alloc[k] += add;
                    rem -= add;
                }
            }
        } else {
            // Weighted water-filling within the tier.
            for _ in 0..4 {
                if rem <= 1e-7 {
                    break;
                }
                let w_sum: f32 = eligible
                    .iter()
                    .filter(|&&k| caps[k] > alloc[k] + 1e-8)
                    .map(|&k| weights[k] * (caps[k] - alloc[k]))
                    .sum();
                if w_sum <= 1e-9 {
                    break;
                }
                let mut progressed = 0f32;
                for &k in &eligible {
                    let room = (caps[k] - alloc[k]).max(0.);
                    if room <= 1e-8 {
                        continue;
                    }
                    let share = (rem * weights[k] * room / w_sum).min(room);
                    alloc[k] += share;
                    progressed += share;
                }
                rem = (rem - progressed).max(0.);
                if progressed <= 1e-8 {
                    break;
                }
            }
            if rem > 1e-7 {
                for &k in &eligible {
                    if rem <= 1e-7 {
                        break;
                    }
                    let add = (caps[k] - alloc[k]).max(0.).min(rem);
                    alloc[k] += add;
                    rem -= add;
                }
            }
        }
    }

    smooth_hann(&alloc, pad)
}

/// Plan a solo tempo recovery on `b` starting at `(end_bar, wall_start, start_src)`
/// within `[start_src, max_end_src]` and at most `max_wall_sec` of wall duration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_solo_recovery(
    b: &TrackAnalysis,
    end_bar: f32,
    wall_start: f32,
    start_src: f32,
    max_end_src: f32,
    held: f32,
    goal: f32,
    max_wall_sec: f32,
    varispeed: bool,
    min_change: f32,
) -> Option<SoloGlide> {
    let avail_src = (max_end_src - start_src).min(max_wall_sec * held.min(goal));
    if avail_src <= 0.25 || max_wall_sec <= 0.25 {
        return None;
    }
    let desired_signed = (goal / held).ln();
    let desired_abs = desired_signed.abs();
    if desired_abs < min_change {
        return None;
    }
    let decelerating = desired_signed < 0.;
    let masking = TrackMasking::cached(b, varispeed, decelerating, true);
    let g = Grid(b);
    let base_bpm = g.bpm(g.beat(start_src)).clamp(20., 400.);
    let mut canonical_bpm = base_bpm;
    while canonical_bpm < 100. {
        canonical_bpm *= 2.;
    }
    while canonical_bpm >= 200. {
        canonical_bpm *= 0.5;
    }
    let bar_src = (g.meter() * 60. / canonical_bpm).max(0.4);
    // 8 cells per bar (~0.125 bar), bounded for long tracks.
    let cell_src = (bar_src / 8.).clamp(0.10, 0.50);
    let n_cells = ((avail_src / cell_src).floor() as usize).max(6);
    let ds = avail_src / n_cells as f32;
    let pad = ((0.5 * bar_src / ds).round() as usize).clamp(1, (n_cells / 4).max(1));

    let rate_hi = held.max(goal);
    let safety = 0.90;
    let mut hint = 0usize;
    let mut caps = Vec::with_capacity(n_cells);
    let mut tiers = Vec::with_capacity(n_cells);
    let mut weights = Vec::with_capacity(n_cells);
    let mut slopes = Vec::with_capacity(n_cells);

    for k in 0..n_cells {
        let mid_sec = start_src + (k as f32 + 0.5) * ds;
        let (sigma, tier, weight) = masking.at_hint(&mut hint, mid_sec);
        let dt_min = ds / rate_hi;
        caps.push(safety * sigma * dt_min);
        tiers.push(tier);
        weights.push(weight);
        slopes.push(sigma);
    }

    let cells_per_bar_x10 = ((bar_src / ds.max(1e-3)) * 10.).round().clamp(10., 640.) as u16;
    let mut deltas = allocate_cells(
        &caps,
        &tiers,
        &weights,
        desired_abs,
        pad,
        AllocMode::SoloRecovery { cells_per_bar_x10 },
    );
    // Trim trailing zero suffix so the plan finishes immediately once settled.
    let last_active = deltas.iter().rposition(|&d| d > 1e-8)?;
    deltas.truncate(last_active + 1);
    let achieved: f32 = deltas.iter().sum();
    if achieved < min_change {
        return None;
    }
    let first_active = deltas.iter().position(|&d| d > 1e-8).unwrap_or(0);
    let sign = desired_signed.signum();

    let mut rates = Vec::with_capacity(deltas.len());
    let mut clock = Vec::with_capacity(deltas.len());
    let mut sources = Vec::with_capacity(deltas.len());
    let mut tempo = Vec::with_capacity(deltas.len());

    let mut prev_rate = held;
    let mut source = 0f64;
    let mut wall = 0f64;
    let mut u = end_bar as f64;
    let mut last_u = end_bar;
    let mut last_wall = wall_start;
    let mut last_src = 0f32;
    let mut active_start_bar = None;

    for (k, &d_abs) in deltas.iter().enumerate() {
        // Estimate step dt with `prev_rate` to enforce strict instantaneous slope bound.
        let est_rate = (prev_rate * (0.5 * sign * d_abs).exp()).clamp(0.5, 2.0);
        let est_dt = ds / est_rate;
        let max_d = slopes[k] * est_dt * 0.98;
        let d_clamped = d_abs.min(max_d);
        let next_rate = (prev_rate * (sign * d_clamped).exp()).clamp(0.5, 2.0);
        let dt = 2. * ds as f64 / (prev_rate as f64 + next_rate as f64);
        if wall + dt > max_wall_sec as f64 + 1e-4 {
            break;
        }
        if k == first_active {
            active_start_bar = Some(u as f32);
        }
        let mid_src = start_src + source as f32 + 0.5 * ds;
        let local_bpm = g.bpm(g.beat(mid_src)).clamp(20., 400.);
        let du = ((ds * local_bpm) / (60. * g.meter())).max(1e-4) as f64;
        source += ds as f64;
        wall += dt;
        u += du;
        let u_f32 = u as f32;
        let wall_f32 = (wall_start as f64 + wall) as f32;
        let src_f32 = source as f32;
        // Guarantee strict f32 monotonicity for `DensePlan::compile` even at large offsets.
        if u_f32 <= last_u || wall_f32 <= last_wall || src_f32 <= last_src + 5e-4 {
            prev_rate = next_rate;
            continue;
        }
        let end_bpm = g.bpm(g.beat(start_src + src_f32)) * next_rate;
        rates.push((u_f32, next_rate));
        clock.push((u_f32, wall_f32));
        sources.push((u_f32, src_f32));
        tempo.push((u_f32, end_bpm));
        last_u = u_f32;
        last_wall = wall_f32;
        last_src = src_f32;
        prev_rate = next_rate;
    }

    if rates.is_empty() || (prev_rate / held).ln().abs() < min_change {
        return None;
    }

    // Only locked playback may retain part of a tempo correction.
    // A partial unlocked glide leaves B between semitones.
    if varispeed && (prev_rate / goal - 1.).abs() > 1e-5 {
        return None;
    }
    Some(SoloGlide {
        rates,
        clock,
        sources,
        tempo,
        active_start_bar: active_start_bar.unwrap_or(end_bar).min(last_u),
        source_consumed: last_src,
        final_rate: prev_rate,
    })
}

/// Compact representation of a monotonic outgoing preparation progress curve
/// on an 8-cell/bar grid, evaluated on demand onto the 64-step/bar clock loop.
pub(crate) struct PrepCurve {
    cell_cum: Vec<f32>,
    change: f32,
    n_cells: usize,
    total_steps: usize,
    masking: Arc<TrackMasking>,
}

impl PrepCurve {
    #[inline]
    pub(crate) fn progress_at(&self, j: usize) -> f32 {
        if j == 0 {
            return 0.;
        }
        if j >= self.total_steps {
            return 1.;
        }
        if self.change <= 1e-6 {
            return (j as f32 / self.total_steps as f32).clamp(0., 1.);
        }
        let ci = (j >> 3).min(self.n_cells - 1);
        let c0 = self.cell_cum[ci];
        let c1 = self.cell_cum[ci + 1];
        if c0 == c1 {
            return c0.clamp(0., 1.);
        }
        let frac = (j as f32 * 0.125 - ci as f32).clamp(0., 1.);
        (c0 + frac * (c1 - c0)).clamp(0., 1.)
    }

    #[inline]
    pub(crate) fn limit_at(&self, hint: &mut usize, sec: f32) -> f32 {
        self.masking.at_hint(hint, sec).0
    }
}

/// Compact representation of a joint-overlap progress curve on an 8-cell/bar
/// grid, evaluated on demand inside `timing::prepare` without redundant `Grid::sec` sweeps.
pub(crate) struct OverlapCurve {
    cell_cum: Vec<f32>,
    change: f32,
    n_cells: usize,
    total_steps: usize,
    mask_a: Arc<TrackMasking>,
    mask_b: Arc<TrackMasking>,
}

impl OverlapCurve {
    #[inline]
    pub(crate) fn progress_at(&self, j: usize) -> f32 {
        if j == 0 {
            return 0.;
        }
        if j >= self.total_steps {
            return 1.;
        }
        if self.change <= 1e-6 {
            return (j as f32 / self.total_steps as f32).clamp(0., 1.);
        }
        let ci = (j >> 3).min(self.n_cells - 1);
        let c0 = self.cell_cum[ci];
        let c1 = self.cell_cum[ci + 1];
        if c0 == c1 {
            return c0.clamp(0., 1.);
        }
        let frac = (j as f32 * 0.125 - ci as f32).clamp(0., 1.);
        (c0 + frac * (c1 - c0)).clamp(0., 1.)
    }

    #[inline]
    pub(crate) fn limit_at(&self, la: &mut usize, lb: &mut usize, ta: f32, tb: f32) -> f32 {
        self.mask_a
            .at_hint(la, ta)
            .0
            .min(self.mask_b.at_hint(lb, tb).0)
    }
}

/// Find the minimum whole number of outgoing bars before `join_beat` whose
/// integrated masking capacity covers `needed_change`.
pub(crate) fn needed_prep_bars(
    a: &TrackAnalysis,
    join_beat: f32,
    rate_start: f32,
    rate_target: f32,
) -> Option<f32> {
    let change = (rate_target / rate_start).ln().abs();
    if change <= 1e-6 {
        return Some(1.);
    }
    crate::memo::prep_bars(
        a,
        [
            join_beat.to_bits(),
            rate_start.to_bits(),
            rate_target.to_bits(),
        ],
        || needed_prep_bars_uncached(a, join_beat, rate_start, rate_target, change),
    )
}

fn needed_prep_bars_uncached(
    a: &TrackAnalysis,
    join_beat: f32,
    rate_start: f32,
    rate_target: f32,
    change: f32,
) -> Option<f32> {
    let ga = Grid(a);
    let meter = ga.meter();
    let max_bars = (join_beat / meter).floor() as usize;
    if max_bars == 0 {
        return None;
    }
    let masking = TrackMasking::cached(a, false, rate_target < rate_start, true);
    let rate_hi = rate_start.max(rate_target);
    let exact_binary = join_beat.is_finite()
        && (0. ..=65536.).contains(&join_beat)
        && join_beat.fract() == 0.
        && meter.is_finite()
        && (1. ..=16.).contains(&meter)
        && meter.fract() == 0.;
    let mut bar_cells: Vec<([(f32, u8, f32); 8], bool)> = Vec::new();
    let mut caps = Vec::new();
    let mut tiers = Vec::new();
    let mut weights = Vec::new();
    let mut hint = 0usize;
    let mut raw_sum = 0f32;
    let mut s_hi = ga.sec(join_beat);
    for k in 1..=max_bars.min(128) {
        let b_lo = join_beat - k as f32 * meter;
        let s_lo = ga.sec(b_lo);
        if s_hi <= s_lo {
            return None;
        }
        let (sigma, _, _) = masking.at_hint(&mut hint, 0.5 * (s_lo + s_hi));
        let dt_min = (s_hi - s_lo) / rate_hi;
        raw_sum += 0.88 * sigma * dt_min;
        s_hi = s_lo;
        // With 0.5-bar cosine tapers at both ends of a `k`-bar window, effective
        // usable capacity is approximately `(k - 1) / k` of the raw sum for `k >= 2`
        // (and `0.5` for `k == 1`).
        let usable = if k == 1 {
            0.5 * raw_sum
        } else {
            raw_sum * (k as f32 - 1.) / k as f32
        };
        if usable >= change {
            if exact_binary {
                while bar_cells.len() < k {
                    let m = bar_cells.len();
                    let b_start = join_beat - (m + 1) as f32 * meter;
                    let mut s0 = ga.sec(b_start);
                    let mut bar_hint = 0usize;
                    let mut cells = [(0f32, 0u8, 0f32); 8];
                    let mut ok = true;
                    for (sub, cell) in cells.iter_mut().enumerate() {
                        let s1 = ga.sec(b_start + ((sub + 1) as f32 / 8.) * meter);
                        if s1 <= s0 {
                            ok = false;
                            break;
                        }
                        let (sig, tier, weight) = masking.at_hint(&mut bar_hint, 0.5 * (s0 + s1));
                        let cap = 0.90 * sig * (s1 - s0) / rate_hi;
                        *cell = (cap, tier, weight);
                        s0 = s1;
                    }
                    bar_cells.push((cells, ok));
                }
                if bar_cells.iter().any(|&(_, ok)| !ok) {
                    return None;
                }
                let n_cells = k * 8;
                let pad = 4.min((n_cells / 4).max(1));
                caps.clear();
                tiers.clear();
                weights.clear();
                caps.reserve(n_cells);
                tiers.reserve(n_cells);
                weights.reserve(n_cells);
                let mut inner_cap_sum = 0f32;
                let mut c = 0usize;
                for &(cells, _) in bar_cells.iter().rev() {
                    for (cap, tier, weight) in cells {
                        if c >= pad && c < n_cells - pad {
                            inner_cap_sum += cap;
                        }
                        caps.push(cap);
                        tiers.push(tier);
                        weights.push(weight);
                        c += 1;
                    }
                }
                if inner_cap_sum >= change * 0.985 {
                    let deltas = allocate_cells(
                        &caps,
                        &tiers,
                        &weights,
                        change,
                        pad,
                        AllocMode::OutgoingPrep,
                    );
                    let sum: f32 = deltas.iter().sum();
                    if sum >= change * 0.99 {
                        return Some(k as f32);
                    }
                }
            } else if prep_curve_deltas(a, &masking, b_lo, k as f32, rate_start, rate_target)
                .is_some()
            {
                return Some(k as f32);
            }
        }
    }
    None
}

fn prep_curve_deltas(
    a: &TrackAnalysis,
    masking: &TrackMasking,
    begin_beat: f32,
    bars: f32,
    rate_start: f32,
    rate_target: f32,
) -> Option<(Vec<f32>, f32, f32, usize, usize)> {
    let bars_usize = bars.round() as usize;
    let total_steps = bars_usize * 64;
    if total_steps == 0 {
        return None;
    }
    let change = (rate_target / rate_start).ln().abs();
    let ga = Grid(a);
    let meter = ga.meter();
    let n_cells = bars_usize * 8;
    let pad = 4.min((n_cells / 4).max(1));
    let rate_hi = rate_start.max(rate_target);
    let mut hint = 0usize;
    let mut caps = Vec::with_capacity(n_cells);
    let mut tiers = Vec::with_capacity(n_cells);
    let mut weights = Vec::with_capacity(n_cells);
    let mut inner_cap_sum = 0f32;
    let mut s0 = ga.sec(begin_beat);

    for c in 0..n_cells {
        let u1 = (c + 1) as f32 / 8.;
        let s1 = ga.sec(begin_beat + u1 * meter);
        if s1 <= s0 {
            return None;
        }
        let (sigma, tier, weight) = masking.at_hint(&mut hint, 0.5 * (s0 + s1));
        let cap = 0.90 * sigma * (s1 - s0) / rate_hi;
        if c >= pad && c < n_cells - pad {
            inner_cap_sum += cap;
        }
        caps.push(cap);
        tiers.push(tier);
        weights.push(weight);
        s0 = s1;
    }

    if change > 1e-6 && inner_cap_sum < change * 0.985 {
        return None;
    }

    let deltas = allocate_cells(
        &caps,
        &tiers,
        &weights,
        change,
        pad,
        AllocMode::OutgoingPrep,
    );
    let sum: f32 = deltas.iter().sum();
    if change > 1e-6 && sum < change * 0.99 {
        return None;
    }
    Some((deltas, sum, change, n_cells, total_steps))
}

/// Build a compact monotonic progress curve for outgoing tempo preparation.
pub(crate) fn prep_curve(
    a: &TrackAnalysis,
    begin_beat: f32,
    bars: f32,
    rate_start: f32,
    rate_target: f32,
) -> Option<PrepCurve> {
    let masking = TrackMasking::cached(a, false, rate_target < rate_start, true);
    let (deltas, sum, change, n_cells, total_steps) =
        prep_curve_deltas(a, &masking, begin_beat, bars, rate_start, rate_target)?;

    let mut cell_cum = Vec::with_capacity(n_cells + 1);
    cell_cum.push(0f32);
    let mut acc = 0f32;
    let norm = sum.max(1e-8);
    for &d in &deltas {
        acc += d / norm;
        cell_cum.push(acc.min(1.0));
    }
    if let Some(last) = cell_cum.last_mut() {
        *last = 1.0;
    }

    Some(PrepCurve {
        cell_cum,
        change,
        n_cells,
        total_steps,
        masking,
    })
}

/// Fast joint-overlap feasibility & compact progress curve for two simultaneously
/// audible beat-blended decks. Elevated (`> MAX_LOG_TEMPO_PER_SEC`) slope is permitted
/// only on cells where BOTH decks are beatless & vocal-clear (`allow_elevated = false`
/// keeps driving beats on either deck strictly `<= MAX_LOG_TEMPO_PER_SEC`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn overlap_curve(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    start_beat_a: f32,
    input_beat_b: f32,
    n_bars: f32,
    factor: f32,
    rate_a_ref: f32,
    log_change: f32,
) -> Option<OverlapCurve> {
    let bars_usize = n_bars.round() as usize;
    let total_steps = bars_usize * 64;
    if total_steps == 0 {
        return None;
    }
    let change = log_change.abs();
    let (ga, gb) = (Grid(a), Grid(b));
    let meter_a = ga.meter();
    let decel = log_change < 0.;
    let mask_a = TrackMasking::cached(a, false, decel, false);
    let mask_b = TrackMasking::cached(b, false, decel, false);

    let n_cells = bars_usize * 8;
    let pad = 4.min((n_cells / 4).max(1));
    let rate_hi = rate_a_ref * log_change.max(0.).exp();
    let inv_rate_hi = 1. / rate_hi.max(0.25);
    let (mut ha, mut hb) = (0usize, 0usize);
    let mut caps = Vec::with_capacity(n_cells);
    let mut tiers = Vec::with_capacity(n_cells);
    let mut weights = Vec::with_capacity(n_cells);
    let mut inner_cap_sum = 0f32;
    let mut sa0 = ga.sec(start_beat_a);

    for c in 0..n_cells {
        let u0 = c as f32 / 8.;
        let u1 = (c + 1) as f32 / 8.;
        let u_mid = 0.5 * (u0 + u1);
        let sa1 = ga.sec(start_beat_a + u1 * meter_a);
        if sa1 <= sa0 {
            return None;
        }
        let ta = 0.5 * (sa0 + sa1);
        let tb = gb.sec(input_beat_b + u_mid * meter_a * factor);
        let (sig_a, tier_a, w_a) = mask_a.at_hint(&mut ha, ta);
        let (sig_b, tier_b, w_b) = mask_b.at_hint(&mut hb, tb);
        let sigma = sig_a.min(sig_b);
        let tier = tier_a.max(tier_b);
        let weight = w_a.min(w_b);
        let cap = 0.92 * sigma * (sa1 - sa0) * inv_rate_hi;
        if c >= pad && c < n_cells - pad {
            inner_cap_sum += cap;
        }
        caps.push(cap);
        tiers.push(tier);
        weights.push(weight);
        sa0 = sa1;
    }

    if change > 1e-6 && inner_cap_sum < change * 0.985 {
        return None;
    }

    let deltas = allocate_cells(&caps, &tiers, &weights, change, pad, AllocMode::Overlap);
    let sum: f32 = deltas.iter().sum();
    if change > 1e-6 && sum < change * 0.99 {
        return None;
    }

    let mut cell_cum = Vec::with_capacity(n_cells + 1);
    cell_cum.push(0f32);
    let mut acc = 0f32;
    let norm = sum.max(1e-8);
    for &d in &deltas {
        acc += d / norm;
        cell_cum.push(acc.min(1.0));
    }
    if let Some(last) = cell_cum.last_mut() {
        *last = 1.0;
    }

    Some(OverlapCurve {
        cell_cum,
        change,
        n_cells,
        total_steps,
        mask_a,
        mask_b,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::Section;

    fn drop_then_breakdown_track() -> TrackAnalysis {
        // 120 BPM => 2.0s / bar. Bars 0..16 Drop, Bars 16..24 beatless Breakdown, Bars 24..64 Drop.
        let mut t = crate::tests::track(1, 120., "8A", S::Drop, 64, 0.9, 0.4);
        t.sections = vec![
            Section {
                start_sec: 0.,
                end_sec: 32.,
                label: S::Drop,
            },
            Section {
                start_sec: 32.,
                end_sec: 48.,
                label: S::Breakdown,
            },
            Section {
                start_sec: 48.,
                end_sec: 128.,
                label: S::Drop,
            },
        ];
        for bar in &mut t.bars {
            if bar.start_sec >= 32. && bar.end_sec <= 48. {
                bar.section = S::Breakdown;
                bar.rms = 0.08;
                bar.kick_salience = 0.05;
                bar.hat_salience = 0.10;
                bar.vocal_presence = 0.0;
                bar.vocal_confidence = Some(0.0);
            } else {
                bar.section = S::Drop;
                bar.rms = 0.45;
                bar.kick_salience = 0.95;
                bar.vocal_presence = 0.65;
                bar.vocal_confidence = Some(0.65);
            }
        }
        t
    }

    #[test]
    fn solo_recovery_holds_drop_flat_and_completes_inside_breakdown() {
        let b = drop_then_breakdown_track();
        let glide = plan_solo_recovery(&b, 4., 8., 8., 60., 1.07, 1.0, 120., false, 0.004)
            .expect("should schedule recovery");
        assert!(
            (glide.final_rate - 1.0).abs() < 1e-4,
            "reaches native rate: {}",
            glide.final_rate
        );
        // Active movement must wait until the Breakdown at 32s (12 bars after start_src=8s => bar >= 16).
        assert!(
            glide.active_start_bar >= 15.5,
            "must hold Drop constant before Breakdown: active_start_bar={}",
            glide.active_start_bar
        );
        for (&(u, r), &(_, src_delta)) in glide.rates.iter().zip(&glide.sources) {
            if 8. + src_delta <= 31.8 {
                assert!(
                    (r - 1.07).abs() < 1e-5,
                    "rate changed inside Drop at u={u}, src={}: {r}",
                    8. + src_delta
                );
            }
        }
        // Finishes inside the Breakdown (<= 48s => source_consumed <= 40.5s).
        assert!(
            8. + glide.source_consumed <= 48.5,
            "should finish inside Breakdown without dragging into second Drop: end_src={}",
            8. + glide.source_consumed
        );
    }

    #[test]
    fn prep_bars_shrink_into_breakdown_instead_of_invading_preceding_drop() {
        let a = drop_then_breakdown_track();
        // Join at 48s (bar 24, right at the end of the 8-bar Breakdown 32..48s).
        // A 6% move at old 0.35%/s quintic would demand ~20 bars (invading bars 4..16 of Drop 1).
        // With beatless Breakdown masking it fits inside the 8-bar Breakdown!
        let needed = needed_prep_bars(&a, 96., 1.0, 1.06).unwrap();
        assert!(
            needed <= 8.0,
            "6% move should fit within 8-bar beatless Breakdown, got {needed} bars"
        );
    }

    #[test]
    fn driving_outro_never_exceeds_standard_tempo_slope_limit() {
        let a = crate::tests::track(1, 128., "8A", S::Outro, 64, 0.9, 0.2);
        let masking = TrackMasking::new(&a, false, true, true);
        let mut hint = 0;
        for sec in [2., 20., 60., 100.] {
            let (sigma, _, _) = masking.at_hint(&mut hint, sec);
            assert!(
                (sigma - MAX_LOG_TEMPO_PER_SEC).abs() < 1e-6,
                "driving kick in Outro must stay capped at MAX_LOG_TEMPO_PER_SEC, got {sigma}"
            );
        }
    }

    #[test]
    fn breakdown_to_drop_step_never_spills_elevated_slope_into_drop() {
        let a = drop_then_breakdown_track();
        // Join at bar 28 (56s: 8 bars Breakdown 32..48s followed by 4 bars Drop 48..56s).
        // A large 9% move forces multi-tier allocation across both Breakdown and Drop.
        let needed = needed_prep_bars(&a, 112., 1.0, 1.09).unwrap();
        let begin = 112. - needed * 4.;
        let curve = prep_curve(&a, begin, needed, 1.0, 1.09).unwrap();
        let ga = Grid(&a);
        let log_delta = 1.09f32.ln();
        let mut prev_sec = ga.sec(begin);
        let mut prev_rate = 1.0f32;
        let mut lim_hint = 0usize;
        for j in 1..=needed as usize * 64 {
            let beat = begin + (j as f32 / 64.) * 4.;
            let sec = ga.sec(beat);
            let rate = (log_delta * curve.progress_at(j)).exp();
            let dt = 2. * (sec - prev_sec) / (rate + prev_rate);
            let slope = (rate / prev_rate).ln().abs() / dt;
            let limit = curve.limit_at(&mut lim_hint, sec);
            assert!(
                slope <= limit * 1.02,
                "spill across Breakdown->Drop boundary at sec={sec:.2}: slope={slope:.5} > limit={limit:.5}",
            );
            prev_sec = sec;
            prev_rate = rate;
        }
    }
    #[test]
    fn unlocked_recovery_needs_room_for_a_full_pitch_safe_glide() {
        let mut b = crate::tests::track(2, 120., "1A", S::Breakdown, 64, 0., 0.1);
        for bar in &mut b.bars {
            bar.hat_salience = 0.1;
            bar.vocal_presence = 0.;
        }
        for semitones in [-1., 1.] {
            let held = 2f32.powf(semitones / 12.);
            let glide = |room: f32| {
                plan_solo_recovery(&b, 4., 8., 8., 8. + room, held, 1., 100., true, 0.005)
            };
            assert!(glide(10.).is_none());
            let g = glide(40.).unwrap();
            let (mut rate, mut wall) = (held, 8.);
            for (&(_, next), &(_, end)) in g.rates.iter().zip(&g.clock) {
                let cents = 1200. * (next / rate).log2().abs();
                assert!(
                    cents <= 6. * (end - wall),
                    "{cents} cents in {} s",
                    end - wall
                );
                (rate, wall) = (next, end);
            }
            assert!((rate - 1.).abs() < 1e-5);
        }
    }
}
