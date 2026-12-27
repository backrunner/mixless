//! Measurements after arranging. Keep all six lanes until after projecting
//! source power. A separate projection of the pitched foreground prevents a
//! loud riser from being counted as a sustained chord in lookahead.
use super::{timing::*, *};
use crate::cursor::{
    sample_log_with_hint, sample_with_hint, source_seconds_with_cursor, source_seconds_with_hint,
    PolylineCursor,
};
use crate::level::evidence::{resolve_frame_index, track_power_arc, TrackPower};
use mixless_protocol::TrackAnalysis;
use std::sync::Arc;

#[cfg(test)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Reading {
    pub total: f32,
    pub dry: [f32; 4],
    pub heard: [f32; 4],
    pub voice: bool,
}

#[inline]
fn dry_roles_from_power(power: &StemPower) -> [f32; 4] {
    let mut dry = [0.0f32; 4];
    for band in 0..3 {
        for lane in [VOICE, DRUMS, BASS] {
            dry[lane] += power.bands[band][lane];
        }
        dry[OTHER] += power.backing_power(band, 1., 1.);
    }
    dry
}

#[cfg(test)]
#[inline]
fn stem_frame_at(t: &TrackAnalysis, sec: f32) -> Option<&mixless_protocol::StemFrame> {
    let stems = t.stems.as_ref()?;
    if let Some(i) = crate::level::evidence::frame_index(t, sec) {
        return stems.frames.get(i).filter(|f| f.start_sec <= sec);
    }
    stems.frame_at(sec)
}

#[cfg(test)]
pub(crate) fn measure(p: &MixPlan, t: &TrackAnalysis, d: usize, u: f32) -> Reading {
    let mut result = Reading::default();
    let Some(mix) = p.six_stem_mix.as_deref() else {
        return result;
    };
    let sec = p.source_seconds_at(d == 1, u);
    let Some(frame) = stem_frame_at(t, sec) else {
        return result;
    };
    let Some(power) = frame.power.as_deref() else {
        return result;
    };
    result.voice = frame.vocal_activity >= 0.2;
    result.dry = dry_roles_from_power(power);
    let deck = channel_gains(p, u)[d];
    if deck == 0. {
        return result;
    }
    let gains = amplitudes(lines(mix, d), u);
    let bands = band_gains(p, d, u, deck);
    for (band, gain) in bands.into_iter().enumerate() {
        let g2 = gain * gain;
        result.total += g2 * power.projected(band, gains);
        for lane in [VOICE, DRUMS, BASS] {
            let raw = power.bands[band][lane];
            result.heard[lane] += raw * g2 * gains[lane].powi(2);
        }
        // Tonal role includes played Keys and residual instruments,
        // independently attenuated. Neither SFX nor bass belongs here.
        result.heard[OTHER] += g2 * power.backing_power(band, gains[OTHER], gains[KEYS]);
    }
    result
}

