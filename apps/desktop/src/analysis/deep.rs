mod progress;

use super::*;
use std::collections::HashSet;
use std::sync::mpsc::{Receiver, RecvTimeoutError};

/// FIFO order lives in `queue`; `pending` additionally covers the job the
/// worker is running. `sender` only wakes the worker.
#[derive(Default)]
pub(super) struct Jobs {
    six: Mutex<()>,
    pub pending: Mutex<HashSet<TrackId>>,
    completed: Mutex<HashMap<TrackId, u64>>,
    queue: Mutex<VecDeque<TrackId>>,
    sender: OnceLock<Sender<()>>,
}

struct Claim<'a> {
    id: TrackId,
    generation: u64,
    _permit: Option<std::sync::MutexGuard<'a, ()>>,
}

impl Jobs {
    pub(super) fn clear_queued(&self) -> HashSet<TrackId> {
        let mut queue = self.queue.lock().expect("deep queue");
        let mut pending = self.pending.lock().expect("deep jobs");
        // Playlist scheduling can precede basic analysis. At that point
        // this queue is the only record of the requested track.
        let queued: HashSet<_> = queue.drain(..).collect();
        for id in &queued {
            pending.remove(id);
        }
        self.completed.lock().expect("deep completion").clear();
        queued
    }

    /// Queue `id` at the back, or move it to the front when `priority` is set.
    /// Returns false only when the worker is already running this track.
    fn enqueue(&self, id: TrackId, priority: bool, queued: impl FnOnce()) -> bool {
        let mut queue = self.queue.lock().expect("deep queue");
        if let Some(pos) = queue.iter().position(|queued| *queued == id) {
            if priority && pos > 0 {
                queue.remove(pos);
                queue.push_front(id);
            }
            return true;
        }
        if !self.pending.lock().expect("deep jobs").insert(id) {
            return false;
        }
        if priority {
            queue.push_front(id);
        } else {
            queue.push_back(id);
        }
        queued();
        true
    }

    fn notify(&self, core: &Arc<AppCore>) {
        let _ = self
            .sender
            .get_or_init(|| {
                let (tx, rx) = channel::<()>();
                let rx = Arc::new(Mutex::new(rx));
                let workers = core
                    .stems
                    .as_ref()
                    .map_or(1, |processor| processor.parallelism());
                for _ in 0..workers {
                    let weak = Arc::downgrade(core);
                    let rx = rx.clone();
                    std::thread::spawn(move || worker(weak, rx));
                }
                tx
            })
            .send(());
    }

    // A pending layout blocks new inferences (including repeated attempts
    // after an out-of-memory failure). A cancelled switch or a same-layout
    // checkpoint change keeps the queue, so replace any consumed wakeups.
    pub(super) fn resume(&self) {
        if let Some(tx) = self.sender.get() {
            let queued = self.queue.lock().expect("deep queue").len();
            for _ in 0..queued {
                let _ = tx.send(());
            }
        }
    }

    fn take_next(&self, core: &AppCore) -> Option<Claim<'_>> {
        loop {
            // Never wait for GPU capacity under the layout lock. Acquire
            // the permit first and verify the layout again before claiming
            // the generation, so a switch cannot start two DeFormers.
            let permit = core
                .six_stems()
                .then(|| self.six.lock().expect("six-stem permit"));
            let _publish = core.analysis.layout.publish.lock().expect("stem layout");
            if core.pending_stem_model().is_some() {
                return None;
            }
            if permit.is_some() != core.six_stems() {
                continue;
            }
            let id = self.queue.lock().expect("deep queue").pop_front()?;
            return Some(Claim {
                id,
                generation: core.analysis.epoch(id).load(Ordering::Acquire),
                _permit: permit,
            });
        }
    }

    #[cfg(test)]
    fn queued(&self) -> Vec<TrackId> {
        self.queue
            .lock()
            .expect("deep queue")
            .iter()
            .copied()
            .collect()
    }
}

