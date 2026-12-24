//! Handovers staged over phrases, and where a handover lands.
//!
//! The independent seeds trade both kits in one bar, so two locked records can
//! share only a few bars however long their window is. Here B's percussion rides
//! above A's bass for a phrase, the bass changes hands on a shared phrase line,
//! and A's kit leaves with it or over the next phrase. Tonal and vocal fades are
//! kept from a schedule that already passed its gates. The new kit fades are
//! scored and checked by the same level, foreground, voice and peak gates.
use super::{Fade, Shape};
use crate::{grid::Grid, PlanContext};
use mixless_protocol::{MixPlan, Polyline, TrackAnalysis};

/// Phrases are usually eight bars with a four-bar half, so a handover on
/// either still reads as the start of something.
const LATTICE: f32 = 4.;
/// About what four more shared bars earn. A longer layer may not buy its way
/// into swapping the bass in the middle of a phrase.
const OFF_PHRASE: f32 = 0.04;
const OFF_BAR: f32 = 0.02;
/// Two records whose phrases never meet stay out of step for the whole overlap.
const APART: f32 = 0.06;
/// Distinct tonal schedules worth restaging. Kit timing multiplies each one.
const TEMPLATES: usize = 6;

/// Beat positions of the phrase marks around one deck's window.
struct Marks<'a> {
    grid: Grid<'a>,
    source: &'a Polyline,
    beats: Vec<f32>,
}

impl<'a> Marks<'a> {
    fn new(track: &'a TrackAnalysis, source: &'a Polyline) -> Self {
        let grid = Grid(track);
        let beats = track
            .phrase_boundaries
            .iter()
            .filter(|p| p.confidence >= 0.5)
            .map(|p| grid.beat(p.time_sec))
            .collect();
        Self {
            grid,
            source,
            beats,
        }
    }

    /// Plan bars past the nearest mark, and the lattice in plan bars. Half and
    /// double time decks count their own bars. No mark is no evidence, which
    /// must not look like a measured misplacement.
    fn position(&self, u: f32) -> Option<(f32, f32)> {
        let at = |u: f32| self.grid.beat(self.source.sample(u));
        let beat = at(u);
        let past = self
            .beats
            .iter()
            .map(|m| beat - m)
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))?;
        let bar = (at(u + 0.5) - at(u - 0.5)).max(0.1);
        Some((past / bar, LATTICE * self.grid.meter() / bar))
    }
}

fn cycle(value: f32, length: f32) -> f32 {
    let x = value.rem_euclid(length);
    x.min(length - x)
}

pub(super) struct Phrases<'a> {
    decks: [Marks<'a>; 2],
    manual: bool,
}

impl<'a> Phrases<'a> {
    pub(super) fn new(p: &'a MixPlan, ctx: &PlanContext<'a>, manual: bool) -> Self {
        Self {
            decks: [
                Marks::new(ctx.outgoing, &p.outgoing_source),
                Marks::new(ctx.incoming, &p.incoming_source),
            ],
            manual,
        }
    }

    /// Bars from the nearest phrase line, and between the two records' lines.
    fn measure(&self, u: f32) -> [f32; 2] {
        match [self.decks[0].position(u), self.decks[1].position(u)] {
            [Some((a, la)), Some((b, lb))] => {
                [cycle(a, la).min(cycle(b, lb)), cycle(a - b, la.min(lb))]
            }
            [Some((x, l)), None] | [None, Some((x, l))] => [cycle(x, l), 0.],
            [None, None] => [0.; 2],
        }
    }

    fn off_phrase(&self, u: f32) -> f32 {
        let [line, apart] = self.measure(u);
        OFF_PHRASE * line.min(1.) + APART * apart.min(1.)
    }

    /// Cost of the bar in which the bass changes hands.
    pub(super) fn cost(&self, shape: &Shape) -> f32 {
        let at = (shape[0][3].end + shape[1][3].start) * 0.5;
        if self.manual || !at.is_finite() {
            return 0.;
        }
        self.off_phrase(at) + OFF_BAR * ((at - at.round()).abs() * 4.).min(1.)
    }

    /// Shared bar lines ordered by phrase agreement, then by distance.
    fn lines(&self, near: f32, from: f32, to: f32) -> Vec<f32> {
        let mut lines: Vec<_> = (from.ceil().max(1.) as usize..=to.floor().max(0.) as usize)
            .map(|bar| bar as f32)
            .map(|u| (self.off_phrase(u), (u - near).abs(), u))
            .collect();
        lines.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        lines.truncate(2);
        lines.into_iter().map(|l| l.2).collect()
    }
}

/// Restage the kit and bass of the best distinct tonal schedules.
pub(super) fn shapes(
    ranked: &[(f32, Shape)],
    phrases: &Phrases<'_>,
    launch: f32,
    arrival: f32,
    protected: f32,
    harmonic: bool,
    n: f32,
) -> Vec<Shape> {
    if phrases.manual {
        return Vec::new();
    }
    let mut order: Vec<_> = (0..ranked.len()).collect();
    order.sort_by(|&a, &b| ranked[a].0.total_cmp(&ranked[b].0).then(a.cmp(&b)));
    let mut seen = super::search::FxHashSet::default();
    let mut result = Vec::new();
    for shape in order
        .into_iter()
        .map(|i| ranked[i].1)
        .filter(|s| seen.insert(super::search::shape_shared_key(s)))
        .take(TEMPLATES)
    {
        let old = (shape[0][3].end + shape[1][3].start) * 0.5;
        // Across keys the bass is one more tonal part. It may only move to
        // the bar line beside the exchange that was already accepted.
        let reach = if harmonic { n } else { 0.5 };
        let from = (launch + 1.).max(protected).max(old - reach);
        let to = (n - 0.25).min(arrival).min(old + reach);
        for swap in phrases.lines(old, from, to) {
            for lead in [4., 8., 16.] {
                let enter = (swap - lead).max(launch);
                // B's whole kit takes over first and carries A's bass, melody
                // and voice for the phrase. No tonal part of B is needed, so
                // this holds across keys too.
                let mut kit = shape;
                kit[0][3] = Fade {
                    start: swap - 0.0625,
                    end: swap,
                };
                kit[1][3] = kit[0][3];
                let trade = enter.max(launch + 0.0625).max(1.);
                kit[0][1] = Fade {
                    start: trade - 0.0625,
                    end: trade,
                };
                kit[1][1] = kit[0][1];
                result.push(kit);
                for tail in [0., 2., 4.] {
                    let mut staged = shape;
                    staged[0][3] = Fade {
                        start: swap - 0.0625,
                        end: swap,
                    };
                    staged[1][3] = staged[0][3];
                    staged[1][1] = Fade {
                        start: enter,
                        end: (enter + 1.).min(swap),
                    };
                    staged[0][1] = if tail == 0. {
                        staged[0][3]
                    } else {
                        Fade {
                            start: swap,
                            end: (swap + tail).min(n),
                        }
                    };
                    result.push(staged);
                }
                if enter == launch {
                    break;
                }
            }
            // The mirror image: A's kit drives B's bass and melody for a phrase.
            for late in [4., 8.] {
                let trade = swap + late;
                if trade > (n - 0.25).min(arrival) {
                    break;
                }
                let mut kit = shape;
                kit[0][3] = Fade {
                    start: swap - 0.0625,
                    end: swap,
                };
                kit[1][3] = kit[0][3];
                kit[0][1] = Fade {
                    start: trade - 0.0625,
                    end: trade,
                };
                kit[1][1] = kit[0][1];
                result.push(kit);
            }
        }
    }
    result
}
