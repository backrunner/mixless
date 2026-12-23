//! Unsmeared source evidence for heard passage and continuity accounting.
use mixless_protocol::{MixPlan, TrackAnalysis};

pub(super) struct Sample {
    pub raw: [f32; 4],
    pub heard: [f32; 4],
    pub voice: bool,
}

pub(super) fn reference(t: &TrackAnalysis) -> Option<f32> {
    let key = t as *const TrackAnalysis as usize;
    if let Some(value) =
        REFERENCES.with(|r| r.get().and_then(|r| r.into_iter().find(|v| v.0 == key)))
    {
        return value.1;
    }
    if let Some(value) = crate::memo::audible_reference(t) {
        return value;
    }
    measure_reference(t)
}

pub(crate) fn measure_reference(t: &TrackAnalysis) -> Option<f32> {
    let stems = t.stems.as_ref()?;
    let mut powers: Vec<f32> = if let Some(tp) =
        crate::level::evidence::track_power_arc(t).or_else(|| crate::memo::track_power(t))
    {
        if let Some(dry_bands) = tp.six_dry_bands_slice() {
            dry_bands.iter().map(|b| b[0] + b[1] + b[2]).collect()
        } else {
            stems
                .frames
                .iter()
                .map(|f| {
                    if let Some(power) = f.power.as_ref() {
                        return (0..3).map(|b| power.projected(b, [1.; 6])).sum();
                    }
                    f.band_db
                        .iter()
                        .flatten()
                        .map(|db| 10f32.powf(*db / 10.))
                        .sum::<f32>()
                })
                .collect()
        }
    } else {
        stems
            .frames
            .iter()
            .map(|f| {
                if let Some(power) = f.power.as_ref() {
                    return (0..3).map(|b| power.projected(b, [1.; 6])).sum();
                }
                f.band_db
                    .iter()
                    .flatten()
                    .map(|db| 10f32.powf(*db / 10.))
                    .sum::<f32>()
            })
            .collect()
    };
    let peak = powers.iter().copied().fold(0f32, f32::max);
    powers.retain(|v| v.is_finite() && *v > peak * 0.001);
    powers.sort_by(f32::total_cmp);
    powers.get(powers.len().saturating_sub(1) * 3 / 4).copied()
}

type References = Option<[(usize, Option<f32>); 2]>;
thread_local! { static REFERENCES: std::cell::Cell<References> = const { std::cell::Cell::new(None) }; }

/// Immutable pair-local evidence only; nested forecasts restore their caller.
pub(crate) struct Scope<'a>(
    References,
    std::marker::PhantomData<(&'a TrackAnalysis, std::rc::Rc<()>)>,
);
pub(crate) struct Evidence<'a>(References, std::marker::PhantomData<&'a TrackAnalysis>);
impl<'a> Evidence<'a> {
    pub(crate) fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        Self(
            Some([a, b].map(|t| (t as *const _ as usize, reference(t)))),
            std::marker::PhantomData,
        )
    }
    pub(crate) fn enter(&self) -> Scope<'a> {
        Scope(
            REFERENCES.with(|r| r.replace(self.0)),
            std::marker::PhantomData,
        )
    }
}
#[cfg(all(test, feature = "trace"))]
impl<'a> Scope<'a> {
    pub(crate) fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        Evidence::new(a, b).enter()
    }
}
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        REFERENCES.with(|r| r.set(self.0));
    }
}

struct SignalTable {
    exp20: f32,
    exp250: f32,
    exp20k: f32,
    gain_db_two: f32,
    pow_gain_two: f32,
    fp_20k_20: [f32; 3],
    fp_20k_exp20: [f32; 3],
    fp_20k_exp250: [f32; 3],
    fp_exp20k_exp20: [f32; 3],
    fp_exp20k_exp250: [f32; 3],
}

#[inline(always)]
fn filter_power_raw(lp: f32, hp: f32) -> [f32; 3] {
    [70f32, 600., 5000.].map(|hz| 1. / ((1. + (hz / lp).powi(4)) * (1. + (hp / hz).powi(4))))
}

