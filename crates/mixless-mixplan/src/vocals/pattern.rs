//! Memoize local evidence only while the planner holds immutable input borrows.
//! Request ownership prevents pointer reuse and edited analyses inheriting
//! another source's vocal classification.
use crate::evidence::cache::{Local, Shared};
use mixless_protocol::{TrackAnalysis, VocalPattern};
use std::{cell::RefCell, marker::PhantomData, rc::Rc, sync::Arc};
type Cache = Local<Option<VocalPattern>>;

pub(crate) fn shared(
    a: &TrackAnalysis,
    b: &TrackAnalysis,
) -> Option<Arc<Shared<Option<VocalPattern>>>> {
    CACHE.with(|c| c.borrow().as_ref().and_then(|c| c.shared(a, b)))
}
thread_local! { static CACHE: RefCell<Option<Cache>> = const { RefCell::new(None) }; }

pub(crate) struct Scope<'a> {
    previous: Option<Cache>,
    reused: bool,
    // Restoring thread-local state must happen on the thread that entered it.
    borrowed: PhantomData<(&'a TrackAnalysis, Rc<()>)>,
}
impl<'a> Scope<'a> {
    #[cfg(test)]
    pub(crate) fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        Self::with_cache(a, b, Arc::default())
    }
    pub(crate) fn with_cache(
        a: &'a TrackAnalysis,
        b: &'a TrackAnalysis,
        shared: Arc<Shared<Option<VocalPattern>>>,
    ) -> Self {
        let already = CACHE.with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|cur| cur.matches(a, b, &shared))
        });
        if already {
            return Self {
                previous: None,
                reused: true,
                borrowed: PhantomData,
            };
        }
        Self {
            previous: CACHE.with(|c| c.replace(Some(Cache::new(a, b, shared)))),
            reused: false,
            borrowed: PhantomData,
        }
    }
}
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        if !self.reused {
            CACHE.with(|c| c.replace(self.previous.take()));
        }
    }
}

pub(crate) fn at(t: &TrackAnalysis, sec: f32) -> Option<VocalPattern> {
    let stems = t.stems.as_ref()?;
    let i = crate::level::evidence::frame_index(t, sec)
        .unwrap_or_else(|| stems.frames.partition_point(|f| f.end_sec <= sec));
    let frame = stems.frames.get(i).filter(|f| f.start_sec <= sec)?;
    if let Some(hit) = crate::level::evidence::with_vocal_index(t, |idx| {
        Some(idx.pattern_at(t, i, (frame.start_sec + frame.end_sec) * 0.5))
    }) {
        return hit;
    }
    let key = (t as *const _ as usize, i);
    if let Some(value) = CACHE.with(|c| c.borrow_mut().as_mut().and_then(|c| c.get(key))) {
        return value;
    }
    let value = mixless_protocol::vocal_pattern(t, (frame.start_sec + frame.end_sec) * 0.5);
    CACHE.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            c.insert(key, value);
        }
    });
    value
}

/// A pattern grants rhythmic fades, not permission to seek into a held slice.
pub(crate) fn boundary(t: &TrackAnalysis, sec: f32) -> bool {
    let Some(pattern) = at(t, sec) else {
        return false;
    };
    let stems = t.stems.as_ref().unwrap();
    if stems.note_crossing(sec, mixless_protocol::StemKind::Vocals) {
        return false;
    }
    let Some(frame) = stems.frame_at(sec) else {
        return false;
    };
    let first = stems
        .frames
        .partition_point(|f| f.end_sec <= sec - pattern.period_sec);
    let peak = stems.frames[first..]
        .iter()
        .take_while(|f| f.start_sec < sec + pattern.period_sec)
        .map(|f| f.rms[0])
        .fold(0., f32::max);
    frame.rms[0] <= peak * 0.5
        || stems.notes.iter().any(|n| {
            n.stem == mixless_protocol::StemKind::Vocals
                && n.confidence >= 0.45
                && (n.start_sec - sec).abs() < 0.04
        })
}

pub(crate) fn window(t: &TrackAnalysis, start: f32, end: f32) -> bool {
    if !start.is_finite() || !end.is_finite() || end < start + 0.05 {
        return false;
    }
    let steps = ((end - start) / 0.25).ceil() as usize;
    (0..=steps).all(|i| at(t, start + (end - start) * i as f32 / steps as f32).is_some())
}
