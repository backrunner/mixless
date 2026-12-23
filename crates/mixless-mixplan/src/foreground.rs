//! Check the audible result, including gain, crossfader, EQ and stems.
use crate::PlanContext;
use mixless_protocol::{MixPlan, StemKind};

#[cfg(test)]
#[path = "foreground/regressions.rs"]
mod regressions;

use crate::cursor::PolylineCursor;

// Exact `((1. + (600. / 20000.0f32).powi(4)) * (1. + (20.0f32 / 600.).powi(4))).sqrt()`.
const NEUTRAL_MID_DENOM: f32 = f32::from_bits(0x3f800008);

struct MidFilterTable {
    exp20: f32,
    exp250: f32,
    exp20k: f32,
    gain_db_two: f32,
    lin_gain_two: f32,
    denom_20k_exp20: f32,
    denom_20k_exp250: f32,
    denom_exp20k_exp20: f32,
    denom_exp20k_exp250: f32,
}

#[inline(always)]
fn mid_filter_denom_raw(lp: f32, hp: f32) -> f32 {
    let lp = lp.max(20.);
    let hp = hp.max(20.);
    ((1. + (600. / lp).powi(4)) * (1. + (hp / 600.).powi(4))).sqrt()
}

#[inline(always)]
fn mid_filter_table() -> &'static MidFilterTable {
    static TABLE: std::sync::OnceLock<MidFilterTable> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let exp20 = crate::cursor::exp_ln_20();
        let exp250 = crate::cursor::exp_ln_250();
        let exp20k = crate::cursor::exp_ln_20k();
        MidFilterTable {
            exp20,
            exp250,
            exp20k,
            gain_db_two: crate::part_routing::gain_db_two(),
            lin_gain_two: crate::part_routing::lin_gain_two(),
            denom_20k_exp20: mid_filter_denom_raw(20000., exp20),
            denom_20k_exp250: mid_filter_denom_raw(20000., exp250),
            denom_exp20k_exp20: mid_filter_denom_raw(exp20k, exp20),
            denom_exp20k_exp250: mid_filter_denom_raw(exp20k, exp250),
        }
    })
}

#[inline(always)]
fn mid_filter_denom_with(mf: &MidFilterTable, lp: f32, hp: f32) -> f32 {
    if lp == 20000. {
        if hp == mf.exp20 {
            return mf.denom_20k_exp20;
        }
        if hp == 20. {
            return NEUTRAL_MID_DENOM;
        }
        if hp == mf.exp250 {
            return mf.denom_20k_exp250;
        }
    } else if lp == mf.exp20k {
        if hp == mf.exp20 {
            return mf.denom_exp20k_exp20;
        }
        if hp == mf.exp250 {
            return mf.denom_exp20k_exp250;
        }
    }
    mid_filter_denom_raw(lp, hp)
}

#[inline(always)]
fn db_to_amp(mf: &MidFilterTable, db: f32) -> f32 {
    if db == 0. {
        1.
    } else if db == mf.gain_db_two {
        mf.lin_gain_two
    } else {
        10f32.powf(db / 20.)
    }
}

#[inline]
fn frame_at_hint<'a>(
    frames: &'a [mixless_protocol::StemFrame],
    hint: &mut usize,
    sec: f32,
) -> Option<&'a mixless_protocol::StemFrame> {
    let mut i = (*hint).min(frames.len());
    if i > 0 && !(frames[i - 1].end_sec <= sec) {
        i = frames.partition_point(|f| f.end_sec <= sec);
    } else {
        while i < frames.len() && frames[i].end_sec <= sec {
            i += 1;
        }
    }
    *hint = i;
    frames.get(i).filter(|f| f.start_sec <= sec)
}

