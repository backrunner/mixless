//! Rendered-PCM seam jump, dual-band ripple-free transient alignment,
//! audible control-to-audio lag and vocal-masking measurements.

use super::{originals, percentile, power_db, Biquad, MixPlan, RoutingRow, SpectrumTrack};
use mixless_protocol::TrackAnalysis;

/// Wideband 90-degree phase-difference allpass network (Olli Niemitalo).
/// Produces an analytic quadrature pair `(I, Q)` across 25 Hz..20 kHz at 48 kHz
/// so `I^2 + Q^2` tracks kick-punch amplitude without 50 Hz carrier ripple.
#[derive(Clone, Copy, Default)]
struct HilbertPair {
    i_z: [[f64; 2]; 4],
    q_z: [[f64; 2]; 4],
    prev_q: f64,
}

impl HilbertPair {
    const I_A2: [f64; 4] = [
        0.16175849836770106,
        0.7330289323414905,
        0.9453497003291133,
        0.9905991566845292,
    ];
    const Q_A2: [f64; 4] = [
        0.47940086558884,
        0.8762184935393101,
        0.9765975895081993,
        0.9974992559355491,
    ];

    fn envelope_power(&mut self, sample: f64) -> f64 {
        let mut xi = sample;
        for (&a2, z) in Self::I_A2.iter().zip(self.i_z.iter_mut()) {
            // H(z) = (a^2 - z^-2) / (1 - a^2 z^-2): poles at z = +-a near DC/Nyquist.
            let w = xi + a2 * z[1];
            let y = a2 * w - z[1];
            z[1] = z[0];
            z[0] = w;
            xi = y;
        }
        let mut xq = self.prev_q;
        self.prev_q = sample;
        for (&a2, z) in Self::Q_A2.iter().zip(self.q_z.iter_mut()) {
            let w = xq + a2 * z[1];
            let y = a2 * w - z[1];
            z[1] = z[0];
            z[0] = w;
            xq = y;
        }
        0.5 * (xi * xi + xq * xq)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct BandTransients {
    pub(super) beat_count: usize,
    pub(super) flam_sidelobe_ratio: f64,
    pub(super) transient_width_ms: f64,
    pub(super) crest_db: f64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct DualTransients {
    pub(super) low: BandTransients,
    pub(super) high: BandTransients,
}

pub(super) struct TransientComparison {
    pub(super) overlap_beats: usize,
    pub(super) pre_flam_ratio: f64,
    pub(super) overlap_flam_ratio: f64,
    pub(super) flam_excess: f64,
    pub(super) overlap_width_ms: f64,
    pub(super) width_excess_ms: f64,
    pub(super) pre_crest_db: f64,
    pub(super) overlap_crest_db: f64,
    pub(super) post_crest_db: f64,
    pub(super) punch_loss_db: f64,
}

fn analyze_flux_series(
    flux: &[f64],
    full_peak: &[f64],
    full_rms2: &[f64],
    hop_ms: f64,
) -> BandTransients {
    let n_hops = flux.len();
    if n_hops < 24 {
        return BandTransients::default();
    }
    let refractory = (200.0 / hop_ms).round() as usize;
    let side_lo = (12.0 / hop_ms).round() as usize;
    let side_hi = (45.0 / hop_ms).round() as usize;
    let local_win = (400.0 / hop_ms).round() as usize;

    let mut active = flux
        .iter()
        .copied()
        .filter(|&v| v > 1e-6)
        .collect::<Vec<_>>();
    let thresh = if active.is_empty() {
        1e9
    } else {
        active.sort_by(f64::total_cmp);
        let med = active[active.len() / 2];
        let p90 = active[(active.len() - 1) * 9 / 10];
        (med * 3.0).max(p90 * 0.45)
    };

    let mut flams = Vec::new();
    let mut widths = Vec::new();
    let mut crests = Vec::new();
    let mut last_peak = 0usize;
    for i in side_hi..n_hops.saturating_sub(side_hi) {
        if flux[i] < thresh || flux[i] < flux[i - 1] || flux[i] <= flux[i + 1] {
            continue;
        }
        if !flams.is_empty() && i < last_peak + refractory {
            continue;
        }
        let win_check = (25.0 / hop_ms).round() as usize;
        let max_near = flux[i.saturating_sub(win_check)..=(i + win_check).min(n_hops - 1)]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        if flux[i] + 1e-12 < max_near {
            continue;
        }
        last_peak = i;

        let mut sidelobe = 0.0f64;
        for d in side_lo..=side_hi {
            if i >= d {
                let j = i - d;
                if flux[j] > flux[j.saturating_sub(1)] && flux[j] >= flux[(j + 1).min(n_hops - 1)] {
                    sidelobe = sidelobe.max(flux[j]);
                }
            }
            let j = i + d;
            if j + 1 < n_hops && flux[j] > flux[j - 1] && flux[j] >= flux[j + 1] {
                sidelobe = sidelobe.max(flux[j]);
            }
        }
        flams.push((sidelobe / flux[i].max(1e-9)).clamp(0.0, 1.0));

        let half = flux[i] * 0.5;
        let mut left = i;
        while left > 0 && flux[left] >= half && i - left < side_hi {
            left -= 1;
        }
        let mut right = i;
        while right + 1 < n_hops && flux[right] >= half && right - i < side_hi {
            right += 1;
        }
        widths.push((right - left) as f64 * hop_ms);

        let pk_lo = i.saturating_sub(2);
        let pk_hi = (i + 4).min(n_hops);
        let pk = full_peak[pk_lo..pk_hi]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        let rms_lo = i.saturating_sub(local_win / 2);
        let rms_hi = (i + local_win / 2).min(n_hops);
        let rms = (full_rms2[rms_lo..rms_hi].iter().sum::<f64>() / (rms_hi - rms_lo).max(1) as f64)
            .sqrt()
            .max(1e-9);
        if pk > 1e-6 {
            crests.push(20.0 * (pk / rms).log10());
        }
    }

    let mean = |v: &[f64]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    BandTransients {
        beat_count: flams.len(),
        flam_sidelobe_ratio: mean(&flams),
        transient_width_ms: mean(&widths),
        crest_db: mean(&crests),
    }
}

/// Measure both kick-punch (`55–220 Hz`, Hilbert analytic envelope so sustained
/// 50–65 Hz sub-bass produces zero half-cycle ripple) and upper percussion
/// (`2–12 kHz`, catching snare/hi-hat flams during bass-swapped blends).
pub(super) fn measure_transients(
    samples: &[f32],
    sr: u32,
    start_sec: f64,
    end_sec: f64,
) -> DualTransients {
    let hop = 128usize; // 2.667 ms at 48 kHz
    let total = samples.len() / 2;
    let s = ((start_sec * sr as f64).round() as usize).min(total);
    let e = ((end_sec * sr as f64).round() as usize).min(total);
    if e <= s + hop * 20 {
        return DualTransients::default();
    }
    let warm_frames = s.min((sr / 10) as usize);
    let sr_f = sr as f64;
    let mut low_hp = [Biquad::highpass(sr_f, 55.0); 2];
    let mut low_lp = [Biquad::lowpass(sr_f, 220.0); 2];
    let mut hilbert = [HilbertPair::default(); 2];
    let mut hi_hp = [Biquad::highpass(sr_f, 2000.0); 2];
    let mut hi_lp = [Biquad::lowpass(sr_f, 12000.0); 2];

    for f in (s - warm_frames)..s {
        for ch in 0..2 {
            let x = samples[f * 2 + ch] as f64;
            let l = low_lp[ch].process(low_hp[ch].process(x));
            let _ = hilbert[ch].envelope_power(l);
            let _ = hi_lp[ch].process(hi_hp[ch].process(x));
        }
    }

    let n_hops = (e - s) / hop;
    let mut low_env = Vec::with_capacity(n_hops);
    let mut hi_env = Vec::with_capacity(n_hops);
    let mut full_peak = Vec::with_capacity(n_hops);
    let mut full_rms2 = Vec::with_capacity(n_hops);

    for h in 0..n_hops {
        let base = s + h * hop;
        let mut le = 0.0f64;
        let mut he = 0.0f64;
        let mut fp = 0.0f64;
        let mut fr = 0.0f64;
        for f in 0..hop {
            let idx = (base + f) * 2;
            let mut frame_p = 0.0f64;
            for ch in 0..2 {
                let x = samples[idx + ch] as f64;
                fp = fp.max(x.abs());
                frame_p += 0.5 * x * x;
                let l = low_lp[ch].process(low_hp[ch].process(x));
                le += 0.5 * hilbert[ch].envelope_power(l);
                let hi = hi_lp[ch].process(hi_hp[ch].process(x));
                he += 0.5 * hi * hi;
            }
            fr += frame_p;
        }
        low_env.push((le / hop as f64).sqrt());
        hi_env.push((he / hop as f64).sqrt());
        full_peak.push(fp);
        full_rms2.push(fr / hop as f64);
    }

    let mut low_flux = vec![0.0f64; n_hops];
    let mut hi_flux = vec![0.0f64; n_hops];
    for i in 1..n_hops {
        low_flux[i] = (low_env[i] - low_env[i - 1]).max(0.0);
        hi_flux[i] = (hi_env[i] - hi_env[i - 1]).max(0.0);
    }
    let hop_ms = hop as f64 * 1000.0 / sr_f;
    DualTransients {
        low: analyze_flux_series(&low_flux, &full_peak, &full_rms2, hop_ms),
        high: analyze_flux_series(&hi_flux, &full_peak, &full_rms2, hop_ms),
    }
}

pub(super) fn compare_transients(
    pre: DualTransients,
    mix: DualTransients,
    post: DualTransients,
) -> TransientComparison {
    let band_excess = |a: BandTransients, m: BandTransients, b: BandTransients| -> Option<f64> {
        (m.beat_count >= 3 && (a.beat_count >= 3 || b.beat_count >= 3)).then(|| {
            (m.flam_sidelobe_ratio - a.flam_sidelobe_ratio.max(b.flam_sidelobe_ratio)).max(0.0)
        })
    };
    let low_ex = band_excess(pre.low, mix.low, post.low);
    let hi_ex = band_excess(pre.high, mix.high, post.high);
    let flam_excess = low_ex.unwrap_or(0.0).max(hi_ex.unwrap_or(0.0));

    let primary = if mix.low.beat_count >= 3 {
        (pre.low, mix.low, post.low)
    } else {
        (pre.high, mix.high, post.high)
    };
    let has_solo = primary.0.beat_count >= 3 || primary.2.beat_count >= 3;
    let width_excess_ms = if primary.1.beat_count >= 3 && has_solo {
        (primary.1.transient_width_ms
            - primary
                .0
                .transient_width_ms
                .max(primary.2.transient_width_ms))
        .max(0.0)
    } else {
        0.0
    };
    let solo_crest = match (primary.0.beat_count >= 3, primary.2.beat_count >= 3) {
        (true, true) => Some(primary.0.crest_db.min(primary.2.crest_db)),
        (true, false) => Some(primary.0.crest_db),
        (false, true) => Some(primary.2.crest_db),
        (false, false) => None,
    };
    let punch_loss_db = if primary.1.beat_count >= 3 {
        solo_crest
            .map(|c| (c - primary.1.crest_db).max(0.0))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let use_high_flam = hi_ex.unwrap_or(-1.0) > low_ex.unwrap_or(-1.0);
    let (pre_flam_ratio, overlap_flam_ratio) = if use_high_flam {
        (pre.high.flam_sidelobe_ratio, mix.high.flam_sidelobe_ratio)
    } else {
        (pre.low.flam_sidelobe_ratio, mix.low.flam_sidelobe_ratio)
    };
    TransientComparison {
        overlap_beats: mix.low.beat_count.max(mix.high.beat_count),
        pre_flam_ratio,
        overlap_flam_ratio,
        flam_excess,
        overlap_width_ms: primary.1.transient_width_ms,
        width_excess_ms,
        pre_crest_db: primary.0.crest_db,
        overlap_crest_db: primary.1.crest_db,
        post_crest_db: primary.2.crest_db,
        punch_loss_db,
    }
}

/// Measure excess 7-band 200 ms spectral jump across the transition relative to
/// the surrounding solo P95 spectral jump baseline.
pub(super) fn measure_seam_spectral_jump_db(
    spectrum: &SpectrumTrack,
    win_start_sec: f64,
    win_end_sec: f64,
    launch: f64,
    overlap_end: f64,
) -> f64 {
    let half = (0.2 / spectrum.hop_sec).round().max(1.0) as usize;
    if spectrum.bands_pow.len() <= half * 2 + 1 {
        return 0.0;
    }
    let s_idx = |sec: f64| -> usize {
        (((sec - win_start_sec) / spectrum.hop_sec).round().max(0.0) as usize)
            .min(spectrum.bands_pow.len().saturating_sub(1))
    };
    let jumps_in = |lo_sec: f64, hi_sec: f64| -> Vec<f64> {
        let a = s_idx(lo_sec).max(half);
        let b = s_idx(hi_sec).min(spectrum.bands_pow.len().saturating_sub(half + 1));
        if b < a {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(b - a + 1);
        for i in a..=b {
            let mut tot0 = 0.0f64;
            let mut tot1 = 0.0f64;
            let mut sq = 0.0f64;
            for band in 0..7 {
                let p0: f64 = spectrum.bands_pow[i - half..i]
                    .iter()
                    .map(|r| r[band])
                    .sum::<f64>()
                    / half as f64;
                let p1: f64 = spectrum.bands_pow[i..i + half]
                    .iter()
                    .map(|r| r[band])
                    .sum::<f64>()
                    / half as f64;
                tot0 += p0;
                tot1 += p1;
                let d = (power_db(p1).max(-80.0) - power_db(p0).max(-80.0)).abs();
                sq += d * d;
            }
            // Ignore silence-to-silence comparisons; silence holes are measured by dip LU.
            if power_db(tot0) > -70.0 && power_db(tot1) > -70.0 {
                out.push((sq / 7.0).sqrt());
            }
        }
        out
    };

    let pre_j = jumps_in(
        win_start_sec + 0.2,
        (launch - 0.25).max(win_start_sec + 0.2),
    );
    let post_j = jumps_in(
        (overlap_end + 0.25).min(win_end_sec - 0.2),
        (win_end_sec - 0.2).max(win_start_sec),
    );
    let max_of = |v: Vec<f64>| v.into_iter().fold(0.0f64, f64::max);
    let baseline = max_of(pre_j).max(max_of(post_j));
    let mix_j = jumps_in(
        (launch - 0.2).max(win_start_sec + 0.2),
        (overlap_end + 0.2).min(win_end_sec - 0.2),
    );
    let peak = max_of(mix_j);
    (peak - baseline).max(0.0)
}

/// Length-invariant rolling 500 ms loudness dip & surge against solo P10/P90,
/// retaining immediate detection of momentary silent dropouts.
pub(super) fn measure_loudness_excursions_lu(
    k_power: &[f64],
    hop_at: impl Fn(f64) -> usize,
    launch: f64,
    overlap_end: f64,
    total_sec: f64,
) -> (f64, f64) {
    let rolling_500ms = |lo: usize, hi: usize| -> Vec<f64> {
        if hi <= lo {
            return Vec::new();
        }
        let m: Vec<f64> = (lo..hi)
            .map(|h| super::window_lufs(k_power, h, 8))
            .filter(|v| *v > -70.0)
            .collect();
        if m.is_empty() {
            return Vec::new();
        }
        let width = m.len().min(10); // 10 * 50 ms = 500 ms smoothing of 400 ms LUFS
        (0..=m.len() - width)
            .map(|i| m[i..i + width].iter().sum::<f64>() / width as f64)
            .collect()
    };

    let pre_r = rolling_500ms(
        hop_at((launch - 4.0).max(0.0)),
        hop_at((launch - 0.2).max(0.0)),
    );
    let post_r = rolling_500ms(
        hop_at((overlap_end + 0.2).min(total_sec)),
        hop_at((overlap_end + 4.0).min(total_sec)),
    );
    if pre_r.is_empty() || post_r.is_empty() {
        return (0.0, 0.0);
    }
    let ref_lo = percentile(pre_r.clone(), 0.10).min(percentile(post_r.clone(), 0.10));
    let ref_hi = percentile(pre_r, 0.90).max(percentile(post_r, 0.90));
    if ref_lo <= -70.0 || ref_hi <= -70.0 {
        return (0.0, 0.0);
    }

    let mix_lo_hop = hop_at(launch.max(0.0));
    let mix_hi_hop = hop_at(overlap_end.min(total_sec)).max(mix_lo_hop + 1);
    let has_silent_hole = (mix_lo_hop..mix_hi_hop.min(k_power.len()))
        .any(|h| super::window_lufs(k_power, h, 8) <= -70.0);

    let mix_r = rolling_500ms(
        hop_at((launch - 0.25).max(0.0)),
        hop_at((overlap_end + 0.25).min(total_sec)),
    );
    let mix_min = if has_silent_hole {
        -70.0
    } else {
        mix_r.iter().copied().fold(f64::INFINITY, f64::min)
    };
    let mix_max = mix_r.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let dip = if mix_min.is_finite() {
        (ref_lo - mix_min).max(0.0)
    } else {
        0.0
    };
    let surge = if mix_max.is_finite() {
        (mix_max - ref_hi).max(0.0)
    } else {
        0.0
    };
    (dip, surge)
}

/// Measure acoustic timing lag between audible bass/low-EQ handoffs and the
/// corresponding low-band energy inflection in the rendered WAV.
/// Ignores control pre-staging on muted or crossfaded-out decks.
pub(super) fn measure_control_audio_lag_ms(
    routing: &[RoutingRow],
    spec: &SpectrumTrack,
    spec_origin_sec: f64,
    sr: u32,
    launch: f64,
    overlap_end: f64,
) -> Option<f64> {
    if overlap_end - launch < 2.0 || spec.bands_pow.len() < 40 {
        return None;
    }
    let rows: Vec<&RoutingRow> = routing
        .iter()
        .filter(|r| {
            let t = r.frame as f64 / sr as f64;
            t >= launch && t <= overlap_end
        })
        .collect();
    if rows.len() < 8 {
        return None;
    }
    let mut best_t = None;
    let mut best_mag = 0.0f64;
    for w in rows.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b.frame <= a.frame {
            continue;
        }
        for d in 0..2 {
            let audible = a.deck_audible_gain(d).max(b.deck_audible_gain(d)) as f64;
            if audible < 0.18 {
                continue;
            }
            let low_eq_lin = 10.0f64
                .powf(a.eq[d][0].max(b.eq[d][0]) as f64 / 20.0)
                .clamp(0.0, 1.0);
            let bass_open = a.stems[d][3].max(b.stems[d][3]).clamp(0.0, 1.0) as f64;
            let stem_diff = (b.stems[d][3] - a.stems[d][3]).abs() as f64 * low_eq_lin;
            let eq_diff = ((b.eq[d][0] - a.eq[d][0]).abs() / 24.0) as f64 * bass_open;
            let mag = audible * stem_diff.max(eq_diff);
            if mag > best_mag && mag >= 0.12 {
                best_mag = mag;
                best_t = Some(0.5 * (a.frame + b.frame) as f64 / sr as f64);
            }
        }
    }
    let control_t = best_t?;
    let center_idx = ((control_t - spec_origin_sec) / spec.hop_sec).round() as isize;
    let lo_off = (-0.15 / spec.hop_sec).round() as isize;
    let hi_off = (0.30 / spec.hop_sec).round() as isize;
    let mut best_diff = 0.0f64;
    let mut best_off = 0isize;
    for off in lo_off..=hi_off {
        let idx = center_idx + off;
        if idx < 4 || (idx as usize) + 4 >= spec.bands_pow.len() {
            continue;
        }
        let i = idx as usize;
        let before: f64 = spec.bands_pow[i - 4..i]
            .iter()
            .map(|b| b[0] + b[1])
            .sum::<f64>()
            / 4.0;
        let after: f64 = spec.bands_pow[i..i + 4]
            .iter()
            .map(|b| b[0] + b[1])
            .sum::<f64>()
            / 4.0;
        let diff = (power_db(after) - power_db(before)).abs();
        if diff > best_diff {
            best_diff = diff;
            best_off = off;
        }
    }
    if best_diff < 1.5 {
        return None;
    }
    Some(best_off as f64 * spec.hop_sec * 1000.0)
}

fn routing_at(rows: &[RoutingRow], frame: u64) -> Option<&RoutingRow> {
    if rows.is_empty() {
        return None;
    }
    let i = rows.partition_point(|r| r.frame < frame);
    if i == 0 {
        rows.first()
    } else if i >= rows.len() {
        rows.last()
    } else if frame - rows[i - 1].frame <= rows[i].frame - frame {
        Some(&rows[i - 1])
    } else {
        Some(&rows[i])
    }
}

fn plan_bar_at(plan: &MixPlan, elapsed_sec: f64) -> f32 {
    let end_bar = plan.overlap_end_bar();
    let mut lo = 0.0f32;
    let mut hi = end_bar.max(0.0);
    for _ in 0..32 {
        let mid = 0.5 * (lo + hi);
        if f64::from(plan.clock.sample(mid)) < elapsed_sec {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// Measure vocal masking in 1-3.5 kHz only when at least one deck has an active
/// heard vocal, combining competing-deck mid/vocal clash buildup with matched-P90
/// master presence excess so instrumental snare builds are never misflagged and
/// equal-power dual-vocal clashes are caught.
#[allow(clippy::too_many_arguments)]
pub(super) fn measure_vocal_masking_db(
    analyses: &[TrackAnalysis],
    routing: &[RoutingRow],
    plan: &MixPlan,
    pair: [i64; 2],
    stage_idx: usize,
    plan_origin_sec: f64,
    launch: f64,
    overlap_end: f64,
    sr: u32,
    solo_band4_p90_db: f64,
    band4_at_wall: impl Fn(f64) -> Option<f64>,
) -> f64 {
    if overlap_end <= launch {
        return 0.0;
    }
    let track_for = |side: usize| -> Option<&TrackAnalysis> {
        if analyses.len() > stage_idx + 1
            && analyses[stage_idx].track_id.0 == pair[0]
            && analyses[stage_idx + 1].track_id.0 == pair[1]
        {
            Some(&analyses[stage_idx + side])
        } else {
            analyses.iter().find(|a| a.track_id.0 == pair[side])
        }
    };
    let (Some(ta), Some(tb)) = (track_for(0), track_for(1)) else {
        return 0.0;
    };
    let tracks = [ta, tb];
    let mut clash_samples = Vec::new();
    let mut active_band4_db = Vec::new();

    let mut t = launch;
    while t <= overlap_end {
        let frame = (t * sr as f64).round() as u64;
        let row = routing_at(routing, frame);
        let u = plan_bar_at(plan, (t - plan_origin_sec).max(0.0));

        let mut vocal_pow = [0.0f64; 2];
        let mut inst_pow = [0.0f64; 2];
        let mut vocal_active = [false; 2];

        for side in 0..2 {
            let phys_deck = (stage_idx + side) % 2;
            let track = tracks[side];
            let sec = originals::source_time(routing, stage_idx + side, track.sample_rate, t)
                .unwrap_or_else(|| f64::from(plan.source_seconds_at(side == 1, u)));

            let ch_amp = row.map_or(0.707, |r| f64::from(r.deck_audible_gain(phys_deck)));
            let v_stem = row.map_or(1.0, |r| f64::from(r.stems[phys_deck][0]).clamp(0.0, 1.0));
            let i_stem = row.map_or(1.0, |r| f64::from(r.stems[phys_deck][2]).clamp(0.0, 1.0));
            let mid_eq_lin =
                row.map_or(1.0, |r| 10.0f64.powf(f64::from(r.eq[phys_deck][1]) / 10.0));

            if let Some(stems) = &track.stems {
                if let Some(sf) = stems.frame_at(sec as f32) {
                    let v_db = f64::from(sf.band_db[0][1]);
                    let i_db = f64::from(sf.band_db[2][1]);
                    let vp = if v_db > -80.0 {
                        (ch_amp * v_stem).powi(2) * mid_eq_lin * 10.0f64.powf(v_db / 10.0)
                    } else {
                        0.0
                    };
                    let ip = if let Some(power) = &sf.power {
                        let mut gains = row.map_or([1.; 6], |r| r.stems[phys_deck]);
                        // All non-vocal, non-drum midrange can mask a singer.
                        gains[0] = 0.;
                        gains[1] = 0.;
                        ch_amp.powi(2) * mid_eq_lin * f64::from(power.projected(1, gains))
                    } else if i_db > -80.0 {
                        let backing = 10.0f64.powf(i_db / 10.0);
                        let bass = sf.bass_band_db.map_or(0., |bands| {
                            10.0f64.powf(f64::from(bands[1]) / 10.).min(backing)
                        });
                        let b_stem = row.map_or(1., |r| f64::from(r.stems[phys_deck][3]));
                        ch_amp.powi(2)
                            * mid_eq_lin
                            * (i_stem.powi(2) * (backing - bass) + b_stem.powi(2) * bass)
                    } else {
                        0.0
                    };
                    vocal_pow[side] = vp;
                    inst_pow[side] = ip;
                    vocal_active[side] =
                        sf.vocal_activity >= 0.35 && ch_amp * v_stem >= 0.18 && v_db > -55.0;
                }
            } else if let Some(bar) = track
                .bars
                .iter()
                .find(|b| (b.start_sec..b.end_sec).contains(&(sec as f32)))
            {
                vocal_active[side] = bar.vocal_presence >= 0.45 && ch_amp >= 0.18;
            }
        }

        if vocal_active[0] || vocal_active[1] {
            if let Some(b4) = band4_at_wall(t) {
                active_band4_db.push(b4);
            }
            let lead = if vocal_pow[0] >= vocal_pow[1] { 0 } else { 1 };
            let other = 1 - lead;
            if vocal_active[lead] && vocal_pow[lead] > 1e-10 {
                // Full weight for a clashing second singer (3x so equal-level dual
                // vocals reach ~6 dB masking) plus competing un-ducked mid instruments.
                let masker = 3.0 * vocal_pow[other] + 0.5 * inst_pow[other];
                clash_samples.push(10.0 * (1.0 + masker / vocal_pow[lead]).log10());
            }
        }
        t += 0.05;
    }

    if active_band4_db.len() < 6 && clash_samples.len() < 6 {
        return 0.0;
    }
    let band_excess = if active_band4_db.len() >= 6 && solo_band4_p90_db > -100.0 {
        (percentile(active_band4_db, 0.90) - solo_band4_p90_db).max(0.0)
    } else {
        0.0
    };
    let stem_clash = if clash_samples.len() >= 10 {
        percentile(clash_samples, 0.90)
    } else {
        0.0
    };
    band_excess.max(stem_clash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_7band_spectrum, compute_k_power_50ms, parse_routing};
    use serde_json::json;
    use std::f64::consts::TAU;

    fn synth_kick_track(
        sr: u32,
        duration_sec: f64,
        flam_ms: Option<f64>,
        hat_flam_ms: Option<f64>,
    ) -> Vec<f32> {
        let frames = (sr as f64 * duration_sec) as usize;
        let mut out = vec![0.0f32; frames * 2];
        let period = (0.5 * sr as f64) as usize; // 120 BPM
        let mut beat_start = (0.25 * sr as f64) as usize;
        while beat_start < frames {
            let add_kick = |buf: &mut [f32], onset: usize, amp: f64| {
                let len = (0.22 * sr as f64) as usize;
                for n in 0..len.min(frames.saturating_sub(onset)) {
                    let t = n as f64 / sr as f64;
                    // Sustained 55 Hz sub-bass body + fast pitch drop click
                    let phase = TAU * (55.0 * t + 1.8 * (1.0 - (-t / 0.012).exp()));
                    let v = (amp * (-t / 0.095).exp() * phase.sin()) as f32;
                    buf[(onset + n) * 2] += v;
                    buf[(onset + n) * 2 + 1] += v;
                }
            };
            let add_hat = |buf: &mut [f32], onset: usize, amp: f64| {
                let len = (0.025 * sr as f64) as usize;
                for n in 0..len.min(frames.saturating_sub(onset)) {
                    let t = n as f64 / sr as f64;
                    // Out-of-phase stereo high-frequency burst (4.5 kHz + 7.1 kHz)
                    let s = ((TAU * 4500.0 * t).sin() + 0.7 * (TAU * 7100.0 * t).sin())
                        * (-t / 0.006).exp()
                        * amp;
                    buf[(onset + n) * 2] += s as f32;
                    buf[(onset + n) * 2 + 1] -= s as f32;
                }
            };
            add_kick(&mut out, beat_start, 0.45);
            add_hat(&mut out, beat_start, 0.22);
            if let Some(ms) = flam_ms {
                let off = (ms * 0.001 * sr as f64).round() as usize;
                add_kick(&mut out, beat_start + off, 0.40);
            }
            if let Some(ms) = hat_flam_ms {
                let off = (ms * 0.001 * sr as f64).round() as usize;
                add_hat(&mut out, beat_start + off, 0.20);
            }
            beat_start += period;
        }
        out
    }

    #[test]
    fn sub_bass_kick_has_no_carrier_ripple_while_kick_and_hat_flams_are_detected() {
        let sr = 48000;
        let clean = synth_kick_track(sr, 4.0, None, None);
        let kick_flam = synth_kick_track(sr, 4.0, Some(26.0), None);
        let hat_flam_bass_swapped = synth_kick_track(sr, 4.0, None, Some(28.0));

        let tr_clean = measure_transients(&clean, sr, 0.0, 4.0);
        assert!(tr_clean.low.beat_count >= 6);
        assert!(
            tr_clean.low.flam_sidelobe_ratio < 0.04,
            "55 Hz sub-bass kick produced carrier ripple: {}",
            tr_clean.low.flam_sidelobe_ratio
        );

        let tr_kflam = measure_transients(&kick_flam, sr, 0.0, 4.0);
        let cmp_kick = compare_transients(tr_clean, tr_kflam, tr_clean);
        assert!(
            cmp_kick.flam_excess > 0.25,
            "Expected clear kick flam excess, got {}",
            cmp_kick.flam_excess
        );

        let tr_hflam = measure_transients(&hat_flam_bass_swapped, sr, 0.0, 4.0);
        let cmp_hat = compare_transients(tr_clean, tr_hflam, tr_clean);
        assert!(
            cmp_hat.flam_excess > 0.25,
            "Expected bass-swapped stereo hi-hat flam excess, got {}",
            cmp_hat.flam_excess
        );
    }

    #[test]
    fn seam_jump_subtracts_solo_drum_baseline_and_catches_mid_window_cut() {
        let sr = 48000;
        let steady = synth_kick_track(sr, 12.0, None, None);
        let spec_steady = compute_7band_spectrum(&steady, sr, 0, steady.len() / 2);
        let steady_seam = measure_seam_spectral_jump_db(&spec_steady, 0.0, 12.0, 4.0, 8.0);
        assert!(
            steady_seam < 1.0,
            "Steady drum track should not be penalized at silent launch: {steady_seam}"
        );

        // Hard spectral cut at t = 6.0s (middle of [4.0, 8.0] window!)
        let cut: Vec<f32> = (0..sr as usize * 12)
            .flat_map(|i| {
                let t = i as f64 / sr as f64;
                let f = if t < 6.0 { 90.0 } else { 3000.0 };
                let s = ((TAU * f * t).sin() * 0.2) as f32;
                [s, s]
            })
            .collect();
        let spec_cut = compute_7band_spectrum(&cut, sr, 0, cut.len() / 2);
        let cut_seam = measure_seam_spectral_jump_db(&spec_cut, 0.0, 12.0, 4.0, 8.0);
        assert!(
            cut_seam > 12.0,
            "Mid-window spectral cut missed: {cut_seam}"
        );
    }

    #[test]
    fn loudness_excursions_are_length_invariant_on_steady_groove_and_catch_holes() {
        let sr = 48000;
        let short_set = synth_kick_track(sr, 10.0, None, None);
        let long_set = synth_kick_track(sr, 40.0, None, None);
        let k_short = compute_k_power_50ms(&short_set, sr);
        let k_long = compute_k_power_50ms(&long_set, sr);

        let (dip_s, _surge_s) = measure_loudness_excursions_lu(
            &k_short,
            |sec| ((sec * 20.0).round() as usize).min(k_short.len() - 1),
            4.0,
            6.0,
            10.0,
        );
        let (dip_l, surge_l) = measure_loudness_excursions_lu(
            &k_long,
            |sec| ((sec * 20.0).round() as usize).min(k_long.len() - 1),
            4.0,
            36.0,
            40.0,
        );
        assert!(
            dip_l < 0.8 && surge_l < 0.8,
            "Long blend penalized: dip={dip_l}, surge={surge_l}"
        );
        assert!((dip_l - dip_s).abs() < 0.5);

        let mut holed = long_set;
        for s in &mut holed[sr as usize * 18 * 2..sr as usize * 19 * 2] {
            *s *= 0.25; // -12 dB 1-second hole
        }
        let k_hole = compute_k_power_50ms(&holed, sr);
        let (dip_hole, _) = measure_loudness_excursions_lu(
            &k_hole,
            |sec| ((sec * 20.0).round() as usize).min(k_hole.len() - 1),
            4.0,
            36.0,
            40.0,
        );
        assert!(dip_hole > 8.0, "Expected >= 8 LU hole, got {dip_hole}");
    }

    #[test]
    fn control_lag_ignores_muted_deck_prestaging_and_locks_onto_audible_swap() {
        let sr = 48000u32;
        // Sub-bass energy turns on at t = 3.0s
        let samples: Vec<f32> = (0..sr as usize * 6)
            .flat_map(|i| {
                let t = i as f64 / sr as f64;
                let low = if t >= 3.0 {
                    0.35 * (TAU * 65.0 * t).sin()
                } else {
                    0.03 * (TAU * 65.0 * t).sin()
                };
                let hi = 0.1 * (TAU * 1200.0 * t).sin();
                [(low + hi) as f32, (low + hi) as f32]
            })
            .collect();
        let spec = compute_7band_spectrum(&samples, sr, 0, samples.len() / 2);

        // At t = 1.5s Deck B (d = 1) snaps its bass stem 1.0 -> 0.0 WHILE xfader = -1.0 (muted!).
        // At t = 3.0s Deck B snaps its bass stem 0.0 -> 1.0 WHILE xfader = 0.0 (audible!).
        let mut routing = Vec::new();
        for step in 0..60 {
            let frame = step * 4800; // every 100 ms
            let t = frame as f64 / sr as f64;
            let xfader = if t < 2.2 { -1.0 } else { 0.0 };
            let b_bass = if t < 1.5 {
                1.0
            } else if t < 3.0 {
                0.0
            } else {
                1.0
            };
            routing.push(parse_routing(&json!({
                "frame": frame,
                "xfader": xfader,
                "faders": [1.0, 1.0],
                "playing": [true, true],
                "stems": [[1.0, 1.0, 1.0, 0.2], [1.0, 1.0, 1.0, b_bass]],
                "eq": [[0.0, 0.0, 0.0], [0.0, 0.0, 0.0]],
            })));
        }
        let lag = measure_control_audio_lag_ms(&routing, &spec, 0.0, sr, 1.0, 5.0).unwrap();
        assert!(
            lag.abs() < 35.0,
            "Expected ~0 ms lag on audible swap at 3.0s, got {lag} ms"
        );
    }

    #[test]
    fn vocal_masking_ignores_instrumental_builds_and_catches_equal_power_dual_vocals() {
        use mixless_protocol::{Polyline, StemAnalysis, StemFrame, TempoMap, TrackId};

        let make_track = |id: i64, vocal_on: bool| TrackAnalysis {
            track_id: TrackId(id),
            duration_sec: 16.0,
            sample_rate: 48000,
            tempo: TempoMap::default(),
            key: None,
            camelot: None,
            key_confidence: 0.0,
            sections: Vec::new(),
            phrase_boundaries: Vec::new(),
            mix_regions: Vec::new(),
            bars: Vec::new(),
            tonal_frames: Vec::new(),
            moments: Vec::new(),
            stems: Some(StemAnalysis {
                version: 2,
                separator_sha256: String::new(),
                notes_sha256: String::new(),
                duration_sec: 16.0,
                residual_rms: 0.0,
                frames: (0..16)
                    .map(|k| StemFrame {
                        start_sec: k as f32,
                        end_sec: (k + 1) as f32,
                        rms: [0.1, 0.1, 0.1],
                        band_db: [
                            if vocal_on {
                                [-24.0, -14.0, -22.0]
                            } else {
                                [-90.0; 3]
                            },
                            [-16.0, -18.0, -20.0],
                            [-20.0, -26.0, -24.0],
                        ],
                        onset: [0.0; 3],
                        drum_low_onset: 0.0,
                        vocal_activity: if vocal_on { 0.85 } else { 0.02 },
                        note_chroma: [0.0; 12],
                        bass_rms: None,
                        bass_band_db: None,
                        power: None,
                    })
                    .collect(),
                notes: Vec::new(),
            }),
            waveform_path: None,
            partial: false,
        };

        let plan = MixPlan {
            clock: Polyline {
                nodes: vec![(0.0, 0.0), (4.0, 8.0)],
            },
            outgoing_source: Polyline {
                nodes: vec![(0.0, 2.0), (4.0, 10.0)],
            },
            incoming_source: Polyline {
                nodes: vec![(0.0, 2.0), (4.0, 10.0)],
            },
            ..Default::default()
        };
        let routing = vec![parse_routing(&json!({
            "frame": 48000,
            "xfader": 0.0,
            "faders": [1.0, 1.0],
            "playing": [true, true],
            "stems": [[1.0, 1.0, 1.0, 1.0], [1.0, 1.0, 1.0, 1.0]],
        }))];

        // Instrumental snare build (+5 dB in 1-3.5 kHz) with zero vocals -> 0.0 dB vocal masking
        let inst_only = [make_track(1, false), make_track(2, false)];
        let m_inst = measure_vocal_masking_db(
            &inst_only,
            &routing,
            &plan,
            [1, 2],
            0,
            0.0,
            0.0,
            4.0,
            48000,
            -20.0,
            |_| Some(-15.0),
        );
        assert_eq!(m_inst, 0.0);

        // Equal-power dual vocals (even with 0 dB total master 1-3.5 kHz change!) -> ~6.0 dB masking
        let dual_vocal = [make_track(1, true), make_track(2, true)];
        let m_clash = measure_vocal_masking_db(
            &dual_vocal,
            &routing,
            &plan,
            [1, 2],
            0,
            0.0,
            0.0,
            4.0,
            48000,
            -14.0,
            |_| Some(-14.0),
        );
        assert!(
            m_clash > 5.5,
            "Expected >= 5.5 dB masking on equal-power dual vocals, got {m_clash}"
        );

        let mut keyboard = [make_track(1, true), make_track(2, false)];
        for track in &mut keyboard {
            let stems = track.stems.as_mut().unwrap();
            stems.version = 3;
            for frame in &mut stems.frames {
                let mut power = mixless_protocol::StemPower::default();
                power.bands[1][4] = 0.1;
                frame.power = Some(Box::new(power));
            }
        }
        let masking = |keys: f32| {
            let controls = [parse_routing(&json!({
                "frame": 0,
                "xfader": 0.,
                "faders": [1., 1.],
                "playing": [true, true],
                "stems": [[1., 1., 1., 1., 1., 1.], [1., 1., 0., 1., keys, 1.]],
            }))];
            measure_vocal_masking_db(
                &keyboard,
                &controls,
                &plan,
                [1, 2],
                0,
                0.,
                0.,
                4.,
                48000,
                -14.,
                |_| Some(-14.),
            )
        };
        assert!(masking(1.) > 3.);
        assert_eq!(masking(0.), 0.);
    }
}
