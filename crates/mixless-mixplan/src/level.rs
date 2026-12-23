//! Predicted master loudness of a plan, band by band. It combines the
//! measured band levels of each source with every lane the engine applies:
//! the equal-power crossfader, channel gain, the three-band isolator, the
//! channel filters and any stem gains. The mix overlay, the stem swap and
//! the gain compensation all judge a transition by the same estimate.
use mixless_protocol::{MixPlan, Polyline, TrackAnalysis};

pub(crate) mod evidence;
pub(crate) mod routed;

/// Representative centres of the isolator's bands (crossovers at 150 Hz and
/// 2 kHz) for the filter responses, Hz.
const CENTRES: [f32; 3] = [70., 600., 5000.];

#[inline]
fn lin(db: f32) -> f32 {
    if db <= -90. {
        0.
    } else if db == 0. {
        1.
    } else if db == crate::part_routing::gain_db_two() {
        crate::part_routing::lin_gain_two()
    } else {
        10f32.powf(db / 20.)
    }
}

#[cfg(test)]
#[inline]
fn filter_gain(lp: f32, hp: f32, hz: f32) -> f32 {
    let low = 1. / (1. + (hz / lp.max(1.)).powi(4)).sqrt();
    let high = 1. / (1. + (hp.max(1.) / hz).powi(4)).sqrt();
    low * high
}

// Exact IEEE-754 neutral filter gains for `CENTRES = [70., 600., 5000.]`
// at `lp = 20000.` and `hp = 20.` (eliminates per-sample `OnceLock` checks).
const NEUTRAL_LP: [f32; 3] = [
    f32::from_bits(0x3f800000),
    f32::from_bits(0x3f7ffffa),
    f32::from_bits(0x3f7f8060),
];
const NEUTRAL_HP: [f32; 3] = [
    f32::from_bits(0x3f7f26b9),
    f32::from_bits(0x3f7ffff6),
    f32::from_bits(0x3f800000),
];
const NEUTRAL_FILTER_GAIN: [f32; 3] = [
    f32::from_bits(0x3f7f26b9),
    f32::from_bits(0x3f7ffff0),
    f32::from_bits(0x3f7f8060),
];

struct FilterGainTable {
    exp20: f32,
    exp250: f32,
    exp20k: f32,
    lp_exp20k: [f32; 3],
    hp_exp20: [f32; 3],
    hp_exp250: [f32; 3],
    fg_20k_exp20: [f32; 3],
    fg_20k_exp250: [f32; 3],
    fg_exp20k_exp20: [f32; 3],
    fg_exp20k_exp250: [f32; 3],
}

#[inline(always)]
fn filter_gain_table() -> &'static FilterGainTable {
    static TABLE: std::sync::OnceLock<FilterGainTable> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let exp20 = crate::cursor::exp_ln_20();
        let exp250 = crate::cursor::exp_ln_250();
        let exp20k = crate::cursor::exp_ln_20k();
        let lp_exp20k = CENTRES.map(|hz| 1. / (1. + (hz / exp20k.max(1.)).powi(4)).sqrt());
        let hp_exp20 = CENTRES.map(|hz| 1. / (1. + (exp20.max(1.) / hz).powi(4)).sqrt());
        let hp_exp250 = CENTRES.map(|hz| 1. / (1. + (exp250.max(1.) / hz).powi(4)).sqrt());
        FilterGainTable {
            exp20,
            exp250,
            exp20k,
            lp_exp20k,
            hp_exp20,
            hp_exp250,
            fg_20k_exp20: std::array::from_fn(|b| NEUTRAL_LP[b] * hp_exp20[b]),
            fg_20k_exp250: std::array::from_fn(|b| NEUTRAL_LP[b] * hp_exp250[b]),
            fg_exp20k_exp20: std::array::from_fn(|b| lp_exp20k[b] * hp_exp20[b]),
            fg_exp20k_exp250: std::array::from_fn(|b| lp_exp20k[b] * hp_exp250[b]),
        }
    })
}

/// Second-order magnitude of the channel filters at `CENTRES[band]`.
#[inline]
pub(super) fn filter_gain_band(lp: f32, hp: f32, band: usize) -> f32 {
    let ft = filter_gain_table();
    let hz = CENTRES[band];
    let low = if lp == 20000. {
        NEUTRAL_LP[band]
    } else if lp == ft.exp20k {
        ft.lp_exp20k[band]
    } else {
        1. / (1. + (hz / lp.max(1.)).powi(4)).sqrt()
    };
    let high = if hp == ft.exp20 {
        ft.hp_exp20[band]
    } else if hp == 20. {
        NEUTRAL_HP[band]
    } else if hp == ft.exp250 {
        ft.hp_exp250[band]
    } else {
        1. / (1. + (hp.max(1.) / hz).powi(4)).sqrt()
    };
    low * high
}

