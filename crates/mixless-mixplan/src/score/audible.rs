//! Measure tonal overlap on the routed plan, including deck and stem fades.
use mixless_protocol::{MixPlan, TrackAnalysis};

/// Use the same audible tonal lanes for choosing a pitch and for ordering.
pub(super) fn tonal_audibility(
    plan: &MixPlan,
) -> impl Fn(&TrackAnalysis, bool, f32, f32) -> bool + '_ {
    let n = plan.overlap_end_bar();
    let ref_db_a = plan.lanes.gain_a.sample(0.);
    let ref_db_b = plan.lanes.gain_b.sample(n);
    let lin_db = |db: f32| {
        if db <= -90. {
            0.
        } else {
            10f32.powf(db / 20.)
        }
    };
    move |track: &TrackAnalysis, side_b: bool, u: f32, sec: f32| -> bool {
        let xf = ((1. + plan.lanes.xfader.sample(u)) * 0.5).clamp(0., 1.);
        let fader = if side_b { xf.sqrt() } else { (1. - xf).sqrt() };
        let ch_gain = if side_b {
            lin_db(plan.lanes.gain_b.sample(u) - ref_db_b)
        } else {
            lin_db(plan.lanes.gain_a.sample(u) - ref_db_a)
        };
        let deck_amp = fader * ch_gain;
        if deck_amp < 0.22 {
            return false;
        }
        let Some(sm) = &plan.stem_mix else {
            return true;
        };
        let lines = if side_b { &sm.incoming } else { &sm.outgoing };
        let g_vox = lines[0].sample(u);
        let g_tonal = lines[2].sample(u).max(lines[3].sample(u));
        if g_vox.max(g_tonal) * deck_amp < 0.22 {
            return false;
        }
        // Check actual stem content so a 1.0 gain on a silent vocal stem never
        // flags a drum-only `Conflict` overlap as a tonal collision.
        if let Some(stems) = &track.stems {
            let idx = stems.frames.partition_point(|f| f.end_sec <= sec);
            if let Some(frame) = stems.frames.get(idx).filter(|f| f.start_sec <= sec) {
                let vox_present = frame.vocal_activity >= 0.25
                    && frame.rms[0] > (frame.rms[1] + frame.rms[2]) * 0.08;
                let inst_present = frame.rms[2] > frame.rms[1] * 0.08 && frame.rms[2] > 1e-4;
                // With a separate bass stem, a live fader on a silent
                // instrument lane cannot make the muted bass audible (or vice versa).
                let backing = if let Some(bass) = frame.bass_rms {
                    let bass_present = bass > frame.rms[1] * 0.08 && bass > 1e-4;
                    (if inst_present { lines[2].sample(u) } else { 0. }).max(if bass_present {
                        lines[3].sample(u)
                    } else {
                        0.
                    })
                } else if inst_present {
                    // Legacy three-stem evidence includes bass in instruments.
                    g_tonal
                } else {
                    0.
                };
                let eff = (if vox_present { g_vox } else { 0. }).max(backing);
                return eff * deck_amp >= 0.22;
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tuning {
    Planned,
    Original,
    Either,
}

/// Recheck a weak chroma proposal after all stem fades are in place.
/// Keep the chosen arrangement when the original tuning is safe and
/// at least as consonant. Missing pitch evidence cannot certify safety.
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
    if plan.stem_mix.is_none()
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
    if m.sounding > 0.
        && (m.observed < m.sounding * 0.5
            || m.original > m.planned
            || m.original > super::tonal::DISSONANT * m.observed)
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
    let tonal_sounding = tonal_audibility(plan);
    let chroma_at = |frames: &[mixless_protocol::TonalFrame], sec: f32| -> Option<[f32; 12]> {
        let idx = frames.partition_point(|f| f.end_sec <= sec);
        frames
            .get(idx)
            .filter(|f| f.start_sec <= sec)
            .map(|f| f.chroma)
    };

    let start_u = plan.incoming_start_bar.clamp(0., n);
    if n <= start_u + 1e-3 {
        return None;
    }
    // Resolve short exchanges when deciding whether to change a record's
    // pitch. Keep the cheaper quarter-bar sampling used for order scoring.
    let resolution = if original.is_some() { 16. } else { 4. };
    let steps = ((n - start_u) * resolution).ceil().max(1.) as usize;
    let mut m = Measurement::default();
    for k in 0..steps {
        let u0 = start_u + (n - start_u) * (k as f32 / steps as f32);
        let u1 = start_u + (n - start_u) * ((k + 1) as f32 / steps as f32);
        let um = 0.5 * (u0 + u1);
        let dt = plan.clock.sample(u1) - plan.clock.sample(u0);
        if dt <= 0. {
            continue;
        }
        let sa = plan.source_seconds_at(false, um);
        let sb = plan.source_seconds_at(true, um);
        if !tonal_sounding(a, false, um, sa) || !tonal_sounding(b, true, um, sb) {
            continue;
        }
        m.sounding += dt;
        let (Some(ca), Some(cb)) = (
            chroma_at(&a.tonal_frames, sa),
            chroma_at(&b.tonal_frames, sb),
        ) else {
            continue;
        };
        let pa = plan.lanes.pitch_a.sample(um);
        let collision = |pb| {
            let shift = super::keys::relative(pa, pb) as usize;
            let shifted = std::array::from_fn(|i| cb[(i + 12 - shift) % 12]);
            super::tonal::dissonance(&ca, &shifted)
        };
        if let Some(d) = collision(plan.incoming_pitch_at(um)) {
            m.observed += dt;
            m.planned += d * dt;
            if let Some(pb) = original {
                m.original += collision(pb)? * dt;
            }
        }
    }
    Some(m)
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
    let mean_d = m.planned / m.observed;
    if mean_d >= 0.24 {
        ((mean_d - 0.20) * 1.2).clamp(0.05, 0.30)
    } else {
        0.
    }
}
