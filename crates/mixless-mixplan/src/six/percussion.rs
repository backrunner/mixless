//! SFX sometimes contains the hats and cymbals missing from a drum pickup.
//! Link only the affected passage. A loud effect on its own is insufficient.
use super::{timing::*, *};

fn detect(grid: &[Row], d: usize, lines: &Lines) -> Vec<(usize, usize)> {
    use crate::cursor::PolylineCursor;
    let power: Vec<_> = grid
        .iter()
        .map(|r| {
            let side = &r.side[d];
            let m = &side.power;
            let dry = side.dry_band;
            [
                dry.iter().sum(),
                dry[2],
                m.contribution(2, DRUMS),
                m.contribution(2, SFX),
                (0..3).map(|b| m.contribution(b, DRUMS)).sum(),
            ]
        })
        .collect();
    let mean = power.iter().map(|r| r[0]).sum::<f32>() / power.len().max(1) as f32;
    let mut flags = vec![(false, false); grid.len()];
    let mut drums_c = PolylineCursor::new(&lines[DRUMS]);
    let mut sfx_c = PolylineCursor::new(&lines[SFX]);
    for (i, w) in power.windows(WINDOW).enumerate() {
        let j = i + WINDOW / 2;
        let r = &grid[j];
        let sum = |k: usize| w.iter().map(|v| v[k]).sum::<f32>() / WINDOW as f32;
        let high = sum(1);
        let total = sum(0);
        let on = drums_c.sample(r.u) >= 0.8
            && sfx_c.sample(r.u) <= 0.2
            && total >= (mean * 0.01).max(1e-9)
            && high >= total * 0.00316228
            // Require an audible kit somewhere in the spectrum. A sweep
            // alone can own nearly all the top end through a breakdown.
            && sum(4) >= total * 0.00316228
            && sum(2) < 0.4 * high
            && sum(3) > 0.5 * high;
        flags[j] = (on && r.side[d].gain >= 0.25118864, on);
    }
    let mut passages = regions(&flags);
    // A single loud transient can light up eight overlapping windows.
    // Require support in the underlying frames too.
    passages.retain(|&(a, b)| {
        power[a..=b]
            .iter()
            .filter(|v| v[1] > 1e-10 && v[3] > 0.5 * v[1])
            .count()
            >= WINDOW
    });
    passages
}

pub(super) fn refine(p: &MixPlan, grid: &[Row], mix: &mut SixStemMix) -> bool {
    let mut changed = false;
    for (d, lines) in [&mut mix.outgoing, &mut mix.incoming]
        .into_iter()
        .enumerate()
    {
        if !lines[SFX].nodes.iter().any(|&(_, g)| g <= 0.2) {
            continue;
        }
        let passages = detect(grid, d, lines);
        if passages.is_empty() {
            continue;
        }
        lines[SFX] = blend(
            p,
            grid,
            &passages,
            d,
            &lines[SFX],
            // Do not turn down an effect if the original gain crosses
            // above the kit during a short gap or the boundary fade.
            |u| lines[DRUMS].sample(u).max(lines[SFX].sample(u)),
            0.75,
        );
        changed = true;
    }
    changed
}
