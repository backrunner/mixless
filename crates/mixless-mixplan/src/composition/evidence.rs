use super::{Fade, PlanContext};
use mixless_protocol::{MixPlan, Polyline, StemKind, TrackAnalysis};
use std::sync::OnceLock;

pub(super) struct Frame {
    pub u: f32,
    pub sec: f32,
    pub bands: [[[f32; 3]; 4]; 2],
    pub voice: [f32; 2],
}

/// Only the source clock determines these observations. A candidate's
/// playback seconds, pitch, control envelopes and scores are always its own.
/// Both initializers are sequential leaf computations with no Rayon work.
#[derive(Default)]
pub(crate) struct SourceWindow {
    power: OnceLock<Option<Vec<Power>>>,
    voices: OnceLock<Box<[Fade]>>,
}

const POWER_SAMPLES: usize = 129;

struct Power {
    bands: [[f32; 3]; 4],
    voice: f32,
}

impl SourceWindow {
    // Reserve before publication so concurrent lazy fills cannot overshoot
    // the cache budget. At most one chop per quarter bar and one breath
    // per stem frame. Box the sorted list to discard Vec growth slack.
    pub(crate) fn reservation(t: &TrackAnalysis, source: &Polyline, n: f32) -> usize {
        let frames = t.stems.as_ref().map_or(0, |s| {
            let lo = source.sample(0.);
            let hi = source.sample(n);
            s.frames
                .partition_point(|f| f.start_sec < hi)
                .saturating_sub(s.frames.partition_point(|f| f.start_sec < lo))
        });
        let fades = frames.saturating_add((n * 4.) as usize + 1);
        (std::mem::size_of::<Self>() + POWER_SAMPLES * std::mem::size_of::<Power>())
            .saturating_add(fades.saturating_mul(std::mem::size_of::<Fade>()))
    }

    pub(super) fn voices(&self, source: &Polyline, t: &TrackAnalysis, n: f32) -> &[Fade] {
        self.voices
            .get_or_init(|| voice_windows(source, t, n, 0.125).into_boxed_slice())
    }

    fn power(&self, t: &TrackAnalysis, source: &Polyline, n: f32, launch: f32) -> Option<&[Power]> {
        self.power
            .get_or_init(|| measure(t, source, n, launch))
            .as_deref()
    }
}

fn measure(t: &TrackAnalysis, source: &Polyline, n: f32, launch: f32) -> Option<Vec<Power>> {
    crate::level::evidence::with_part_frames(t, |frames| {
        let mut cursor = crate::cursor::PolylineCursor::new(source);
        let mut result = Vec::with_capacity(POWER_SAMPLES);
        for i in 0..POWER_SAMPLES {
            let u = n * i as f32 / (POWER_SAMPLES - 1) as f32;
            let mut bands = [[0.; 3]; 4];
            let mut voice = 0f32;
            // Never sample a parked source before its audible launch.
            if u + 0.0001 >= launch {
                let base_sec = cursor.sample(u);
                let max_sec = t.duration_sec - 0.001;
                for j in 0..5 {
                    let sec = (base_sec + (j as f32 - 2.) * 0.05).clamp(0., max_sec);
                    let (activity, parts) = frames.at(sec)?;
                    voice = voice.max(activity);
                    for (sum, part) in bands.iter_mut().zip(parts) {
                        for band in 0..3 {
                            sum[band] += part[band] / 5.;
                        }
                    }
                }
            }
            result.push(Power { bands, voice });
        }
        Some(result)
    })
}

#[cfg(test)]
pub(super) fn frames(p: &MixPlan, ctx: &PlanContext<'_>) -> Option<Vec<Frame>> {
    measured_frames(p, ctx, [&SourceWindow::default(), &SourceWindow::default()])
}