/// Hinted 6-stem pair evaluation used by `routed::Cache` (`hints` has 29 slots:
/// `0 = xfader`, and `1 + d * 14 .. 1 + (d + 1) * 14` per deck).
/// Returns `([total_a, total_b], ([raw_fg_a, raw_fg_b], [heard_fg_a, heard_fg_b]))`.
pub(crate) fn measure_pair_hinted(
    p: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    hints: &mut [usize; 29],
    powers: &[Option<Arc<TrackPower>>; 2],
) -> ([f32; 2], ([f32; 2], [f32; 2])) {
    let Some(mix) = p.six_stem_mix.as_deref() else {
        return ([0.; 2], ([0.; 2], [0.; 2]));
    };
    let l = &p.lanes;
    let xf = sample_with_hint(&l.xfader, &mut hints[0], u);
    let x = ((1. + xf) * 0.5).clamp(0., 1.);
    let tracks = [a, b];

    let mut eval_deck = |d: usize| -> (f32, f32, f32) {
        let base = 1 + d * 14;
        let sec = source_seconds_with_hint(p, d == 1, u, &mut hints[base]);
        let Some(stems) = tracks[d].stems.as_ref() else {
            return (0., 0., 0.);
        };
        let tp = powers[d].as_deref();
        let Some(idx) = resolve_frame_index(&stems.frames, sec, tp, &mut hints[base + 13]) else {
            return (0., 0., 0.);
        };
        let power_opt = tp
            .and_then(|v| v.six_power(idx))
            .or_else(|| stems.frames[idx].power.as_deref());
        let Some(power) = power_opt else {
            return (0., 0., 0.);
        };
        let dry = tp
            .and_then(|v| v.six_dry_roles(idx))
            .unwrap_or_else(|| dry_roles_from_power(power));
        let raw_fg = dry[VOICE] + dry[OTHER];

        let deck = if d == 0 {
            let ga = sample_with_hint(&l.gain_a, &mut hints[base + 1], u);
            (1. - x).sqrt() * if ga == 0. { 1. } else { 10f32.powf(ga / 20.) }
        } else if u < p.incoming_start_bar {
            0.
        } else {
            let gb = sample_with_hint(&l.gain_b, &mut hints[base + 1], u);
            x.sqrt() * if gb == 0. { 1. } else { 10f32.powf(gb / 20.) }
        };
        if deck == 0. {
            return (0., raw_fg, 0.);
        }

        let side_lines = lines(mix, d);
        let gains: [f32; 6] =
            std::array::from_fn(|i| sample_with_hint(&side_lines[i], &mut hints[base + 7 + i], u));
        let (eq, filter) = if d == 0 {
            (&l.eq_a, &l.filter_a)
        } else {
            (&l.eq_b, &l.filter_b)
        };
        let db = [
            sample_with_hint(&eq.low, &mut hints[base + 2], u),
            sample_with_hint(&eq.mid, &mut hints[base + 3], u),
            sample_with_hint(&eq.high, &mut hints[base + 4], u),
        ];
        let lp = if filter.lp_hz.nodes.is_empty() {
            20000.
        } else {
            sample_log_with_hint(&filter.lp_hz, &mut hints[base + 5], u)
        };
        let hp = if filter.hp_hz.nodes.is_empty() {
            20.
        } else {
            sample_log_with_hint(&filter.hp_hz, &mut hints[base + 6], u)
        };
        let bands = band_gains_from(db, lp, hp, deck);

        let mut total = 0.0f32;
        let mut heard_v = 0.0f32;
        let mut heard_o = 0.0f32;
        let gv2 = gains[VOICE].powi(2);
        for (band, gain) in bands.into_iter().enumerate() {
            let g2 = gain * gain;
            total += g2 * power.projected(band, gains);
            heard_v += power.bands[band][VOICE] * g2 * gv2;
            heard_o += g2 * power.backing_power(band, gains[OTHER], gains[KEYS]);
        }
        (total, raw_fg, heard_v + heard_o)
    };

    let (t0, r0, h0) = eval_deck(0);
    let (t1, r1, h1) = eval_deck(1);
    ([t0, t1], ([r0, r1], [h0, h1]))
}

/// Stateful cursor for `backing_gain` inside monotonic `1/16`- and `1/32`-bar sweeps.
pub(crate) struct BackingCursor<'a> {
    plan: &'a MixPlan,
    incoming: bool,
    keys: Option<PolylineCursor<'a>>,
    source: PolylineCursor<'a>,
    power_loaded: bool,
    power: Option<Arc<TrackPower>>,
    frame_hint: usize,
}

impl<'a> BackingCursor<'a> {
    #[inline]
    pub(crate) fn new(p: &'a MixPlan, incoming: bool) -> Self {
        let source_line = if incoming {
            &p.incoming_source
        } else {
            &p.outgoing_source
        };
        Self {
            plan: p,
            incoming,
            keys: p
                .six_stem_mix
                .as_deref()
                .map(|mix| PolylineCursor::new(&lines(mix, usize::from(incoming))[KEYS])),
            source: PolylineCursor::new(source_line),
            power_loaded: false,
            power: None,
            frame_hint: 0,
        }
    }

