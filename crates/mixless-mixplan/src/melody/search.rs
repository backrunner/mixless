//! Reuse phrase-window searches while fitting one immutable pair of clocks.
use crate::{composition::FxHashMap, PlanContext};
use mixless_protocol::{MixPlan, Polyline, TrackAnalysis};
use std::rc::Rc;

type Windows = Rc<[(f32, f32)]>;
pub(crate) struct Search<'a> {
    tracks: [&'a TrackAnalysis; 2],
    sources: [&'a Polyline; 2],
    n: f32,
    proposals: [super::Proposals; 2],
    values: FxHashMap<(bool, bool, u32, u32), Windows>,
}
impl<'a> Search<'a> {
    pub(crate) fn new(ctx: &'a PlanContext<'_>, p: &'a MixPlan, n: f32) -> Self {
        Self {
            tracks: [ctx.outgoing, ctx.incoming],
            sources: [&p.outgoing_source, &p.incoming_source],
            n,
            proposals: Default::default(),
            values: FxHashMap::default(),
        }
    }

    pub(crate) fn windows(&mut self, outgoing: bool, desired: (f32, f32)) -> Windows {
        self.get(outgoing, desired, false)
    }

    pub(crate) fn note_windows(&mut self, outgoing: bool, desired: (f32, f32)) -> Windows {
        self.get(outgoing, desired, true)
    }

    fn get(&mut self, outgoing: bool, desired: (f32, f32), notes: bool) -> Windows {
        let key = if notes {
            let anchor = if outgoing { desired.1 } else { desired.0 };
            (outgoing, true, anchor.to_bits(), 0u32)
        } else {
            (outgoing, false, desired.0.to_bits(), desired.1.to_bits())
        };
        if let Some(value) = self.values.get(&key) {
            return Rc::clone(value);
        }
        let d = usize::from(!outgoing);
        let compute = if notes {
            super::note_windows
        } else {
            super::structural
        };
        let value: Windows = compute(
            self.tracks[d],
            self.sources[d],
            self.n,
            desired,
            outgoing,
            &self.proposals[d],
        )
        .into();
        if self.values.len() >= 1024 {
            self.values.clear();
        }
        self.values.insert(key, Rc::clone(&value));
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{Section, SectionLabel as S};
    #[test]
    fn shared_source_keeps_order_for_each_gate_and_deck() {
        let mut a = crate::tests::track(1, 120., "8A", S::Intro, 32, 0.8, 0.2);
        a.sections = (0..4)
            .map(|i| Section {
                start_sec: 16. * i as f32,
                end_sec: 16. * (i + 1) as f32,
                label: if i % 2 == 0 { S::Intro } else { S::Drop },
            })
            .collect();
        let b = a.clone();
        let c = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_in: &[],
            cues_out: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        let p = MixPlan {
            outgoing_source: Polyline {
                nodes: vec![(0., 0.), (16., 32.)],
            },
            incoming_source: Polyline {
                nodes: vec![(0., 8.), (5., 19.), (16., 40.)],
            },
            ..Default::default()
        };
        let mut reused = Search::new(&c, &p, 16.);
        for outgoing in [true, false] {
            for desired in [(4., 8.), (8., 10.), (6., 8.), (1., 3.), (8., 10.)] {
                let mut fresh = Search::new(&c, &p, 16.);
                let expected = fresh.windows(outgoing, desired);
                assert!(!expected.is_empty());
                assert_eq!(reused.windows(outgoing, desired), expected);
                assert_eq!(
                    reused.note_windows(outgoing, desired),
                    fresh.note_windows(outgoing, desired)
                );
            }
        }
    }
}