/// Uncertain source association affects preference, never the availability of
/// an otherwise safe mix. Inspect the audible voice exchange, not the start of
/// a drum-only preload or the residual deck's final stop.
pub(crate) fn uncertainty(p: &MixPlan, ctx: &PlanContext<'_>) -> f32 {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    let mf = mid_filter_table();
    let grid = crate::level::routed::projection(p);
    let mut risk = 0f32;
    for (side, track, source, gain, eq, filter) in [
        (
            0,
            ctx.outgoing,
            &p.outgoing_source,
            &p.lanes.gain_a,
            &p.lanes.eq_a,
            &p.lanes.filter_a,
        ),
        (
            1,
            ctx.incoming,
            &p.incoming_source,
            &p.lanes.gain_b,
            &p.lanes.eq_b,
            &p.lanes.filter_b,
        ),
    ] {
        let boundary = if side == 0 { p.t_out_a } else { p.t_in_b };
        let sec = if n < 2. || source.nodes.is_empty() {
            boundary
        } else {
            let reference = grid
                .as_ref()
                .and_then(|g| {
                    if side == 0 {
                        g.endpoint_zero().map(|k| k.gain(0))
                    } else {
                        g.endpoint_end().map(|k| k.gain(1))
                    }
                })
                .unwrap_or_else(|| gain.sample(if side == 0 { 0. } else { n }));
            let mut xf_c = PolylineCursor::new(&p.lanes.xfader);
            let mut gain_c = PolylineCursor::new(gain);
            let mut eq_c = PolylineCursor::new(&eq.mid);
            let mut lp_c = PolylineCursor::new(&filter.lp_hz);
            let mut hp_c = PolylineCursor::new(&filter.hp_hz);
            let mut stem_c = p.stem_lines(side == 1).map(|s| PolylineCursor::new(&s[0]));
            let start = if side == 0 {
                0
            } else {
                (p.incoming_start_bar.max(0.) * 16.).floor() as usize
            };
            (start..=(n * 16.) as usize)
                .map(|i| i as f32 / 16.)
                .filter(|u| side == 0 || *u >= p.incoming_start_bar)
                .find(|&u| {
                    let amplitude = if let Some((row, interior)) =
                        grid.as_ref().and_then(|g| g.get_any(u))
                    {
                        let x = ((1. + row.route.crossfader) * 0.5).clamp(0., 1.);
                        let fader = if side == 0 { 1. - x } else { x };
                        let stem = row.route.stems[side][0];
                        if fader == 0. || stem == 0. {
                            0.
                        } else {
                            let db = row.gain(side) - reference + row.eq[side][1];
                            let hp = if interior {
                                row.cutoff(side)
                            } else {
                                row.hp[side]
                            };
                            fader.sqrt() * stem * db_to_amp(mf, db)
                                / mid_filter_denom_with(mf, 20000., hp)
                        }
                    } else {
                        let x = ((1. + xf_c.sample(u)) * 0.5).clamp(0., 1.);
                        let fader = if side == 0 { 1. - x } else { x };
                        let stem = stem_c.as_mut().map_or(1., |c| c.sample(u));
                        if fader == 0. || stem == 0. {
                            0.
                        } else {
                            let db = gain_c.sample(u) - reference + eq_c.sample(u);
                            fader.sqrt() * stem * db_to_amp(mf, db)
                                / mid_filter_denom_with(mf, lp_c.sample_log(u), hp_c.sample_log(u))
                        }
                    };
                    if side == 0 {
                        amplitude < 0.5
                    } else {
                        amplitude > 0.5
                    }
                })
                .map_or(boundary, |u| source.sample(u))
        };
        risk = risk.max(crate::vocals::continuation(track, sec).cost());
    }
    risk.min(0.05)
}

pub(crate) fn preserved(p: &MixPlan, ctx: &PlanContext<'_>) -> bool {
    preserved_inner(p, ctx, true, None, None)
}

/// Witnesses for later shapes on exactly the same source grids. For
/// rolling sums keep the ring index too, so the bound adds in the same order.
#[derive(Default)]
pub(crate) struct Failures {
    pub lyric: Option<usize>,
    pub peak: Option<(usize, usize, f32)>,
    pub foreground: Option<(usize, f32)>,
}

// The optimistic checks before rendering must use the same strict
// thresholds as the final checks on routed power.
pub(crate) fn foreground_lost(raw: f32, heard: f32) -> bool {
    raw > 0.02 && heard < 0.02 && heard < raw * 0.125
}