/// Band powers of one source around `sec`: low, mid, high in linear power.
/// Stem evidence splits each band into vocals, drums and instruments (the
/// bass stem is part of instruments in the meters).
fn bands(t: &TrackAnalysis, sec: f32, stems: Option<[f32; 4]>) -> [f32; 3] {
    if t.stems.is_some() {
        let mut count = 0;
        let mut power = [0f32; 3];
        evidence::nearby_with_bass(t, sec, |f, bass| {
            count += 1;
            if let Some(bp) = bass {
                let g = stems.unwrap_or([1.; 4]);
                for band in 0..3 {
                    power[band] += f[0][band] * g[0] * g[0]
                        + f[1][band] * g[1] * g[1]
                        + (f[2][band] - bp[band]).max(0.) * g[2] * g[2]
                        + bp[band] * g[3] * g[3];
                }
            } else {
                for (stem, gains) in f.iter().enumerate() {
                    for band in 0..3 {
                        let part = if stem == 2 && band == 0 { 3 } else { stem };
                        let g = stems.map_or(1., |s| s[part]);
                        power[band] += gains[band] * g * g;
                    }
                }
            }
        });
        if count > 0 {
            return power.map(|p| p / count as f32);
        }
    }
    let Some(bar) = crate::musical::feature(t, sec) else {
        return [0.; 3];
    };
    let raw = [bar.low_db, bar.mid_db, bar.high_db].map(|db| 10f32.powf(db / 10.));
    let total = raw.iter().sum::<f32>().max(1e-12);
    raw.map(|p| p / total * bar.rms * bar.rms)
}

#[cfg(test)]
fn parts(mix: &[Polyline; 4], u: f32) -> [f32; 4] {
    std::array::from_fn(|i| mix[i].sample(u).clamp(0., 1.))
}

pub(crate) fn unmixed(t: &TrackAnalysis, sec: f32) -> f32 {
    10. * bands(t, sec, None).iter().sum::<f32>().max(1e-12).log10()
}

/// The same source sampling as `bands`, before any routing attenuation.
pub(crate) fn unmixed_parts(t: &TrackAnalysis, sec: f32) -> Option<[f32; 4]> {
    t.stems.as_ref()?;
    let mut power = [0.; 4];
    let mut count = 0;
    evidence::nearby_with_bass(t, sec, |f, bass| {
        count += 1;
        if let Some(bp) = bass {
            for band in 0..3 {
                power[0] += f[0][band];
                power[1] += f[1][band];
                power[2] += (f[2][band] - bp[band]).max(0.);
                power[3] += bp[band];
            }
        } else {
            for (stem, bands) in f.iter().enumerate() {
                for (band, db) in bands.iter().enumerate() {
                    let part = if stem == 2 && band == 0 { 3 } else { stem };
                    power[part] += db;
                }
            }
        }
    });
    (count > 0).then(|| power.map(|p| p / count as f32))
}

pub(crate) fn unmixed_foreground(t: &TrackAnalysis, sec: f32) -> Option<f32> {
    t.stems.as_ref()?;
    if sec >= t.duration_sec {
        return Some(0.);
    }
    // Do not smooth across the edit: pre-cut power would turn a real silence
    // immediately after the boundary into an invented ongoing foreground.
    let (_, power, bass) = evidence::frame_with_bass(t, sec)?;
    if let Some(bp) = bass {
        let vocals: f32 = power[0].iter().copied().sum();
        let inst: f32 = (0..3).map(|b| (power[2][b] - bp[b]).max(0.)).sum();
        Some(vocals + inst)
    } else {
        Some(power[0].iter().chain(&power[2][1..]).copied().sum())
    }
}

/// Predicted master level in dB at bar `u` of the plan.
pub(crate) fn at(plan: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis, u: f32) -> f32 {
    let total: f32 = deck_power(plan, a, b, u).iter().sum();
    10. * total.max(1e-12).log10()
}

pub(crate) struct ForegroundSession<'a>(routed::Session<'a>);

