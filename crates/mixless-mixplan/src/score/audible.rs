//! Measure tonal overlap on the routed plan, including deck and stem fades.
use mixless_protocol::{MixPlan, TrackAnalysis};

mod notes;

/// Only levels attributable to transcribed stems. A deck may be audible
/// without having usable note evidence (e.g. a solo legacy bass lane).
#[derive(Default)]
struct Levels {
    voice: f32,
    instruments: f32,
    keys: f32,
    bass: f32,
}

/// Use the same audible tonal lanes for choosing a pitch and for ordering.
pub(super) fn tonal_audibility(
    plan: &MixPlan,
) -> impl Fn(&TrackAnalysis, bool, f32, f32) -> bool + '_ {
    let levels = tonal_levels(plan);
    move |track, side_b, u, sec| levels(track, side_b, u, sec).is_some()
}

#[inline]
fn lin_db(db: f32) -> f32 {
    if db <= -90. {
        0.
    } else {
        10f32.powf(db / 20.)
    }
}

#[inline]
fn levels_from_frame(
    frame: Option<&mixless_protocol::StemFrame>,
    deck_amp: f32,
    g_vox: f32,
    inst: f32,
    bass: f32,
    keys: f32,
) -> Option<Levels> {
    // Check actual stem content so a 1.0 gain on a silent vocal stem never
    // flags a drum-only `Conflict` overlap as a tonal collision.
    let Some(frame) = frame else {
        return Some(Levels::default());
    };
    let vox = frame.vocal_activity >= 0.25 && frame.rms[0] > (frame.rms[1] + frame.rms[2]) * 0.08;
    let present = |rms: f32| rms > frame.rms[1] * 0.08 && rms > 1e-4;
    if let Some(power) = &frame.power {
        let heard = |i: usize, g: f32| {
            let rms = power.rms[i];
            if present(rms) && g * deck_amp >= 0.22 {
                g * deck_amp * rms
            } else {
                0.
            }
        };
        let levels = Levels {
            voice: if vox { heard(0, g_vox) } else { 0. },
            instruments: heard(2, inst),
            bass: heard(3, bass),
            keys: heard(4, keys),
        };
        return (levels
            .voice
            .max(levels.instruments)
            .max(levels.bass)
            .max(levels.keys)
            > 0.)
            .then_some(levels);
    }
    let instruments = present(frame.rms[2]);
    let separate = frame.bass_rms.is_some();
    let low = frame.bass_rms.map_or(instruments, present);
    let heard = |active: bool, gain: f32| active && gain * deck_amp >= 0.22;
    if !(heard(vox, g_vox) || heard(instruments, inst) || heard(low, bass)) {
        return None;
    }
    // Legacy instrument notes could belong to either backing lane.
    // Count them only at the gain guaranteed for both.
    let level = |active, gain, rms| {
        if heard(active, gain) {
            gain * deck_amp * rms
        } else {
            0.
        }
    };
    Some(Levels {
        voice: level(vox, g_vox, frame.rms[0]),
        keys: 0.,
        instruments: level(
            instruments,
            if separate { inst } else { inst.min(bass) },
            frame.rms[2],
        ),
        bass: level(low, bass, frame.bass_rms.unwrap_or(0.)),
    })
}

