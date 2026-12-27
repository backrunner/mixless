//! Monotonic cursor for `Polyline::sample` / `sample_log`. Preserves exact
//! interpolation bits while replacing repeated binary searches with O(1) scans.
use mixless_protocol::Polyline;

#[inline(always)]
pub(crate) fn exp_ln_20() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 20.0f32.ln().exp())
}

#[inline(always)]
pub(crate) fn exp_ln_250() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 250.0f32.ln().exp())
}

#[inline(always)]
pub(crate) fn exp_ln_20k() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 20000.0f32.ln().exp())
}

#[derive(Clone, Copy)]
pub(crate) struct PolylineCursor<'a> {
    nodes: &'a [(f32, f32)],
    next: usize,
}

impl<'a> PolylineCursor<'a> {
    #[inline]
    pub(crate) fn new(line: &'a Polyline) -> Self {
        Self {
            nodes: &line.nodes,
            next: 0,
        }
    }

    #[inline]
    fn locate(&mut self, bar: f32) -> usize {
        let len = self.nodes.len();
        if self.next > 0 && !(self.nodes[self.next - 1].0 <= bar) {
            // Fast backward step for reverse sweeps (e.g. `established_entry`);
            // NaN fails `>` and falls straight through to `partition_point`.
            let mut steps = 0;
            while self.next > 0 && self.nodes[self.next - 1].0 > bar && steps < 8 {
                self.next -= 1;
                steps += 1;
            }
            if self.next > 0 && !(self.nodes[self.next - 1].0 <= bar) {
                self.next = self.nodes.partition_point(|(u, _)| *u <= bar);
            }
        } else {
            while self.next < len && self.nodes[self.next].0 <= bar {
                self.next += 1;
            }
        }
        self.next
    }

    #[inline(always)]
    pub(crate) fn sample(&mut self, bar: f32) -> f32 {
        let len = self.nodes.len();
        if len == 0 {
            return 0.0;
        }
        let (first, value) = self.nodes[0];
        if len == 1 || bar <= first || (len == 2 && value.to_bits() == self.nodes[1].1.to_bits()) {
            return value;
        }
        let next = self.locate(bar);
        if next > 0 && next < len {
            let (a, x) = self.nodes[next - 1];
            let (b, y) = self.nodes[next];
            if x.to_bits() == y.to_bits() || (bar == a && x != 0.0 && a < b) {
                return x;
            }
            let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
            return x + t * (y - x);
        }
        self.nodes[len - 1].1
    }

    #[inline]
    pub(crate) fn sample_log(&mut self, bar: f32) -> f32 {
        let len = self.nodes.len();
        if len == 0 {
            return 0.0;
        }
        let (first, value) = self.nodes[0];
        if len == 1 || bar <= first {
            return value;
        }
        let next = self.locate(bar);
        if next > 0 && next < len {
            let (a, x) = self.nodes[next - 1];
            let (b, y) = self.nodes[next];
            if x == 20.0 && y == 20.0 {
                return exp_ln_20();
            }
            if x == 20000.0 && y == 20000.0 {
                return exp_ln_20k();
            }
            if x == 250.0 && y == 250.0 {
                return exp_ln_250();
            }
            let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
            return (x.max(1.0).ln() + t * (y.max(1.0).ln() - x.max(1.0).ln())).exp();
        }
        self.nodes[len - 1].1
    }
}

/// Cutoffs follow the playback engine's logarithmic frequency ramp, even
/// when an adjacent gain lane has the same timestamps.
#[inline]
pub(crate) fn sample_log_with_hint(line: &Polyline, hint: &mut usize, bar: f32) -> f32 {
    let mut cursor = PolylineCursor::new(line);
    cursor.next = (*hint).min(line.nodes.len());
    let value = cursor.sample_log(bar);
    *hint = cursor.next;
    value
}

#[derive(Clone, Copy)]
pub(crate) struct Bracket {
    next: usize,
    a_bits: u32,
    b_bits: u32,
    t: f32,
}

/// Stateless helper that keeps a single `usize` hint so callers can store
/// cursors without lifetime parameters (for example inside thread-local caches).
#[inline]
pub(crate) fn sample_with_hint(line: &Polyline, hint: &mut usize, bar: f32) -> f32 {
    let nodes = &line.nodes;
    let len = nodes.len();
    if len == 0 {
        return 0.0;
    }
    let (first, value) = nodes[0];
    if len == 1 || bar <= first {
        return value;
    }
    let mut next = (*hint).min(len);
    if next > 0 && !(nodes[next - 1].0 <= bar) {
        next = nodes.partition_point(|(u, _)| *u <= bar);
    } else {
        while next < len && nodes[next].0 <= bar {
            next += 1;
        }
    }
    *hint = next;
    if next > 0 && next < len {
        let (a, x) = nodes[next - 1];
        let (b, y) = nodes[next];
        let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
        return x + t * (y - x);
    }
    nodes[len - 1].1
}

