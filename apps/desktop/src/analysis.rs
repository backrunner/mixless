//! Host-side readiness gate. File I/O, hashing and analysis never run on the
//! UI/audio thread. A decoded deck and its analysis share one file revision.
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
    mpsc::{Sender, channel},
};

mod deep;
mod layout;
mod playback;
mod reanalysis;
mod sources;
mod stems;
pub use deep::promote as promote_deep;
pub use deep::schedule as schedule_deep;
pub use playback::{load_manual, unload};
pub use reanalysis::reanalyze;
pub use sources::{relink_file, remove_track};
pub use stems::attach_stems;

use crate::state::AppCore;
use mixless_protocol::{DeckId, Track, TrackAnalysis, TrackId};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Queued,
    Checking,
    Analyzing,
    Ready(String),
    MissingFile(String),
    Failed(String),
}

/// Optional source separation never changes basic analysis readiness.
#[derive(Clone, Debug, PartialEq)]
pub enum StemStatus {
    Queued,
    Running(String),
    Ready,
    Failed(String),
}

#[derive(Clone)]
pub struct PreparedTrack {
    pub(crate) six: bool,
    pub track: Track,
    pub analysis: Arc<TrackAnalysis>,
    pub wave: Arc<mixless_protocol::Waveform>,
    // Cached stream-hash of `analysis` JSON; invalidated automatically whenever
    // a new `PreparedTrack` is constructed (reanalysis or stem enhancement).
    pub(crate) evidence_hash: Arc<OnceLock<Result<[u8; 32], String>>>,
}

impl PreparedTrack {
    pub(crate) fn evidence_hash(&self) -> Result<[u8; 32], String> {
        self.evidence_hash
            .get_or_init(|| hash_analysis(&self.analysis))
            .clone()
    }
}

// Playback, directional pair costs and complete orders share a single
// stable digest of immutable analysis data. Buffer the serializer's small
// writes without retaining the full JSON payload.
pub(crate) fn hash_analysis(analysis: &TrackAnalysis) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    struct Sink(Sha256);
    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.update(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Sink(Sha256::new());
    let mut writer = std::io::BufWriter::new(&mut sink);
    serde_json::to_writer(&mut writer, analysis).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    drop(writer);
    Ok(sink.0.finalize().into())
}

#[derive(Default)]
pub struct AnalysisJobs {
    layout: layout::Layout,
    states: Mutex<HashMap<TrackId, Status>>,
    stem_states: Mutex<HashMap<TrackId, StemStatus>>,
    locks: Mutex<HashMap<TrackId, Arc<Mutex<()>>>>,
    audio_locks: Mutex<HashMap<TrackId, Arc<Mutex<()>>>>,
    epochs: Mutex<HashMap<TrackId, Arc<AtomicU64>>>,
    deep_jobs: deep::Jobs,
    updates: Mutex<HashMap<TrackId, Track>>,
    pub latest: Mutex<HashMap<TrackId, Track>>,
    sender: OnceLock<Sender<TrackId>>,
    prepared: Mutex<VecDeque<PreparedTrack>>,
    decoded: Mutex<VecDeque<(TrackId, String, Arc<mixless_engine::AudioBuffer>)>>,
    pub revision: AtomicU64,
    /// Six-stem orders may be computed while long jobs report progress.
    /// A percentage update alone never changes their musical evidence.
    pub readiness: AtomicU64,
    pub content_revision: AtomicU64,
    pub loaded: Mutex<[Option<PreparedTrack>; 2]>,
    playback_revision: Mutex<[Option<(std::sync::Weak<mixless_engine::AudioBuffer>, String)>; 2]>,
}

