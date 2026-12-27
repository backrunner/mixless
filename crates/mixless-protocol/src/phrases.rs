//! Shared phrase semantics for cue suggestions and transition planning.
use crate::{SectionLabel as S, TrackAnalysis};

mod relative;
pub use relative::{relative_recoveries, PeakEvidence, PeakScope, TrackPeaks};

/// Primary cue locations and the end of non-silent bars, in source seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixCuePoints {
    pub entry: f32,
    pub exit: f32,
    pub audible_end: f32,
}

/// Audible IN and the natural OUT after the main peak, in source seconds.
/// Keep the visible cue suggestions and the planner on the same anchors.
pub fn automatic_mix_points(t: &TrackAnalysis) -> Option<MixCuePoints> {
    let mut audible = t
        .bars
        .iter()
        .filter(|b| b.rms > 0.001 && b.section != S::Silence);
    let first = audible.next()?;
    let last = audible.next_back().unwrap_or(first);
    let entry = first.start_sec;
    // The natural exit follows the main drop, the moment the track builds
    // towards, not a shorter preview drop before it.
    let exit = main_peak(t, entry)
        .filter(|&(start, end)| {
            end - start >= 8. && end > entry + 16. && drop_suspension(t, end).is_none()
        })
        .or_else(|| {
            peak_ranges(t).into_iter().find(|&(start, end)| {
                end - start >= 8. && end > entry + 16. && drop_suspension(t, end).is_none()
            })
        })
        .map_or(last.end_sec.min(t.duration_sec), |(_, end)| end);
    Some(MixCuePoints {
        entry,
        exit,
        audible_end: last.end_sec,
    })
}

/// Merge adjacent peak variations before applying the minimum duration. A
/// timbre or vocal change inside a drop does not finish its musical phrase.
pub fn peak_ranges(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    relative::cached_peak_ranges(track, compute_peak_ranges)
}

pub fn with_peak_ranges<T>(track: &TrackAnalysis, f: impl FnOnce(&[(f32, f32)]) -> T) -> T {
    relative::with_cached_peak_ranges(track, compute_peak_ranges, f)
}

fn compute_peak_ranges(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    let mut peaks: Vec<(f32, f32)> = Vec::new();
    if track.sections.len() < 2 {
        return peaks;
    }
    for s in &track.sections {
        if !matches!(s.label, S::Drop | S::Chorus) {
            continue;
        }
        if let Some(last) = peaks.last_mut() {
            if (s.start_sec - last.1).abs() < 0.1 {
                last.1 = s.end_sec;
                continue;
            }
        }
        peaks.push((s.start_sec, s.end_sec));
    }
    // Coarse Drop/Chorus labels can cover a quieter arrangement within a
    // heavily limited recording. Only independently measured, sustained arrangement
    // retreat may split such a run; a periodic marker alone never does.
    for (lo, hi) in relative_recoveries(track) {
        peaks = peaks
            .into_iter()
            .flat_map(|(start, end)| {
                if lo > start && hi < end {
                    vec![(start, lo), (hi, end)]
                } else {
                    vec![(start, end)]
                }
            })
            .collect();
    }
    peaks.retain(|&(start, end)| end - start >= 3.5 * local_bar(track, start));
    peaks
}

fn local_bar(track: &TrackAnalysis, sec: f32) -> f32 {
    track
        .bars
        .iter()
        .find(|b| b.start_sec <= sec + 0.01 && b.end_sec > sec + 0.01)
        .map(|b| b.end_sec - b.start_sec)
        .filter(|d| *d >= 0.5)
        .unwrap_or(track.tempo.meter_num.max(1) as f32 * 60. / track.tempo.global_bpm.max(20.))
}