/// Sample `line` and return the verified interpolation bracket so sibling lanes
/// sharing the exact same node timestamps can interpolate in O(1) without
/// scanning or dividing again.
#[inline]
pub(crate) fn sample_with_bracket(
    line: &Polyline,
    hint: &mut usize,
    bar: f32,
) -> (f32, Option<Bracket>) {
    let nodes = &line.nodes;
    let len = nodes.len();
    if len == 0 {
        return (0.0, None);
    }
    let (first, value) = nodes[0];
    if len == 1 || bar <= first {
        return (value, None);
    }
    let mut next = (*hint).min(len);
    if next > 0 && !(nodes[next - 1].0 <= bar) {
        next = nodes.partition_point(|(u, _)| *u <= bar);
    } else {
        while next < len && nodes[next].0 <= bar {
            next += 1;
        }
    }
    *hint = next;
    if next > 0 && next < len {
        let (a, x) = nodes[next - 1];
        let (b, y) = nodes[next];
        let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
        return (
            x + t * (y - x),
            Some(Bracket {
                next,
                a_bits: a.to_bits(),
                b_bits: b.to_bits(),
                t,
            }),
        );
    }
    (nodes[len - 1].1, None)
}

/// Sample `line` reusing a sibling lane's exact `(next, a, b, t)` bracket when
/// the adjacent node timestamps match bit-for-bit; otherwise falls back to
/// `sample_with_hint`.
#[inline(always)]
pub(crate) fn sample_shared(
    line: &Polyline,
    hint: &mut usize,
    bar: f32,
    bracket: Option<Bracket>,
) -> f32 {
    let nodes = &line.nodes;
    let len = nodes.len();
    if len == 0 {
        return 0.0;
    }
    if len == 1 {
        return nodes[0].1;
    }
    if let Some(br) = bracket {
        if br.next < len {
            let (a, x) = nodes[br.next - 1];
            let (b, y) = nodes[br.next];
            if a.to_bits() == br.a_bits && b.to_bits() == br.b_bits {
                return x + br.t * (y - x);
            }
        }
    }
    sample_with_hint(line, hint, bar)
}

#[inline]
pub(crate) fn source_seconds_with_cursor(
    p: &mixless_protocol::MixPlan,
    incoming: bool,
    u: f32,
    cursor: &mut PolylineCursor<'_>,
) -> f32 {
    let (source, op) = if incoming {
        (&p.incoming_source, &p.lanes.loop_b)
    } else {
        (&p.outgoing_source, &p.lanes.loop_a)
    };
    let sr = p.source_sample_rates[usize::from(incoming)];
    if let Some(&(last, _)) = source.nodes.last() {
        if u <= last
            && !op
                .as_ref()
                .is_some_and(|o| sr > 0 && o.length_src_frames > 0)
        {
            return cursor.sample(u);
        }
    }
    p.source_seconds_at(incoming, u)
}

#[inline]
pub(crate) fn source_seconds_with_hint(
    p: &mixless_protocol::MixPlan,
    incoming: bool,
    u: f32,
    hint: &mut usize,
) -> f32 {
    let (source, op) = if incoming {
        (&p.incoming_source, &p.lanes.loop_b)
    } else {
        (&p.outgoing_source, &p.lanes.loop_a)
    };
    let sr = p.source_sample_rates[usize::from(incoming)];
    if let Some(&(last, _)) = source.nodes.last() {
        if u <= last
            && !op
                .as_ref()
                .is_some_and(|o| sr > 0 && o.length_src_frames > 0)
        {
            return sample_with_hint(source, hint, u);
        }
    }
    p.source_seconds_at(incoming, u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hinted_cutoff_follows_octaves_in_both_directions() {
        let line = Polyline {
            nodes: vec![(0., 20.), (2., 2000.), (3., 80.)],
        };
        let mut hint = 0;
        for u in [-1., 0., 1., 2.5, 3., 4., 2., 1., 0.] {
            assert_eq!(
                sample_log_with_hint(&line, &mut hint, u),
                line.sample_log(u)
            );
        }
        assert!((sample_log_with_hint(&line, &mut hint, 1.) - 200.).abs() < 0.001);
    }

    #[test]
    fn cursor_matches_polyline_sample_and_sample_log_bit_for_bit() {
        let line = Polyline {
            nodes: (0..=128)
                .map(|i| (i as f32 / 8., 20. + i as f32 * 150.))
                .collect(),
        };
        let mut cursor = PolylineCursor::new(&line);
        let mut log_cursor = PolylineCursor::new(&line);
        let mut hint = 0usize;
        for i in -10..=300 {
            let u = i as f32 / 17.;
            assert_eq!(cursor.sample(u).to_bits(), line.sample(u).to_bits());
            assert_eq!(
                sample_with_hint(&line, &mut hint, u).to_bits(),
                line.sample(u).to_bits()
            );
            assert_eq!(
                log_cursor.sample_log(u).to_bits(),
                line.sample_log(u).to_bits()
            );
        }
        // Out-of-order and NaN/signed-zero reset check.
        for u in [
            12.3,
            0.0,
            -0.0,
            16.0,
            f32::NAN,
            3.7,
            -1.0,
            20.0,
            f32::NAN,
            5.25,
        ] {
            assert_eq!(cursor.sample(u).to_bits(), line.sample(u).to_bits());
            assert_eq!(
                sample_with_hint(&line, &mut hint, u).to_bits(),
                line.sample(u).to_bits()
            );
            assert_eq!(
                log_cursor.sample_log(u).to_bits(),
                line.sample_log(u).to_bits()
            );
        }
    }
}