impl AnalysisJobs {
    pub fn summary(&self) -> String {
        let states = self.states.lock().expect("analysis states");
        let ready = states
            .values()
            .filter(|s| matches!(s, Status::Ready(_)))
            .count();
        let failed = states
            .values()
            .filter(|s| matches!(s, Status::Failed(_)))
            .count();
        let missing = states
            .values()
            .filter(|s| matches!(s, Status::MissingFile(_)))
            .count();
        let pending = states.len() - ready - failed - missing;
        let mut text = if pending > 0 {
            format!(
                "Analyzing · {ready}/{} complete · {pending} remaining",
                states.len()
            )
        } else {
            format!("{ready} analyzed")
        };
        if failed > 0 {
            text.push_str(&format!(" · {failed} failed"));
        }
        if missing > 0 {
            let noun = if missing == 1 { "file" } else { "files" };
            text.push_str(&format!(" · {missing} {noun} not found"));
        }
        let stems = self.stem_states.lock().expect("stem states");
        let stem_pending = stems
            .values()
            .filter(|s| matches!(s, StemStatus::Queued | StemStatus::Running(_)))
            .count();
        let stem_failed = stems
            .values()
            .filter(|s| matches!(s, StemStatus::Failed(_)))
            .count();
        if stem_pending > 0 {
            text.push_str(&format!(" · Stems: {stem_pending} remaining"));
        }
        if stem_failed > 0 {
            text.push_str(&format!(" · Stems: {stem_failed} unavailable"));
        }
        text
    }

    pub fn take_updates(&self) -> HashMap<TrackId, Track> {
        std::mem::take(&mut *self.updates.lock().expect("analysis updates"))
    }

    /// Queue a track row refresh after an out-of-band library write
    /// (e.g. storage cleanup cleared its analysis).
    pub fn updated(&self, track: Track) {
        self.updates
            .lock()
            .expect("analysis updates")
            .insert(track.id, track);
    }

    pub fn statuses(&self) -> HashMap<TrackId, Status> {
        self.states.lock().expect("analysis states").clone()
    }

    pub(crate) fn stem_status(&self, id: TrackId) -> Option<StemStatus> {
        self.stem_states
            .lock()
            .expect("stem states")
            .get(&id)
            .cloned()
    }

    pub fn stem_statuses(&self) -> HashMap<TrackId, StemStatus> {
        self.stem_states.lock().expect("stem states").clone()
    }