/// Sustained kit withdrawal while a tonal bed remains. A synth can keep the
/// mixture loud and spectrally similar throughout a useful breakdown. Compare
/// separated power on either side, not a mixture novelty threshold.
pub fn percussion_release(track: &TrackAnalysis, start: f32, end: f32) -> bool {
    let Some(stems) = &track.stems else {
        return false;
    };
    let width = end - start;
    if width < 2. * local_bar(track, start) - 0.05
        || start < width
        || end >= track.duration_sec - 0.05
    {
        return false;
    }
    let powers = |lo: f32, hi: f32| -> Option<[f32; 3]> {
        let first = stems.frames.partition_point(|f| f.end_sec <= lo);
        let (mut seconds, mut sum) = (0., [0.; 3]);
        for f in stems.frames[first..]
            .iter()
            .take_while(|f| f.start_sec < hi)
        {
            let w = (f.end_sec.min(hi) - f.start_sec.max(lo)).max(0.);
            seconds += w;
            for i in 0..3 {
                sum[i] += f.rms[i].powi(2) * w;
            }
        }
        (seconds >= (hi - lo) * 0.95).then(|| sum.map(|v| v / seconds))
    };
    let (Some(before), Some(after)) = (powers(start - width, start), powers(start, end)) else {
        return false;
    };
    // At least 6 dB kit retreat; the former kit must actually have been
    // audible. Silence, separator leakage and bass-only mutes do not qualify.
    before[1] > before.iter().sum::<f32>() * 0.01
        && after[1] <= before[1] * 0.25
        && after[2] >= before[2] * 0.25
        && after[2] > after.iter().sum::<f32>() * 0.1
        && [0., 0.5].into_iter().all(|part| {
            powers(start + width * part, start + width * (part + 0.5))
                .is_some_and(|p| p[1] <= before[1] * 0.35)
        })
}

/// A short, measured retreat between sustained peaks is a suspension. Length
/// alone cannot distinguish one from a usable short breakdown. Compare its
/// source duration with both surrounding passages, independently of half/double
/// tempo interpretation, then require level, bass and attack retreat + return.
fn compute_drop_suspensions(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    peak_ranges(track)
        .windows(2)
        .filter_map(|pair| {
            let (start, end) = (pair[0].1, pair[1].0);
            (end > start + 0.1
                && (end - start) * 2. <= (pair[0].1 - pair[0].0).min(pair[1].1 - pair[1].0)
                // A recovery with its own supported phrase is an independent
                // passage, even between much longer peaks. Do not consume it just
                // because the whole interval is quieter than those peaks.
                && !track.phrase_boundaries.iter().any(|p| {
                    p.confidence >= 0.5 && p.time_sec > start + 0.08 && p.time_sec < end - 0.08
                })
                && track
                    .sections
                    .iter()
                    .filter(|s| s.start_sec < end && s.end_sec > start)
                    .all(|s| {
                        matches!(
                            s.label,
                            S::Break | S::Breakdown | S::BuildUp | S::Silence | S::Unknown
                        )
                    })
                && measured_retreat(track, start, end))
            .then_some((start, end))
        })
        .collect()
}

pub fn drop_suspension(track: &TrackAnalysis, sec: f32) -> Option<(f32, f32)> {
    if let Some(cached) = relative::cached_drop_suspension(track, sec, compute_drop_suspensions) {
        return cached;
    }
    peak_ranges(track).windows(2).find_map(|pair| {
        let (start, end) = (pair[0].1, pair[1].0);
        (end > start + 0.1
            && (end - start) * 2. <= (pair[0].1 - pair[0].0).min(pair[1].1 - pair[1].0)
            && sec >= start - 0.05
            && sec < end - 0.05
            // A recovery with its own supported phrase is an independent
            // passage, even between much longer peaks. Do not consume it just
            // because the whole interval is quieter than those peaks.
            && !track.phrase_boundaries.iter().any(|p| {
                p.confidence >= 0.5 && p.time_sec > start + 0.08 && p.time_sec < end - 0.08
            })
            && track
                .sections
                .iter()
                .filter(|s| s.start_sec < end && s.end_sec > start)
                .all(|s| {
                    matches!(
                        s.label,
                        S::Break | S::Breakdown | S::BuildUp | S::Silence | S::Unknown
                    )
                })
            && measured_retreat(track, start, end))
        .then_some((start, end))
    })
}

struct Activity {
    rms: f32,
    low_db: f32,
    attacks: f32,
}

