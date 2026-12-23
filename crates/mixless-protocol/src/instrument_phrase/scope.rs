use super::{InstrumentBoundary, TrackAnalysis};
use std::{cell::RefCell, marker::PhantomData, rc::Rc, sync::Arc};

/// Immutable per-track instrument boundaries safe to share across workers
/// within a single immutable planning session.
#[derive(Clone)]
pub struct TrackInstruments(Arc<Vec<InstrumentBoundary>>);

impl TrackInstruments {
    pub fn new(t: &TrackAnalysis) -> Self {
        Self(Arc::new(super::instrument_boundaries(t)))
    }

    /// Build boundaries when `t.stems` has already passed `StemAnalysis::valid(t.duration_sec)`.
    pub fn new_validated(t: &TrackAnalysis) -> Self {
        Self(Arc::new(
            super::scope::cached(t).unwrap_or_else(|| super::detect_validated(t)),
        ))
    }

    pub fn empty() -> Self {
        Self(Arc::new(Vec::new()))
    }
}

type Cache = [(usize, TrackInstruments); 2];
thread_local! { static CACHE: RefCell<Option<Cache>> = const { RefCell::new(None) }; }

/// Optional call-scoped memoization for analysis consumers, tied to immutable inputs.
/// Nested scopes restore their parent; the scope cannot move across threads.
pub struct InstrumentScope<'a> {
    previous: Option<Cache>,
    borrowed: PhantomData<(&'a TrackAnalysis, Rc<()>)>,
}
/// Share the measured boundaries, never a thread-local guard, across workers.
pub struct InstrumentEvidence<'a> {
    values: Cache,
    borrowed: PhantomData<&'a TrackAnalysis>,
}
impl<'a> InstrumentEvidence<'a> {
    pub fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        Self {
            values: [a, b].map(|t| {
                let key = t as *const _ as usize;
                let existing = CACHE.with(|c| {
                    c.borrow()
                        .as_ref()
                        .and_then(|c| c.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()))
                });
                (key, existing.unwrap_or_else(|| TrackInstruments::new(t)))
            }),
            borrowed: PhantomData,
        }
    }
    pub fn from_tracks(
        a: (&'a TrackAnalysis, TrackInstruments),
        b: (&'a TrackAnalysis, TrackInstruments),
    ) -> Self {
        Self {
            values: [
                (a.0 as *const _ as usize, a.1),
                (b.0 as *const _ as usize, b.1),
            ],
            borrowed: PhantomData,
        }
    }
    pub fn enter(&self) -> InstrumentScope<'a> {
        InstrumentScope {
            previous: CACHE.with(|c| c.replace(Some(self.values.clone()))),
            borrowed: PhantomData,
        }
    }
}
impl<'a> InstrumentScope<'a> {
    pub fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        InstrumentEvidence::new(a, b).enter()
    }
}
impl Drop for InstrumentScope<'_> {
    fn drop(&mut self) {
        CACHE.with(|c| c.replace(self.previous.take()));
    }
}
pub(super) fn cached(t: &TrackAnalysis) -> Option<Vec<InstrumentBoundary>> {
    CACHE.with(|c| {
        c.borrow().as_ref().and_then(|v| {
            v.iter()
                .find(|(key, _)| *key == t as *const _ as usize)
                .map(|(_, v)| v.0.as_ref().clone())
        })
    })
}

/// Borrow cached instrument boundaries without cloning `Vec<InstrumentBoundary>`.
pub fn with_instrument_boundaries<R>(
    t: &TrackAnalysis,
    f: impl FnOnce(&[InstrumentBoundary]) -> R,
) -> R {
    let hit = CACHE.with(|c| {
        c.borrow().as_ref().and_then(|v| {
            v.iter()
                .find(|(key, _)| *key == t as *const _ as usize)
                .map(|(_, v)| Arc::clone(&v.0))
        })
    });
    match hit {
        Some(arc) => f(&arc),
        None => {
            let computed = super::detect(t);
            f(&computed)
        }
    }
}