pub(super) fn measured_frames(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    windows: [&SourceWindow; 2],
) -> Option<Vec<Frame>> {
    let n = p.summary.as_ref()?.length_bars as f32;
    ctx.outgoing.stems.as_ref()?;
    let a = windows[0].power(ctx.outgoing, &p.outgoing_source, n, 0.)?;
    let b = windows[1].power(ctx.incoming, &p.incoming_source, n, p.incoming_start_bar)?;
    let mut clk_c = crate::cursor::PolylineCursor::new(&p.clock);
    let mut result = Vec::with_capacity(POWER_SAMPLES);
    for (i, (a, b)) in a.iter().zip(b).enumerate() {
        let u = n * i as f32 / (POWER_SAMPLES - 1) as f32;
        result.push(Frame {
            u,
            sec: clk_c.sample(u),
            bands: [a.bands, b.bands],
            voice: [a.voice, b.voice],
        });
    }
    Some(result)
}

/// Fade only while the singer is resting. A low frame between consonants or
/// a sustained note at a section edge cannot authorize removing a phrase.
pub(super) fn voice_windows(
    source: &mixless_protocol::Polyline,
    t: &TrackAnalysis,
    n: f32,
    minimum_bars: f32,
) -> Vec<Fade> {
    let Some(meters) = &t.stems else {
        return vec![];
    };
    if let Some(windows) = crate::level::evidence::with_track_vocal(t, |power, vi| {
        Some(voice_windows_indexed(
            source,
            t,
            meters,
            power,
            vi,
            n,
            minimum_bars,
        ))
    }) {
        return windows;
    }
    voice_windows_fallback(source, t, meters, n, minimum_bars)
}