impl ForegroundSession<'_> {
    #[inline]
    pub(crate) fn foreground_at_slot(
        &mut self,
        plan: &MixPlan,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        slot: usize,
        u: f32,
    ) -> Option<([f32; 2], [f32; 2])> {
        a.stems.as_ref()?;
        b.stems.as_ref()?;
        if plan.six_stem_mix.is_some() {
            return Some(self.0.eval_six_foreground_slot(plan, a, b, slot, u));
        }
        Some(self.0.eval_foreground_slot(
            plan,
            slot,
            u,
            |hints, pre_sources| compute_controls(plan, a, b, u, hints, pre_sources),
            |controls, pre_raw, powers| {
                let mask = [1., 0., 1., 0.];
                let raw = pre_raw.unwrap_or_else(|| {
                    let tracks = [a, b];
                    std::array::from_fn(|d| {
                        let p = controls[d]
                            .and_then(|c| {
                                if c.nearby_count == 0 {
                                    None
                                } else if let Some(tp) = powers.and_then(|ps| ps[d].as_ref()) {
                                    Some(tp.bands_from_indices_raw(
                                        &c.nearby_idx,
                                        c.nearby_count,
                                        mask,
                                    ))
                                } else {
                                    evidence::bands_from_indices(
                                        tracks[d],
                                        &c.nearby_idx,
                                        c.nearby_count,
                                        Some(mask),
                                    )
                                }
                            })
                            .unwrap_or_else(|| {
                                let src = if d == 0 {
                                    plan.outgoing_source.sample(u)
                                } else {
                                    plan.incoming_source.sample(u)
                                };
                                bands(tracks[d], src, Some(mask))
                            });
                        p[0] + p[1] + p[2]
                    })
                });
                let heard = apply_controls_with_powers(controls, a, b, mask, powers);
                (raw, heard)
            },
        ))
    }

    #[inline]
    pub(crate) fn peak_at_slot(
        &mut self,
        plan: &MixPlan,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        slot: usize,
        u: f32,
        sec_a: f32,
    ) -> (f32, f32) {
        let reference = self
            .0
            .unmixed_a_at_slot(slot)
            .unwrap_or_else(|| 10f32.powf(unmixed(a, sec_a) / 10.));
        let full = if plan.six_stem_mix.is_some() {
            self.0.eval_six_full_slot(plan, a, b, slot, u)
        } else {
            self.0.eval_full_slot(
                plan,
                slot,
                u,
                |hints, pre_sources| compute_controls(plan, a, b, u, hints, pre_sources),
                |controls, powers| apply_controls_with_powers(controls, a, b, [1.; 4], powers),
            )
        };
        let heard = full.iter().sum::<f32>().max(1e-12);
        (reference, heard)
    }
}