fn tonal_levels(plan: &MixPlan) -> impl Fn(&TrackAnalysis, bool, f32, f32) -> Option<Levels> + '_ {
    let n = plan.overlap_end_bar();
    let ref_db_a = plan.lanes.gain_a.sample(0.);
    let ref_db_b = plan.lanes.gain_b.sample(n);
    move |track: &TrackAnalysis, side_b: bool, u: f32, sec: f32| {
        let xf = ((1. + plan.lanes.xfader.sample(u)) * 0.5).clamp(0., 1.);
        let fader = if side_b { xf.sqrt() } else { (1. - xf).sqrt() };
        let ch_gain = if side_b {
            lin_db(plan.lanes.gain_b.sample(u) - ref_db_b)
        } else {
            lin_db(plan.lanes.gain_a.sample(u) - ref_db_a)
        };
        let deck_amp = fader * ch_gain;
        if deck_amp < 0.22 {
            return None;
        }
        let Some(lines) = plan.stem_lines(side_b) else {
            return Some(Levels::default());
        };
        let g_vox = lines[0].sample(u);
        let inst = lines[2].sample(u);
        let bass = lines[3].sample(u);
        let keys = lines.get(4).map_or(inst, |l| l.sample(u));
        let g_tonal = inst.max(bass).max(keys);
        if g_vox.max(g_tonal) * deck_amp < 0.22 {
            return None;
        }
        let frame = track.stems.as_ref().and_then(|st| {
            if let Some(i) = crate::level::evidence::frame_index(track, sec) {
                st.frames.get(i).filter(|f| f.start_sec <= sec)
            } else {
                st.frame_at(sec)
            }
        });
        levels_from_frame(frame, deck_amp, g_vox, inst, bass, keys)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tuning {
    Planned,
    Original,
    Either,
}

/// Recheck a pitch proposal after all stem fades are in place.
/// Compare both pitches on the same arrangement. Missing pitch evidence
/// cannot certify safety.
pub(crate) fn tuning(plan: &MixPlan, ctx: &crate::PlanContext<'_>) -> Tuning {
    if plan.summary.is_none()
        || plan.send_fx.is_some()
        || plan.incoming_varispeed
        || plan.incoming_offset_end.pitch_semitones == ctx.offset_b.pitch_semitones
    {
        return Tuning::Planned;
    }
    // Final routing can remove the proposed echo from a boundary cut.
    if plan.incoming_start_bar >= plan.overlap_end_bar() {
        return Tuning::Original;
    }
    if plan.stem_lines(false).is_none()
        || plan.lanes.loop_a.is_some()
        || plan.lanes.loop_b.is_some()
        || plan.transition_mode != Some(mixless_protocol::TransitionMode::BeatBlend)
    {
        return Tuning::Planned;
    }
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let original = ctx.offset_b.pitch_semitones;
    let Some(m) = measure(plan, a, b, Some(original)) else {
        return Tuning::Planned;
    };
    // When both full mixes still clash and the measured gain is marginal,
    // check the exposed notes before committing B to a new key.
    let limit = super::tonal::DISSONANT * m.observed;
    if m.observed >= m.sounding * 0.5
        && m.planned > limit
        && m.original > limit
        && (m.original - m.planned).abs() < super::tonal::MIN_GAIN * m.observed
        && notes::prefers_original(plan, a, b, original)
    {
        return Tuning::Original;
    }
    if m.sounding > 0.
        && (m.observed < m.sounding * 0.5 || m.original > m.planned || m.original > limit)
    {
        return Tuning::Planned;
    }
    // A tempo preparation or solo recovery contributes no harmonic evidence.
    let range = |side_b| {
        (
            plan.source_seconds_at(side_b, plan.incoming_start_bar),
            plan.source_seconds_at(side_b, plan.overlap_end_bar()),
        )
    };
    let safe = super::local_keys(a, b, range(false), range(true))
        .is_some_and(|keys| !keys.reliable() && keys.permits_mix(plan, a, b, original));
    if !safe {
        Tuning::Planned
    } else if m.sounding == 0. {
        // Separate tonal lanes leave both keys available for B's departure.
        Tuning::Either
    } else {
        Tuning::Original
    }
}

#[derive(Default)]
struct Measurement {
    sounding: f32,
    observed: f32,
    planned: f32,
    original: f32,
}

/// Observed seconds and time-weighted dissonance at the planned pitch
/// and, when requested, the incoming deck's original pitch.
fn measure(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    original: Option<f32>,
) -> Option<Measurement> {
    if original.is_none() {
        return crate::experience::cached_tonal_measure_4(plan, a, b, || {
            measure_uncached(plan, a, b, None).map(|m| (m.sounding, m.observed, m.planned))
        })
        .map(|(sounding, observed, planned)| Measurement {
            sounding,
            observed,
            planned,
            original: 0.,
        });
    }
    measure_uncached(plan, a, b, original)
}

fn measure_uncached(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    original: Option<f32>,
) -> Option<Measurement> {
    let n = plan.overlap_end_bar();
    if n < 1.
        || a.tonal_frames.is_empty()
        || b.tonal_frames.is_empty()
        || plan.outgoing_source.nodes.is_empty()
        || plan.incoming_source.nodes.is_empty()
        || plan.clock.nodes.is_empty()
    {
        return None;
    }
    let start_u = plan.incoming_start_bar.clamp(0., n);
    if n <= start_u + 1e-3 {
        return None;
    }
    // Resolve short exchanges when deciding whether to change a record's
    // pitch. Keep the cheaper quarter-bar sampling used for order scoring.
    let resolution = if original.is_some() { 16. } else { 4. };
    let mut m = Measurement::default();
    let mut hints = [0usize; 2];
    for s in samples(plan, a, b, resolution) {
        m.sounding += s.dt;
        let Some((ca, cb)) = s.chroma_with_hints(a, b, &mut hints) else {
            continue;
        };
        if let Some(d) = collision(&ca, &cb, s.pa, s.pb) {
            m.observed += s.dt;
            m.planned += d * s.dt;
            if let Some(pb) = original {
                m.original += collision(&ca, &cb, s.pa, pb)? * s.dt;
            }
        }
    }
    Some(m)
}

struct Sample {
    index: usize,
    dt: f32,
    sa: f32,
    sb: f32,
    pa: f32,
    pb: f32,
    a: Levels,
    b: Levels,
}

#[inline]
fn chroma_at_with_hint(t: &TrackAnalysis, sec: f32, hint: &mut usize) -> Option<[f32; 12]> {
    let frames = &t.tonal_frames;
    let len = frames.len();
    let h = *hint;
    let idx = if h < len && (h == 0 || frames[h - 1].end_sec <= sec) && sec < frames[h].end_sec {
        h
    } else if h + 1 < len && frames[h].end_sec <= sec && sec < frames[h + 1].end_sec {
        h + 1
    } else {
        frames.partition_point(|f| f.end_sec <= sec)
    };
    *hint = idx;
    frames
        .get(idx)
        .filter(|f| f.start_sec <= sec)
        .map(|f| f.chroma)
}

fn chroma_at(t: &TrackAnalysis, sec: f32) -> Option<[f32; 12]> {
    let mut hint = 0;
    chroma_at_with_hint(t, sec, &mut hint)
}

impl Sample {
    #[inline]
    pub(super) fn chroma_with_hints(
        &self,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        hints: &mut [usize; 2],
    ) -> Option<([f32; 12], [f32; 12])> {
        Some((
            chroma_at_with_hint(a, self.sa, &mut hints[0])?,
            chroma_at_with_hint(b, self.sb, &mut hints[1])?,
        ))
    }
}

pub(crate) struct SourceTension {
    pub dominant: [usize; 2],
    pub dissonance: f32,
    // Unlike dominant, each pitch here indexes its own source transcript.
    pub neighbours: Option<([usize; 2], f32)>,
}

/// Sustained neighbouring pitch classes are stronger evidence of a clash
/// than a high collision score from a changing or diffuse chord. Keep the
/// dominant pair in the outgoing record's pitch coordinates.
pub(crate) fn source_tension(
    plan: &MixPlan,
    ctx: &crate::PlanContext<'_>,
    u: f32,
    check_parts: bool,
) -> Option<SourceTension> {
    let mut b = chroma_at(ctx.incoming, plan.source_seconds_at(true, u))?;
    let a = chroma_at(ctx.outgoing, plan.source_seconds_at(false, u))?;
    let pa = plan.lanes.pitch_a.sample(u);
    let pb = plan.incoming_pitch_at(u);
    let shift = super::keys::relative(pa, pb);
    b.rotate_right(shift as usize);
    let dominant = |c: &[f32; 12]| {
        let mut best = 0;
        for i in 1..12 {
            if c[i] > c[best] {
                best = i;
            }
        }
        best
    };
    let pair = [dominant(&a), dominant(&b)];
    let d = super::tonal::dissonance(&a, &b)?;
    // A chord tone can rub against the other backing without being
    // the root or loudest note. Ignore bins below a flat spectrum and
    // require at least half the joint mass of two four-note chord tones.
    let neighbours = if check_parts && ((pb - pa) - (pb - pa).round()).abs() <= 0.005 {
        neighbours(&a, &b, shift as usize)
    } else {
        None
    };
    Some(SourceTension {
        dominant: pair,
        dissonance: d,
        neighbours,
    })
}

fn neighbours(a: &[f32; 12], b: &[f32; 12], shift: usize) -> Option<([usize; 2], f32)> {
    let mut neighbours = None;
    let total_a = a.iter().sum::<f32>();
    let total_b = b.iter().sum::<f32>();
    let mut best = total_a * total_b / 32.;
    for (i, &x) in a.iter().enumerate() {
        if x <= total_a / 12. {
            continue;
        }
        for j in [(i + 11) % 12, (i + 1) % 12] {
            let mass = x * b[j];
            if b[j] > total_b / 12. && mass > best {
                best = mass;
                neighbours = Some(([i, (j + 12 - shift) % 12], mass / (total_a * total_b)));
            }
        }
    }
    neighbours
}

fn collision(ca: &[f32; 12], cb: &[f32; 12], pa: f32, pb: f32) -> Option<f32> {
    let shift = super::keys::relative(pa, pb) as usize;
    let shifted = std::array::from_fn(|i| cb[(i + 12 - shift) % 12]);
    super::tonal::dissonance(ca, &shifted)
}

fn samples<'a>(
    plan: &'a MixPlan,
    a: &'a TrackAnalysis,
    b: &'a TrackAnalysis,
    resolution: f32,
) -> impl Iterator<Item = Sample> + 'a {
    use crate::cursor::{source_seconds_with_cursor, PolylineCursor};
    use crate::level::evidence::{resolve_frame_index, track_power_arc};
    let n = plan.overlap_end_bar();
    let start = plan.incoming_start_bar.clamp(0., n);
    let steps = ((n - start) * resolution).ceil().max(1.) as usize;
    let ref_db = [plan.lanes.gain_a.sample(0.), plan.lanes.gain_b.sample(n)];
    let mut clock_c = PolylineCursor::new(&plan.clock);
    let mut xf_c = PolylineCursor::new(&plan.lanes.xfader);
    let mut gain_c = [
        PolylineCursor::new(&plan.lanes.gain_a),
        PolylineCursor::new(&plan.lanes.gain_b),
    ];
    let mut src_c = [
        PolylineCursor::new(&plan.outgoing_source),
        PolylineCursor::new(&plan.incoming_source),
    ];
    let mut pa_c = PolylineCursor::new(&plan.lanes.pitch_a);
    let mut pb_c = PolylineCursor::new(&plan.lanes.pitch_b);
    let mut rb_c = PolylineCursor::new(&plan.lanes.rate_b);
    let mut stem_c = [false, true].map(|side_b| {
        plan.stem_lines(side_b).map(|lines| {
            (
                PolylineCursor::new(&lines[0]),
                PolylineCursor::new(&lines[2]),
                PolylineCursor::new(&lines[3]),
                lines.get(4).map(PolylineCursor::new),
            )
        })
    });
    let powers = [track_power_arc(a), track_power_arc(b)];
    let mut frame_hints = [0usize; 2];
    let mut u0 = start;
    let mut t0 = clock_c.sample(start);
    (0..steps).filter_map(move |k| {
        let u1 = start + (n - start) * ((k + 1) as f32 / steps as f32);
        let um = 0.5 * (u0 + u1);
        let t1 = clock_c.sample(u1);
        let dt = t1 - t0;
        (u0, t0) = (u1, t1);
        if dt <= 0. {
            return None;
        }
        let xf = ((1. + xf_c.sample(um)) * 0.5).clamp(0., 1.);
        let sa = source_seconds_with_cursor(plan, false, um, &mut src_c[0]);
        let amp_a = (1. - xf).sqrt() * lin_db(gain_c[0].sample(um) - ref_db[0]);
        if amp_a < 0.22 {
            return None;
        }
        let la = match stem_c[0].as_mut() {
            None => Levels::default(),
            Some((vox_c, inst_c, bass_c, keys_c)) => {
                let g_vox = vox_c.sample(um);
                let inst = inst_c.sample(um);
                let bass = bass_c.sample(um);
                let keys = keys_c.as_mut().map_or(inst, |c| c.sample(um));
                if g_vox.max(inst.max(bass).max(keys)) * amp_a < 0.22 {
                    return None;
                }
                let frame = a.stems.as_ref().and_then(|st| {
                    let idx = resolve_frame_index(
                        &st.frames,
                        sa,
                        powers[0].as_deref(),
                        &mut frame_hints[0],
                    )?;
                    Some(&st.frames[idx])
                });
                levels_from_frame(frame, amp_a, g_vox, inst, bass, keys)?
            }
        };
        let sb = source_seconds_with_cursor(plan, true, um, &mut src_c[1]);
        let amp_b = xf.sqrt() * lin_db(gain_c[1].sample(um) - ref_db[1]);
        if amp_b < 0.22 {
            return None;
        }
        let lb = match stem_c[1].as_mut() {
            None => Levels::default(),
            Some((vox_c, inst_c, bass_c, keys_c)) => {
                let g_vox = vox_c.sample(um);
                let inst = inst_c.sample(um);
                let bass = bass_c.sample(um);
                let keys = keys_c.as_mut().map_or(inst, |c| c.sample(um));
                if g_vox.max(inst.max(bass).max(keys)) * amp_b < 0.22 {
                    return None;
                }
                let frame = b.stems.as_ref().and_then(|st| {
                    let idx = resolve_frame_index(
                        &st.frames,
                        sb,
                        powers[1].as_deref(),
                        &mut frame_hints[1],
                    )?;
                    Some(&st.frames[idx])
                });
                levels_from_frame(frame, amp_b, g_vox, inst, bass, keys)?
            }
        };
        let pb = pb_c.sample(um)
            + if plan.incoming_varispeed {
                mixless_protocol::varispeed_semitones(rb_c.sample(um))
            } else {
                0.
            };
        Some(Sample {
            index: k,
            dt,
            sa,
            sb,
            pa: pa_c.sample(um),
            pb,
            a: la,
            b: lb,
        })
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub(crate) enum Alignment {
    Unavailable,
    Compromised,
    #[default]
    Unconfirmed,
    Compatible,
    Exact,
}

/// Keep entrances that can deliver the first available drop or major chorus.
/// Later phrases still compete on overall merit, but key alone must not
/// skip an entire passage. Respect the set of feasible cue choices.
pub(crate) fn entrance_priority<'a>(
    ctx: &'a crate::PlanContext<'_>,
    candidates: &[MixPlan],
) -> impl Fn(&MixPlan) -> Alignment + 'a {
    let first = candidates
        .iter()
        .filter(|p| p.failure_reason.is_none())
        .map(|p| p.t_in_b)
        .min_by(f32::total_cmp)
        .unwrap_or(0.);
    // A lighter chorus before the main passage can remain a preview.
    // Preserve complete drops even if a later chorus is mastered louder.
    let b = ctx.incoming;
    let peak = crate::drops::major_peaks(b)
        .into_iter()
        .chain(crate::drops::runs(b).into_iter().filter(|&(start, end)| {
            b.sections.iter().any(|s| {
                s.label == mixless_protocol::SectionLabel::Drop
                    && s.start_sec < end - 0.05
                    && s.end_sec > start + 0.05
            })
        }))
        .map(|(start, _)| start)
        .filter(|&start| start >= first - 0.05)
        .min_by(f32::total_cmp);
    move |p| {
        if p.failure_reason.is_some() {
            return Alignment::Unavailable;
        }
        // Only apply the vocal guard to a verified key preference.
        // Keep the normal safety ranking for uncertain chroma, where
        // pitch may already be avoiding a measured collision.
        let pitch = p.incoming_pitch_at(p.incoming_start_bar);
        let changed = (pitch - ctx.offset_b.pitch_semitones).abs() >= 0.5;
        let fit = alignment(p, ctx);
        let fragment = fit >= Alignment::Compatible && crate::experience::vocal_fragment(p, b);
        // Avoid carrying a large pitch change through the whole song for
        // a terminal exchange that barely overlaps.
        let terminal = pitch.abs() > 1. + crate::varispeed::TOLERANCE
            && crate::experience::terminal_handoff(p, ctx.outgoing, b);
        if changed && (fragment || terminal) {
            Alignment::Compromised
        } else if peak.is_some_and(|start| p.t_in_b > start + 0.05) {
            Alignment::Unconfirmed
        } else {
            fit
        }
    }
}