fn voice_windows_indexed(
    source: &mixless_protocol::Polyline,
    t: &TrackAnalysis,
    meters: &mixless_protocol::StemAnalysis,
    power: &crate::level::evidence::TrackPower,
    vi: &crate::vocals::VocalIndex,
    n: f32,
    minimum_bars: f32,
) -> Vec<Fade> {
    let mut windows = vec![];
    let window_start = source.sample(0.);
    let window_end = source.sample(n);
    // A corroborated repeating sample can fade as a rhythmic part while the
    // same control would truncate a sentence. Skip entirely when fewer than
    // 6 vocal notes can reach this window.
    let may_have_chops = vi.notes_len() >= 6
        && (!vi.monotonic_ends() || {
            let lo_idx = power.frame_index_at(window_start);
            let hi_idx = power
                .frame_index_at(window_end)
                .min(meters.frames.len().saturating_sub(1));
            let lo_pat = meters
                .frames
                .get(lo_idx)
                .map_or(window_start, |f| (f.start_sec + f.end_sec) * 0.5)
                .min(window_start);
            let hi_pat = meters
                .frames
                .get(hi_idx)
                .map_or(window_end, |f| (f.start_sec + f.end_sec) * 0.5)
                .max(window_end);
            vi.has_any_pattern_near(lo_pat, hi_pat)
        });
    if may_have_chops {
        let min_w = minimum_bars.max(0.25);
        for i in 0..=(n * 4.) as usize {
            let u = i as f32 / 4.;
            let end = u + min_w;
            if end <= n {
                let s = crate::smooth::timing::sample_nodes(&source.nodes, u);
                let e = crate::smooth::timing::sample_nodes(&source.nodes, end);
                if s.is_finite() && e.is_finite() && e >= s + 0.05 {
                    let steps = ((e - s) / 0.25).ceil() as usize;
                    let all_chop = (0..=steps).all(|k| {
                        let sec = s + (e - s) * k as f32 / steps as f32;
                        let fi = power.frame_index_at(sec);
                        meters
                            .frames
                            .get(fi)
                            .filter(|f| f.start_sec <= sec)
                            .and_then(|f| vi.pattern_at(t, fi, (f.start_sec + f.end_sec) * 0.5))
                            .is_some()
                    });
                    if all_chop {
                        windows.push(Fade { start: u, end });
                    }
                }
            }
        }
    }
    let chops_pushed = !windows.is_empty();
    let first_frame = meters
        .frames
        .partition_point(|f| f.start_sec < window_start);
    let last_frame = meters.frames.partition_point(|f| f.start_sec < window_end);
    let mut bar_hint = 0usize;
    let mut first_idx = first_frame;
    let mut last_idx = first_frame;
    let mut prev_u = f32::NEG_INFINITY;
    let mut sorted = !chops_pushed;
    for fi in first_frame..last_frame {
        if vi.is_active(fi) {
            continue;
        }
        let frame = &meters.frames[fi];
        let u = super::bar_at_hint(source, &mut bar_hint, frame.start_sec);
        let (lo, hi) = ((u - 0.5).max(0.), (u + 0.5).min(n));
        let seconds_per_bar = (crate::smooth::timing::sample_nodes(&source.nodes, hi)
            - crate::smooth::timing::sample_nodes(&source.nodes, lo))
            / (hi - lo).max(0.001);
        let width = minimum_bars.max(0.2 / seconds_per_bar.max(0.01));
        if u + width > n {
            continue;
        }
        let (start, end) = (
            crate::smooth::timing::sample_nodes(&source.nodes, u),
            crate::smooth::timing::sample_nodes(&source.nodes, u + width),
        );
        if first_idx > 0 && !(meters.frames[first_idx - 1].end_sec <= start) {
            first_idx = meters.frames.partition_point(|f| f.end_sec <= start);
        } else {
            while first_idx < meters.frames.len() && meters.frames[first_idx].end_sec <= start {
                first_idx += 1;
            }
        }
        if last_idx < first_idx || (last_idx > 0 && !(meters.frames[last_idx - 1].start_sec < end))
        {
            last_idx = meters.frames.partition_point(|f| f.start_sec < end);
        } else {
            while last_idx < meters.frames.len() && meters.frames[last_idx].start_sec < end {
                last_idx += 1;
            }
        }
        if first_idx >= last_idx {
            continue;
        }
        if vi.any_active_in(first_idx, last_idx) {
            continue;
        }
        let covered_ok = if (end - start) > 0.01
            && vi.contiguous_in(first_idx, last_idx)
            && meters.frames[first_idx].start_sec <= start
            && meters.frames[last_idx - 1].end_sec >= end
        {
            true
        } else {
            let mut covered = 0f32;
            for f in &meters.frames[first_idx..last_idx] {
                covered += (f.end_sec.min(end) - f.start_sec.max(start)).max(0.);
            }
            covered >= (end - start) * 0.95
        };
        if !covered_ok {
            continue;
        }
        if vi.continues_cached(t, (start + end) * 0.5) {
            continue;
        }
        if !vi.all_negligible_in(first_idx, last_idx) {
            let blocked = vi.has_supported_note(start, end).unwrap_or_else(|| {
                let note_limit = meters.notes.partition_point(|note| note.start_sec < end);
                meters.notes[..note_limit].iter().any(|note| {
                    note.stem == StemKind::Vocals
                        && note.confidence >= 0.45
                        && note.end_sec > start
                        && crate::vocals::note_supported(t, note)
                })
            });
            if blocked {
                continue;
            }
        }
        if sorted && prev_u.total_cmp(&u).is_gt() {
            sorted = false;
        }
        prev_u = u;
        windows.push(Fade {
            start: u,
            end: u + width,
        });
    }
    if !sorted {
        windows.sort_by(|a, b| a.start.total_cmp(&b.start));
    }
    windows
}

