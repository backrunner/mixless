//! Prepare immutable whole-track evidence once for a group of worker jobs.
use crate::PlanContext;
use mixless_protocol::{InstrumentEvidence, PeakEvidence, TrackAnalysis};
use std::sync::Arc;
pub(crate) mod cache;

#[derive(Clone, Default)]
pub(crate) struct Sources {
    patterns: Arc<cache::Shared<Option<mixless_protocol::VocalPattern>>>,
    continuations: Arc<cache::Shared<crate::vocals::Continuation>>,
}
impl Sources {
    fn new(a: &TrackAnalysis, b: &TrackAnalysis) -> Self {
        crate::memo::sources(a, b).unwrap_or_else(|| Self {
            patterns: crate::vocals::pattern::shared(a, b).unwrap_or_default(),
            continuations: crate::vocals::shared(a, b).unwrap_or_default(),
        })
    }
}

pub(crate) struct Prepared<'a> {
    tracks: [&'a TrackAnalysis; 2],
    sources: Sources,
    power: crate::level::evidence::Evidence<'a>,
    audible: crate::experience::Evidence<'a>,
    peaks: PeakEvidence<'a>,
    instruments: Option<InstrumentEvidence<'a>>,
}
impl<'a> Prepared<'a> {
    pub(crate) fn new(ctx: &PlanContext<'a>, stems: bool) -> Self {
        let (a, b) = (ctx.outgoing, ctx.incoming);
        let peaks = match (crate::memo::track_peaks(a), crate::memo::track_peaks(b)) {
            (Some(pa), Some(pb)) => PeakEvidence::from_tracks((a, pa), (b, pb)),
            _ => PeakEvidence::new(a, b),
        };
        let instruments = stems.then(|| {
            match (
                crate::memo::track_instruments(a),
                crate::memo::track_instruments(b),
            ) {
                (Some(ia), Some(ib)) => InstrumentEvidence::from_tracks((a, ia), (b, ib)),
                _ => InstrumentEvidence::new(a, b),
            }
        });
        Self {
            tracks: [a, b],
            sources: Sources::new(a, b),
            power: crate::level::evidence::Evidence::new(a, b),
            audible: crate::experience::Evidence::new(a, b),
            peaks,
            instruments,
        }
    }
    pub(crate) fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        let _power = self.power.enter();
        let _audible = self.audible.enter();
        let _peaks = self.peaks.enter();
        let _instruments = self.instruments.as_ref().map(InstrumentEvidence::enter);
        let [a, b] = self.tracks;
        let _patterns =
            crate::vocals::pattern::Scope::with_cache(a, b, Arc::clone(&self.sources.patterns));
        let _continuation =
            crate::vocals::Scope::with_cache(a, b, Arc::clone(&self.sources.continuations));
        f()
    }
}
