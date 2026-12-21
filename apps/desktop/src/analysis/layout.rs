//! A mode switch changes analysis, scheduling and deck routing together.
//! Model jobs hold an immutable Processor handle; an old job can only ever
//! finish in its own cache and cannot publish into a new generation.
use super::*;
use mixless_stems::{Processor, StemModel};
use std::sync::atomic::{AtomicBool, AtomicU8};

#[derive(Default)]
pub(super) struct Layout {
    // Serialize short metadata publications with invalidation. Never keep
    // this guard across PCM decoding, inference or a deck commit.
    pub(super) publish: Mutex<()>,
    current: AtomicU8,
    pending: AtomicU8,
    pub(super) repairs: AtomicU8,
    changing: AtomicBool,
}

impl Layout {
    pub(super) fn six(&self) -> bool {
        decode(self.current.load(Ordering::Acquire)).six()
    }
}

#[cfg(test)]
impl Layout {
    pub(super) fn set_for_test(&self, model: StemModel) {
        self.current.store(code(model), Ordering::Release);
    }
}
fn code(m: StemModel) -> u8 {
    match m {
        StemModel::Four => 1,
        StemModel::DeFormerM => 2,
        StemModel::DeFormerS => 3,
    }
}
fn decode(v: u8) -> StemModel {
    match v {
        2 => StemModel::DeFormerM,
        3 => StemModel::DeFormerS,
        _ => StemModel::Four,
    }
}
fn resolve_with_capacity(
    six: bool,
    preferred: crate::settings::SixStemModel,
    allowed: StemModel,
) -> StemModel {
    if !six {
        return StemModel::Four;
    }
    match (preferred, allowed) {
        (crate::settings::SixStemModel::DeFormerM, StemModel::DeFormerM) => StemModel::DeFormerM,
        (_, StemModel::DeFormerM | StemModel::DeFormerS) => StemModel::DeFormerS,
        (_, StemModel::Four) => StemModel::Four,
    }
}

fn resolve(six: bool, preferred: crate::settings::SixStemModel) -> StemModel {
    if !six {
        return StemModel::Four;
    }
    resolve_with_capacity(true, preferred, mixless_stems::recommendation(240.))
}

impl PreparedTrack {
    /// A plan derived from independent Keys/SFX measurements must never
    /// drive the older four-lane signal, including during a late upgrade.
    pub(crate) fn supports_stems(&self, bass: bool, six: bool) -> bool {
        if !self.six {
            return bass && !six;
        }
        bass && six
            && self
                .analysis
                .stems
                .as_ref()
                .is_some_and(|s| s.version == mixless_stems::six::VERSION)
    }

    pub(crate) fn check_stem_capacity(&self) -> mixless_stems::Result<()> {
        if !self.six {
            return Ok(());
        }
        let frames = f64::from(self.analysis.duration_sec) * f64::from(self.analysis.sample_rate);
        mixless_stems::six::check_playback_capacity(frames.round() as u64)
    }

    pub(crate) fn stem_reader(&self, core: &AppCore) -> Option<mixless_stems::Processor> {
        let processor = core.stem_processor()?;
        if self.six != processor.model().six() {
            return None;
        }
        processor.for_evidence(self.analysis.stems.as_ref())
    }

    pub(super) fn same_origin(&self, model: Option<mixless_protocol::StemModel>) -> bool {
        !self.six
            || model.is_some_and(|m| {
                m.six()
                    && self
                        .analysis
                        .stems
                        .as_ref()
                        .is_some_and(|s| s.separator_sha256 == m.artifact().sha256)
            })
    }

    pub(crate) fn deck_stems_ready(&self, d: &mixless_protocol::DeckSnapshot) -> bool {
        d.track_id == Some(self.track.id)
            && d.stems_ready
            && self.supports_stems(d.bass_ready, d.six_stems_ready)
            && self.same_origin(d.six_stem_model)
    }

    /// A drum pull can also play on legacy three-lane audio. Six-stem
    /// gestures require the exact checkpoint, just like the transition.
    pub(crate) fn performance_stems_ready(&self, d: &mixless_protocol::DeckSnapshot) -> bool {
        if self.six {
            self.deck_stems_ready(d)
        } else {
            d.track_id == Some(self.track.id) && d.stems_ready && !d.six_stems_ready
        }
    }
}

impl AppCore {
    #[cfg(test)]
    pub(crate) fn force_six_for_test(&self) {
        self.analysis.layout.set_for_test(StemModel::DeFormerM);
    }