fn activity(track: &TrackAnalysis, start: f32, end: f32) -> Option<Activity> {
    let (mut seconds, mut power, mut bass, mut attacks) = (0., 0., 0., 0.);
    for b in &track.bars {
        let w = (end.min(b.end_sec) - start.max(b.start_sec)).max(0.);
        if w == 0. {
            continue;
        }
        if ![b.rms, b.low_db, b.onset_density]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        seconds += w;
        power += b.rms * b.rms * w;
        bass += 10f32.powf(b.low_db / 10.) * w;
        attacks += b.onset_density * w;
    }
    (seconds > 0. && seconds >= (end - start) * 0.95).then(|| Activity {
        rms: (power / seconds).sqrt(),
        low_db: 10. * (bass / seconds).max(f32::MIN_POSITIVE).log10(),
        attacks: attacks / seconds,
    })
}

fn measured_retreat(track: &TrackAnalysis, start: f32, end: f32) -> bool {
    let width = end - start;
    let (Some(before), Some(gap), Some(after)) = (
        activity(track, start - width, start),
        activity(track, start, end),
        activity(track, end, end + width),
    ) else {
        return false;
    };
    // These are contrast thresholds, not genre/tempo rules: at least 3 dB
    // overall retreat, 6 dB bass retreat and a third fewer attacks on BOTH
    // sides. A changed section label or a single bass mute is insufficient.
    gap.rms <= before.rms.min(after.rms) * std::f32::consts::FRAC_1_SQRT_2
        && gap.low_db <= before.low_db.min(after.low_db) - 6.
        && before.attacks > 0.
        && after.attacks > 0.
        && gap.attacks <= before.attacks.min(after.attacks) * (2. / 3.)
        && after.rms >= before.rms * 0.5
        && after.low_db >= before.low_db - 6.
}

#[cfg(test)]
mod tests;

/// The peaks a play-through is held to, each one played whole. Adjacent
/// drop and chorus sections form one run, and a short run stays whole: a
/// section boundary inside it is a variation, not an exit. A run longer than
/// 32 bars is a sequence of complete sections (a sung track can stay at full
/// energy for minutes), so it splits on the boundaries the analysis measured,
/// keeping every part at least eight bars long.
pub fn peak_units(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    relative::cached_peak_units(track, compute_peak_units)
}

pub fn with_peak_units<T>(track: &TrackAnalysis, f: impl FnOnce(&[(f32, f32)]) -> T) -> T {
    relative::with_cached_peak_units(track, compute_peak_units, f)
}

fn compute_peak_units(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    let bar = track.tempo.meter_num.max(1) as f32 * 60. / track.tempo.global_bpm.max(20.);
    let mut units = Vec::new();
    for (start, end) in peak_ranges(track) {
        if end - start <= 32. * bar + 0.05 {
            units.push((start, end));
            continue;
        }
        let mut from = start;
        for edge in track
            .sections
            .iter()
            .map(|s| s.start_sec)
            .filter(|&t| t > start + 0.05 && t < end - 0.05)
        {
            if edge - from >= 8. * bar - 0.05 && end - edge >= 8. * bar - 0.05 {
                units.push((from, edge));
                from = edge;
            }
        }
        units.push((from, end));
    }
    units
}

/// The track's full-weight peaks: at least eight bars long and within ~1.2 dB
/// of the loudest peak's median bar level. A lighter first chorus is not the
/// moment the track is waiting for.
pub fn major_peaks(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    relative::cached_major_peaks(track, compute_major_peaks)
}

pub fn with_major_peaks<T>(track: &TrackAnalysis, f: impl FnOnce(&[(f32, f32)]) -> T) -> T {
    relative::with_cached_major_peaks(track, compute_major_peaks, f)
}

fn compute_major_peaks(track: &TrackAnalysis) -> Vec<(f32, f32)> {
    let peaks = peak_units(track);
    let medians: Vec<f32> = peaks
        .iter()
        .map(|p| {
            let mut rms: Vec<_> = track
                .bars
                .iter()
                .filter(|b| b.start_sec >= p.0 - 0.01 && b.end_sec <= p.1 + 0.01)
                .map(|b| b.rms)
                .collect();
            rms.sort_by(f32::total_cmp);
            rms.get(rms.len() / 2).copied().unwrap_or(0.)
        })
        .collect();
    let top = medians.iter().copied().fold(0., f32::max);
    let bar = track.tempo.meter_num.max(1) as f32 * 60. / track.tempo.global_bpm.max(20.);
    let major: Vec<_> = peaks
        .iter()
        .zip(medians)
        .filter(|(p, m)| *m >= top * 0.87 && p.1 - p.0 >= 7.5 * bar)
        .map(|(&p, _)| p)
        .collect();
    if major.is_empty() {
        peaks
    } else {
        major
    }
}