pub(crate) fn peak_lost(raw: f32, heard: f32) -> bool {
    heard < raw * 0.5
}

pub(crate) fn preserved_without_melody(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    grid: &crate::level::routed::Projection,
    failures: &mut Failures,
) -> bool {
    preserved_inner(p, ctx, false, Some(grid), Some(failures))
}

fn preserved_inner(
    p: &MixPlan,
    ctx: &PlanContext<'_>,
    check_melody: bool,
    grid: Option<&crate::level::routed::Projection>,
    failures: Option<&mut Failures>,
) -> bool {
    let outgoing_override = crate::constraints::user_range(ctx.cues_out, ctx.outgoing.sample_rate)
        .is_some()
        || p.lanes.loop_a.is_some();
    let Some(summary) = &p.summary else {
        return true;
    };
    let n = summary.length_bars as f32;
    if n < 2. {
        return (outgoing_override || !crate::vocals::continues(ctx.outgoing, p.t_out_a))
            && (crate::constraints::user_range(ctx.cues_in, ctx.incoming.sample_rate).is_some()
                || !crate::vocals::continues(ctx.incoming, p.t_in_b));
    }
    if check_melody && !crate::melody::preserved(p, ctx) {
        return false;
    }
    // The incoming singer must enter at a complete breath too. A safe source
    // IN alone is insufficient when a later stem/fader envelope hides the
    // beginning of the word and reveals its middle.
    let l = &p.lanes;
    let mf = mid_filter_table();
    let reference_b = grid
        .and_then(|g| g.endpoint_end().map(|k| k.gain(1)))
        .unwrap_or_else(|| l.gain_b.sample(n));
    let stem_in_line = p.stem_lines(true).map(|s| &s[StemKind::Vocals.index()]);
    let projected_step = |step32: usize, deck: usize, part: usize| {
        let (row, interior) = grid?.get_step32(step32)?;
        let x = row.route.crossfader;
        let fader = ((if deck == 0 { 1. - x } else { 1. + x }) * 0.5).clamp(0., 1.);
        let stem = row.route.stems[deck][part];
        if stem == 0. || fader == 0. {
            return Some(0.);
        }
        let mut db = row.gain(deck);
        if deck == 1 {
            db -= reference_b;
        }
        if part == 0 {
            db += row.eq[deck][1];
        }
        let g = db_to_amp(mf, db);
        let amp = fader.sqrt() * stem * g;
        Some(if part == 0 {
            let hp = if interior {
                row.cutoff(deck)
            } else {
                row.hp[deck]
            };
            amp / mid_filter_denom_with(mf, 20000., hp)
        } else {
            amp
        })
    };
    let projected = |u: f32, deck: usize, part: usize| {
        let step = u * 32.;
        let i = step as usize;
        if i as f32 != step {
            return None;
        }
        projected_step(i, deck, part)
    };
    let mut in_hints = [0usize; 6];
    let mut src_in = PolylineCursor::new(&p.incoming_source);
    let mut incoming_voice = |u: f32, step32: Option<usize>| {
        if let Some(v) = match step32 {
            Some(s) => projected_step(s, 1, 0),
            None => projected(u, 1, 0),
        } {
            return v;
        }
        use crate::cursor::{sample_shared as ss, sample_with_bracket as sb};
        let (xf, br) = sb(&l.xfader, &mut in_hints[0], u);
        let fader = ((1. + xf) * 0.5).clamp(0., 1.);
        let stem = stem_in_line.map_or(1., |s| ss(s, &mut in_hints[1], u, br));
        if stem == 0. || fader == 0. {
            return 0.;
        }
        let db = ss(&l.gain_b, &mut in_hints[2], u, br) - reference_b
            + ss(&l.eq_b.mid, &mut in_hints[3], u, br);
        let g = db_to_amp(mf, db);
        fader.sqrt() * stem * g
            / mid_filter_denom_with(
                mf,
                crate::cursor::sample_log_with_hint(&l.filter_b.lp_hz, &mut in_hints[4], u),
                crate::cursor::sample_log_with_hint(&l.filter_b.hp_hz, &mut in_hints[5], u),
            )
    };
    // Once the whole singer is present (the same -3 dB presence floor used
    // below), a small level restoration cannot reveal a missing word. Fades
    // from silence still pass through the guarded range before this point.
    let launch = p.incoming_start_bar.clamp(0., n);
    let mut previous = incoming_voice(launch, None);
    if previous > 0.01
        && crate::constraints::user_range(ctx.cues_in, ctx.incoming.sample_rate).is_none()
        && !crate::vocals::safe_entry(ctx.incoming, src_in.sample(launch))
    {
        return false;
    }
    let mut in_frame_hint = 0usize;
    for i in (launch * 32.).floor() as usize + 1..=(n * 32.) as usize {
        let u = i as f32 / 32.;
        let current = incoming_voice(u, Some(i));
        if current > previous + 0.0001 && current > 0.01 && previous < 0.7 {
            let sec = src_in.sample(u);
            let sung = ctx.incoming.stems.as_ref().map_or_else(
                || crate::continuity::voice_active(ctx.incoming, sec) > 0.35,
                |stems| {
                    frame_at_hint(&stems.frames, &mut in_frame_hint, sec).is_none_or(|f| {
                        f.rms[0].powi(2) > (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001
                            && (f.vocal_activity >= 0.2
                                || crate::vocals::held_note(ctx.incoming, sec))
                    })
                },
            );
            if (sung || crate::vocals::continues(ctx.incoming, sec))
                && crate::vocals::pattern::at(ctx.incoming, sec).is_none()
            {
                return false;
            }
        }
        previous = current;
    }
    // A manual outgoing cue or its loop has authority over that source only.
    // The incoming singer still needs an intact audible entrance.
    if outgoing_override {
        return true;
    }
    let a = ctx.outgoing;
    let peaks = crate::drops::peaks(a);
    let stem_out_line = p.stem_lines(false).map(|s| &s[StemKind::Vocals.index()]);
    let mut out_hints = [0usize; 6];
    let mut src_out = PolylineCursor::new(&p.outgoing_source);
    let mut voice_gain = |u: f32, step32: usize| {
        if let Some(v) = projected_step(step32, 0, 0) {
            return v;
        }
        use crate::cursor::{sample_shared as ss, sample_with_bracket as sb};
        let (xf, br) = sb(&l.xfader, &mut out_hints[0], u);
        let fader = ((1. - xf) * 0.5).clamp(0., 1.);
        let stem = stem_out_line.map_or(1., |s| ss(s, &mut out_hints[1], u, br));
        if stem == 0. || fader == 0. {
            return 0.;
        }
        let db =
            ss(&l.gain_a, &mut out_hints[2], u, br) + ss(&l.eq_a.mid, &mut out_hints[3], u, br);
        let g = db_to_amp(mf, db);
        fader.sqrt() * stem * g
            / mid_filter_denom_with(
                mf,
                crate::cursor::sample_log_with_hint(&l.filter_a.lp_hz, &mut out_hints[4], u),
                crate::cursor::sample_log_with_hint(&l.filter_a.hp_hz, &mut out_hints[5], u),
            )
    };
    // A continuing drum layer does not own the old melodic foreground.
    let bed_stem_line = p
        .stem_lines(false)
        .map(|s| &s[StemKind::Instruments.index()]);
    let mut bed_hints = [0usize; 3];
    let mut backing_out = crate::six::signal::BackingCursor::new(p, false);
    let mut bed_gain = |u: f32, step32: usize| {
        if let Some(v) = projected_step(step32, 0, 2) {
            return v;
        }
        use crate::cursor::{sample_shared as ss, sample_with_bracket as sb};
        let (xf, br) = sb(&l.xfader, &mut bed_hints[0], u);
        let fader = ((1. - xf) * 0.5).clamp(0., 1.);
        let stem = bed_stem_line.map_or(1., |s| ss(s, &mut bed_hints[1], u, br));
        let stem = backing_out.sample(a, u, stem);
        if stem == 0. || fader == 0. {
            return 0.;
        }
        let db = ss(&l.gain_a, &mut bed_hints[2], u, br);
        let g = db_to_amp(mf, db);
        fader.sqrt() * stem * g
    };
    let mut prior = voice_gain(0., 0);
    if prior < 0.7 && crate::continuity::voice_active(a, src_out.sample(0.)) > 0.35 {
        return false;
    }
    let mut power_window = [[0f32; 2]; 16];
    let references =
        crate::level::reference_power(a).zip(crate::level::reference_power(ctx.incoming));
    let mut foreground_window = [[0f32; 2]; 16];
    let mut count = 0usize;
    let mut out_frame_hint = 0usize;
    crate::level::with_foreground_session(p, a, ctx.incoming, |mut session| {
        for i in 1..=(n * 16.) as usize {
            let u = i as f32 / 16.;
            let step32 = i * 2;
            let sec = src_out.sample(u);
            let current = voice_gain(u, step32);
            // A low syllable or held tail is still part of the line. Check the
            // whole audible descent, not just its crossing of a -3 dB threshold.
            let fading =
                current < prior - 0.0001 && current < 0.95 && (current > 0.01 || prior >= 0.7);
            if fading && sec < a.duration_sec - 0.001 {
                let sung = if let Some(stems) = &a.stems {
                    frame_at_hint(&stems.frames, &mut out_frame_hint, sec).is_none_or(|f| {
                        let audible =
                            f.rms[0].powi(2) > (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.0001;
                        audible && (f.vocal_activity >= 0.2 || crate::vocals::held_note(a, sec))
                    })
                } else {
                    crate::continuity::voice_active(a, sec) > 0.35
                };
                if (sung || crate::vocals::continues(a, sec))
                    && crate::vocals::pattern::at(a, sec).is_none()
                {
                    return false;
                }
            }
            // A voice muted in one breath must not drop the next whole line while
            // A's peak arrangement is still plainly heard. That reads as a lyric
            // edit, and a total-power check cannot see it under a loud bed.
            // An incoming singer who has taken the floor is a vocal exchange.
            if current < 0.1
                && sec < a.duration_sec - 0.001
                && bed_gain(u, step32) > 0.5
                && incoming_voice(u, Some(step32)) < 0.5
            {
                let in_peak = peaks
                    .iter()
                    .any(|p0| sec > p0.0 + 0.05 && sec < p0.1 - 0.05);
                let sung = a.stems.as_ref().is_some_and(|stems| {
                    frame_at_hint(&stems.frames, &mut out_frame_hint, sec).is_some_and(|f| {
                        f.rms[0].powi(2) > (f.rms[1].powi(2) + f.rms[2].powi(2)) * 0.01
                            && f.vocal_activity >= 0.5
                    })
                });
                if in_peak && sung && crate::vocals::pattern::at(a, sec).is_none() {
                    if let Some(f) = failures {
                        f.lyric = Some(i);
                    }
                    return false;
                }
            }
            prior = current;
            if let Some((ra, rb)) = references {
                let fg = match session.as_deref_mut() {
                    Some(s) => s.foreground_at_slot(p, a, ctx.incoming, i, u),
                    None => crate::level::foreground_power(p, a, ctx.incoming, u),
                };
                if let Some((raw, heard)) = fg {
                    foreground_window[(i - 1) % 16] = [raw[0] / ra, heard[0] / ra + heard[1] / rb];
                    if i >= 16 {
                        let average: [f32; 2] = std::array::from_fn(|d| {
                            foreground_window.iter().map(|v| v[d]).sum::<f32>() / 16.
                        });
                        // A real source break remains a break. Controls cannot
                        // remove a meaningful foreground for a whole local bar,
                        // even when loud drums hide the hole in total power.
                        if foreground_lost(average[0], average[1]) {
                            if let Some(f) = failures {
                                f.foreground = Some((i, average[0]));
                            }
                            return false;
                        }
                    }
                }
            }
            if u >= n - 0.25 {
                continue;
            }
            if peaks
                .iter()
                .any(|p0| sec > p0.0 + 0.05 && sec < p0.1 - 0.05)
            {
                let (reference, heard) = match session.as_deref_mut() {
                    Some(s) => s.peak_at_slot(p, a, ctx.incoming, i, u, sec),
                    None => (
                        crate::level::routed::source_unmixed_a_power(p, a, ctx.incoming, u)
                            .unwrap_or_else(|| 10f32.powf(crate::level::unmixed(a, sec) / 10.)),
                        crate::level::deck_power(p, a, ctx.incoming, u)
                            .iter()
                            .sum::<f32>()
                            .max(1e-12),
                    ),
                };
                power_window[count % 16] = [reference, heard];
                count += 1;
                // A single kick or one short pause is not sustained energy loss.
                // Compare a complete local bar of power, not isolated samples.
                if count >= 16 {
                    let sum: [f32; 2] =
                        std::array::from_fn(|d| power_window.iter().map(|p| p[d]).sum());
                    if peak_lost(sum[0], sum[1]) {
                        if let Some(f) = failures {
                            f.peak = Some((i, count % 16, sum[0]));
                        }
                        return false;
                    }
                }
            } else {
                count = 0;
            }
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, Polyline, Section, SectionLabel as S, StrategyId};
    #[test]
    fn neutral_mid_denom_matches_formula_bit_for_bit() {
        let exact = ((1. + (600. / 20000.0f32).powi(4)) * (1. + (20.0f32 / 600.).powi(4))).sqrt();
        assert_eq!(NEUTRAL_MID_DENOM.to_bits(), exact.to_bits());
    }

    #[test]
    fn a_peak_can_exchange_for_equal_energy_but_cannot_fade_into_a_quiet_intro() {
        let mut a = crate::tests::track(1, 120., "8A", S::Drop, 64, 0.9, 0.2);
        a.sections = vec![
            Section {
                start_sec: 0.,
                end_sec: 64.,
                label: S::Drop,
            },
            Section {
                start_sec: 64.,
                end_sec: 128.,
                label: S::Outro,
            },
        ];
        let mut b = crate::tests::track(2, 120., "8A", S::Intro, 64, 0.9, 0.2);
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::BassSwap,
                score: 1.,
                used_fallback: false,
                length_bars: 16,
            }),
            t_in_a: 32.,
            t_out_a: 64.,
            t_end_b: 32.,
            outgoing_source: Polyline {
                nodes: vec![(0., 32.), (16., 64.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 0.), (16., 32.)],
            },
            ..Default::default()
        };
        p.lanes.xfader = Polyline {
            nodes: vec![(0., -1.), (16., 1.)],
        };
        p.lanes.gain_a = Polyline::constant(0.);
        p.lanes.gain_b = Polyline::constant(0.);
        for filter in [&mut p.lanes.filter_a, &mut p.lanes.filter_b] {
            filter.lp_hz = Polyline::constant(20000.);
            filter.hp_hz = Polyline::constant(20.);
        }
        let check = |p: &MixPlan, b: &mixless_protocol::TrackAnalysis| {
            preserved(
                p,
                &PlanContext {
                    outgoing: &a,
                    incoming: b,
                    cues_out: &[],
                    cues_in: &[],
                    offset_a: Default::default(),
                    offset_b: Default::default(),
                },
            )
        };
        assert!(check(&p, &b));
        let mut dip = p.clone();
        for width in [0.25, 2.] {
            for gain in [&mut dip.lanes.gain_a, &mut dip.lanes.gain_b] {
                gain.nodes = vec![
                    (0., 0.),
                    (7., 0.),
                    (7.0625, -6.),
                    (7. + width, -6.),
                    (7. + width + 0.0625, 0.),
                    (16., 0.),
                ];
            }
            assert_eq!(
                check(&dip, &b),
                width < 1.,
                "a short crossing may dip; a sustained loss still rejects the rendered plan"
            );
        }
        for bar in &mut b.bars {
            bar.rms *= 0.1;
        }
        assert!(!check(&p, &b));
    }
}
