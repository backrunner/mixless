//! Measurements after arranging. Keep all six lanes until after projecting
//! source power. A separate projection of the pitched foreground prevents a
//! loud riser from being counted as a sustained chord in lookahead.
use super::{timing::*, *};
use mixless_protocol::TrackAnalysis;

#[derive(Default)]
pub(crate) struct Reading {
    pub total: f32,
    pub dry: [f32; 4],
    pub heard: [f32; 4],
    pub voice: bool,
}

#[inline]
fn stem_frame_at(t: &TrackAnalysis, sec: f32) -> Option<&mixless_protocol::StemFrame> {
    let stems = t.stems.as_ref()?;
    if let Some(i) = crate::level::evidence::frame_index(t, sec) {
        return stems.frames.get(i).filter(|f| f.start_sec <= sec);
    }
    stems.frame_at(sec)
}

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
    let deck = channel_gains(p, u)[d];
    if deck == 0. {
        for band in 0..3 {
            for lane in [VOICE, DRUMS, BASS] {
                result.dry[lane] += power.bands[band][lane];
            }
            result.dry[OTHER] += power.backing_power(band, 1., 1.);
        }
        return result;
    }
    let gains = amplitudes(lines(mix, d), u);
    let bands = band_gains(p, d, u, deck);
    for (band, gain) in bands.into_iter().enumerate() {
        let g2 = gain * gain;
        result.total += g2 * power.projected(band, gains);
        for lane in [VOICE, DRUMS, BASS] {
            let raw = power.bands[band][lane];
            result.dry[lane] += raw;
            result.heard[lane] += raw * g2 * gains[lane].powi(2);
        }
        // Tonal role includes played Keys and residual instruments,
        // independently attenuated. Neither SFX nor bass belongs here.
        let chord = |a, b| power.backing_power(band, a, b);
        result.dry[OTHER] += chord(1., 1.);
        result.heard[OTHER] += g2 * chord(gains[OTHER], gains[KEYS]);
    }
    result
}

/// For melodic entry and exit checks, a parked but silent keyboard
/// must neither conceal a cut guitar nor stand in for a muted piano.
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
    let powers: Vec<_> = grid
        .iter()
        .map(|r| {
            let mut pair = [0.; 2];
            for (d, s) in r.side.iter().enumerate() {
                if s.gain < 0.03 {
                    continue;
                }
                let amps = amplitudes(lines(mix, d), r.u);
                for b in 0..3 {
                    let g = s.band_gain[b].powi(2);
                    pair[0] += g * s.power.projected(b, [1.; 6]);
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
