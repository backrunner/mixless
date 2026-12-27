//! The incoming passage is established by its sounding content, not silent lanes.
use super::signal;
use mixless_protocol::{MixPlan, TrackAnalysis};

fn present(raw: [f32; 4], heard: [f32; 4], voice: bool, reference: f32) -> bool {
    let total: f32 = raw.iter().sum();
    if total <= reference * 0.01 {
        return true;
    }
    let foreground = raw[0] + raw[2];
    // The same 3 dB complete-bar presence budget used for peak weight. A
    // continuing outgoing kit may supply rhythm, but cannot supply B's melody.
    let content = if foreground > reference * 0.02 {
        heard[0] + heard[2] >= foreground * 0.5
    } else {
        heard.iter().sum::<f32>() >= total * 0.5
    };
    content && (!voice || raw[0] <= total * 0.01 || heard[0] >= raw[0] * 0.5)
}

fn covered(
    sampler: &mut signal::Sampler<'_>,
    p: &MixPlan,
    b: &TrackAnalysis,
    lo: f32,
    hi: f32,
    reference: f32,
) -> Option<bool> {
    let n = p.summary.as_ref()?.length_bars as f32;
    let gain_b_n = crate::level::routed::projection(p)
        .and_then(|g| g.endpoint_end().map(|k| k.gain(1)))
        .unwrap_or_else(|| p.lanes.gain_b.sample(n));
    let trim = 10f32.powf(gain_b_n / 10.).max(1e-12);
    let mut raw = [0.; 4];
    let mut heard = [0.; 4];
    let mut voice = false;
    for i in 0..16 {
        let f = sampler.sample_incoming(b, lo + (hi - lo) * (i as f32 + 0.5) / 16.)?;
        for s in 0..4 {
            raw[s] += f.raw[s] / 16.;
            heard[s] += f.heard[s] / (16. * trim);
        }
        voice |= f.voice;
    }
    Some(present(raw, heard, voice, reference))
}

/// Start of the final established incoming passage, in source seconds. Missing
/// source/stem evidence retains the conservative control-only interpretation.
pub fn established_entry(p: &MixPlan, b: &TrackAnalysis) -> f32 {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    if n < 1. || p.incoming_source.nodes.is_empty() || p.lanes.loop_b.is_some() {
        return super::control_entry(p);
    }
    let Some(reference) = signal::reference(b) else {
        return super::control_entry(p);
    };
    let gain_b_n = crate::level::routed::projection(p)
        .and_then(|g| g.endpoint_end().map(|k| k.gain(1)))
        .unwrap_or_else(|| p.lanes.gain_b.sample(n));
    let trim = 10f32.powf(gain_b_n / 10.).max(1e-12);
    let mut sampler = signal::Sampler::new(p);
    let mut entry = p.t_in_b;
    for i in (0..(n * 16.) as usize).rev() {
        let u = (i as f32 + 0.5) / 16.;
        let Some(f) = sampler.sample_incoming(b, u) else {
            return super::control_entry(p);
        };
        if !present(f.raw, f.heard.map(|v| v / trim), f.voice, reference) {
            entry = p.source_seconds_at(true, (i + 1) as f32 / 16.);
            break;
        }
    }
    // A complementary fade during a peak's first bar can still deliver its
    // full-weight opening. Credit it only with B's own content and only when
    // the remaining passage is already established; drums alone cannot do it.
    let grid = crate::grid::Grid(b);
    let end_source = p.incoming_source.sample(n) + 0.001;
    for (start, _) in crate::drops::peaks(b) {
        let end = grid.sec(grid.beat(start) + grid.meter());
        if start >= p.t_in_b - 0.05
            && start < entry
            && end >= entry
            && end <= end_source
            && covered(
                &mut sampler,
                p,
                b,
                signal::bar_at(p, start),
                signal::bar_at(p, end),
                reference,
            ) == Some(true)
        {
            entry = start;
        }
    }
    entry.clamp(p.t_in_b, p.t_end_b)
}