    pub(crate) fn init_stem_mode(&self, six: bool) {
        let model = resolve(six, self.settings.get().six_stem_model);
        self.analysis
            .layout
            .current
            .store(code(model), Ordering::Release);
        self.engine.try_select_stem_layout(model.six());
    }
    pub(crate) fn stem_model(&self) -> StemModel {
        decode(self.analysis.layout.current.load(Ordering::Acquire))
    }
    pub(crate) fn six_stems(&self) -> bool {
        self.stem_model().six()
    }
    pub(crate) fn stem_processor(&self) -> Option<Processor> {
        self.stems.as_ref().map(|p| p.select(self.stem_model()))
    }
    pub(crate) fn pending_stem_model(&self) -> Option<StemModel> {
        let value = self.analysis.layout.pending.load(Ordering::Acquire);
        (value != 0).then(|| decode(value))
    }
    pub(crate) fn request_stem_mode(&self, six: bool) {
        self.request_stem_model(resolve(six, self.settings.get().six_stem_model));
    }

    pub(super) fn request_stem_model(&self, next: StemModel) {
        let _publish = self.analysis.layout.publish.lock().expect("stem layout");
        let pending = if self.stem_model() == next {
            0
        } else {
            code(next)
        };
        let previous = self.analysis.layout.pending.swap(pending, Ordering::AcqRel);
        drop(_publish);
        if previous != 0 && pending == 0 {
            self.analysis.deep_jobs.resume();
        }
    }