    fn set_stems(&self, id: TrackId, status: StemStatus) {
        let mut states = self.stem_states.lock().expect("stem states");
        if states.get(&id) != Some(&status) {
            if !matches!(status, StemStatus::Running(_)) {
                self.readiness.fetch_add(1, Ordering::Release);
            }
            states.insert(id, status);
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    pub fn status(&self, track: &Track) -> Status {
        match self.states.lock().expect("analysis states").get(&track.id) {
            Some(Status::Ready(hash))
                if (!track.analyzed && !self.layout.six()) || *hash != track.content_hash =>
            {
                Status::Checking
            }
            Some(status) => status.clone(),
            None => Status::Checking,
        }
    }

    fn set(&self, id: TrackId, status: Status) {
        let mut states = self.states.lock().expect("analysis states");
        if states.get(&id) != Some(&status) {
            states.insert(id, status);
            self.readiness.fetch_add(1, Ordering::Release);
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    fn fail(&self, id: TrackId, error: String) {
        let mut states = self.states.lock().expect("analysis states");
        // Source resolution already published a typed, actionable failure.
        if !matches!(states.get(&id), Some(Status::MissingFile(_))) {
            states.insert(id, Status::Failed(error));
            self.readiness.fetch_add(1, Ordering::Release);
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    pub fn cached_prepared(&self, id: TrackId, content_hash: &str) -> Option<PreparedTrack> {
        if let Some(found) = self
            .prepared
            .lock()
            .expect("prepared cache")
            .iter()
            .find(|p| p.track.id == id && p.track.content_hash == content_hash)
        {
            return Some(found.clone());
        }
        self.loaded
            .lock()
            .expect("loaded decks")
            .iter()
            .flatten()
            .find(|p| p.track.id == id && p.track.content_hash == content_hash)
            .cloned()
    }

    pub fn playback_hash_matches(&self, deck: DeckId, hash: &str) -> bool {
        self.playback_revision.lock().expect("source revision")[deck.index()]
            .as_ref()
            .is_some_and(|(_, current)| current == hash)
    }

    pub fn forget(&self, id: TrackId) {
        self.epoch(id).fetch_add(1, Ordering::AcqRel);
        self.prepared
            .lock()
            .expect("prepared cache")
            .retain(|p| p.track.id != id);
        self.decoded
            .lock()
            .expect("decoded cache")
            .retain(|(tid, _, _)| *tid != id);
        self.states.lock().expect("analysis states").remove(&id);
        self.stem_states.lock().expect("stem states").remove(&id);
        self.latest.lock().expect("analysis metadata").remove(&id);
        self.updates.lock().expect("analysis updates").remove(&id);
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn epoch(&self, id: TrackId) -> Arc<AtomicU64> {
        self.epochs
            .lock()
            .expect("analysis epochs")
            .entry(id)
            .or_default()
            .clone()
    }
}

/// Queue each visible track once; refreshes must not overwrite worker states.
pub fn schedule(core: &std::sync::Arc<AppCore>, tracks: &[Track]) {
    let mut states = core.analysis.states.lock().expect("analysis states");
    let mut pending = Vec::new();
    for track in tracks {
        let stale = matches!(states.get(&track.id), Some(Status::Ready(hash))
            if (!track.analyzed&&!core.six_stems()) || hash != &track.content_hash);
        if !states.contains_key(&track.id) || stale {
            states.insert(track.id, Status::Queued);
            pending.push(track.id);
        }
    }
    drop(states);
    if pending.is_empty() {
        return;
    }
    let sender = core.analysis.sender.get_or_init(|| {
        let (tx, rx) = channel();
        let rx = Arc::new(Mutex::new(rx));
        let workers = mixless_analyze::analysis_workers();
        tracing::info!(?workers, budget = ?mixless_protocol::BackgroundWorkers::detected(), "Starting CPU-sized analysis pool");
        for _ in 0..workers {
            let rx = rx.clone();
            let core = Arc::downgrade(core);
            std::thread::spawn(move || {
                loop {
                    let Ok(id) = rx.lock().expect("analysis queue").recv() else {
                        break;
                    };
                    let Some(core) = core.upgrade() else { break };
                    if let Ok(prepared) = prepare(&core, id) {
                        let _ = reanalysis::update_loaded(&core, &prepared, true);
                        deep::schedule(&core, id);
                        crate::automix::refresh_previews(&core);
                    }
                }
            });
        }
        tx
    });
    for id in pending {
        let _ = sender.send(id);
    }
}

/// Only AutoMix waits. Manual deck loads can always play the original.
pub fn needs_work(core: &AppCore, tracks: &[TrackId]) -> bool {
    core.pending_stem_model().is_some() || work_progress(core, tracks).0 < tracks.len()
}

/// A terminal decode/analysis failure cannot be resolved by waiting longer.
pub fn preparation_error(core: &AppCore, tracks: &[TrackId]) -> Option<String> {
    let statuses = core.analysis.statuses();
    tracks.iter().find_map(|id| match statuses.get(id) {
        Some(Status::Failed(error) | Status::MissingFile(error)) => Some(error.clone()),
        _ => None,
    })
}

/// Tracks ready for AutoMix in the active layout.
pub fn work_progress(core: &AppCore, tracks: &[TrackId]) -> (usize, usize) {
    let statuses = core.analysis.statuses();
    if core.six_stems() && !core.settings.get().deep_analysis {
        let ready = tracks
            .iter()
            .filter(|id| matches!(statuses.get(id), Some(Status::Ready(_))))
            .count();
        return (ready, tracks.len());
    }
    let stems = core.analysis.stem_statuses();
    let ready = tracks
        .iter()
        .filter(|id| {
            let analyzed = matches!(statuses.get(id), Some(Status::Ready(_)));
            // Separation is optional: a terminal failure falls back to full
            // track playback, while queued/running separation still waits.
            let separated = matches!(
                stems.get(id),
                Some(StemStatus::Ready | StemStatus::Failed(_)) | None
            );
            analyzed && separated
        })
        .count();
    (ready, tracks.len())
}

/// Coalesce duplicate requests per track, while independent tracks run in parallel.
pub fn prepare(core: &AppCore, id: TrackId) -> Result<PreparedTrack, String> {
    let lock = core
        .analysis
        .locks
        .lock()
        .expect("analysis locks")
        .entry(id)
        .or_default()
        .clone();
    let _track = lock.lock().map_err(|_| "Analysis worker lock poisoned")?;
    if matches!(
        core.analysis
            .states
            .lock()
            .expect("analysis states")
            .get(&id),
        Some(Status::MissingFile(_))
    ) {
        core.analysis.set(id, Status::Checking);
    }
    let (result, _publish) = loop {
        let six = core.six_stems();
        let result = prepare_inner(core, id, six);
        let publish = core.analysis.layout.publish.lock().expect("stem layout");
        if core.six_stems() == six {
            break (result, publish);
        }
    };
    match &result {
        Ok(prepared) => {
            if core.analysis.status(&prepared.track)
                != Status::Ready(prepared.track.content_hash.clone())
            {
                core.analysis
                    .latest
                    .lock()
                    .expect("analysis metadata")
                    .insert(id, prepared.track.clone());
                core.analysis
                    .updates
                    .lock()
                    .expect("analysis updates")
                    .insert(id, prepared.track.clone());
            }
            core.analysis
                .set(id, Status::Ready(prepared.track.content_hash.clone()));
        }
        Err(error) => {
            if matches!(
                core.library.get_track(id),
                Err(mixless_library::LibraryError::NotFound)
            ) {
                core.analysis.forget(id);
            } else {
                core.analysis.fail(id, error.clone());
            }
        }
    }
    result
}

/// A small PCM cache makes recently prepared/next tracks instant without keeping a playlist in RAM.
pub fn decode(
    core: &AppCore,
    prepared: &PreparedTrack,
) -> Result<Arc<mixless_engine::AudioBuffer>, String> {
    playback::audio(core, &prepared.track).map(|audio| audio.buf)
}

fn remember_audio(core: &AppCore, track: &Track, buf: Arc<mixless_engine::AudioBuffer>) {
    const MAX_BYTES: usize = 256 * 1024 * 1024;
    let mut cache = core.analysis.decoded.lock().expect("decoded cache");
    cache.retain(|(id, _, _)| *id != track.id);
    if buf.samples.len() * 4 > MAX_BYTES {
        return;
    }
    cache.push_back((track.id, track.content_hash.clone(), buf));
    while cache.len() > 2
        || cache
            .iter()
            .map(|(_, _, b)| b.samples.len() * 4)
            .sum::<usize>()
            > MAX_BYTES
    {
        cache.pop_front();
    }
}

fn prepare_inner(core: &AppCore, id: TrackId, six: bool) -> Result<PreparedTrack, String> {
    let track = playback::current_track(core, id)?;
    let path = Path::new(&track.path);
    let hash = track.content_hash.clone();
    if let Some(prepared) = core
        .analysis
        .prepared
        .lock()
        .expect("prepared cache")
        .iter()
        .find(|p| {
            p.six == six
                && p.track.id == id
                && p.track.content_hash == hash
                && (track.analyzed || six)
        })
    {
        let mut prepared = prepared.clone();
        prepared.track = track;
        if six {
            prepared.track.project_analysis(&prepared.analysis);
        }
        return Ok(prepared);
    }
    // Cache hits must not flicker a finished row: only a real decode/analysis
    // below may publish a busy status over Ready.
    let cached = if track.analyzed || six {
        core.library
            .load_analysis_for(id, mixless_analyze::ANALYSIS_VERSION, six)
            .ok()
            .flatten()
    } else {
        None
    };
    // The six-stem cache can arrive first (portable packs or a previous
    // basic analysis revision). Always rebuild from dry audio before
    // applying replacement evidence. Never modify the four-stem payload.
    let evidence = (|| {
        if !six {
            return None;
        }
        let processor = core.stem_processor()?;
        let identity = core.library.known_stem_hash(&hash).ok()??;
        let duration = cached
            .as_ref()
            .map_or(track.duration_ms as f32 / 1000., |a| a.duration_sec);
        if let Some(previous) = cached.as_ref().and_then(|a| a.stems.as_ref())
            && let Some(reader) = processor.for_evidence(Some(previous))
            && reader.cached(&identity, duration).ok().flatten().is_some()
        {
            return None;
        }
        let found = processor.cached(&identity, duration).ok()??;
        if !mixless_stems::six::compatible(&found)
            || cached
                .as_ref()
                .and_then(|a| a.stems.as_ref())
                .is_some_and(|old| old.separator_sha256 == found.separator_sha256)
        {
            return None;
        }
        Some(found)
    })();
    let cached = if evidence.is_some() { None } else { cached };
    let cached_wave = core.library.load_waveform(id).ok().flatten();
    let (analysis, wave) = if let (Some(analysis), Some(wave)) = (&cached, &cached_wave) {
        (analysis.clone(), Arc::new(wave.clone()))
    } else {
        if cached.is_none() && !six {
            core.library
                .begin_analysis(id, &hash)
                .map_err(|e| e.to_string())?;
        }
        core.analysis.set(id, Status::Analyzing);
        // Publish the spectral cache before musical analysis. A manual load
        // can now use it while this track's beat/phrase analysis is still running.
        let audio = playback::audio(core, &track)?;
        let mut analysis = cached.unwrap_or_else(|| core.analyzer.analyze_buffer(id, &audio.buf).0);
        if let Some(stems) = evidence {
            mixless_analyze::Analyzer::apply_stems(&mut analysis, stems);
        }
        let wave = audio.wave;
        if core
            .library
            .verified_content_hash(path)
            .map_err(|e| e.to_string())?
            != hash
        {
            return Err("File changed during analysis; retry".into());
        }
        core.library
            .finish_analysis_for(&analysis, &hash, mixless_analyze::ANALYSIS_VERSION, six)
            .map_err(|e| e.to_string())?;
        core.library
            .save_waveform(id, &hash, &wave)
            .map_err(|e| e.to_string())?;
        (analysis, wave)
    };
    let track = core.library.get_track(id).map_err(|e| e.to_string())?;
    if track.content_hash != hash || (!track.analyzed && !six) {
        return Err("Track revision changed during analysis".into());
    }
    // Automatic cues are versioned independently of ANALYSIS_VERSION. Reanalyzing
    // for a newer analysis version must never overwrite user cues or resurrect
    // cleared cue slots once automatic cues have been generated for this track.
    if !core
        .library
        .automatic_cues_current_for(id, six)
        .map_err(|e| e.to_string())?
    {
        core.library
            .replace_auto_cues_for(id, &mixless_analyze::automatic_cues(&analysis), six)
            .map_err(|e| e.to_string())?;
    }
    if !six {
        core.library.write_track_metadata_if_possible(id);
    }
    let track = core.library.get_track(id).map_err(|e| e.to_string())?;
    if track.content_hash != hash {
        // Tag writeback verified the audio stream is unchanged; keep loaded deck
        // revisions in sync so in-flight loads and reanalysis refreshes still match.
        let mut revisions = core
            .analysis
            .playback_revision
            .lock()
            .expect("source revision");
        for slot in revisions.iter_mut().flatten() {
            if slot.1 == hash {
                slot.1 = track.content_hash.clone();
            }
        }
    }
    let mut track = track;
    if six {
        track.project_analysis(&analysis);
    }
    let prepared = PreparedTrack {
        six,
        track,
        analysis: Arc::new(analysis),
        wave,
        evidence_hash: Arc::new(OnceLock::new()),
    };
    replace_cached(core, &prepared);
    Ok(prepared)
}

fn replace_cached(core: &AppCore, prepared: &PreparedTrack) {
    // A sequential forecast followed by staging from the top evicts every
    // upcoming entry if the working set wraps the FIFO. Keep a typical set
    // of analysis + waveform data, never PCM. The dense features scale with
    // duration, so budget long recordings separately from the track count.
    const TRACK_LIMIT: usize = 32;
    const SECONDS_LIMIT: f32 = 2. * 60. * 60.;
    let mut cache = core.analysis.prepared.lock().expect("prepared cache");
    if prepared.six != core.six_stems() {
        return;
    }
    cache.retain(|p| p.track.id != prepared.track.id);
    cache.push_back(prepared.clone());
    while cache.len() > 1
        && (cache.len() > TRACK_LIMIT
            || cache.iter().map(|p| p.analysis.duration_sec).sum::<f32>() > SECONDS_LIMIT)
    {
        cache.pop_front();
    }
}

/// Verify the decoded revision before the short publication lock. Cancelling
/// AUTO must never wait for filesystem I/O on the UI thread.
pub fn load(
    core: &Arc<AppCore>,
    deck: DeckId,
    id: TrackId,
    active: impl Fn() -> bool,
) -> Result<bool, String> {
    if !active() {
        return Ok(false);
    }
    let ready = ready_load(core, id)?;
    if !active() {
        return Ok(false);
    }
    publish_load(core, deck, ready, active)
}

pub struct ReadyLoad {
    pub prepared: PreparedTrack,
    pub buf: Arc<mixless_engine::AudioBuffer>,
    pub stems: Option<Arc<mixless_engine::StemBuffer>>,
}
impl ReadyLoad {
    pub fn plan_stems_ready(&self) -> bool {
        self.stems.as_ref().is_some_and(|s| {
            self.prepared.supports_stems(s.has_bass(), s.has_six())
                && self.prepared.same_origin(s.six_stem_model())
        })
    }
}

/// Resolve every expensive source operation before replacing an armed deck.
pub fn ready_load(core: &Arc<AppCore>, id: TrackId) -> Result<ReadyLoad, String> {
    let prepared = prepare(core, id)?;
    let buf = decode(core, &prepared)?;
    let stems = prepared.stem_reader(core).and_then(|processor| {
        let hash = core
            .library
            .stem_hash(Path::new(&prepared.track.path))
            .ok()?;
        stems::read(core, &processor, &hash, &buf).ok().flatten()
    });
    Ok(ReadyLoad {
        prepared,
        buf,
        stems,
    })
}

pub fn publish_load(
    core: &Arc<AppCore>,
    deck: DeckId,
    ready: ReadyLoad,
    accept: impl FnOnce() -> bool,
) -> Result<bool, String> {
    let ReadyLoad {
        prepared,
        buf,
        stems,
    } = ready;
    let id = prepared.track.id;
    let track = &prepared.track;
    let cues = core
        .library
        .cues_for(id, prepared.six)
        .map_err(|e| e.to_string())?;
    if core
        .library
        .verified_content_hash(Path::new(&track.path))
        .map_err(|e| e.to_string())?
        != track.content_hash
    {
        core.analysis.forget(id);
        return Err("File changed while loading; retry".into());
    }
    let _load = core
        .deck_load
        .lock()
        .map_err(|_| "Deck load mutex poisoned")?;
    let _commit = core
        .automix_commit
        .lock()
        .map_err(|_| "Automix commit lock poisoned")?;
    if prepared.six != core.six_stems() {
        return Ok(false);
    }
    let source = Arc::downgrade(&buf);
    let committed = core
        .engine
        .load_buffer_if(
            deck,
            id,
            buf,
            prepared.wave.clone(),
            track.title.clone(),
            track.artist.clone(),
            accept,
        )
        .map_err(|e| e.to_string())?;
    if !committed {
        return Ok(false);
    }
    core.analysis
        .playback_revision
        .lock()
        .expect("source revision")[deck.index()] =
        Some((source.clone(), track.content_hash.clone()));
    if prepared.analysis.tempo.beats.len() >= 2 {
        core.engine
            .set_beat_grid(deck, id, prepared.analysis.tempo.clone())
            .map_err(|e| e.to_string())?;
    }
    core.engine
        .set_bpm(deck, prepared.analysis.tempo.global_bpm);
    for cue in cues {
        core.engine.set_cue_frame(deck, cue.index, cue.frame);
        let _ = core.engine.dispatch(mixless_protocol::Command::SetCueKind {
            track_id: id,
            index: cue.index,
            kind: if cue.user_set {
                cue.kind
            } else {
                mixless_protocol::CueKind::Hot
            },
        });
    }
    core.analysis.loaded.lock().expect("loaded analysis")[deck.index()] = Some(prepared);
    drop(_commit);
    drop(_load);
    if let Some(stems) = stems {
        if let Some(source) = source.upgrade() {
            stems::publish(core, deck, id, &source, stems).map_err(|e| e.to_string())?;
        }
    } else {
        // No disk reads in this publication path; preparation completion will
        // attach stems later and request a safe plan refresh.
        deep::retry_for_playback(core, id);
    }
    deep::promote(core, id);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forecast_cache_is_bounded_by_track_count_and_audio_duration() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let mut p = prepare(&core, tracks[0]).unwrap();
        Arc::make_mut(&mut p.analysis).duration_sec = 180.;
        for i in 1..=33 {
            p.track.id = TrackId(i);
            replace_cached(&core, &p);
        }
        let cached = |id| {
            core.analysis
                .cached_prepared(TrackId(id), &p.track.content_hash)
        };
        assert!(cached(1).is_none());
        assert!(cached(2).is_some());
        assert!(cached(33).is_some());
        Arc::make_mut(&mut p.analysis).duration_sec = 7200.;
        replace_cached(&core, &p);
        assert!(cached(32).is_none());
        assert_eq!(cached(33).unwrap().analysis.duration_sec, 7200.);
        core.analysis.forget(p.track.id);
        assert!(cached(33).is_none());
    }

    #[test]
    fn both_mixers_wait_for_requested_evidence_but_not_terminal_failures() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let original = core.analysis.statuses()[&id].clone();
        core.analysis.set(id, Status::Queued);
        assert!(needs_work(&core, &tracks));
        core.analysis.set(id, original);
        core.analysis.set_stems(id, StemStatus::Queued);
        assert!(needs_work(&core, &tracks));
        core.analysis
            .layout
            .set_for_test(mixless_stems::StemModel::DeFormerM);
        assert!(needs_work(&core, &tracks));
        core.analysis
            .set_stems(id, StemStatus::Running("Separating".into()));
        assert!(needs_work(&core, &tracks));
        let revision = core.analysis.readiness.load(Ordering::Acquire);
        core.analysis
            .set_stems(id, StemStatus::Running("Separating 90%".into()));
        assert_eq!(revision, core.analysis.readiness.load(Ordering::Acquire));
        core.analysis
            .set_stems(id, StemStatus::Failed("separator unavailable".into()));
        assert!(!needs_work(&core, &tracks));
        assert!(preparation_error(&core, &tracks).is_none());
        for status in [
            Status::Failed("decode failed".into()),
            Status::MissingFile("missing audio".into()),
        ] {
            core.analysis.set(id, status);
            assert!(preparation_error(&core, &tracks).is_some());
            assert!(preparation_error(&core, &tracks[1..]).is_none());
        }
    }

    #[test]
    fn basic_completion_is_published_while_stems_remain_pending() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        core.analysis.deep_jobs.pending.lock().unwrap().insert(id);
        core.analysis.set(id, Status::Analyzing);
        core.analysis
            .set_stems(id, StemStatus::Running("Stems · Separating · 20%".into()));
        let prepared = prepare(&core, id).unwrap();
        assert_eq!(
            core.analysis.status(&prepared.track),
            Status::Ready(prepared.track.content_hash)
        );
        assert!(matches!(
            core.analysis.stem_statuses().get(&id),
            Some(StemStatus::Running(_))
        ));
        let summary = core.analysis.summary();
        assert!(summary.starts_with("3 analyzed"), "{summary}");
        assert!(summary.contains("Stems: 1 remaining"), "{summary}");
    }

    #[test]
    fn cache_hit_revalidation_does_not_flicker_ready_status() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let hash = core.library.get_track(id).unwrap().content_hash;
        // Drop the in-memory prepared entry so the next prepare revalidates
        // from SQLite, like an automix sweep past the 8-entry cache.
        core.analysis
            .prepared
            .lock()
            .expect("prepared cache")
            .retain(|p| p.track.id != id);
        let before = core.analysis.revision.load(Ordering::Acquire);
        let prepared = prepare(&core, id).unwrap();
        assert_eq!(prepared.track.content_hash, hash);
        assert_eq!(core.analysis.status(&prepared.track), Status::Ready(hash));
        assert_eq!(core.analysis.revision.load(Ordering::Acquire), before);
    }

    #[test]
    fn stem_failure_does_not_change_or_repeat_basic_analysis() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let hash = core.library.get_track(id).unwrap().content_hash;
        core.analysis
            .set_stems(id, StemStatus::Failed("separation failed".into()));
        core.analysis
            .prepared
            .lock()
            .expect("prepared cache")
            .retain(|p| p.track.id != id);
        prepare(&core, id).unwrap();
        assert!(matches!(
            core.analysis.status(&core.library.get_track(id).unwrap()),
            Status::Ready(current) if current == hash
        ));
        assert!(matches!(
            core.analysis.stem_statuses().get(&id),
            Some(StemStatus::Failed(_))
        ));
    }

    #[test]
    fn cached_analysis_does_not_recreate_a_deleted_suggestion() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let index = core.library.cues(id).unwrap()[0].index;
        core.library.clear_cue(id, index).unwrap();
        core.analysis.forget(id);
        prepare(&core, id).unwrap();
        assert!(
            core.library
                .cues(id)
                .unwrap()
                .iter()
                .all(|c| c.index != index)
        );
    }

    #[test]
    fn analysis_version_reanalysis_keeps_manual_cues_cleared_slots_and_sample_rate() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let hash = core.library.get_track(id).unwrap().content_hash;
        let auto_index = core.library.cues(id).unwrap()[0].index;
        core.library.clear_cue(id, auto_index).unwrap();
        core.library
            .set_cue(id, 5, 96_000, mixless_protocol::CueKind::In, true)
            .unwrap();
        // Simulate an older ANALYSIS_VERSION in SQLite: prepare must reanalyze
        // the audio without dropping the user's cue or recreating cleared slots.
        let mut stale = (*prepare(&core, id).unwrap().analysis).clone();
        stale.track_id = id;
        core.library
            .save_analysis(&stale, &hash, mixless_analyze::ANALYSIS_VERSION - 1)
            .unwrap();
        core.analysis.forget(id);

        // Even while begin_analysis marks the track unanalyzed for the same
        // file hash, cue_sample_rate stays available so saved cues stay visible.
        core.library.begin_analysis(id, &hash).unwrap();
        assert_eq!(core.library.cue_sample_rate(id).unwrap(), Some(48_000));

        prepare(&core, id).unwrap();
        assert!(
            core.library
                .load_analysis(id, mixless_analyze::ANALYSIS_VERSION)
                .unwrap()
                .is_some()
        );
        let cues = core.library.cues(id).unwrap();
        assert!(
            cues.iter().any(|c| c.index == 5
                && c.frame == 96_000
                && c.kind == mixless_protocol::CueKind::In
                && c.user_set),
            "manual cue lost during reanalysis: {cues:?}"
        );
        assert!(
            cues.iter().all(|c| c.index != auto_index),
            "cleared slot was recreated on ANALYSIS_VERSION bump: {cues:?}"
        );
    }

