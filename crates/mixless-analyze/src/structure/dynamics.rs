//! Sustained bass/energy state complements timbral novelty. A dense, limited
//! DnB mix can keep the same timbre through a break; kick salience alone also
//! saturates on bass synths, so require level and attack evidence together.
use super::{quantile, BarFeature};

pub(super) fn driving(bars: &[BarFeature], level: f32, attacks: f32) -> Vec<bool> {
    let bass = quantile(bars.iter().map(|b| b.low_db), 0.8);
    let mut on = false;
    let mut state: Vec<_> = bars
        .iter()
        .map(|b| {
            let strong = b.rms >= level * 0.80
                && b.low_db >= bass - 3.5
                && b.kick_salience >= 0.45
                && b.onset_density >= attacks * 0.30;
            let sustained = b.rms >= level * 0.58
                && b.low_db >= bass - 6.
                && b.kick_salience >= 0.3
                && b.onset_density >= attacks * 0.15;
            on = strong || (on && sustained);
            on
        })
        .collect();
    // A one-bar fill or bass mute inside the drop is still part of the drop.
    let original = state.clone();
    for i in 1..state.len().saturating_sub(1) {
        if original[i - 1] && original[i + 1] {
            state[i] = true;
        }
    }
    // Brief two-bar variations cannot establish a new breakdown either.
    let mut i = 0;
    while i < state.len() {
        let start = i;
        let value = state[i];
        while i < state.len() && state[i] == value {
            i += 1;
        }
        if !value
            && start > 0
            && i < state.len()
            && bars[i - 1].end_sec - bars[start].start_sec < 6.
            && i - start < 4
        {
            state[start..i].fill(true);
        }
    }
    // Symmetric to the gap fill: a loud two-bar fill or impact inside a break
    // is not a drop. A run reaching the last bar stays — an outro that keeps
    // driving to the end is real.
    let mut i = 0;
    while i < state.len() {
        let start = i;
        let value = state[i];
        while i < state.len() && state[i] == value {
            i += 1;
        }
        if value && i - start < 4 && i < state.len() {
            state[start..i].fill(false);
        }
    }
    state
}

pub(super) fn build_edges(bars: &[BarFeature], driving: &[bool]) -> Vec<usize> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < bars.len() {
        let start = i;
        let state = driving[i];
        while i < bars.len() && driving[i] == state {
            i += 1;
        }
        if state || i - start < 8 || i == bars.len() {
            continue;
        }
        let base = quantile(bars[start..start + 3].iter().map(|b| b.rms), 0.5);
        let attacks = quantile(bars[start..start + 3].iter().map(|b| b.onset_density), 0.5);
        if let Some(at) = (start + 4..i - 2).find(|&at| {
            let tail = &bars[at..i];
            if bars[at..at + 2]
                .iter()
                .any(|b| b.rms <= base * 1.25 || b.onset_density <= attacks.max(0.1) * 1.5)
            {
                return false;
            }
            quantile(tail.iter().map(|b| b.rms), 0.25) > base * 1.25
                && quantile(tail.iter().map(|b| b.onset_density), 0.25) > attacks.max(0.1) * 1.5
        }) {
            result.push(at);
        }
    }
    result
}

pub(super) fn edges(state: &[bool]) -> Vec<usize> {
    (2..state.len().saturating_sub(2))
        .filter(|&i| {
            state[i - 2] == state[i - 1] && state[i] == state[i + 1] && state[i] != state[i - 1]
        })
        .collect()
}

/// An opening rhythm can precede the actual full-spectrum release. Require a
/// measured bass/attack interruption, a restart, and a persistent upper-band
/// expansion; a loud impact or bass mute alone cannot establish a drop.
pub(super) fn resolve_opening(bars: &[BarFeature], state: &mut [bool]) -> Option<(usize, usize)> {
    let start = state.iter().position(|v| *v)?;
    let end = (start..state.len())
        .find(|&i| !state[i])
        .unwrap_or(state.len());
    for at in start + 4..end.min(start + 25).min(bars.len().saturating_sub(6)) {
        let before = &bars[start..at.saturating_sub(2).max(start + 1)];
        let after = &bars[at..at + 6];
        let high_before = quantile(before.iter().map(|b| b.high_db), 0.5);
        let high_after = quantile(after.iter().map(|b| b.high_db), 0.25);
        let bass_before = quantile(before.iter().map(|b| b.low_db), 0.5);
        let bass_after = quantile(after.iter().map(|b| b.low_db), 0.5);
        let interrupted = bars[at.saturating_sub(2)..at]
            .iter()
            .any(|b| b.low_db < bass_before.min(bass_after) - 6. && b.kick_salience < 0.5);
        if interrupted
            && bars[at].kick_salience >= 0.5
            && bars[at].high_db >= high_before + 3.
            && bars[at].low_db >= bass_before.min(bass_after) - 3.
            && high_after >= high_before + 3.
            && after
                .iter()
                .filter(|b| b.high_db >= high_before + 3. && b.kick_salience >= 0.5)
                .count()
                >= 5
            && quantile(after.iter().map(|b| b.rms), 0.5)
                >= quantile(before.iter().map(|b| b.rms), 0.5) * 0.9
            && quantile(after.iter().map(|b| b.onset_density), 0.5)
                >= quantile(before.iter().map(|b| b.onset_density), 0.5)
        {
            state[start..at].fill(false);
            return Some((start, at));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel;

    fn bar(index: u32, start_sec: f32, end_sec: f32, driving_like: bool) -> BarFeature {
        BarFeature {
            bar_index: index,
            start_sec,
            end_sec,
            rms: if driving_like { 0.35 } else { 0.08 },
            crest: 2.0,
            low_db: if driving_like { -8.0 } else { -26.0 },
            mid_db: -12.0,
            high_db: -14.0,
            chroma: [0.0; 12],
            chord: None,
            local_key: None,
            onset_density: if driving_like { 6.0 } else { 0.6 },
            kick_salience: if driving_like { 0.8 } else { 0.1 },
            hat_salience: 0.2,
            vocal_presence: 0.0,
            vocal_confidence: None,
            acoustic_live: 0.0,
            ambient_sustained: 0.0,
            energy_slope: 0.0,
            section: SectionLabel::Unknown,
        }
    }

    #[test]
    fn fast_four_bar_dnb_breakdown_is_preserved_while_two_bar_fill_merges() {
        // 175 BPM => 1 bar = 1.371s, so 4 bars = 5.49s (< 6s).
        let bar_sec = 240.0 / 175.0;
        let bars_4: Vec<_> = (0..20)
            .map(|i| {
                let is_break = (8..12).contains(&i);
                bar(i, i as f32 * bar_sec, (i + 1) as f32 * bar_sec, !is_break)
            })
            .collect();
        let state_4 = driving(&bars_4, 0.35, 6.0);
        assert!(
            state_4[8..12].iter().all(|&d| !d),
            "4-bar breakdown at 175 BPM must remain non-driving: {state_4:?}"
        );

        let bars_2: Vec<_> = (0..20)
            .map(|i| {
                let is_fill = (8..10).contains(&i);
                bar(i, i as f32 * bar_sec, (i + 1) as f32 * bar_sec, !is_fill)
            })
            .collect();
        let state_2 = driving(&bars_2, 0.35, 6.0);
        assert!(
            state_2[8..10].iter().all(|&d| d),
            "2-bar fill inside a drop must merge back into driving: {state_2:?}"
        );
    }
}