fn first_audible_entry(p: &MixPlan, b: &TrackAnalysis) -> Option<f32> {
    let n = p.summary.as_ref()?.length_bars as f32;
    if n < 1. || p.incoming_source.nodes.is_empty() || p.lanes.loop_b.is_some() {
        return None;
    }
    let reference = signal::reference(b)?;
    let gain_b_n = crate::level::routed::projection(p)
        .and_then(|g| g.endpoint_end().map(|k| k.gain(1)))
        .unwrap_or_else(|| p.lanes.gain_b.sample(n));
    let trim = 10f32.powf(gain_b_n / 10.).max(1e-12);
    let mut sampler = signal::Sampler::new(p);
    for i in 0..(n * 16.) as usize {
        let u = (i as f32 + 0.5) / 16.;
        let f = sampler.sample_incoming(b, u)?;
        let heard_total: f32 = f.heard.iter().map(|v| *v / trim).sum();
        if heard_total > reference * 0.01 {
            return Some(
                p.source_seconds_at(true, i as f32 / 16.)
                    .clamp(p.t_in_b, p.t_end_b),
            );
        }
    }
    Some(p.t_end_b)
}

/// Use the existing skipped-peak cost for peaks hidden by the arrangement too,
/// and claw back nominal `Intro` / early-position credit when the incoming
/// playhead rolls completely muted past its nominal entrance section.
/// This is a preference, never permission to expose an incomplete vocal line.
pub(crate) fn arrival_debt(p: &MixPlan, b: &TrackAnalysis) -> f32 {
    let entry = established_entry(p, b);
    let mut debt = SKIPPED_PEAK
        * crate::drops::skipped(b, entry).saturating_sub(crate::drops::skipped(b, p.t_in_b)) as f32;
    if let Some(first) = first_audible_entry(p, b) {
        let muted_sec = (first - p.t_in_b).max(0.);
        if muted_sec > 0.25 {
            debt += 0.03 / 1.4 * (muted_sec / b.duration_sec.max(1.));
            if crate::score::section(b, p.t_in_b + 0.001) == mixless_protocol::SectionLabel::Intro
                && crate::score::section(b, first + 0.01) != mixless_protocol::SectionLabel::Intro
            {
                debt += 0.065 / 1.4;
            }
        }
    }
    debt
}

/// A legal breath need not start a new line. Only hearing a few last syllables
/// can lose most of a phrase, even with the backing and the total level intact.
/// Do not penalize an entirely withheld singer or a complete new entrance.
pub(crate) fn vocal_fragment(p: &MixPlan, b: &TrackAnalysis) -> bool {
    if p.summary.is_none() || p.failure_reason.is_some() || p.lanes.loop_b.is_some() {
        return false;
    }
    // An immediate launch has no source ramp. It still exposes the remainder
    // of the line at the source cue, at full level.
    let immediate = p.incoming_source.nodes.is_empty();
    if immediate
        && !p.summary.as_ref().is_some_and(|s| {
            s.length_bars == 0 && s.strategy == mixless_protocol::StrategyId::DryCut
        })
    {
        return false;
    }
    let Some(stems) = &b.stems else { return false };
    let Some(reference) = signal::reference(b) else {
        return false;
    };
    let gap = 2. * crate::vocals::normalized_pulse(b.tempo.global_bpm);
    let trim = 10f32
        .powf(p.lanes.gain_b.sample(p.overlap_end_bar()) / 10.)
        .max(1e-12);
    let mut sampler = signal::Sampler::new(p);
    // The complete source phrase can extend on both sides of the mix. At
    // least 150 ms must emerge above half power and over 6 dB of the phrase's
    // energy must be missing. Short, fully muted phrases do not qualify.
    let fragment = |raw: f32, heard: f32, exposed: f32| exposed >= 0.15 && heard < raw * 0.25;
    let mut last = f32::NEG_INFINITY;
    let (mut raw, mut heard, mut exposed) = (0., 0., 0.);
    for frame in &stems.frames {
        if frame.start_sec > p.t_end_b && frame.start_sec - last > gap {
            break;
        }
        let sec = 0.5 * (frame.start_sec + frame.end_sec);
        let power = frame.band_db[0]
            .iter()
            .map(|db| 10f32.powf(*db / 10.))
            .sum::<f32>();
        if power < 0.002 * reference
            || (frame.vocal_activity < 0.2 && !crate::vocals::held_note(b, sec))
        {
            continue;
        }
        if frame.start_sec - last > gap {
            if fragment(raw, heard, exposed) {
                return true;
            }
            (raw, heard, exposed) = (0., 0., 0.);
        }
        last = frame.end_sec;
        let dt = frame.end_sec - frame.start_sec;
        let gain = if sec < p.t_in_b {
            0.
        } else if immediate || sec >= p.t_end_b {
            1.
        } else {
            let Some(sample) = sampler.sample_incoming(b, signal::bar_at(p, sec)) else {
                return false;
            };
            (sample.heard[0] / (sample.raw[0] * trim).max(1e-12)).clamp(0., 1.)
        };
        raw += power * dt;
        heard += power * dt * gain;
        if gain > 0.5 {
            exposed += dt;
        }
    }
    fragment(raw, heard, exposed)
}

