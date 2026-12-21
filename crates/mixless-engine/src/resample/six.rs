//! Block downsampling for a six-stem stretcher input. Gains are constant
//! for this fill. Every output uses the same tap order as stereo_at().
use super::{Resampler, SampleSource, PHASES, TAPS};

const GROUP: usize = 8;
const WINDOW: usize = TAPS + 5 * (GROUP - 1);
type Stereo = [f32; 2];

impl Resampler {
    /// Return the number of complete output frames. Leave short tails,
    /// source edges and discontinuities to the regular interpolator.
    pub(crate) fn downsample_six(
        &self,
        source: &impl SampleSource,
        cursor: &mut f64,
        step: f64,
        looping: Option<(f64, f64)>,
        dst: &mut [f32],
    ) -> usize {
        // Below 1.05 the anti-alias filter blends with dry interpolation.
        // A step of five covers an input of 192 kHz at 44.1 kHz output.
        if !(1.05..=5.).contains(&step) || source.frames() < WINDOW as u64 {
            return 0;
        }
        let rate = step.log2() * 4.;
        let row = rate as usize;
        let blend = (rate - row as f64) as f32;
        let rows = &self.kernels.as_chunks::<TAPS>().0[row * (PHASES + 1)..];
        if step == 2. || step == 4. {
            if let Some(span) = integral_span(*cursor, looping, source.frames()) {
                let n = if step == 2. {
                    decimate::<2, { TAPS + 2 * (INTEGER - 1) }>(source, span, &rows[0], dst)
                } else {
                    decimate::<4, { TAPS + 4 * (INTEGER - 1) }>(source, span, &rows[0], dst)
                };
                *cursor += n as f64 * step;
                return n;
            }
        }
        let mut count = 0;
        for out in dst.as_chunks_mut::<{ 2 * GROUP }>().0 {
            let mut next = *cursor;
            // Accumulate step for every position, including fractional steps.
            // Computing the last position as first + n*step can change phase.
            let frames: [f64; GROUP] = std::array::from_fn(|_| {
                let frame = if let Some((lo, hi)) = looping {
                    lo + (next - lo).rem_euclid(hi - lo)
                } else {
                    next
                };
                next += step;
                frame
            });
            let origin = frames[0] as usize;
            let Some(first) = origin.checked_sub(TAPS / 2 - 1) else {
                break;
            };
            if first > source.frames() as usize - WINDOW {
                break;
            }
            let offsets = frames.map(|f| (f as usize).wrapping_sub(origin));
            if offsets.iter().any(|&i| i > WINDOW - TAPS) {
                break;
            }
            let Some(data) = source.tap_window::<WINDOW>(first) else {
                break;
            };
            let y = interpolate(&data, rows, blend, frames, offsets);
            out.copy_from_slice(y.as_flattened());
            count += GROUP;
            *cursor = next;
        }
        count
    }
}

const INTEGER: usize = 32;

// The input clock advances exactly for two or four integer source
// frames at a time. Stop at the first loop seam or track edge.
fn integral_span(cursor: f64, looping: Option<(f64, f64)>, frames: u64) -> Option<(usize, usize)> {
    // Keep every addition and loop difference exactly representable.
    let exact = |x: f64| x.fract() == 0. && x.abs() <= u32::MAX as f64;
    if !exact(cursor) || frames > u64::from(u32::MAX) {
        return None;
    }
    let (position, end) = match looping {
        None => (cursor, frames as f64),
        Some((lo, hi)) if exact(lo) && exact(hi) && hi > lo => (
            lo + (cursor - lo).rem_euclid(hi - lo),
            hi.min(frames as f64),
        ),
        _ => return None,
    };
    Some(((position as usize).checked_sub(TAPS / 2 - 1)?, end as usize))
}

fn decimate<const STRIDE: usize, const SAMPLES: usize>(
    source: &impl SampleSource,
    (mut first, end): (usize, usize),
    weights: &[f32; TAPS],
    dst: &mut [f32],
) -> usize {
    let mut count = 0;
    for out in dst.as_chunks_mut::<{ 2 * INTEGER }>().0 {
        if first + SAMPLES > end {
            break;
        }
        let Some(data) = source.tap_window::<SAMPLES>(first) else {
            break;
        };
        let mut y = [[0.; 2]; INTEGER];
        for (t, &w) in weights.iter().enumerate() {
            for (i, sample) in y.iter_mut().enumerate() {
                let [l, r] = data[STRIDE * i + t];
                sample[0] += l * w;
                sample[1] += r * w;
            }
        }
        out.copy_from_slice(y.as_flattened());
        count += INTEGER;
        first += STRIDE * INTEGER;
    }
    count
}

#[inline]
fn interpolate(
    data: &[Stereo; WINDOW],
    rows: &[[f32; TAPS]],
    blend: f32,
    frames: [f64; GROUP],
    offsets: [usize; GROUP],
) -> [Stereo; GROUP] {
    let mut weights = [[0.; TAPS]; GROUP];
    for (coeff, f) in weights.iter_mut().zip(frames) {
        let phase = f.fract() * PHASES as f64;
        let idx = phase as usize;
        let fraction = (phase - idx as f64) as f32;
        if blend == 0. && fraction == 0. {
            *coeff = rows[idx];
            continue;
        }
        let [a, b] = [&rows[idx], &rows[idx + 1]];
        let [c, d] = [&rows[idx + PHASES + 1], &rows[idx + PHASES + 2]];
        for tap in 0..TAPS {
            let lower = a[tap] + fraction * (b[tap] - a[tap]);
            let upper = c[tap] + fraction * (d[tap] - c[tap]);
            coeff[tap] = lower + blend * (upper - lower);
        }
    }
    let mut y = [[0.; 2]; GROUP];
    for t in 0..TAPS {
        for i in 0..GROUP {
            let s = data[offsets[i] + t];
            y[i][0] += s[0] * weights[i][t];
            y[i][1] += s[1] * weights[i][t];
        }
    }
    y
}