fn voice_windows_fallback(
    source: &mixless_protocol::Polyline,
    t: &TrackAnalysis,
    meters: &mixless_protocol::StemAnalysis,
    n: f32,
    minimum_bars: f32,
) -> Vec<Fade> {
    let mut windows = vec![];
    // A corroborated repeating sample can fade as a rhythmic part while the
    // same control would truncate a sentence. Require local evidence across
    // the entire fade; final heard harmony and energy checks still apply.
    let mut src_u = crate::cursor::PolylineCursor::new(source);
    let mut src_end = crate::cursor::PolylineCursor::new(source);
    for i in 0..=(n * 4.) as usize {
        let u = i as f32 / 4.;
        let end = u + minimum_bars.max(0.25);
        if end <= n && crate::vocals::chops(t, src_u.sample(u), src_end.sample(end)) {
            windows.push(Fade { start: u, end });
        }
    }
    // A transcribed note in separator leakage is not a sung foreground.
    // Use a relative -40 dB power floor, invariant to recording gain.
    let negligible = |f: &mixless_protocol::StemFrame| {
        f.rms[0].powi(2) <= (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001
    };
    // Include exact measured quiet-frame starts so a short real breath is
    // not lost between subdivisions of the planner grid.
    let window_start = source.sample(0.);
    let window_end = source.sample(n);
    let first_frame = meters
        .frames
        .partition_point(|f| f.start_sec < window_start);
    let last_frame = meters.frames.partition_point(|f| f.start_sec < window_end);
    let note_limit = meters
        .notes
        .partition_point(|note| note.start_sec < window_end);
    let mut vocal_notes: Vec<(&mixless_protocol::StemNote, Option<bool>)> = meters.notes
        [..note_limit]
        .iter()
        .filter(|note| {
            note.stem == StemKind::Vocals && note.confidence >= 0.45 && note.end_sec > window_start
        })
        .map(|note| (note, None))
        .collect();
    let mut bar_hint = 0usize;
    let mut lo_c = crate::cursor::PolylineCursor::new(source);
    let mut hi_c = crate::cursor::PolylineCursor::new(source);
    let mut start_c = crate::cursor::PolylineCursor::new(source);
    let mut end_c = crate::cursor::PolylineCursor::new(source);
    let mut first_idx = first_frame;
    let mut last_idx = first_frame;
    let mut note_lo = 0usize;
    for frame in meters.frames[first_frame..last_frame]
        .iter()
        .filter(|f| f.vocal_activity < 0.2 || negligible(f))
    {
        let u = super::bar_at_hint(source, &mut bar_hint, frame.start_sec);
        let (lo, hi) = ((u - 0.5).max(0.), (u + 0.5).min(n));
        let seconds_per_bar = (hi_c.sample(hi) - lo_c.sample(lo)) / (hi - lo).max(0.001);
        let width = minimum_bars.max(0.2 / seconds_per_bar.max(0.01));
        if u + width > n {
            continue;
        }
        let (start, end) = (start_c.sample(u), end_c.sample(u + width));
        if first_idx > 0 && !(meters.frames[first_idx - 1].end_sec <= start) {
            first_idx = meters.frames.partition_point(|f| f.end_sec <= start);
        } else {
            while first_idx < meters.frames.len() && meters.frames[first_idx].end_sec <= start {
                first_idx += 1;
            }
        }
        if last_idx < first_idx || (last_idx > 0 && !(meters.frames[last_idx - 1].start_sec < end))
        {
            last_idx = meters.frames.partition_point(|f| f.start_sec < end);
        } else {
            while last_idx < meters.frames.len() && meters.frames[last_idx].start_sec < end {
                last_idx += 1;
            }
        }
        let fs = &meters.frames[first_idx..last_idx];
        if fs.is_empty() {
            continue;
        }
        let mut covered = 0f32;
        let mut all_negligible = true;
        let mut has_active = false;
        for f in fs {
            covered += (f.end_sec.min(end) - f.start_sec.max(start)).max(0.);
            let neg = negligible(f);
            all_negligible &= neg;
            if f.vocal_activity >= 0.2 && !neg {
                has_active = true;
                break;
            }
        }
        if has_active || covered < (end - start) * 0.95 {
            continue;
        }
        // Check cheap frame-level coverage & activity before querying vocal continuation.
        if crate::vocals::continues(t, (start + end) * 0.5) {
            continue;
        }
        if !all_negligible {
            while note_lo < vocal_notes.len() && vocal_notes[note_lo].0.end_sec <= start {
                note_lo += 1;
            }
            let mut blocked = false;
            for (note, supported) in &mut vocal_notes[note_lo..] {
                if note.start_sec >= end {
                    break;
                }
                if note.end_sec > start {
                    let ok =
                        *supported.get_or_insert_with(|| crate::vocals::note_supported(t, note));
                    if ok {
                        blocked = true;
                        break;
                    }
                }
            }
            if blocked {
                continue;
            }
        }
        windows.push(Fade {
            start: u,
            end: u + width,
        });
    }
    windows.sort_by(|a, b| a.start.total_cmp(&b.start));
    windows
}
