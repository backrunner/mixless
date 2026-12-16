//! Native voice evidence supplements (never lowers) the DSP foreground risk.
use crate::{AnalysisOptions, VocalModelStatus};
use mixless_protocol::TrackAnalysis;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Interval {
    start_sec: f64,
    end_sec: f64,
    confidence: f64,
    acoustic_live: f64,
    ambient_sustained: f64,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn mixless_voice_analyze(
        stereo: *const f32,
        frames: usize,
        sr: u32,
        output: *mut Interval,
        capacity: u32,
        budget_seconds: f64,
    ) -> i32;
}

pub(crate) fn enhance(
    analysis: &mut TrackAnalysis,
    stereo: &[f32],
    options: &AnalysisOptions,
) -> VocalModelStatus {
    if !options.native_vocals {
        return VocalModelStatus::Disabled;
    }
    // Do not publish a partial pass when the tail was skipped or time expired.
    if analysis.duration_sec > 600. || analysis.duration_sec < 1.5 || options.vocal_budget.is_zero()
    {
        return VocalModelStatus::BudgetSkipped;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stereo;
        VocalModelStatus::Unavailable
    }
    #[cfg(target_os = "macos")]
    {
        use std::sync::{Condvar, Mutex, OnceLock};
        static MODEL: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
        let (lock, cvar) = MODEL.get_or_init(|| (Mutex::new(false), Condvar::new()));
        // Wait briefly for concurrent batch imports using a condvar instead of
        // polling sleeps so waiting threads wake immediately upon completion.
        let wait_deadline =
            std::time::Instant::now() + options.vocal_budget.min(std::time::Duration::from_secs(1));
        {
            let mut busy = lock.lock().unwrap_or_else(|p| p.into_inner());
            while *busy {
                let Some(remaining) =
                    wait_deadline.checked_duration_since(std::time::Instant::now())
                else {
                    return VocalModelStatus::Busy;
                };
                if remaining.is_zero() {
                    return VocalModelStatus::Busy;
                }
                let (guard, timeout) = cvar
                    .wait_timeout(busy, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                busy = guard;
                if *busy && timeout.timed_out() {
                    return VocalModelStatus::Busy;
                }
            }
            *busy = true;
        }
        struct Release<'a>(&'a Mutex<bool>, &'a Condvar);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                let mut busy = self.0.lock().unwrap_or_else(|p| p.into_inner());
                *busy = false;
                self.1.notify_one();
            }
        }
        let _guard = Release(lock, cvar);
        let mut intervals =
            vec![Interval::default(); (analysis.duration_sec / 0.75).ceil() as usize + 8];
        // SAFETY: both slices stay live until the synchronous native call has
        // removed its observer. Writes are bounded by the supplied capacity.
        let count = unsafe {
            mixless_voice_analyze(
                stereo.as_ptr(),
                stereo.len() / 2,
                analysis.sample_rate,
                intervals.as_mut_ptr(),
                intervals.len() as u32,
                options.vocal_budget.as_secs_f64().min(5.),
            )
        };
        match count {
            -2 => VocalModelStatus::BudgetSkipped,
            n if n <= 0 || n as usize > intervals.len() => VocalModelStatus::Unavailable,
            n => {
                intervals.truncate(n as usize);
                if apply(analysis, &intervals) {
                    VocalModelStatus::Applied
                } else {
                    VocalModelStatus::Unavailable
                }
            }
        }
    }
}

