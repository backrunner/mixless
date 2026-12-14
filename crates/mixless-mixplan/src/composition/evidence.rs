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
    voices: OnceLock<Vec<Fade>>,
}

struct Power {
    bands: [[f32; 3]; 4],
    voice: f32,
}

impl SourceWindow {
    pub(super) fn voices(&self, source: &Polyline, t: &TrackAnalysis, n: f32) -> Vec<Fade> {
        self.voices
            .get_or_init(|| voice_windows(source, t, n, 0.125))
            .clone()
    }

    fn power(&self, t: &TrackAnalysis, source: &Polyline, n: f32, launch: f32) -> Option<&[Power]> {
        self.power
            .get_or_init(|| measure(t, source, n, launch))
            .as_deref()
    }
}

fn measure(t: &TrackAnalysis, source: &Polyline, n: f32, launch: f32) -> Option<Vec<Power>> {
    t.stems.as_ref()?;
    let mut cursor = crate::cursor::PolylineCursor::new(source);
    let mut result = Vec::with_capacity(129);
    for i in 0..=128 {
        let u = n * i as f32 / 128.;
        let mut bands = [[0.; 3]; 4];
        let mut voice = 0f32;
        // Never sample a parked source before its audible launch.
        if u + 0.0001 >= launch {
            let base_sec = cursor.sample(u);
            let max_sec = t.duration_sec - 0.001;
            for j in 0..5 {
                let sec = (base_sec + (j as f32 - 2.) * 0.05).clamp(0., max_sec);
                let (f, power, bass) = crate::level::evidence::frame_with_bass(t, sec)?;
                voice = voice.max(f.vocal_activity);
                if let Some(bass_p) = bass {
                    // True 4-stem measurement: separate bass from upper instruments.
                    for band in 0..3 {
                        bands[0][band] += power[0][band] / 5.;
                        bands[1][band] += power[1][band] / 5.;
                        let inst_p = (power[2][band] - bass_p[band]).max(0.);
                        bands[2][band] += inst_p / 5.;
                        bands[3][band] += bass_p[band] / 5.;
                    }
                } else {
                    for part in 0..3 {
                        for band in 0..3 {
                            // Legacy 3-group payload: low instruments act as bass proxy.
                            let s = if part == 2 && band == 0 { 3 } else { part };
                            bands[s][band] += power[part][band] / 5.;
                        }
                    }
                }
            }
        }
        result.push(Power { bands, voice });
    }
    Some(result)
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
    let mut result = Vec::with_capacity(129);
    for (i, (a, b)) in a.iter().zip(b).enumerate() {
        let u = n * i as f32 / 128.;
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