/// The peak a play-through owes: the first major peak still ahead of the
/// entry that is the track's main drop, at least 80% as long as the longest
/// one left. A shorter first drop is a preview; leaving after it skips the
/// moment the track builds towards. Peaks are compared as whole runs of drop
/// and chorus, so a long run split into sections still counts as one drop.
pub fn main_peak(track: &TrackAnalysis, entry: f32) -> Option<(f32, f32)> {
    let ahead: Vec<_> = major_peaks(track)
        .into_iter()
        .filter(|p| p.1 > entry + 0.1)
        .collect();
    let ranges = peak_ranges(track);
    let run = |p: &(f32, f32)| {
        ranges
            .iter()
            .copied()
            .find(|r| r.0 <= p.0 + 0.05 && r.1 >= p.1 - 0.05)
            .unwrap_or(*p)
    };
    let longest = ahead
        .iter()
        .map(|p| run(p))
        .map(|r| r.1 - r.0)
        .fold(0., f32::max);
    let first = ahead.iter().find(|p| {
        let r = run(p);
        r.1 - r.0 >= 0.8 * longest - 0.05
    })?;
    // The run is owed through its last section that is still a major peak.
    let r = run(first);
    ahead
        .into_iter()
        .filter(|p| p.0 >= r.0 - 0.05 && p.1 <= r.1 + 0.05)
        .last()
}

/// A full-weight peak followed by an independently phrased, measured release.
/// This gives a set planner an earlier opportunity than the longest-drop cue;
/// it does not move that generic cue or authorize a cut inside either phrase.
pub fn released_peak(track: &TrackAnalysis, entry: f32) -> Option<(f32, f32)> {
    let major = major_peaks(track);
    peak_ranges(track).into_iter().find(|&(start, end)| {
        if start < entry - 0.05
            || !major
                .iter()
                .any(|p| p.0 >= start - 0.05 && (p.1 - end).abs() < 0.05)
            || drop_suspension(track, end).is_some()
            || !track.phrase_boundaries.iter().any(|p| {
                (p.time_sec - end).abs() < 0.08 && p.confidence >= 0.5 && p.novelty >= 0.15
            })
        {
            return false;
        }
        let Some(release_end) = track
            .phrase_boundaries
            .iter()
            .filter(|p| p.time_sec > end + 0.08 && p.confidence >= 0.5)
            .map(|p| p.time_sec)
            .min_by(f32::total_cmp)
        else {
            return false;
        };
        // A whole recovery phrase must be quieter than a whole preceding
        // phrase. The peak must have supplied at least two such phrases;
        // one impact, a fill or a final silent tail cannot satisfy this.
        let width = release_end - end;
        if end - start < 2. * width - 0.05 || release_end >= track.duration_sec - 0.05 {
            return false;
        }
        let mut covered = end;
        for s in track
            .sections
            .iter()
            .filter(|s| s.start_sec < release_end && s.end_sec > end)
        {
            if s.start_sec > covered + 0.05
                || !matches!(s.label, S::Break | S::Breakdown | S::Outro)
            {
                return false;
            }
            covered = s.end_sec;
        }
        if covered < release_end - 0.05 {
            return false;
        }
        let (Some(before), Some(after)) = (
            activity(track, end - width, end),
            activity(track, end, release_end),
        ) else {
            return false;
        };
        // Same contrast evidence as a suspension, but this release has its
        // own phrase. Gain and half/double tempo interpretations do not alter
        // these source-time comparisons. Silence is not a layering bed.
        after.rms > before.rms * 0.05
            && after.rms <= before.rms * std::f32::consts::FRAC_1_SQRT_2
            && after.low_db <= before.low_db - 6.
            && before.attacks > 0.
            && after.attacks <= before.attacks * (2. / 3.)
    })
}