fn worker(weak: std::sync::Weak<AppCore>, rx: Arc<Mutex<Receiver<()>>>) {
    // Releasing the model set on every idle gap makes the next queued
    // track pay a full reload. Only drop it after a sustained quiet spell.
    const IDLE_RELEASE: std::time::Duration = std::time::Duration::from_secs(30);
    loop {
        // Release the receiver lock before processing; independent workers
        // must be able to receive the next queued recording during inference.
        let message = rx.lock().expect("deep wakeups").recv_timeout(IDLE_RELEASE);
        match message {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => {
                let Some(core) = weak.upgrade() else { break };
                core.engine.reclaim_retired_stems();
                if core
                    .analysis
                    .deep_jobs
                    .queue
                    .lock()
                    .expect("deep queue")
                    .is_empty()
                {
                    if let Some(processor) = core.stem_processor() {
                        processor.release_models();
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let Some(core) = weak.upgrade() else { break };
        if let Some(claim) = core.analysis.deep_jobs.take_next(&core) {
            job(&core, claim.id, claim.generation);
        }
    }
}

// A resource handoff can be deferred while the decks are playing. It has
// neither published a track nor failed permanently. Keep it queueable if
// the user cancels the switch before the transport stops.
type Attempt = Result<Option<PreparedTrack>, String>;

fn job(core: &Arc<AppCore>, id: TrackId, generation: u64) {
    let revision = core.analysis.content_revision.load(Ordering::Acquire);
    let result = run(core, id, generation);
    if let Ok(Some(prepared)) = &result
        && prepared.six == core.six_stems()
        && core.analysis.epoch(id).load(Ordering::Acquire) == generation
    {
        for deck in [DeckId::A, DeckId::B] {
            stems::attach_stems(core, deck, id, &prepared.track.content_hash);
        }
    }
    if let Err(error) = &result {
        tracing::warn!(?id,%error,"Stem analysis did not publish");
    }
    finish_job(core, id, generation, result);
    if core.analysis.content_revision.load(Ordering::Acquire) != revision
        || (core.six_stems() && !super::needs_work(core, &core.mix_preparation.tracks()))
    {
        crate::automix::refresh_previews(core);
    }
}

fn finish_job(core: &Arc<AppCore>, id: TrackId, generation: u64, result: Attempt) {
    let _publish = core.analysis.layout.publish.lock().expect("stem layout");
    let current = core.analysis.epoch(id).load(Ordering::Acquire) == generation;
    let complete = current && !matches!(result, Ok(None));
    if complete {
        core.analysis
            .deep_jobs
            .completed
            .lock()
            .expect("deep completion")
            .insert(id, generation);
        match result {
            Ok(Some(prepared)) if prepared.analysis.stems.is_some() => {
                core.analysis.set_stems(id, StemStatus::Ready)
            }
            Ok(_) => {
                core.analysis
                    .stem_states
                    .lock()
                    .expect("stem states")
                    .remove(&id);
                core.analysis.revision.fetch_add(1, Ordering::Release);
            }
            Err(error) => core.analysis.set_stems(id, StemStatus::Failed(error)),
        }
    }
    core.analysis
        .deep_jobs
        .pending
        .lock()
        .expect("deep jobs")
        .remove(&id);
    if !complete {
        schedule(core, id);
    }
}

fn queueable(core: &AppCore, id: TrackId) -> bool {
    mixless_stems::inference_supported()
        && core.stems.is_some()
        && core.settings.get().deep_analysis
        && core
            .analysis
            .deep_jobs
            .completed
            .lock()
            .expect("deep completion")
            .get(&id)
            != Some(&core.analysis.epoch(id).load(Ordering::Acquire))
}

pub fn schedule(core: &Arc<AppCore>, id: TrackId) {
    if !queueable(core, id) {
        return;
    }
    if core.analysis.deep_jobs.enqueue(id, false, || {
        core.analysis.set_stems(id, StemStatus::Queued)
    }) {
        core.analysis.deep_jobs.notify(core);
    }
}

/// A track on a deck is heard soon; it jumps ahead of library preparation.
/// A job already running is left to finish.
pub fn promote(core: &Arc<AppCore>, id: TrackId) {
    if !queueable(core, id) {
        return;
    }
    if core
        .analysis
        .deep_jobs
        .enqueue(id, true, || core.analysis.set_stems(id, StemStatus::Queued))
    {
        core.analysis.deep_jobs.notify(core);
    }
}

pub(super) fn retry_for_playback(core: &Arc<AppCore>, id: TrackId) {
    if !core.settings.get().deep_analysis {
        return;
    }
    core.analysis
        .deep_jobs
        .completed
        .lock()
        .expect("deep completion")
        .remove(&id);
    promote(core, id);
}

fn run(core: &AppCore, id: TrackId, generation: u64) -> Attempt {
    with_checkpoint(core, |model| run_selected(core, id, generation, model))
}

// M and S share a layout and a recording generation. A user retry or a
// concurrent model download can change the checkpoint during inference.
// A cancelled attempt must not mark this recording complete with no stems.
fn with_checkpoint<T>(core: &AppCore, mut attempt: impl FnMut(mixless_stems::StemModel) -> T) -> T {
    let mut model = core.stem_model();
    loop {
        let result = attempt(model);
        let next = core.stem_model();
        if model == next {
            return result;
        }
        if let Some(p) = &core.stems {
            p.select(model).release_models();
        }
        if !model.six() || !next.six() || core.pending_stem_model().is_some() {
            // Family changes invalidate the generation and schedule again.
            return result;
        }
        model = next;
    }
}

fn run_selected(
    core: &AppCore,
    id: TrackId,
    generation: u64,
    model: mixless_stems::StemModel,
) -> Attempt {
    let epoch = core.analysis.epoch(id);
    let active = || {
        !core.shutting_down.load(Ordering::Acquire)
            && core.stem_model() == model
            && core.settings.get().deep_analysis
            && epoch.load(Ordering::Acquire) == generation
    };
    if !active() {
        return Err("Stem separation cancelled".into());
    }
    let prepared = prepare(core, id)?;
    if prepared.six != model.six() || !active() {
        return Err("Stem layout changed".into());
    }
    let Some(processor) = core
        .stems
        .as_ref()
        .filter(|_| active())
        .map(|p| p.select(model))
    else {
        return Ok(Some(prepared));
    };
    if let Err(error) = prepared.check_stem_capacity() {
        if let mixless_stems::Error::Capacity(next) = &error
            && active()
        {
            processor.release_models();
            core.lower_stem_model(model, *next);
            return Ok(None);
        }
        return Err(error.to_string());
    }
    let stem_hash = core
        .library
        .stem_hash(Path::new(&prepared.track.path))
        .map_err(|e| e.to_string())?;
    if prepared.analysis.stems.as_ref().is_some_and(|s| {
        mixless_stems::is_current(s)
            && s.valid(prepared.analysis.duration_sec)
            && processor
                .for_evidence(Some(s))
                .and_then(|reader| {
                    reader
                        .cached(&stem_hash, prepared.analysis.duration_sec)
                        .ok()
                        .flatten()
                })
                .is_some_and(|pcm| {
                    pcm.version == s.version && pcm.separator_sha256 == s.separator_sha256
                })
    }) {
        // Six-stem readiness unlocks AutoMix. Both cached and newly
        // separated audio must reach loaded decks before job() signals it.
        if !prepared.six {
            core.analysis.set_stems(id, StemStatus::Ready);
        }
        return Ok(Some(prepared));
    }
    let track = &prepared.track;
    if !active() {
        return Err("Stem separation cancelled".into());
    }
    core.analysis
        .set_stems(track.id, StemStatus::Running("Stems (waiting)".into()));
    // A downgrade may be waiting for the very memory that detached
    // six-stem decks held. Reclaim off the render and UI threads.
    core.engine.reclaim_retired_stems();
    let result = processor.analyze(
        &stem_hash,
        prepared.analysis.duration_sec,
        || playback::pcm(core, track).map_err(mixless_stems::Error::Model),
        &mut |progress| {
            if active() {
                core.analysis.set_stems(
                    track.id,
                    StemStatus::Running(progress::label(model, progress)),
                );
            }
        },
        &active,
    );
    if !active() {
        return Ok(Some(prepared));
    }
    if let Err(mixless_stems::Error::Capacity(next)) = &result {
        processor.release_models();
        core.lower_stem_model(model, *next);
        return Ok(None);
    }
    let evidence = result.map_err(|error| error.to_string())?;
    // Rebuild once from dry audio on a model change. The previous set of
    // bar weights, keys and automatic cues came from a different separator.
    let old = prepared.analysis.stems.as_ref();
    let same = old.is_some_and(|s| {
        s.separator_sha256 == evidence.separator_sha256 && mixless_stems::compatible_evidence(s)
    });
    let mut analysis = if old.is_some() && !same {
        let audio = playback::pcm(core, track)?;
        core.analyzer.analyze_buffer(id, &audio).0
    } else {
        (*prepared.analysis).clone()
    };
    if same {
        analysis.stems = Some(evidence);
    } else if !mixless_analyze::Analyzer::apply_stems(&mut analysis, evidence) {
        return Err("Stem analysis did not cover the complete track".into());
    }
    let lock = core
        .analysis
        .locks
        .lock()
        .expect("analysis locks")
        .entry(id)
        .or_default()
        .clone();
    let _publish = lock
        .lock()
        .map_err(|_| "Analysis publication lock poisoned")?;
    if !active() {
        return Ok(Some(prepared));
    }
    if core
        .library
        .verified_content_hash(Path::new(&track.path))
        .map_err(|e| e.to_string())?
        != track.content_hash
    {
        return Err("File changed during stem analysis; retry".into());
    }
    core.library
        .finish_analysis_for(
            &analysis,
            &track.content_hash,
            mixless_analyze::ANALYSIS_VERSION,
            prepared.six,
        )
        .map_err(|e| e.to_string())?;
    if !core
        .library
        .automatic_cues_current_for(id, prepared.six)
        .map_err(|e| e.to_string())?
    {
        core.library
            .replace_auto_cues_for(
                id,
                &mixless_analyze::automatic_cues(&analysis),
                prepared.six,
            )
            .map_err(|e| e.to_string())?;
    }
    let mut updated = core.library.get_track(id).map_err(|e| e.to_string())?;
    if prepared.six {
        updated.project_analysis(&analysis);
    }
    let enhanced = PreparedTrack {
        six: prepared.six,
        track: updated,
        analysis: Arc::new(analysis),
        wave: prepared.wave,
        evidence_hash: Arc::new(OnceLock::new()),
    };
    replace_cached(core, &enhanced);
    reanalysis::update_loaded(core, &enhanced, false)?;
    let _layout = core.analysis.layout.publish.lock().expect("stem layout");
    if !active() {
        return Ok(Some(enhanced));
    }
    core.analysis
        .updates
        .lock()
        .expect("analysis updates")
        .insert(id, enhanced.track.clone());
    core.analysis
        .latest
        .lock()
        .expect("analysis metadata")
        .insert(id, enhanced.track.clone());
    if !enhanced.six {
        core.analysis.set_stems(id, StemStatus::Ready);
    }
    core.analysis
        .content_revision
        .fetch_add(1, Ordering::AcqRel);
    Ok(Some(enhanced))
}

#[cfg(test)]
mod tests;
