//! A build earns a release. Compare the push before the boundary, the
//! resolution it would have reached and the material actually replacing it.
use crate::grid::Grid;
use mixless_protocol::TrackAnalysis;

#[derive(Clone, Copy)]
struct Impact {
    level: f32,
    bass: f32,
    edge: f32,
    activity: f32,
}

fn db(power: f32) -> f32 {
    // Don't magnify changes in negligible bands or near-zero occupancy.
    10. * power.max(0.001).log10()
}

fn window(t: &TrackAnalysis, start: f32, end: f32) -> Option<Impact> {
    let reference = super::reference(t)?;
    let width = end - start;
    if width <= 0. || start < -0.001 || end > t.duration_sec + 0.001 {
        return None;
    }
    let mut sum = [0.; 4];
    let mut cursor = start;
    let first = t.bars.partition_point(|b| b.end_sec <= start);
    for bar in t.bars[first..].iter().take_while(|b| b.start_sec < end) {
        if (bar.start_sec - cursor) > 0.001 {
            return None;
        }
        let dt = bar.end_sec.min(end) - cursor;
        let bands = [bar.low_db, bar.mid_db, bar.high_db].map(|v| 10f32.powf(v / 10.));
        let total = bands.iter().sum::<f32>();
        if dt <= 0. || total <= 0. || !total.is_finite() {
            return None;
        }
        let level = (bar.rms / reference).powi(2);
        let activity = mixless_protocol::bar_energy(bar, reference).activity;
        // Spectral shares must be independent of the level term. A
        // crescendo returning to its own mix balance loses no colour.
        for (s, value) in sum
            .iter_mut()
            .zip([level, bands[0] / total, bands[2] / total, activity])
        {
            *s += value * dt;
        }
        cursor = bar.end_sec;
    }
    if end - cursor > 0.001 || !sum.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [level, bass, edge, activity] = sum.map(|s| db(s / width));
    Some(Impact {
        level,
        bass,
        edge,
        activity,
    })
}

fn loss(a: &TrackAnalysis, b: &TrackAnalysis, out: f32, input: f32) -> Option<f32> {
    let (ga, gb) = (Grid(a), Grid(b));
    let (x, y) = (ga.beat(out), gb.beat(input));
    let before = window(a, ga.sec(x - 2. * ga.meter()), out)?;
    let natural = window(a, out, ga.sec(x + 2. * ga.meter())).unwrap_or(before);
    let middle = gb.sec(y + gb.meter());
    let first = window(b, input, middle)?;
    let next = window(b, middle, gb.sec(y + 2. * gb.meter()))?;
    // Cap the expectation at twice the preceding power. A large natural
    // drop following a sparse build should not force another hard drop.
    // Average the two landing bars in dB so a lone hit can't cover a hole.
    let deficit = |get: fn(Impact) -> f32| {
        let expected = get(natural).clamp(get(before), get(before) + 3.);
        expected - (get(first) + get(next)) * 0.5
    };
    let level = deficit(|v| v.level);
    // A thin build may legitimately resolve softly. Compare attack
    // occupancy to what was actually playing, not to an unheard drum part.
    let rhythm = before.activity - (first.activity + next.activity) * 0.5;
    let spectrum = deficit(|v| v.bass).max(deficit(|v| v.edge));
    // Darker voicing alone, or half-time drums with the body intact,
    // do not establish a weak release. Require a second loss of support.
    // Two corroborating 3 dB losses (half the activity AND half the
    // spectral support) carry the same weight as a 6 dB level drop.
    Some(level.max(2. * rhythm.min(spectrum)).max(0.))
}

/// Use the existing 3/6 dB continuity budgets. A marginal loss progressively
/// spends the accent bonus. A severe loss removes this candidate only.
pub(crate) fn cost(a: &TrackAnalysis, b: &TrackAnalysis, out: f32, input: f32) -> Option<f32> {
    let Some(loss) = loss(a, b, out, input) else {
        return Some(0.);
    };
    (loss < 6.).then_some(0.20 * ((loss - 3.) / 3.).clamp(0., 1.))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel as S;

    #[test]
    fn loud_first_hit_or_bass_alone_cannot_answer_a_dense_build() {
        for (tempo, gain) in [(75., 0.1), (150., 1.), (300., 2.)] {
            let mut a = crate::tests::track(1, tempo, "8A", S::BuildUp, 32, 0.9, 0.2);
            let mut b = crate::tests::track(2, tempo, "8A", S::Drop, 32, 0.9, 0.2 * gain);
            for bar in a.bars.iter_mut().chain(&mut b.bars) {
                bar.onset_density = 48.;
            }
            let at = a.bars[8].start_sec;
            let input = b.bars[4].start_sec;
            let price = |x: &_, y: &_| cost(x, y, at, input);
            assert_eq!(price(&a, &b), Some(0.));
            b.bars[5].rms *= 0.1;
            assert_eq!(price(&a, &b), None);
            b.bars[5].rms *= 10.;
            for bar in &mut b.bars {
                bar.high_db -= 12.;
            }
            assert_eq!(price(&a, &b), Some(0.), "darker but equally active");
            for bar in &mut b.bars {
                bar.onset_density = 12.;
            }
            assert_eq!(price(&a, &b), None, "strong kick, little sustained drive");
            for bar in &mut a.bars[..8] {
                bar.onset_density = 12.;
            }
            assert_eq!(price(&a, &b), Some(0.), "gentle buildup");
        }
    }

    #[test]
    fn gradual_loss_before_the_limit_and_incomplete_evidence() {
        let a = crate::tests::track(1, 120., "8A", S::BuildUp, 32, 0.8, 0.2);
        let mut b = a.clone();
        for (loss_db, expected) in [(2.9, Some(0.)), (4.5, Some(0.1)), (6.1, None)] {
            for bar in &mut b.bars[8..10] {
                bar.rms = 0.2 * 10f32.powf(-loss_db / 20.);
            }
            let result = cost(&a, &b, 16., 16.);
            assert_eq!(result.is_some(), expected.is_some());
            if let Some(value) = expected {
                assert!((result.unwrap() - value).abs() < 1e-4);
            }
        }
        b.bars.remove(9);
        assert!(loss(&a, &b, 16., 16.).is_none());
        assert!(loss(&a, &b, 16., b.duration_sec - 2.).is_none());
    }
}