    #[inline]
    pub(crate) fn sample(&mut self, t: &TrackAnalysis, u: f32, other: f32) -> f32 {
        let Some(keys_cur) = self.keys.as_mut() else {
            return other;
        };
        let keys = keys_cur.sample(u);
        if keys == other {
            return other;
        }
        let sec = source_seconds_with_cursor(self.plan, self.incoming, u, &mut self.source);
        let Some(stems) = t.stems.as_ref() else {
            return other;
        };
        if !self.power_loaded {
            self.power = track_power_arc(t);
            self.power_loaded = true;
        }
        let tp = self.power.as_deref();
        let Some(idx) = resolve_frame_index(&stems.frames, sec, tp, &mut self.frame_hint) else {
            return other;
        };
        let Some(power) = tp
            .and_then(|v| v.six_power(idx))
            .or_else(|| stems.frames[idx].power.as_deref())
        else {
            return other;
        };
        let dry = tp.and_then(|v| v.six_dry_roles(idx)).map_or_else(
            || {
                (0..3)
                    .map(|band| power.backing_power(band, 1., 1.))
                    .sum::<f32>()
            },
            |roles| roles[OTHER],
        );
        if dry <= 1e-8 {
            return other.max(keys);
        }
        let heard = (0..3)
            .map(|band| power.backing_power(band, other, keys))
            .sum::<f32>();
        (heard / dry).sqrt()
    }
}

/// For melodic entry and exit checks, a parked but silent keyboard
/// must neither conceal a cut guitar nor stand in for a muted piano.
#[cfg(test)]
pub(crate) fn backing_gain(
    p: &MixPlan,
    t: &TrackAnalysis,
    incoming: bool,
    u: f32,
    other: f32,
) -> f32 {
    let Some(mix) = p.six_stem_mix.as_deref() else {
        return other;
    };
    let keys = lines(mix, incoming as usize)[KEYS].sample(u);
    if keys == other {
        return other;
    }
    let sec = p.source_seconds_at(incoming, u);
    let Some(power) = stem_frame_at(t, sec).and_then(|f| f.power.as_deref()) else {
        return other;
    };
    // Match the three-band foreground in measure(). A bass-register piano
    // or bright guitar can be the only pitched part left under a vocal.
    let chord = |a, b| {
        (0..3)
            .map(|band| power.backing_power(band, a, b))
            .sum::<f32>()
    };
    let dry = chord(1., 1.);
    if dry <= 1e-8 {
        // With no identifiable part, one closed lane cannot prove an exit.
        return other.max(keys);
    }
    (chord(other, keys) / dry).sqrt()
}

/// Penalize sustained, audible holes and surges only. The reference is the
/// same recordings on the same deck curves with their stems at unity.
/// Don't reward missing instrumentation or silent source material.
pub(super) fn penalty(grid: &[Row], mix: &SixStemMix) -> f32 {
    if grid.len() < WINDOW {
        return 0.;
    }
    let mut cursors: [[PolylineCursor<'_>; 6]; 2] = [
        std::array::from_fn(|i| PolylineCursor::new(&mix.outgoing[i])),
        std::array::from_fn(|i| PolylineCursor::new(&mix.incoming[i])),
    ];
    let powers: Vec<_> = grid
        .iter()
        .map(|r| {
            let mut pair = [0.; 2];
            for (d, s) in r.side.iter().enumerate() {
                if s.gain < 0.03 {
                    continue;
                }
                let amps: [f32; 6] = std::array::from_fn(|i| cursors[d][i].sample(r.u));
                for b in 0..3 {
                    let g = s.band_gain[b].powi(2);
                    pair[0] += g * s.dry_band[b];
                    pair[1] += g * s.power.projected(b, amps);
                }
            }
            pair
        })
        .collect();
    let mut weight = 0.;
    let mut cost = 0.;
    for (i, w) in powers.windows(WINDOW).enumerate() {
        let balance = grid[i + WINDOW / 2]
            .side
            .iter()
            .map(|s| s.gain)
            .fold(1., f32::min);
        if balance < 0.1 {
            continue;
        }
        let before = w.iter().map(|p| p[0]).sum::<f32>();
        let after = w.iter().map(|p| p[1]).sum::<f32>();
        if before < 1e-6 {
            continue;
        }
        let db = 10. * (after / before).max(1e-10).log10();
        cost += balance * ((-db - 6.).max(0.) + (db - 3.).max(0.)).min(12.);
        weight += balance;
    }
    (0.006 * cost / weight.max(1.)).min(0.06)
}