pub(crate) fn with_foreground_session<T>(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    f: impl FnOnce(Option<&mut ForegroundSession<'_>>) -> T,
) -> T {
    routed::with_session(plan, a, b, |session| match session {
        Some(s) => {
            let mut fg = ForegroundSession(s);
            f(Some(&mut fg))
        }
        None => f(None),
    })
}

/// Separate routed powers so musical comparisons can remove each recording's
/// mastering gain without changing any playback controls.
pub(crate) fn deck_power(plan: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis, u: f32) -> [f32; 2] {
    if plan.six_stem_mix.is_some() {
        return routed::eval_six_full(plan, a, b, u);
    }
    routed::eval_full(
        plan,
        a,
        b,
        u,
        |hints, pre_sources| compute_controls(plan, a, b, u, hints, pre_sources),
        |controls, powers| apply_controls_with_powers(controls, a, b, [1.; 4], powers),
    )
}

/// Raw and heard vocal/melodic power. A parked incoming voice is an available
/// option, not a foreground that the audience has already heard and lost.
pub(crate) fn foreground_power(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
) -> Option<([f32; 2], [f32; 2])> {
    a.stems.as_ref()?;
    b.stems.as_ref()?;
    if plan.six_stem_mix.is_some() {
        return Some(routed::eval_six_foreground(plan, a, b, u));
    }
    Some(routed::eval_foreground(
        plan,
        a,
        b,
        u,
        |hints, pre_sources| compute_controls(plan, a, b, u, hints, pre_sources),
        |controls, pre_raw, powers| {
            let mask = [1., 0., 1., 0.];
            let raw = pre_raw.unwrap_or_else(|| {
                let tracks = [a, b];
                std::array::from_fn(|d| {
                    let p = controls[d]
                        .and_then(|c| {
                            if c.nearby_count == 0 {
                                None
                            } else if let Some(tp) = powers.and_then(|ps| ps[d].as_ref()) {
                                Some(tp.bands_from_indices_raw(&c.nearby_idx, c.nearby_count, mask))
                            } else {
                                evidence::bands_from_indices(
                                    tracks[d],
                                    &c.nearby_idx,
                                    c.nearby_count,
                                    Some(mask),
                                )
                            }
                        })
                        .unwrap_or_else(|| {
                            let src = if d == 0 {
                                plan.outgoing_source.sample(u)
                            } else {
                                plan.incoming_source.sample(u)
                            };
                            bands(tracks[d], src, Some(mask))
                        });
                    p[0] + p[1] + p[2]
                })
            });
            let heard = apply_controls_with_powers(controls, a, b, mask, powers);
            (raw, heard)
        },
    ))
}

#[inline]
fn compute_controls(
    plan: &MixPlan,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    u: f32,
    hints: &mut [usize; 23],
    pre_sources: Option<[routed::SourceDeck; 2]>,
) -> routed::Controls {
    use crate::cursor::{sample_shared as ss, sample_with_bracket as sb, sample_with_hint as sh};
    let l = &plan.lanes;
    let (xf, bracket) = sb(&l.xfader, &mut hints[0], u);
    let x = (xf.clamp(-1., 1.) + 1.) * 0.5;
    let compute_deck = |d: usize, hints: &mut [usize; 23]| -> Option<routed::Deck> {
        let base = 1 + d * 11;
        let (track, source, fader, gain, eq, filter, stem) = if d == 0 {
            (
                a,
                &plan.outgoing_source,
                (1. - x).sqrt(),
                &l.gain_a,
                &l.eq_a,
                &l.filter_a,
                plan.stem_mix.as_ref().map(|s| &s.outgoing),
            )
        } else {
            if !(u + 0.0001 >= plan.incoming_start_bar) {
                return None;
            }
            (
                b,
                &plan.incoming_source,
                x.sqrt(),
                &l.gain_b,
                &l.eq_b,
                &l.filter_b,
                plan.stem_mix.as_ref().map(|s| &s.incoming),
            )
        };
        if source.nodes.is_empty() || fader <= 0. {
            return None;
        }
        let selected = match stem {
            None => [1.; 4],
            Some(s) => [
                ss(&s[0], &mut hints[base + 7], u, bracket).clamp(0., 1.),
                ss(&s[1], &mut hints[base + 8], u, bracket).clamp(0., 1.),
                ss(&s[2], &mut hints[base + 9], u, bracket).clamp(0., 1.),
                ss(&s[3], &mut hints[base + 10], u, bracket).clamp(0., 1.),
            ],
        };
        let g = fader * lin(ss(gain, &mut hints[base + 1], u, bracket));
        let db0 = ss(&eq.low, &mut hints[base + 2], u, bracket);
        let db1 = ss(&eq.mid, &mut hints[base + 3], u, bracket);
        let db2 = ss(&eq.high, &mut hints[base + 4], u, bracket);
        let (src, nearby_idx, nearby_count) = match pre_sources {
            Some(s) => s[d],
            None => {
                let src = sh(source, &mut hints[base], u);
                let (idx, cnt) = evidence::nearby_indices(track, src).unwrap_or(([0; 4], 0));
                (src, idx, cnt)
            }
        };
        Some(deck_controls(
            (src, nearby_idx, nearby_count),
            selected,
            g,
            [db0, db1, db2],
            crate::cursor::sample_log_with_hint(&filter.lp_hz, &mut hints[base + 5], u),
            crate::cursor::sample_log_with_hint(&filter.hp_hz, &mut hints[base + 6], u),
        ))
    };
    let d0 = compute_deck(0, hints);
    let d1 = compute_deck(1, hints);
    [d0, d1]
}

#[inline]
fn deck_controls(
    (src, nearby_idx, nearby_count): routed::SourceDeck,
    selected: [f32; 4],
    g: f32,
    [db0, db1, db2]: [f32; 3],
    lp: f32,
    hp: f32,
) -> routed::Deck {
    let [eq0, eq1, eq2] = if db0 == 0. && db1 == 0. && db2 == 0. {
        [1., 1., 1.]
    } else {
        let eq0 = lin(db0);
        let eq1 = if db1 == db0 { eq0 } else { lin(db1) };
        let eq2 = if db2 == db1 {
            eq1
        } else if db2 == db0 {
            eq0
        } else {
            lin(db2)
        };
        [eq0, eq1, eq2]
    };
    let ft = filter_gain_table();
    let [fg0, fg1, fg2] = if lp == 20000. {
        if hp == ft.exp20 {
            ft.fg_20k_exp20
        } else if hp == 20. {
            NEUTRAL_FILTER_GAIN
        } else if hp == ft.exp250 {
            ft.fg_20k_exp250
        } else {
            [
                filter_gain_band(lp, hp, 0),
                filter_gain_band(lp, hp, 1),
                filter_gain_band(lp, hp, 2),
            ]
        }
    } else if lp == ft.exp20k {
        if hp == ft.exp20 {
            ft.fg_exp20k_exp20
        } else if hp == ft.exp250 {
            ft.fg_exp20k_exp250
        } else {
            [
                filter_gain_band(lp, hp, 0),
                filter_gain_band(lp, hp, 1),
                filter_gain_band(lp, hp, 2),
            ]
        }
    } else {
        [
            filter_gain_band(lp, hp, 0),
            filter_gain_band(lp, hp, 1),
            filter_gain_band(lp, hp, 2),
        ]
    };
    routed::Deck {
        source: src,
        selected,
        multiplier: [
            (g * eq0 * fg0).powi(2),
            (g * eq1 * fg1).powi(2),
            (g * eq2 * fg2).powi(2),
        ],
        nearby_idx,
        nearby_count,
    }
}

#[inline]
fn projected_controls(
    p: &MixPlan,
    u: f32,
    row: &routed::Knot,
    is_interior: bool,
    src: [routed::SourceDeck; 2],
) -> routed::Controls {
    let x = (row.route.crossfader.clamp(-1., 1.) + 1.) * 0.5;
    let ft = filter_gain_table();
    let build = |d: usize, power: f32, db: f32| -> routed::Deck {
        let g = power.sqrt() * lin(db);
        let [db0, db1, db2] = row.eq[d];
        let [eq0, eq1, eq2] = if db0 == 0. && db1 == 0. && db2 == 0. {
            [1., 1., 1.]
        } else {
            let eq0 = lin(db0);
            let eq1 = if db1 == db0 { eq0 } else { lin(db1) };
            let eq2 = if db2 == db1 {
                eq1
            } else if db2 == db0 {
                eq0
            } else {
                lin(db2)
            };
            [eq0, eq1, eq2]
        };
        let hz = row.hp[d];
        let [fg0, fg1, fg2] = if hz == 20. {
            if is_interior {
                ft.fg_20k_exp20
            } else {
                NEUTRAL_FILTER_GAIN
            }
        } else if hz == 250. && is_interior {
            ft.fg_20k_exp250
        } else {
            let hp = if is_interior {
                hz.max(1.).ln().exp()
            } else {
                hz
            };
            [
                filter_gain_band(20000., hp, 0),
                filter_gain_band(20000., hp, 1),
                filter_gain_band(20000., hp, 2),
            ]
        };
        let (source, nearby_idx, nearby_count) = src[d];
        routed::Deck {
            source,
            selected: row.route.stems[d].map(|v| v.clamp(0., 1.)),
            multiplier: [
                (g * eq0 * fg0).powi(2),
                (g * eq1 * fg1).powi(2),
                (g * eq2 * fg2).powi(2),
            ],
            nearby_idx,
            nearby_count,
        }
    };
    let d0 = if !p.outgoing_source.nodes.is_empty() && (1. - x) > 0. {
        Some(build(0, 1. - x, row.gain_a))
    } else {
        None
    };
    let d1 = if !p.incoming_source.nodes.is_empty() && u + 0.0001 >= p.incoming_start_bar && x > 0.
    {
        Some(build(1, x, row.route.gain_db))
    } else {
        None
    };
    [d0, d1]
}

#[inline]
fn apply_controls_with_powers(
    controls: &routed::Controls,
    a: &TrackAnalysis,
    b: &TrackAnalysis,
    mask: [f32; 4],
    powers: Option<&[Option<std::sync::Arc<evidence::TrackPower>>; 2]>,
) -> [f32; 2] {
    let tracks = [a, b];
    let apply_one = |d: usize| -> f32 {
        let Some(c) = controls[d] else {
            return 0.;
        };
        let weights = [
            c.selected[0] * mask[0],
            c.selected[1] * mask[1],
            c.selected[2] * mask[2],
            c.selected[3] * mask[3],
        ];
        let p = if c.nearby_count > 0 {
            if let Some(tp) = powers.and_then(|ps| ps[d].as_ref()) {
                tp.bands_from_indices_raw(&c.nearby_idx, c.nearby_count, weights)
            } else {
                evidence::bands_from_indices(
                    tracks[d],
                    &c.nearby_idx,
                    c.nearby_count,
                    Some(weights),
                )
                .unwrap_or_else(|| bands(tracks[d], c.source, Some(weights)))
            }
        } else {
            bands(tracks[d], c.source, Some(weights))
        };
        p[0] * c.multiplier[0] + p[1] * c.multiplier[1] + p[2] * c.multiplier[2]
    };
    [apply_one(0), apply_one(1)]
}

pub(crate) fn reference_power(t: &TrackAnalysis) -> Option<f32> {
    evidence::reference(t)
}

fn measure_reference(t: &TrackAnalysis) -> Option<f32> {
    let mut powers: Vec<_> = t
        .bars
        .iter()
        .filter(|b| b.rms.is_finite() && b.rms > 0.001)
        .map(|b| {
            bands(t, (b.start_sec + b.end_sec) * 0.5, None)
                .iter()
                .sum::<f32>()
        })
        .filter(|p| p.is_finite() && *p > 1e-12)
        .collect();
    powers.sort_by(f32::total_cmp);
    powers.get(powers.len().saturating_sub(1) * 3 / 4).copied()
}

/// Hold the master near the straight line between the plan's own level at
/// its two ends, by attenuating only: a transition never gets louder than
/// the decks it mixes, so a quiet source is never lifted to match a loud
/// one. Surges where a bass exchange or a stem overlap adds power are
/// pulled back to the line.
pub(crate) fn compensate(plan: &mut MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) {
    const STEP_BARS: f32 = 0.25;
    const SLACK_DB: f32 = 1.5;
    let Some(summary) = &plan.summary else { return };
    let n = summary.length_bars as f32;
    if n <= 0. || plan.outgoing_source.nodes.is_empty() || plan.incoming_source.nodes.is_empty() {
        return;
    }
    // One correction per step, held flat only within the step it measures,
    // so the curve returns to zero wherever the level is back on the line.
    let steps = (n / STEP_BARS).ceil().max(1.) as usize;
    let correction: Vec<f32> = routed::with_plan_sources(plan, a, b, None, || {
        let start = at(plan, a, b, 0.);
        let finish = at(plan, a, b, n);
        if !start.is_finite() || !finish.is_finite() {
            return Vec::new();
        }
        (0..=steps)
            .map(|i| {
                let u = n * i as f32 / steps as f32;
                let target = start + (finish - start) * i as f32 / steps as f32;
                let offset = (target - at(plan, a, b, u)).clamp(-12., 0.);
                if offset < -SLACK_DB {
                    offset
                } else {
                    0.
                }
            })
            .collect()
    });
    if correction.is_empty() || correction.iter().all(|c| *c == 0.) {
        return;
    }
    let at_u = |u: f32| {
        let x = (u / n * steps as f32).clamp(0., steps as f32);
        let (lo, hi) = (x.floor() as usize, (x.ceil() as usize).min(steps));
        let t = x - lo as f32;
        correction[lo] + (correction[hi] - correction[lo]) * t
    };
    for gain in [&mut plan.lanes.gain_a, &mut plan.lanes.gain_b] {
        let mut nodes: Vec<(f32, f32)> = gain
            .nodes
            .iter()
            .map(|(u, v)| (*u, (v + at_u(*u)).clamp(-96., 6.)))
            .collect();
        if nodes.first().is_none_or(|(u, _)| *u > 0.) {
            nodes.insert(0, (0., (gain.sample(0.) + correction[0]).clamp(-96., 6.)));
        }
        nodes.sort_by(|x, y| x.0.total_cmp(&y.0));
        nodes.dedup_by(|x, y| x.0 == y.0);
        gain.nodes = nodes;
    }
}

/// The deepest hole in a transition, in dB below the straight line between
/// the level each source plays at on its own. A transition that drops far
/// below that line leaves a gap a listener hears as the mix disappearing.
pub(crate) fn worst_dip(plan: &MixPlan, a: &TrackAnalysis, b: &TrackAnalysis) -> f32 {
    const STEP_BARS: f32 = 0.25;
    let Some(summary) = &plan.summary else {
        return 0.;
    };
    let n = summary.length_bars as f32;
    if n <= 0. || plan.outgoing_source.nodes.is_empty() || plan.incoming_source.nodes.is_empty() {
        return 0.;
    }
    routed::with_plan_sources(plan, a, b, None, || {
        let start = at(plan, a, b, 0.);
        let finish = at(plan, a, b, n);
        if !start.is_finite() || !finish.is_finite() {
            return 0.;
        }
        let steps = (n / STEP_BARS).ceil().max(1.) as usize;
        (0..=steps)
            .map(|i| {
                let u = n * i as f32 / steps as f32;
                let target = start + (finish - start) * i as f32 / steps as f32;
                target - at(plan, a, b, u)
            })
            .fold(0., f32::max)
    })
}

/// Clamp every lane to the range the engine accepts. Curve evaluation of an
/// eased blend can land a hair outside the limit (1.0000007 on a crossfader),
/// which the engine treats as an invalid plan rather than a rounding artefact.
pub(crate) fn sanitize(plan: &mut MixPlan) {
    let clamp = |line: &mut Polyline, lo: f32, hi: f32| {
        for (_, v) in &mut line.nodes {
            if !v.is_finite() {
                *v = lo;
            } else {
                *v = v.clamp(lo, hi);
            }
        }
    };
    let l = &mut plan.lanes;
    clamp(&mut l.xfader, -1., 1.);
    for line in [
        &mut l.gain_a,
        &mut l.gain_b,
        &mut l.eq_a.low,
        &mut l.eq_a.mid,
        &mut l.eq_a.high,
        &mut l.eq_b.low,
        &mut l.eq_b.mid,
        &mut l.eq_b.high,
    ] {
        clamp(line, -96., 12.);
    }
    clamp(&mut l.fx_send_a, 0., 1.);
    clamp(&mut l.fx_send_b, 0., 1.);
    clamp(&mut l.rate_a, 0.5, 2.);
    clamp(&mut l.rate_b, 0.5, 2.);
    clamp(&mut l.pitch_a, -24., 24.);
    clamp(&mut l.pitch_b, -24., 24.);
    for line in [
        &mut l.filter_a.lp_hz,
        &mut l.filter_a.hp_hz,
        &mut l.filter_b.lp_hz,
        &mut l.filter_b.hp_hz,
    ] {
        clamp(line, 20., 20000.);
    }
    if let Some(stems) = &mut plan.six_stem_mix {
        for line in stems.outgoing.iter_mut().chain(stems.incoming.iter_mut()) {
            clamp(line, 0., 1.);
        }
    }
    if let Some(stems) = &mut plan.stem_mix {
        for line in stems.outgoing.iter_mut().chain(stems.incoming.iter_mut()) {
            clamp(line, 0., 1.);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoff_sweep_and_its_geometric_midpoint_predict_the_same_power() {
        let a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Drop,
            64,
            0.9,
            0.2,
        );
        let mut plan = MixPlan {
            outgoing_source: Polyline {
                nodes: vec![(0., 0.), (2., 4.)],
            },
            ..Default::default()
        };
        plan.lanes.xfader = Polyline::constant(-1.);
        plan.lanes.filter_a.hp_hz = Polyline::constant(20.);
        plan.lanes.filter_a.lp_hz = Polyline {
            nodes: vec![(0., 20.), (2., 2000.)],
        };
        let power = deck_power(&plan, &a, &a, 1.)[0];
        assert!(power > 0.);
        plan.lanes.filter_a.lp_hz = Polyline::constant(plan.lanes.filter_a.lp_hz.sample_log(1.));
        assert_eq!(power, deck_power(&plan, &a, &a, 1.)[0]);
        plan.lanes.filter_a.lp_hz = Polyline::constant(1010.);
        assert!(power < deck_power(&plan, &a, &a, 1.)[0]);
    }

    #[test]
    fn six_stem_routed_cache_matches_stateless_measure_bit_for_bit() {
        use mixless_protocol::{MixPlanSummary, SectionLabel, SixStemMix, StemPower, StrategyId};
        let make = |id: i64, phase: f32| {
            let mut t = crate::stem_regressions::with_stems(crate::tests::track(
                id,
                126.,
                "8A",
                SectionLabel::Drop,
                16,
                0.85,
                0.22,
            ));
            let stems = t.stems.as_mut().unwrap();
            stems.version = 3;
            for (k, f) in stems.frames.iter_mut().enumerate() {
                let s = k as f32 * 0.09 + phase;
                let amps = [
                    0.22 + 0.10 * s.sin().abs(),
                    0.30 + 0.11 * (s * 1.3).cos().abs(),
                    0.18 + 0.08 * (s * 0.7).sin().abs(),
                    0.26 + 0.09 * (s * 1.1).cos().abs(),
                    0.16 + 0.07 * (s * 1.7).sin().abs(),
                    0.09 + 0.04 * (s * 2.1).cos().abs(),
                ];
                let bands = std::array::from_fn(|bnd| {
                    let scale = [0.45, 0.35, 0.20][bnd];
                    let mut m = [0.0f32; 21];
                    for i in 0..6 {
                        m[i] = scale * amps[i] * amps[i];
                    }
                    let mut next = 6;
                    for i in 0..6 {
                        for j in i + 1..6 {
                            m[next] = scale * amps[i] * amps[j] * 0.12 * ((i + j) as f32).cos();
                            next += 1;
                        }
                    }
                    m
                });
                f.power = Some(Box::new(StemPower { rms: amps, bands }));
            }
            t
        };
        let a = make(1, 0.1);
        let b = make(2, 0.8);
        let mut plan = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::StemSwap,
                score: 0.82,
                used_fallback: false,
                length_bars: 8,
            }),
            incoming_start_bar: 1.0,
            outgoing_source: Polyline {
                nodes: vec![(0., 2.), (8., 18.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 0.), (8., 16.)],
            },
            six_stem_mix: Some(Box::new(SixStemMix {
                outgoing: std::array::from_fn(|i| Polyline {
                    nodes: vec![(0., 1.), (4. + i as f32 * 0.25, 0.5), (8., 0.)],
                }),
                incoming: std::array::from_fn(|i| Polyline {
                    nodes: vec![(0., 0.), (2. + i as f32 * 0.25, 0.6), (8., 1.)],
                }),
            })),
            ..Default::default()
        };
        plan.lanes.xfader = Polyline {
            nodes: vec![(0., -1.), (4., 0.), (8., 1.)],
        };
        plan.lanes.gain_a = Polyline {
            nodes: vec![(0., 0.), (8., -3.)],
        };
        plan.lanes.gain_b = Polyline {
            nodes: vec![(0., -2.), (8., 0.)],
        };
        plan.lanes.eq_a.low = Polyline {
            nodes: vec![(0., 0.), (8., -12.)],
        };
        plan.lanes.eq_b.low = Polyline {
            nodes: vec![(0., -12.), (8., 0.)],
        };
        plan.lanes.filter_a.lp_hz = Polyline {
            nodes: vec![(0., 20000.), (8., 2500.)],
        };
        plan.lanes.filter_b.hp_hz = Polyline {
            nodes: vec![(0., 250.), (8., 20.)],
        };

        let ev = evidence::Evidence::new(&a, &b);
        let _ev_scope = ev.enter();
        let grid = routed::SourceGrid::new(&plan, &a, &b);
        routed::with_plan_sources(&plan, &a, &b, Some(grid), || {
            with_foreground_session(&plan, &a, &b, |mut session| {
                let s = session
                    .as_deref_mut()
                    .expect("six-stem foreground session active");
                for slot in 0..=128 {
                    let u = slot as f32 / 16.;
                    let ref_a = crate::six::signal::measure(&plan, &a, 0, u);
                    let ref_b = crate::six::signal::measure(&plan, &b, 1, u);
                    let expected_full = [ref_a.total.to_bits(), ref_b.total.to_bits()];
                    let expected_fg = (
                        [
                            (ref_a.dry[0] + ref_a.dry[2]).to_bits(),
                            (ref_b.dry[0] + ref_b.dry[2]).to_bits(),
                        ],
                        [
                            (ref_a.heard[0] + ref_a.heard[2]).to_bits(),
                            (ref_b.heard[0] + ref_b.heard[2]).to_bits(),
                        ],
                    );
                    let fg = s.foreground_at_slot(&plan, &a, &b, slot, u).unwrap();
                    assert_eq!(
                        (fg.0.map(f32::to_bits), fg.1.map(f32::to_bits)),
                        expected_fg
                    );
                    let (_, heard) =
                        s.peak_at_slot(&plan, &a, &b, slot, u, plan.outgoing_source.sample(u));
                    assert_eq!(
                        heard.to_bits(),
                        (ref_a.total + ref_b.total).max(1e-12).to_bits()
                    );
                    let _ = expected_full;
                }
            });
            for slot in 0..=128 {
                let u = slot as f32 / 16.;
                let ref_a = crate::six::signal::measure(&plan, &a, 0, u);
                let ref_b = crate::six::signal::measure(&plan, &b, 1, u);
                assert_eq!(
                    deck_power(&plan, &a, &b, u).map(f32::to_bits),
                    [ref_a.total.to_bits(), ref_b.total.to_bits()]
                );
                let fg = foreground_power(&plan, &a, &b, u).unwrap();
                assert_eq!(
                    (fg.0.map(f32::to_bits), fg.1.map(f32::to_bits)),
                    (
                        [
                            (ref_a.dry[0] + ref_a.dry[2]).to_bits(),
                            (ref_b.dry[0] + ref_b.dry[2]).to_bits(),
                        ],
                        [
                            (ref_a.heard[0] + ref_a.heard[2]).to_bits(),
                            (ref_b.heard[0] + ref_b.heard[2]).to_bits(),
                        ],
                    )
                );
            }
            // Non-1/16 off-grid point via `cache.extra`
            for u in [0.13, 2.71, 5.39, 7.83] {
                let ref_a = crate::six::signal::measure(&plan, &a, 0, u);
                let ref_b = crate::six::signal::measure(&plan, &b, 1, u);
                assert_eq!(
                    deck_power(&plan, &a, &b, u).map(f32::to_bits),
                    [ref_a.total.to_bits(), ref_b.total.to_bits()]
                );
                let fg = foreground_power(&plan, &a, &b, u).unwrap();
                assert_eq!(
                    (fg.0.map(f32::to_bits), fg.1.map(f32::to_bits)),
                    (
                        [
                            (ref_a.dry[0] + ref_a.dry[2]).to_bits(),
                            (ref_b.dry[0] + ref_b.dry[2]).to_bits(),
                        ],
                        [
                            (ref_a.heard[0] + ref_a.heard[2]).to_bits(),
                            (ref_b.heard[0] + ref_b.heard[2]).to_bits(),
                        ],
                    )
                );
            }
        });
    }
}