    #[test]
    fn manual_load_does_not_wait_for_the_musical_analysis_lock() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        let id = tracks[0];
        let hash = core.library.get_track(id).unwrap().content_hash;
        core.library.begin_analysis(id, &hash).unwrap();
        core.analysis.forget(id);
        let lock = core
            .analysis
            .locks
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .clone();
        let guard = lock.lock().unwrap();
        let (tx, rx) = channel();
        let worker_core = core.clone();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(load_manual(&worker_core, DeckId::A, id, || true));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(guard);
        worker.join().unwrap();
        assert!(result.unwrap().unwrap().is_some());
        assert_eq!(core.engine.snapshot().decks[0].track_id, Some(id));
        assert!(!core.library.get_track(id).unwrap().analyzed);
    }

    #[test]
    fn superseded_manual_load_cannot_publish_after_decode() {
        let (_dir, core, tracks) = crate::automix::tests::fixture();
        load_manual(&core, DeckId::A, tracks[0], || true).unwrap();
        let checks = std::sync::atomic::AtomicUsize::new(0);
        assert!(
            load_manual(&core, DeckId::A, tracks[1], || checks
                .fetch_add(1, Ordering::Relaxed)
                == 0)
            .unwrap()
            .is_none()
        );
        assert_eq!(core.engine.snapshot().decks[0].track_id, Some(tracks[0]));
        load_manual(&core, DeckId::B, tracks[2], || true).unwrap();
        assert_eq!(core.engine.snapshot().decks[1].track_id, Some(tracks[2]));
    }
}