/// Compare the sounding overlap only. Tempo preparation and solo recovery
/// can add many bars in other keys. A nominal match without a shared tonal
/// foreground, or with conflicting chords, earns no selection priority.
pub(crate) fn alignment(plan: &MixPlan, ctx: &crate::PlanContext<'_>) -> Alignment {
    use Alignment::*;
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let start = plan.incoming_start_bar;
    let end = plan.overlap_end_bar();
    if plan.failure_reason.is_some()
        || plan.transition_mode != Some(mixless_protocol::TransitionMode::BeatBlend)
        || plan.lanes.loop_a.is_some()
        || plan.lanes.loop_b.is_some()
        || end <= start
    {
        return Unconfirmed;
    }
    let Some(m) = measure(plan, a, b, None) else {
        return Unconfirmed;
    };
    if m.observed < 1.
        || m.observed < m.sounding * 0.5
        || m.planned > super::tonal::DISSONANT * m.observed
    {
        return Unconfirmed;
    }
    let range = |side| {
        (
            plan.source_seconds_at(side, start),
            plan.source_seconds_at(side, end),
        )
    };
    let Some(keys) = super::local_keys(a, b, range(false), range(true)) else {
        return Unconfirmed;
    };
    let pa = plan.lanes.pitch_a.sample(start);
    let pb = plan.incoming_pitch_at(start);
    let tolerance = if plan.incoming_varispeed {
        crate::varispeed::TOLERANCE
    } else {
        0.005
    };
    let (fit, shift, reliable) = keys.match_at(pa, pb, |_| None);
    if !reliable
        || shift.abs() > tolerance
        || fit == 0.
        || crate::experience::needs_repair(plan, a, b)
    {
        Unconfirmed
    } else if fit == 1. {
        Exact
    } else {
        Compatible
    }
}

pub(crate) fn audible_tonal_clash_cost(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
) -> f32 {
    let Some(m) = measure(plan, a, b, None) else {
        return 0.;
    };
    if m.observed < 1.0 {
        return 0.;
    }
    clash_cost(m.planned / m.observed)
}

pub(crate) fn clash_cost(mean_d: f32) -> f32 {
    if mean_d >= 0.24 {
        ((mean_d - 0.20) * 1.2).clamp(0.05, 0.30)
    } else {
        0.
    }
}

#[cfg(test)]
mod tests;