fn apply(analysis: &mut TrackAnalysis, intervals: &[Interval]) -> bool {
    if intervals.iter().any(|v| {
        !v.start_sec.is_finite()
            || !v.end_sec.is_finite()
            || !v.confidence.is_finite()
            || !v.acoustic_live.is_finite()
            || !v.ambient_sustained.is_finite()
            || v.start_sec < 0.
            || v.end_sec <= v.start_sec
            || v.end_sec > analysis.duration_sec as f64 + 0.1
            || !(0.0..=1.0).contains(&v.confidence)
            || !(0.0..=1.0).contains(&v.acoustic_live)
            || !(0.0..=1.0).contains(&v.ambient_sustained)
    }) || intervals
        .windows(2)
        .any(|p| p[1].start_sec < p[0].start_sec - 0.001)
    {
        return false;
    }
    // `intervals` is validated sorted by `start_sec` (within 1 ms tolerance);
    // precompute prefix max `end_sec` so overlapping intervals can be swept in O(M + I).
    let mut prefix_max_end = Vec::with_capacity(intervals.len());
    let mut max_end = f64::NEG_INFINITY;
    for v in intervals {
        max_end = max_end.max(v.end_sec);
        prefix_max_end.push(max_end);
    }
    let mut m_lo = 0usize;
    for moment in &mut analysis.moments {
        let center = (moment.start_sec + moment.end_sec) as f64 * 0.5;
        if m_lo > 0 && prefix_max_end[m_lo - 1] > center {
            m_lo = prefix_max_end.partition_point(|&e| e <= center);
        } else {
            while m_lo < intervals.len() && prefix_max_end[m_lo] <= center {
                m_lo += 1;
            }
        }
        let mut best = None;
        for v in &intervals[m_lo..] {
            if v.start_sec > center + 0.002 {
                break;
            }
            if center >= v.start_sec && center < v.end_sec {
                best =
                    Some(best.map_or(v.confidence as f32, |old: f32| old.max(v.confidence as f32)));
            }
        }
        moment.vocal_confidence = best;
    }
    let mut b_lo = 0usize;
    for bar in &mut analysis.bars {
        let b_start = bar.start_sec as f64;
        let b_end = bar.end_sec as f64;
        let bar_len = (bar.end_sec - bar.start_sec).max(1e-4) as f64;
        if b_lo > 0 && prefix_max_end[b_lo - 1] > b_start {
            b_lo = prefix_max_end.partition_point(|&e| e <= b_start);
        } else {
            while b_lo < intervals.len() && prefix_max_end[b_lo] <= b_start {
                b_lo += 1;
            }
        }
        let mut weighted = 0.;
        let mut peak_voice = 0f64;
        let mut acoustic_w = 0.;
        let mut ambient_w = 0.;
        let mut weight_sum = 0.;
        let mut covered_lo = f64::INFINITY;
        let mut covered_hi = f64::NEG_INFINITY;
        for interval in &intervals[b_lo..] {
            if interval.start_sec > b_end + 0.002 {
                break;
            }
            let lo = b_start.max(interval.start_sec);
            let hi = b_end.min(interval.end_sec);
            let overlap = hi - lo;
            if overlap > 0. {
                weighted += interval.confidence * overlap;
                acoustic_w += interval.acoustic_live * overlap;
                ambient_w += interval.ambient_sustained * overlap;
                weight_sum += overlap;
                if overlap >= (0.25 * bar_len).min(0.35) {
                    peak_voice = peak_voice.max(interval.confidence);
                }
                covered_lo = covered_lo.min(lo);
                covered_hi = covered_hi.max(hi);
            }
        }
        let span = (covered_hi - covered_lo).max(0.);
        if weight_sum > 0. && span >= bar_len * 0.25 {
            let mean_voice = weighted / weight_sum;
            let voice =
                (0.55 * mean_voice + 0.45 * peak_voice.max(mean_voice)).clamp(0., 1.) as f32;
            bar.vocal_confidence = Some(voice);
            bar.vocal_presence = bar.vocal_presence.max(voice);
            bar.acoustic_live = bar
                .acoustic_live
                .max((acoustic_w / weight_sum).clamp(0., 1.) as f32);
            bar.ambient_sustained = bar
                .ambient_sustained
                .max((ambient_w / weight_sum).clamp(0., 1.) as f32);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track() -> TrackAnalysis {
        crate::features::analyze(
            mixless_protocol::TrackId(1),
            &vec![0.; 22050 * 8 * 2],
            22050,
        )
    }
    #[test]
    fn model_evidence_cannot_clear_a_foreground_and_invalid_results_are_atomic() {
        let mut a = track();
        for b in &mut a.bars {
            b.vocal_presence = 0.8;
        }
        assert!(apply(
            &mut a,
            &[Interval {
                start_sec: 0.,
                end_sec: 8.,
                confidence: 0.05,
                ..Default::default()
            }]
        ));
        assert!(a.bars.iter().all(|b| b.vocal_presence == 0.8));
        let before: Vec<_> = a.bars.iter().map(|b| b.vocal_confidence).collect();
        assert!(!apply(
            &mut a,
            &[
                Interval {
                    start_sec: 0.,
                    end_sec: 8.,
                    confidence: 0.9,
                    ..Default::default()
                },
                Interval {
                    start_sec: 7.,
                    end_sec: 8.,
                    confidence: f64::NAN,
                    ..Default::default()
                }
            ]
        ));
        assert_eq!(
            before,
            a.bars
                .iter()
                .map(|b| b.vocal_confidence)
                .collect::<Vec<_>>()
        );
    }
    #[test]
    fn missing_model_coverage_is_unknown_and_budget_skip_preserves_dsp() {
        let mut a = track();
        assert!(apply(
            &mut a,
            &[Interval {
                start_sec: 0.,
                end_sec: 0.1,
                confidence: 0.9,
                ..Default::default()
            }]
        ));
        assert!(a.bars.iter().all(|b| b.vocal_confidence.is_none()));
        assert_eq!(
            enhance(
                &mut a,
                &[],
                &AnalysisOptions {
                    native_vocals: true,
                    vocal_budget: std::time::Duration::ZERO
                }
            ),
            VocalModelStatus::BudgetSkipped
        );
    }
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "runs the macOS 12+ system model; validate explicitly on a Mac"]
    fn native_model_runs_and_deadline_discards_partial_results() {
        let mut a = track();
        let pcm = vec![0.; 22050 * 8 * 2];
        // Verify actual inference separately from the production two-second
        // budget: a cold model load during compilation can use that budget.
        assert_eq!(
            enhance(
                &mut a,
                &pcm,
                &AnalysisOptions {
                    native_vocals: true,
                    vocal_budget: std::time::Duration::from_secs(5),
                }
            ),
            VocalModelStatus::Applied
        );
        assert!(a.bars.iter().any(|b| b.vocal_confidence.is_some()));
        let mut b = track();
        assert_eq!(
            enhance(
                &mut b,
                &pcm,
                &AnalysisOptions {
                    native_vocals: true,
                    vocal_budget: std::time::Duration::from_nanos(1)
                }
            ),
            VocalModelStatus::BudgetSkipped
        );
        assert!(b.bars.iter().all(|b| b.vocal_confidence.is_none()));
    }
}