const SKIPPED_PEAK: f32 = 0.08 / 1.4;

/// Lower bound for one skipped peak per source window. Only charge it when
/// a candidate must keep the required stems silent past the last point
/// where the opening could still earn credit. No estimate of actual gain.
pub(crate) struct ArrivalFloor {
    voice: f32,
    foreground: f32,
    any: f32,
}

impl ArrivalFloor {
    pub(crate) fn new(p: &MixPlan, b: &TrackAnalysis) -> Option<Self> {
        let n = p.summary.as_ref()?.length_bars as f32;
        if n < 1. || p.incoming_source.nodes.is_empty() || p.lanes.loop_b.is_some() {
            return None;
        }
        let at = crate::drops::major_peaks(b)
            .into_iter()
            .map(|p| p.0)
            .filter(|&t| t >= p.t_in_b - 0.05 && t < p.t_end_b - 0.05)
            .min_by(f32::total_cmp)?;
        let reference = signal::reference(b)?;
        let grid = crate::grid::Grid(b);
        // established_entry may rewind to the start of a covered first
        // bar. Walk those possible rewinds backwards, allowing every
        // opening to qualify even before we know its routed power.
        let mut deadline = at;
        for (start, _) in crate::drops::peaks(b).into_iter().rev() {
            if start >= p.t_in_b - 0.05 && (start <= deadline || start - 0.05 <= at) {
                deadline = deadline.max(grid.sec(grid.beat(start) + grid.meter()));
            }
        }
        let mut sampler = signal::Sampler::new(p);
        let mut result = Self {
            voice: f32::INFINITY,
            foreground: f32::INFINITY,
            any: f32::INFINITY,
        };
        // Match the backwards scan exactly. A later failure can only
        // confirm the debt. Stop at missing evidence, since that would
        // switch the full scan to its control-only fallback.
        for i in (0..(n * 16.) as usize).rev() {
            let u = (i as f32 + 0.5) / 16.;
            let entry = p.source_seconds_at(true, (i + 1) as f32 / 16.);
            if entry <= deadline || entry - 0.05 <= at {
                break;
            }
            let Some(f) = sampler.sample_incoming(b, u) else {
                break;
            };
            // Even unlimited power on the remaining parts cannot
            // compensate for a missing voice or foreground here.
            let absent = |heard| !present(f.raw, heard, f.voice, reference);
            let inf = f32::INFINITY;
            if absent([0.; 4]) {
                result.any = u;
            }
            if absent([0., inf, 0., inf]) {
                result.foreground = u;
            }
            if absent([0., inf, inf, inf]) {
                result.voice = u;
            }
        }
        result.any.is_finite().then_some(result)
    }
    pub(crate) fn minimum(&self, incoming: &[crate::composition::Fade; 4]) -> f32 {
        // Leave two 1/64-bar control knots for interpolation. At these
        // sample points a closed part is zero through the routed mixer.
        let closed = |s: usize, u: f32| incoming[s].start.min(incoming[s].end) > u + 1. / 32.;
        if closed(0, self.voice)
            || closed(0, self.foreground) && closed(2, self.foreground)
            || (0..4).all(|s| closed(s, self.any))
        {
            SKIPPED_PEAK
        } else {
            0.
        }
    }
}