#[inline(always)]
fn signal_table() -> &'static SignalTable {
    static TABLE: std::sync::OnceLock<SignalTable> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let exp20 = crate::cursor::exp_ln_20();
        let exp250 = crate::cursor::exp_ln_250();
        let exp20k = crate::cursor::exp_ln_20k();
        SignalTable {
            exp20,
            exp250,
            exp20k,
            gain_db_two: crate::part_routing::gain_db_two(),
            pow_gain_two: crate::part_routing::pow_gain_two(),
            fp_20k_20: filter_power_raw(20000., 20.),
            fp_20k_exp20: filter_power_raw(20000., exp20),
            fp_20k_exp250: filter_power_raw(20000., exp250),
            fp_exp20k_exp20: filter_power_raw(exp20k, exp20),
            fp_exp20k_exp250: filter_power_raw(exp20k, exp250),
        }
    })
}

#[inline(always)]
fn pow10_tenth(tbl: &SignalTable, g: f32) -> f32 {
    if g == 0. {
        1.
    } else if g == tbl.gain_db_two {
        tbl.pow_gain_two
    } else {
        10f32.powf(g / 10.)
    }
}

pub(super) struct DeckCursors<'a> {
    source: crate::cursor::PolylineCursor<'a>,
    gain: crate::cursor::PolylineCursor<'a>,
    eq: [crate::cursor::PolylineCursor<'a>; 3],
    lp: crate::cursor::PolylineCursor<'a>,
    hp: crate::cursor::PolylineCursor<'a>,
    has_lp: bool,
    has_hp: bool,
    stems: Option<[crate::cursor::PolylineCursor<'a>; 4]>,
    six_stems: Option<[crate::cursor::PolylineCursor<'a>; 6]>,
    power_loaded: bool,
    power: Option<std::sync::Arc<crate::level::evidence::TrackPower>>,
    frame_hint: usize,
}

pub(super) struct Sampler<'a> {
    plan: &'a MixPlan,
    projection: Option<std::sync::Arc<crate::level::routed::Projection>>,
    table: &'static SignalTable,
    xfader: crate::cursor::PolylineCursor<'a>,
    decks: [DeckCursors<'a>; 2],
}

impl<'a> Sampler<'a> {
    pub(super) fn new(p: &'a MixPlan) -> Self {
        let l = &p.lanes;
        let deck =
            |source,
             gain,
             eq: &'a mixless_protocol::EqLane,
             filter: &'a mixless_protocol::FilterLane,
             stems: Option<&'a [mixless_protocol::Polyline; 4]>,
             six_stems: Option<&'a [mixless_protocol::Polyline; 6]>| DeckCursors {
                source: crate::cursor::PolylineCursor::new(source),
                gain: crate::cursor::PolylineCursor::new(gain),
                eq: [
                    crate::cursor::PolylineCursor::new(&eq.low),
                    crate::cursor::PolylineCursor::new(&eq.mid),
                    crate::cursor::PolylineCursor::new(&eq.high),
                ],
                lp: crate::cursor::PolylineCursor::new(&filter.lp_hz),
                hp: crate::cursor::PolylineCursor::new(&filter.hp_hz),
                has_lp: !filter.lp_hz.nodes.is_empty(),
                has_hp: !filter.hp_hz.nodes.is_empty(),
                stems: stems
                    .map(|s| std::array::from_fn(|i| crate::cursor::PolylineCursor::new(&s[i]))),
                six_stems: six_stems
                    .map(|s| std::array::from_fn(|i| crate::cursor::PolylineCursor::new(&s[i]))),
                power_loaded: false,
                power: None,
                frame_hint: 0,
            };
        Self {
            plan: p,
            projection: crate::level::routed::projection(p),
            table: signal_table(),
            xfader: crate::cursor::PolylineCursor::new(&l.xfader),
            decks: [
                deck(
                    &p.outgoing_source,
                    &l.gain_a,
                    &l.eq_a,
                    &l.filter_a,
                    p.stem_mix.as_ref().map(|s| &s.outgoing),
                    p.six_stem_mix.as_deref().map(|s| &s.outgoing),
                ),
                deck(
                    &p.incoming_source,
                    &l.gain_b,
                    &l.eq_b,
                    &l.filter_b,
                    p.stem_mix.as_ref().map(|s| &s.incoming),
                    p.six_stem_mix.as_deref().map(|s| &s.incoming),
                ),
            ],
        }
    }

    #[inline]
    pub(super) fn sample_pair(
        &mut self,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        u: f32,
    ) -> Option<[Sample; 2]> {
        if self.plan.six_stem_mix.is_some() {
            let x = ((1. + self.xfader.sample(u)) * 0.5).clamp(0., 1.);
            let s0 = self.sample_six_side(a, 0, u, 1. - x);
            let s1 = self.sample_six_side(
                b,
                1,
                u,
                if u < self.plan.incoming_start_bar {
                    0.
                } else {
                    x
                },
            );
            return Some([s0, s1]);
        }
        let row = self.projection.as_deref().and_then(|g| g.get(u)).copied();
        let xf = row.map_or_else(|| self.xfader.sample(u), |r| r.route.crossfader);
        let x = ((xf + 1.) * 0.5).clamp(0., 1.);
        let s0 = self.sample_side(a, 0, u, 1. - x, row.as_ref())?;
        let s1 = self.sample_side(
            b,
            1,
            u,
            if u + 0.0001 >= self.plan.incoming_start_bar {
                x
            } else {
                0.
            },
            row.as_ref(),
        )?;
        Some([s0, s1])
    }

    #[inline]
    pub(super) fn sample_incoming(&mut self, b: &TrackAnalysis, u: f32) -> Option<Sample> {
        if self.plan.six_stem_mix.is_some() {
            let x = ((1. + self.xfader.sample(u)) * 0.5).clamp(0., 1.);
            let fader = if u < self.plan.incoming_start_bar {
                0.
            } else {
                x
            };
            return Some(self.sample_six_side(b, 1, u, fader));
        }
        let row = self.projection.as_deref().and_then(|g| g.get(u)).copied();
        let xf = row.map_or_else(|| self.xfader.sample(u), |r| r.route.crossfader);
        let x = ((xf + 1.) * 0.5).clamp(0., 1.);
        let fader = if u + 0.0001 >= self.plan.incoming_start_bar {
            x
        } else {
            0.
        };
        self.sample_side(b, 1, u, fader, row.as_ref())
    }

    #[inline]
    pub(super) fn source_a(&mut self, u: f32) -> f32 {
        crate::cursor::source_seconds_with_cursor(self.plan, false, u, &mut self.decks[0].source)
    }

    fn sample_six_side(&mut self, t: &TrackAnalysis, side: usize, u: f32, fader: f32) -> Sample {
        let mut result = Sample {
            raw: [0.; 4],
            heard: [0.; 4],
            voice: false,
        };
        let d = &mut self.decks[side];
        let sec = crate::cursor::source_seconds_with_cursor(self.plan, side == 1, u, &mut d.source);
        let Some(stems) = t.stems.as_ref() else {
            return result;
        };
        if !d.power_loaded {
            d.power =
                crate::level::evidence::track_power_arc(t).or_else(|| crate::memo::track_power(t));
            d.power_loaded = true;
        }
        let tp = d.power.as_deref();
        let Some(idx) =
            crate::level::evidence::resolve_frame_index(&stems.frames, sec, tp, &mut d.frame_hint)
        else {
            return result;
        };
        let frame = &stems.frames[idx];
        let Some(power) = tp
            .and_then(|v| v.six_power(idx))
            .or_else(|| frame.power.as_deref())
        else {
            return result;
        };
        result.voice = frame.vocal_activity >= 0.2;
        result.raw = tp.and_then(|v| v.six_dry_roles(idx)).unwrap_or_else(|| {
            let mut dry = [0.0f32; 4];
            for band in 0..3 {
                for lane in [0usize, 1, 3] {
                    dry[lane] += power.bands[band][lane];
                }
                dry[2] += power.backing_power(band, 1., 1.);
            }
            dry
        });
        if fader == 0. {
            return result;
        }
        let g_db = d.gain.sample(u);
        let deck = fader.sqrt()
            * if g_db == 0. {
                1.
            } else {
                10f32.powf(g_db / 20.)
            };
        if deck == 0. {
            return result;
        }
        let Some(six_cursors) = d.six_stems.as_mut() else {
            return result;
        };
        let gains: [f32; 6] = std::array::from_fn(|i| six_cursors[i].sample(u));
        let db = [d.eq[0].sample(u), d.eq[1].sample(u), d.eq[2].sample(u)];
        let lp = if d.has_lp { d.lp.sample_log(u) } else { 20000. };
        let hp = if d.has_hp { d.hp.sample_log(u) } else { 20. };
        let eq0 = if db[0] == 0. {
            1.
        } else {
            10f32.powf(db[0] / 20.)
        };
        let eq1 = if db[1] == db[0] {
            eq0
        } else if db[1] == 0. {
            1.
        } else {
            10f32.powf(db[1] / 20.)
        };
        let eq2 = if db[2] == db[1] {
            eq1
        } else if db[2] == db[0] {
            eq0
        } else if db[2] == 0. {
            1.
        } else {
            10f32.powf(db[2] / 20.)
        };
        let eq_lin = [eq0, eq1, eq2];
        let g_sq = [gains[0].powi(2), gains[1].powi(2), 0.0, gains[3].powi(2)];
        for band in 0..3 {
            let bg = deck * crate::level::filter_gain_band(lp, hp, band) * eq_lin[band];
            let g2 = bg * bg;
            for lane in [0usize, 1, 3] {
                result.heard[lane] += power.bands[band][lane] * g2 * g_sq[lane];
            }
            result.heard[2] += g2 * power.backing_power(band, gains[2], gains[4]);
        }
        result
    }

    fn sample_side(
        &mut self,
        t: &TrackAnalysis,
        side: usize,
        u: f32,
        fader: f32,
        row: Option<&crate::level::routed::Knot>,
    ) -> Option<Sample> {
        let d = &mut self.decks[side];
        let source =
            crate::cursor::source_seconds_with_cursor(self.plan, side == 1, u, &mut d.source);
        t.stems.as_ref()?;
        if source >= t.duration_sec {
            return Some(Sample {
                raw: [0.; 4],
                heard: [0.; 4],
                voice: false,
            });
        }
        if !d.power_loaded {
            d.power = crate::level::evidence::track_power_arc(t);
            d.power_loaded = true;
        }
        let (frame, power) = crate::level::evidence::frame_with_power_hint(
            t,
            source,
            d.power.as_deref(),
            &mut d.frame_hint,
        )?;
        let mut result = Sample {
            raw: [0.; 4],
            heard: [0.; 4],
            voice: frame.vocal_activity >= 0.2,
        };
        if fader == 0. {
            for stem in 0..3 {
                for band in 0..3 {
                    let part = if stem == 2 && band == 0 { 3 } else { stem };
                    result.raw[part] += power[stem][band];
                }
            }
            return Some(result);
        }
        let (eq, gain, lp, hp, stem_gain) = if let Some(row) = row {
            (
                row.eq[side],
                row.gain(side),
                20000.,
                row.cutoff(side),
                row.route.stems[side].map(|v| v.clamp(0., 1.)),
            )
        } else {
            let eq = [d.eq[0].sample(u), d.eq[1].sample(u), d.eq[2].sample(u)];
            let gain = d.gain.sample(u);
            let lp = d.lp.sample_log(u).max(1.);
            let hp = d.hp.sample_log(u).max(1.);
            let stem_gain = match &mut d.stems {
                Some(stems) => [
                    stems[0].sample(u).clamp(0., 1.),
                    stems[1].sample(u).clamp(0., 1.),
                    stems[2].sample(u).clamp(0., 1.),
                    stems[3].sample(u).clamp(0., 1.),
                ],
                None => [1.; 4],
            };
            (eq, gain, lp, hp, stem_gain)
        };
        let tbl = self.table;
        let filter_power = if lp == 20000. {
            if hp == tbl.exp20 {
                tbl.fp_20k_exp20
            } else if hp == 20. {
                tbl.fp_20k_20
            } else if hp == tbl.exp250 {
                tbl.fp_20k_exp250
            } else {
                filter_power_raw(lp, hp)
            }
        } else if lp == tbl.exp20k {
            if hp == tbl.exp20 {
                tbl.fp_exp20k_exp20
            } else if hp == tbl.exp250 {
                tbl.fp_exp20k_exp250
            } else {
                filter_power_raw(lp, hp)
            }
        } else {
            filter_power_raw(lp, hp)
        };
        let gp0 = pow10_tenth(tbl, gain + eq[0]);
        let gp1 = if eq[1] == eq[0] {
            gp0
        } else {
            pow10_tenth(tbl, gain + eq[1])
        };
        let gp2 = if eq[2] == eq[1] {
            gp1
        } else if eq[2] == eq[0] {
            gp0
        } else {
            pow10_tenth(tbl, gain + eq[2])
        };
        let gain_power = [gp0, gp1, gp2];
        let stem_p2 = [
            stem_gain[0] * stem_gain[0],
            stem_gain[1] * stem_gain[1],
            stem_gain[2] * stem_gain[2],
            stem_gain[3] * stem_gain[3],
        ];
        for stem in 0..3 {
            for band in 0..3 {
                let part = if stem == 2 && band == 0 { 3 } else { stem };
                let raw = power[stem][band];
                result.raw[part] += raw;
                result.heard[part] +=
                    raw * fader * gain_power[band] * stem_p2[part] * filter_power[band];
            }
        }
        Some(result)
    }
}

#[cfg(test)]
pub(super) fn sample(p: &MixPlan, t: &TrackAnalysis, side: usize, u: f32) -> Option<Sample> {
    let source = p.source_seconds_at(side == 1, u);
    t.stems.as_ref()?;
    if source >= t.duration_sec {
        return Some(Sample {
            raw: [0.; 4],
            heard: [0.; 4],
            voice: false,
        });
    }
    let (frame, power) = crate::level::evidence::frame(t, source)?;
    let x = ((p.lanes.xfader.sample(u) + 1.) * 0.5).clamp(0., 1.);
    let (fader, gain, eq, filter, stems) = if side == 0 {
        (
            1. - x,
            &p.lanes.gain_a,
            &p.lanes.eq_a,
            &p.lanes.filter_a,
            p.stem_mix.as_ref().map(|s| &s.outgoing),
        )
    } else {
        (
            if u + 0.0001 >= p.incoming_start_bar {
                x
            } else {
                0.
            },
            &p.lanes.gain_b,
            &p.lanes.eq_b,
            &p.lanes.filter_b,
            p.stem_mix.as_ref().map(|s| &s.incoming),
        )
    };
    let mut result = Sample {
        raw: [0.; 4],
        heard: [0.; 4],
        voice: frame.vocal_activity >= 0.2,
    };
    let eq = [eq.low.sample(u), eq.mid.sample(u), eq.high.sample(u)];
    let gain = gain.sample(u);
    let lp = filter.lp_hz.sample_log(u).max(1.);
    let hp = filter.hp_hz.sample_log(u).max(1.);
    let filter_power =
        [70f32, 600., 5000.].map(|hz| 1. / ((1. + (hz / lp).powi(4)) * (1. + (hp / hz).powi(4))));
    let gain_power = eq.map(|eq| 10f32.powf((gain + eq) / 10.));
    let stem_gain: [f32; 4] =
        std::array::from_fn(|part| stems.map_or(1., |s| s[part].sample(u).clamp(0., 1.)));
    for stem in 0..3 {
        for band in 0..3 {
            let part = if stem == 2 && band == 0 { 3 } else { stem };
            let raw = power[stem][band];
            result.raw[part] += raw;
            result.heard[part] +=
                raw * fader * gain_power[band] * stem_gain[part].powi(2) * filter_power[band];
        }
    }
    Some(result)
}

pub(super) fn bar_at(p: &MixPlan, sec: f32) -> f32 {
    let source = &p.incoming_source;
    let i = source
        .nodes
        .partition_point(|v| v.1 < sec)
        .min(source.nodes.len().saturating_sub(1));
    if i == 0 {
        return source.nodes.first().map_or(0., |v| v.0);
    }
    let (a, b) = (source.nodes[i - 1], source.nodes[i]);
    a.0 + (b.0 - a.0) * ((sec - a.1) / (b.1 - a.1).max(1e-6)).clamp(0., 1.)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{MixPlanSummary, Polyline, SectionLabel, StemMix, StrategyId};

    #[test]
    fn sampler_matches_stateless_sample_forward_and_reverse_bit_for_bit() {
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            120.,
            "8A",
            SectionLabel::Outro,
            32,
            0.8,
            0.2,
        ));
        let b = a.clone();
        a.track_id = mixless_protocol::TrackId(1);
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::StemSwap,
                score: 0.9,
                used_fallback: false,
                length_bars: 8,
            }),
            outgoing_source: Polyline {
                nodes: vec![(0., 8.), (8., 24.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 0.), (8., 16.)],
            },
            ..Default::default()
        };
        p.lanes.xfader = Polyline {
            nodes: vec![(0., -1.), (4., 0.), (8., 1.)],
        };
        p.lanes.gain_a = Polyline {
            nodes: vec![(0., 0.), (4., -1.5), (8., -3.)],
        };
        p.lanes.gain_b = Polyline {
            nodes: vec![(0., -2.), (4., -1.), (8., 0.)],
        };
        p.lanes.eq_b.mid = Polyline {
            nodes: vec![(0., -6.), (4., -3.), (8., 0.)],
        };
        p.lanes.filter_b.lp_hz = Polyline {
            nodes: vec![(0., 20000.), (8., 20000.)],
        };
        p.lanes.filter_b.hp_hz = Polyline {
            nodes: vec![(0., 20.), (4., 20.), (8., 20.)],
        };
        p.stem_mix = Some(StemMix {
            outgoing: std::array::from_fn(|_| Polyline {
                nodes: vec![(0., 1.), (8., 0.)],
            }),
            incoming: std::array::from_fn(|_| Polyline {
                nodes: vec![(0., 0.), (8., 1.)],
            }),
        });
        let mut sampler = Sampler::new(&p);
        // Forward pair sweep
        for i in 0..=64 {
            let u = i as f32 / 8.;
            let [s0, s1] = sampler.sample_pair(&a, &b, u).unwrap();
            let e0 = sample(&p, &a, 0, u).unwrap();
            let e1 = sample(&p, &b, 1, u).unwrap();
            for s in 0..4 {
                assert_eq!(s0.raw[s].to_bits(), e0.raw[s].to_bits());
                assert_eq!(s0.heard[s].to_bits(), e0.heard[s].to_bits());
                assert_eq!(s1.raw[s].to_bits(), e1.raw[s].to_bits());
                assert_eq!(s1.heard[s].to_bits(), e1.heard[s].to_bits());
            }
            assert_eq!(s0.voice, e0.voice);
            assert_eq!(s1.voice, e1.voice);
        }
        // Reverse incoming sweep (as in `established_entry`)
        for i in (0..64).rev() {
            let u = (i as f32 + 0.5) / 8.;
            let got = sampler.sample_incoming(&b, u).unwrap();
            let exp = sample(&p, &b, 1, u).unwrap();
            for s in 0..4 {
                assert_eq!(got.raw[s].to_bits(), exp.raw[s].to_bits());
                assert_eq!(got.heard[s].to_bits(), exp.heard[s].to_bits());
            }
            assert_eq!(got.voice, exp.voice);
        }
    }

    #[test]
    fn six_stem_sampler_matches_stateless_measure_forward_and_reverse_bit_for_bit() {
        use mixless_protocol::{SixStemMix, StemAnalysis, StemPower};
        let mut a = crate::stem_regressions::with_stems(crate::tests::track(
            1,
            124.,
            "8A",
            SectionLabel::Outro,
            32,
            0.8,
            0.2,
        ));
        let stems = a.stems.as_mut().unwrap();
        stems.version = StemAnalysis::SIX_VERSION;
        for (idx, f) in stems.frames.iter_mut().enumerate() {
            let mut sp = StemPower {
                rms: [0.18, 0.25, 0.14, 0.22, 0.12, 0.05],
                bands: [[0.; 21]; 3],
            };
            for band in 0..3 {
                for lane in 0..6 {
                    sp.bands[band][lane] = 0.01 * ((idx + band * 3 + lane * 5) % 19 + 1) as f32;
                }
                sp.bands[band][16] = -0.004 * ((idx + band) % 7) as f32;
            }
            f.power = Some(Box::new(sp));
        }
        let mut b = a.clone();
        b.track_id = mixless_protocol::TrackId(2);
        let mut p = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (a.track_id, b.track_id),
                strategy: StrategyId::StemSwap,
                score: 0.9,
                used_fallback: false,
                length_bars: 8,
            }),
            incoming_start_bar: 1.0,
            outgoing_source: Polyline {
                nodes: vec![(0., 8.), (8., 24.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 0.), (8., 16.)],
            },
            six_stem_mix: Some(Box::new(SixStemMix {
                outgoing: std::array::from_fn(|i| Polyline {
                    nodes: vec![(0., 1.), (2. + i as f32 * 0.5, 0.4), (8., 0.)],
                }),
                incoming: std::array::from_fn(|i| Polyline {
                    nodes: vec![(0., 0.), (1. + i as f32 * 0.5, 0.5), (8., 1.)],
                }),
            })),
            ..Default::default()
        };
        p.lanes.xfader = Polyline {
            nodes: vec![(0., -1.), (4., 0.), (8., 1.)],
        };
        p.lanes.gain_a = Polyline {
            nodes: vec![(0., 0.), (4., -1.5), (8., -3.)],
        };
        p.lanes.gain_b = Polyline {
            nodes: vec![(0., -2.), (4., 0.), (8., 0.)],
        };
        p.lanes.eq_a.low = Polyline {
            nodes: vec![(0., 0.), (4., -9.), (8., -18.)],
        };
        p.lanes.eq_b.mid = Polyline {
            nodes: vec![(0., -6.), (4., -3.), (8., 0.)],
        };
        p.lanes.filter_b.hp_hz = Polyline {
            nodes: vec![(0., 250.), (4., 20.), (8., 20.)],
        };

        let _ev = crate::level::evidence::Evidence::new(&a, &b).enter();
        let mut sampler = Sampler::new(&p);
        for i in 0..=64 {
            let u = i as f32 / 8.;
            let [s0, s1] = sampler.sample_pair(&a, &b, u).unwrap();
            let e0 = crate::six::signal::measure(&p, &a, 0, u);
            let e1 = crate::six::signal::measure(&p, &b, 1, u);
            for s in 0..4 {
                assert_eq!(
                    s0.raw[s].to_bits(),
                    e0.dry[s].to_bits(),
                    "u={u} d=0 raw[{s}]"
                );
                assert_eq!(
                    s0.heard[s].to_bits(),
                    e0.heard[s].to_bits(),
                    "u={u} d=0 heard[{s}]"
                );
                assert_eq!(
                    s1.raw[s].to_bits(),
                    e1.dry[s].to_bits(),
                    "u={u} d=1 raw[{s}]"
                );
                assert_eq!(
                    s1.heard[s].to_bits(),
                    e1.heard[s].to_bits(),
                    "u={u} d=1 heard[{s}]"
                );
            }
            assert_eq!(s0.voice, e0.voice);
            assert_eq!(s1.voice, e1.voice);
        }
        for i in (0..64).rev() {
            let u = (i as f32 + 0.5) / 8.;
            let got = sampler.sample_incoming(&b, u).unwrap();
            let exp = crate::six::signal::measure(&p, &b, 1, u);
            for s in 0..4 {
                assert_eq!(got.raw[s].to_bits(), exp.dry[s].to_bits());
                assert_eq!(got.heard[s].to_bits(), exp.heard[s].to_bits());
            }
            assert_eq!(got.voice, exp.voice);
        }
    }
}
