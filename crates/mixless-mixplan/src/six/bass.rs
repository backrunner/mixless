//! Test up to 12 beat-aligned delays of a short bass exchange. Preserve
//! both curves, including a break between roots, and the deck handoff.
//! Never fill an intentional rhythm break between different tempos.
use super::{timing::*, *};
use mixless_protocol::TransitionMode;

fn near(x: f32, y: f32) -> bool {
    (x - y).abs() < 1e-4
}

/// Find the changing segment of a single, complete ramp of at most one beat.
fn ramp(line: &Polyline, from: f32, to: f32) -> Option<(f32, f32)> {
    if !near(line.sample(0.), from)
        || line
            .nodes
            .windows(2)
            .any(|w| (w[0].1 - w[1].1) * (to - from) > 1e-4)
    {
        return None;
    }
    let start = line.nodes.windows(2).find(|w| !near(w[1].1, from))?[0].0;
    let end = line.nodes.iter().find(|v| near(v.1, to))?.0;
    (end > start && end - start <= 0.2501).then_some((start, end))
}

fn exchange(p: &MixPlan, a: &Polyline, b: &Polyline) -> Option<(f32, f32, f32)> {
    if p.transition_mode != Some(TransitionMode::BeatBlend) {
        return None;
    }
    let (start, release) = ramp(a, 1., 0.)?;
    let (onset, end) = ramp(b, 0., 1.)?;
    // A fitted swap may reach full level before the end of its stage.
    // Keep the roots disjoint, even if the new one takes only one hop.
    let separate = near(release, onset) && p.handoff_bar.is_some_and(|u| near(u, onset));
    let complementary = near(end - onset, 1. / 16.)
        && near(start, onset)
        && near(release, end)
        && a.nodes
            .iter()
            .chain(&b.nodes)
            .all(|&(u, _)| near(a.sample(u) + b.sample(u), 1.));
    (separate || complementary).then_some((start, onset, end))
}

fn shift(line: &mut Polyline, start: f32, end: f32, delta: f32) {
    let first = line.sample(0.);
    let last = line.nodes.last().map_or(end + delta, |n| n.0);
    let mut nodes = vec![(0., first)];
    nodes.push((start + delta, line.sample(start)));
    nodes.extend(
        line.nodes
            .iter()
            .filter(|n| n.0 > start && n.0 < end)
            .map(|&(u, x)| (u + delta, x)),
    );
    nodes.push((end + delta, line.sample(end)));
    if last > end + delta {
        nodes.push((last, line.sample(last)));
    }
    line.nodes = nodes;
}

struct Low {
    u: f32,
    // Residual + bass covariance, so phase cancellation is preserved
    // without evaluating both 6x6 quadratic forms for every delay.
    residual: f32,
    cross: [f32; 2],
    bass: [f32; 2],
}

fn predict_into(
    rows: &[Low],
    a: &Polyline,
    b: &Polyline,
    delta: f32,
    range: Option<(f32, f32)>,
    samples: &mut Vec<f32>,
    out: &mut Vec<(f32, f32)>,
) {
    use crate::cursor::PolylineCursor;
    samples.clear();
    out.clear();
    if rows.len() < WINDOW {
        return;
    }
    let mut ca = PolylineCursor::new(a);
    let mut cb = PolylineCursor::new(b);
    samples.extend(rows.iter().map(|row| {
        let u = row.u - delta;
        let ga = ca.sample(u);
        let gb = cb.sample(u);
        let mut power = row.residual;
        power += ga * (row.cross[0] + ga * row.bass[0]);
        power += gb * (row.cross[1] + gb * row.bass[1]);
        power.max(0.)
    }));
    for (i, w) in samples.windows(WINDOW).enumerate() {
        let u = (rows[i].u + rows[i + WINDOW - 1].u) * 0.5;
        if let Some((lo, hi)) = range {
            if u < lo || u > hi {
                continue;
            }
        }
        let power = w.iter().sum::<f32>() / WINDOW as f32;
        out.push((u, 10. * power.max(1e-12).log10()));
    }
}

fn median(db: &[(f32, f32)], center: f32) -> Option<f32> {
    let mut values: Vec<_> = db
        .iter()
        .filter(|v| (v.0 - center).abs() <= 0.25)
        .map(|v| v.1)
        .collect();
    if values.len() < 4 {
        return None;
    }
    values.sort_by(f32::total_cmp);
    Some((values[(values.len() - 1) / 2] + values[values.len() / 2]) * 0.5)
}

struct Loss {
    deviation: f32,
    gap_frames: usize,
    peak: f32,
    missing_db_sec: f32,
}

// Measure how long the bass is missing as well as how deep the hole is.
// A single unchanged dip elsewhere can obscure a successful repair if we
// compare the worst window alone.
fn measure_into(
    db: &[(f32, f32)],
    a: f32,
    b: f32,
    from: f32,
    to: f32,
    offsets: &mut Vec<f32>,
    deficits: &mut Vec<f32>,
) -> Loss {
    let mut gap_frames = 0;
    let mut peak = 0f32;
    let mut missing_db_sec = 0.;
    offsets.clear();
    deficits.clear();
    for &(u, v) in db.iter().filter(|v| v.0 >= a + 0.375 && v.0 <= b - 0.375) {
        let diff = v - (from + (to - from) * (u - a) / (b - a));
        gap_frames += usize::from(diff < -6.);
        missing_db_sec += (-diff - 6.).max(0.) * STEP;
        peak = peak.max(diff);
        offsets.push(diff.abs());
        deficits.push((-diff).max(0.));
    }
    offsets.sort_by(f32::total_cmp);
    let p90 = offsets.get(offsets.len() * 9 / 10).copied().unwrap_or(0.);
    let deepest = deficits
        .windows(WINDOW)
        .map(|w| w.iter().sum::<f32>() / WINDOW as f32)
        .fold(0., f32::max);
    Loss {
        deviation: p90.max(deepest),
        gap_frames,
        peak,
        missing_db_sec,
    }
}