    pub(crate) fn lower_stem_model(&self, was: StemModel, to: StemModel) -> bool {
        let _publish = self.analysis.layout.publish.lock().expect("stem layout");
        if self.pending_stem_model().is_some() || self.stem_model() != was {
            return false;
        }
        if to.six() && was == StemModel::DeFormerM && to == StemModel::DeFormerS {
            // The two checkpoints have the same lane contract. Keep M
            // playback and its exact evidence for already analysed songs.
            return self
                .analysis
                .layout
                .current
                .compare_exchange(code(was), code(to), Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        }
        if !to.six() && was.six() {
            let _ = self.analysis.layout.pending.compare_exchange(
                0,
                code(to),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            self.analysis.revision.fetch_add(1, Ordering::Release);
        }
        false
    }

    pub(crate) fn poll_stem_mode(self: &Arc<Self>) {
        let layout = &self.analysis.layout;
        if (layout.pending.load(Ordering::Acquire) == 0
            && layout.repairs.load(Ordering::Acquire) == 0)
            || layout.changing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let core = self.clone();
        std::thread::spawn(move || {
            apply(&core);
            stems::retry_repairs(&core);
            core.analysis
                .layout
                .changing
                .store(false, Ordering::Release);
        });
    }
}

fn apply(core: &Arc<AppCore>) {
    let jobs = &core.analysis;
    let layout = &jobs.layout;
    let Some(next) = core.pending_stem_model() else {
        return;
    };
    let previous;
    let mut requested;
    {
        let Ok(_commit) = core.automix_commit.lock() else {
            return;
        };
        let _publish = layout.publish.lock().expect("stem layout");
        previous = core.stem_model();
        if core.pending_stem_model() != Some(next)
            || !core.engine.try_select_stem_layout(next.six())
        {
            return;
        }
        layout.current.store(code(next), Ordering::Release);
        let _ = layout
            .pending
            .compare_exchange(code(next), 0, Ordering::AcqRel, Ordering::Acquire);
        if previous.six() == next.six() {
            jobs.revision.fetch_add(1, Ordering::Release);
            drop(_publish);
            drop(_commit);
            jobs.deep_jobs.resume();
            if previous != next
                && let Some(p) = &core.stems
            {
                p.select(previous).release_models();
            }
            return;
        }
        for epoch in jobs.epochs.lock().expect("analysis epochs").values() {
            epoch.fetch_add(1, Ordering::AcqRel);
        }
        requested = jobs.deep_jobs.clear_queued();
        jobs.prepared.lock().expect("prepared cache").clear();
        *jobs.loaded.lock().expect("loaded decks") = Default::default();
        let mut states = jobs.states.lock().expect("analysis states");
        requested.extend(states.drain().map(|(id, _)| id));
        drop(states);
        jobs.stem_states.lock().expect("stem states").clear();
        jobs.latest.lock().expect("analysis metadata").clear();
        jobs.updates.lock().expect("analysis updates").clear();
        jobs.revision.fetch_add(1, Ordering::Release);
        jobs.content_revision.fetch_add(1, Ordering::Release);
        core.mix_preparation.reset_stem_plans();
    }
    if let Some(p) = core.stems.as_ref() {
        p.select(previous).release_models();
    }
    core.engine.reclaim_retired_stems();
    // Refresh loaded source evidence before the rest of the library, without
    // seeking, replacing dry audio, clearing cues or touching the transport.
    for deck in [DeckId::A, DeckId::B] {
        if let Some(id) = core.engine.snapshot().deck(deck).track_id
            && let Ok(p) = prepare(core, id)
        {
            let _ = reanalysis::update_loaded(core, &p, true);
            stems::attach_stems(core, deck, id, &p.track.content_hash);
            deep::promote(core, id);
        }
    }
    // A switch is not a bulk import. Respect the current preparation scope.
    if !requested.is_empty()
        && let Ok(mut tracks) = core.library.list_tracks()
    {
        tracks.retain(|t| requested.contains(&t.id));
        schedule(core, &tracks);
    }
    crate::automix::refresh_previews(core);
    // The audio thread may have observed the switch during deck reload.
    core.engine.reclaim_retired_stems();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_analyze::ANALYSIS_VERSION;
    use mixless_protocol::Command;

    #[test]
    fn mode_changes_are_deferred_and_restore_original_analysis() {
        let (_dir, core, ids) = crate::automix::tests::fixture();
        let id = ids[0];
        let deck = DeckId::A;
        core.init_stem_mode(false);
        let four = prepare(&core, id).unwrap();
        let original = core
            .library
            .load_analysis(id, ANALYSIS_VERSION)
            .unwrap()
            .unwrap();
        assert!(!four.six);
        load(&core, deck, id, || true).unwrap();
        let stale = ready_load(&core, ids[1]).unwrap();
        core.engine.dispatch(Command::PlayPause { deck }).unwrap();
        core.analysis
            .layout
            .pending
            .store(code(StemModel::DeFormerM), Ordering::Release);
        apply(&core);
        assert_eq!(core.stem_model(), StemModel::Four);
        assert!(core.engine.snapshot().deck(deck).playing);
        core.engine.dispatch(Command::PlayPause { deck }).unwrap();
        apply(&core);
        assert_eq!(core.stem_model(), StemModel::DeFormerM);
        assert!(core.pending_stem_model().is_none());
        assert!(!publish_load(&core, deck, stale, || true).unwrap());
        let six = prepare(&core, id).unwrap();
        assert!(six.six);
        assert_eq!(core.engine.snapshot().deck(deck).track_id, Some(id));
        assert!(
            core.analysis.loaded.lock().unwrap()[0]
                .as_ref()
                .unwrap()
                .six
        );
        let mut different = (*six.analysis).clone();
        different.key = Some("Six-only key".into());
        core.library
            .finish_analysis_for(&different, &six.track.content_hash, ANALYSIS_VERSION, true)
            .unwrap();
        // A cold return to four stems has no replacement PCM to trigger
        // retirement. The switch itself must release detached lanes.
        let source = core.engine.stem_source(deck, id).unwrap();
        let zero = || vec![0.; source.samples.len()];
        let lanes = Arc::new(
            mixless_engine::StemBuffer::six(
                source.sample_rate,
                zero(),
                zero(),
                zero(),
                zero(),
                zero(),
            )
            .unwrap()
            .with_origin(StemModel::DeFormerM),
        );
        let retired = Arc::downgrade(&lanes);
        assert!(core.engine.attach_stems(deck, id, &source, lanes).unwrap());
        core.request_stem_mode(false);
        apply(&core);
        assert_eq!(retired.strong_count(), 0);
        assert!(Arc::ptr_eq(
            &source,
            &core.engine.stem_source(deck, id).unwrap()
        ));
        let restored = prepare(&core, id).unwrap();
        assert!(!restored.six);
        assert_eq!(
            hash_analysis(&restored.analysis).unwrap(),
            hash_analysis(&original).unwrap()
        );
        assert!(
            !core.analysis.loaded.lock().unwrap()[0]
                .as_ref()
                .unwrap()
                .six
        );
        assert_eq!(
            core.library
                .load_analysis_for(id, ANALYSIS_VERSION, true)
                .unwrap()
                .unwrap()
                .key,
            different.key
        );
        core.library.reset_analysis_for(id, false, true).unwrap();
        assert!(
            core.library
                .load_analysis_for(id, ANALYSIS_VERSION, true)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            hash_analysis(
                &core
                    .library
                    .load_analysis(id, ANALYSIS_VERSION)
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            hash_analysis(&original).unwrap()
        );
    }

    #[test]
    fn prepared_six_survives_clearing_the_inactive_four_analysis() {
        let (_dir, core, ids) = crate::automix::tests::fixture();
        let id = ids[0];
        let original = core.library.get_track(id).unwrap();
        core.analysis
            .layout
            .pending
            .store(code(StemModel::DeFormerM), Ordering::Release);
        apply(&core);
        let six = prepare(&core, id).unwrap();
        core.library.clear_analysis(None).unwrap();
        core.analysis.forget(id);
        let restored = prepare(&core, id).unwrap();
        assert!(restored.six && restored.track.analyzed);
        assert_eq!(
            hash_analysis(&restored.analysis).unwrap(),
            hash_analysis(&six.analysis).unwrap()
        );
        let source = core.library.get_track(id).unwrap();
        assert!(!source.analyzed);
        assert!(matches!(core.analysis.status(&source), Status::Ready(_)));
        assert_eq!(source.content_hash, original.content_hash);
    }

    #[test]
    fn drum_gestures_accept_legacy_decks_but_require_the_matching_six_stem_audio() {
        use StemModel::{DeFormerM, DeFormerS};
        use mixless_protocol::{DeckSnapshot, StemAnalysis};
        let (_dir, core, ids) = crate::automix::tests::fixture();
        let mut track = prepare(&core, ids[0]).unwrap();
        let mut deck = DeckSnapshot {
            track_id: Some(ids[0]),
            stems_ready: true,
            ..DeckSnapshot::default()
        };
        assert!(track.performance_stems_ready(&deck));
        assert!(!track.deck_stems_ready(&deck));
        deck.bass_ready = true;
        deck.six_stems_ready = true;
        deck.six_stem_model = Some(DeFormerM);
        assert!(!track.performance_stems_ready(&deck));
        track.six = true;
        assert!(!track.performance_stems_ready(&deck));
        let t = Arc::make_mut(&mut track.analysis);
        t.stems = Some(StemAnalysis {
            version: StemAnalysis::SIX_VERSION,
            separator_sha256: DeFormerM.artifact().sha256.into(),
            notes_sha256: mixless_protocol::STEM_NOTES.sha256.into(),
            duration_sec: t.duration_sec,
            residual_rms: 0.,
            frames: Vec::new(),
            notes: Vec::new(),
        });
        assert!(track.performance_stems_ready(&deck));
        deck.six_stem_model = Some(DeFormerS);
        assert!(!track.performance_stems_ready(&deck));
        deck.six_stem_model = None;
        assert!(!track.performance_stems_ready(&deck));
        deck.six_stem_model = Some(DeFormerM);
        deck.track_id = Some(ids[1]);
        assert!(!track.performance_stems_ready(&deck));
    }

    #[test]
    fn only_the_active_variant_can_downgrade_and_a_user_request_wins() {
        use StemModel::*;
        let (_dir, core, _) = crate::automix::tests::fixture();
        core.force_six_for_test();
        assert!(core.lower_stem_model(DeFormerM, DeFormerS));
        assert_eq!(core.stem_model(), DeFormerS);
        assert!(!core.lower_stem_model(DeFormerM, Four));
        assert!(core.pending_stem_model().is_none());
        assert!(!core.lower_stem_model(DeFormerS, Four));
        assert_eq!(core.pending_stem_model(), Some(Four));
        apply(&core);
        assert_eq!(core.stem_model(), Four);
        core.force_six_for_test();
        core.request_stem_mode(false);
        assert!(!core.lower_stem_model(DeFormerM, DeFormerS));
        assert_eq!(core.pending_stem_model(), Some(Four));
    }

    #[test]
    fn six_stem_resolution_defaults_to_small_and_honors_explicit_m_when_supported() {
        use crate::settings::SixStemModel;
        use StemModel::*;
        assert_eq!(
            resolve_with_capacity(false, SixStemModel::DeFormerM, DeFormerM),
            Four
        );
        assert_eq!(
            resolve_with_capacity(true, SixStemModel::DeFormerS, DeFormerM),
            DeFormerS
        );
        assert_eq!(
            resolve_with_capacity(true, SixStemModel::DeFormerM, DeFormerM),
            DeFormerM
        );
        assert_eq!(
            resolve_with_capacity(true, SixStemModel::DeFormerM, DeFormerS),
            DeFormerS
        );
        assert_eq!(
            resolve_with_capacity(true, SixStemModel::DeFormerM, Four),
            Four
        );
    }
}