pub(super) fn refine(
    p: &mut MixPlan,
    pair: [&StemAnalysis; 2],
    grid: &[Row],
    mix: &mut SixStemMix,
) -> bool {
    use crate::cursor::PolylineCursor;
    let line = &mix.incoming[BASS];
    let exit = &mix.outgoing[BASS];
    let Some((start, onset, end)) = exchange(p, exit, line) else {
        return false;
    };
    let beats = ((p.overlap_end_bar() - end - 0.75) * 4.)
        .floor()
        .clamp(0., 12.) as usize;
    if start < 0.75 || start < p.incoming_start_bar || beats == 0 {
        return false;
    }
    let mut cursors: [[PolylineCursor<'_>; 6]; 2] = [
        std::array::from_fn(|i| PolylineCursor::new(&mix.outgoing[i])),
        std::array::from_fn(|i| PolylineCursor::new(&mix.incoming[i])),
    ];
    let rows: Vec<_> = grid
        .iter()
        .filter(|r| r.u >= start - 1.5 && r.u <= end + 4.5)
        .map(|r| {
            let mut row = Low {
                u: r.u,
                residual: 0.,
                cross: [0.; 2],
                bass: [0.; 2],
            };
            for (d, side) in r.side.iter().enumerate() {
                let mut gains: [f32; 6] = std::array::from_fn(|i| cursors[d][i].sample(r.u));
                gains[BASS] = 0.;
                let amp = side.band_gain[0].powi(2);
                let other = amp * side.power.projected(0, gains);
                row.residual += other;
                row.bass[d] = amp * side.power.bands[0][BASS];
                gains[BASS] = 1.;
                row.cross[d] = amp * side.power.projected(0, gains) - other - row.bass[d];
            }
            row
        })
        .collect();
    // Leave space on each side for the reference levels, including
    // transitions shorter than the maximum three-bar search.
    let a = start - 0.5;
    let b = end + beats as f32 * 0.25 + 0.5;
    let mut samples = Vec::with_capacity(rows.len());
    let mut db = Vec::with_capacity(rows.len());
    let mut offsets = Vec::with_capacity(rows.len());
    let mut deficits = Vec::with_capacity(rows.len());
    predict_into(&rows, exit, line, 0., None, &mut samples, &mut db);
    let (Some(from), Some(to)) = (median(&db, a), median(&db, b)) else {
        return false;
    };
    if from.min(to) < -55. || (from - to).abs() > 15. {
        return false;
    }
    let original = measure_into(&db, a, b, from, to, &mut offsets, &mut deficits);
    if original.deviation < 6. || original.gap_frames < WINDOW {
        return false;
    }
    let mut best = (original.missing_db_sec, 0.);
    let eval_range = Some((a + 0.375, b - 0.375));
    for i in 1..=beats {
        let delta = i as f32 * 0.25;
        predict_into(&rows, exit, line, delta, eval_range, &mut samples, &mut db);
        let candidate = measure_into(&db, a, b, from, to, &mut offsets, &mut deficits);
        // Demand 200 ms fewer missing frames and at least a 1 dB
        // improvement over 400 ms. Prefer the earlier beat on near ties.
        if candidate.missing_db_sec + 0.1 < best.0
            && candidate.missing_db_sec + 0.4 < original.missing_db_sec
            && candidate.deviation <= original.deviation + 0.1
            && candidate.gap_frames + 4 <= original.gap_frames
            && candidate.peak <= original.peak.max(3.) + 0.5
        {
            best = (candidate.missing_db_sec, delta);
        }
    }
    let delta = best.1;
    if delta == 0. {
        return false;
    }
    // Only move a bass stage that describes this attack. A short fitted
    // attack can finish early inside that stage. Preserve the stage width.
    let stage = p.stages.iter().position(|s| {
        near(s.start_bar, onset) && s.end_bar >= end - 1e-4 && s.end_bar <= onset + 0.2501
    });
    let boundary = stage.map_or(end, |i| p.stages[i].end_bar);
    if p.stages.iter().any(|s| {
        s.start_bar > boundary + 1e-4 && s.start_bar < boundary + delta
            || s.start_bar >= boundary - 1e-4 && s.end_bar <= boundary + delta
    }) {
        return false;
    }
    let original = [mix.outgoing[BASS].clone(), mix.incoming[BASS].clone()];
    shift(&mut mix.outgoing[BASS], start, end, delta);
    shift(&mut mix.incoming[BASS], start, end, delta);
    if !keys::bass_guard(p, pair, grid, mix, start, end + delta) {
        [mix.outgoing[BASS], mix.incoming[BASS]] = original;
        return false;
    }
    if let Some(i) = stage {
        if i > 0 {
            p.stages[i - 1].end_bar = onset + delta;
        }
        p.stages[i].start_bar = onset + delta;
        p.stages[i].end_bar = boundary + delta;
        if let Some(next) = p.stages.get_mut(i + 1) {
            next.start_bar = boundary + delta;
        }
    }
    true
}
