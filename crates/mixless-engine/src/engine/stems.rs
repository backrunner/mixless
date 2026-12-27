//! Host publication only; the callback retains the last immutable source on contention.
use super::*;

pub(super) struct PreparedStems {
    pub source: Arc<AudioBuffer>,
    pub audio: Arc<crate::StemBuffer>,
}

// The number of lanes is enough for legacy and untagged sources. A tagged
// six-stem source also needs its checkpoint in the same atomic publication.
impl PreparedStems {
    fn status(&self) -> u8 {
        use mixless_protocol::StemModel;
        match self.audio.six_stem_model() {
            Some(StemModel::DeFormerM) => b'M',
            Some(StemModel::DeFormerS) => b'S',
            _ => self.audio.lanes() as u8,
        }
    }
}

impl Engine {
    /// Switch both decks atomically with respect to plan/PCM publication.
    /// Keep dry buffers, transport, grid and cues. Audio is never stopped here.
    pub fn try_select_stem_layout(&self, six: bool) -> bool {
        let Ok(_gate) = self.shared.automation.control.try_lock() else {
            return false;
        };
        let next = if six { 6 } else { 4 };
        if self.shared.stem_layout.load(Ordering::Acquire) == next {
            return true;
        }
        if self.shared.automation.enabled.load(Ordering::Acquire)
            || self
                .shared
                .decks
                .iter()
                .any(|d| d.playing.load(Ordering::Acquire))
        {
            return false;
        }
        self.shared.stem_layout.store(next, Ordering::Release);
        for deck in [DeckId::A, DeckId::B] {
            self.clear_stems(deck);
        }
        true
    }

    pub fn stem_source(&self, deck: DeckId, id: TrackId) -> Option<Arc<AudioBuffer>> {
        let slot = &self.shared.decks[deck.index()];
        let buffer = slot.buffer.lock().ok()?;
        (slot.track_id.load(Ordering::Acquire) == id.0 as u64)
            .then(|| buffer.clone())
            .flatten()
    }
    /// The source identity, dimensions and finite samples are checked off callback.
    pub fn attach_stems(
        &self,
        deck: DeckId,
        id: TrackId,
        source: &Arc<AudioBuffer>,
        audio: Arc<crate::StemBuffer>,
    ) -> Result<bool, EngineError> {
        if source.frames != audio.frames || source.sample_rate != audio.sample_rate {
            return Err(EngineError::Protocol("Stem source alignment mismatch"));
        }
        let _control = self
            .shared
            .automation
            .control
            .lock()
            .expect("publish stems");
        let layout = self.shared.stem_layout.load(Ordering::Acquire);
        if layout != 0 && (layout == 6) != audio.has_six() {
            return Ok(false);
        }
        let slot = &self.shared.decks[deck.index()];
        let buffer = slot
            .buffer
            .lock()
            .map_err(|_| EngineError::Protocol("source lock poisoned"))?;
        if slot.track_id.load(Ordering::Acquire) != id.0 as u64
            || buffer.as_ref().is_none_or(|b| !Arc::ptr_eq(b, source))
        {
            return Ok(false);
        }
        let mut current = slot
            .stems
            .lock()
            .map_err(|_| EngineError::Protocol("stem publication lock poisoned"))?;
        if let Some(s) = current
            .as_ref()
            .filter(|s| Arc::ptr_eq(&s.source, source) && s.audio.lanes() >= audio.lanes())
        {
            // Repair may rebuild the same recording with the other DeFormer
            // checkpoint. Equal lane counts alone cannot establish identity.
            let changed = s
                .audio
                .six_stem_model()
                .zip(audio.six_stem_model())
                .is_some_and(|(old, new)| old != new);
            if !changed {
                return Ok(true);
            }
            // The host will retry when idle. This check shares the gate with
            // PlayPause and plan commits, including a paused transition.
            if slot.playing.load(Ordering::Acquire)
                || self.shared.automation.enabled.load(Ordering::Acquire)
            {
                return Ok(false);
            }
        }
        let next = Arc::new(PreparedStems {
            source: source.clone(),
            audio,
        });
        // Late stem upgrades change the rendered signal. Retire the old
        // measurement without cancelling the musical plan. A prepared
        // replacement can still publish after its exact stems are attached:
        // commit verifies those identities under this same gate.
        self.shared
            .automation
            .gain_cancelled
            .store(true, Ordering::Release);
        let status = next.status();
        let old = current.replace(next);
        slot.stem_status.store(status, Ordering::Release);
        drop(current);
        drop(buffer);
        drop(_control);
        // Reclaim large retired PCM buffers outside the publication gate.
        self.retire_stems(old);
        Ok(true)
    }
    pub fn stems_ready(&self, deck: DeckId) -> bool {
        self.shared.decks[deck.index()].stems_ready()
    }
    pub fn six_stems_ready(&self, deck: DeckId) -> bool {
        self.shared.decks[deck.index()].stem_lanes() == 6
    }
    pub fn four_stems_ready(&self, deck: DeckId) -> bool {
        self.shared.decks[deck.index()].four_stems_ready()
    }
    /// Host housekeeping after switching mixers. The callback keeps its
    /// previous sources until the next block. A cold fallback may have no
    /// new stem attachment to trigger the usual retirement pass.
    pub fn reclaim_retired_stems(&self) {
        self.retire_stems(None);
    }
    fn retire_stems(&self, old: Option<Arc<PreparedStems>>) {
        let mut retired = self.retired_stems.lock().expect("retired stems");
        retired.retain(|s| Arc::strong_count(s) > 1);
        if let Some(old) = old {
            retired.push(old);
        }
    }
    pub(super) fn clear_stems(&self, deck: DeckId) {
        let slot = &self.shared.decks[deck.index()];
        slot.stem_status.store(0, Ordering::Release);
        self.retire_stems(slot.stems.lock().expect("stems").take());
        for mute in &slot.stem_muted {
            mute.store(false, Ordering::Relaxed);
        }
        for eq in slot.stem_eq_centi.iter().flatten() {
            eq.store(0, Ordering::Relaxed);
        }
        for gain in &slot.stem_gain {
            gain.store(1000, Ordering::Relaxed);
        }
        for gain in &slot.stem_stretch_gain {
            gain.store(1000, Ordering::Relaxed);
        }
        slot.stem_stretch_active.store(false, Ordering::Release);
    }
}
impl DeckSlot {
    pub(super) fn four_stems_ready(&self) -> bool {
        self.stem_lanes() >= 4
    }
    pub(super) fn stems_ready(&self) -> bool {
        self.stem_lanes() >= 3
    }
    pub(super) fn stem_lanes(&self) -> usize {
        self.stem_origin().0
    }
    pub(super) fn stem_origin(&self) -> (usize, Option<mixless_protocol::StemModel>) {
        use mixless_protocol::StemModel;
        // A busy PCM mutex means the callback is reading it, not that the
        // deck lost its stems. Publication and clear run under the host gate.
        match self.stem_status.load(Ordering::Acquire) {
            b'M' => (6, Some(StemModel::DeFormerM)),
            b'S' => (6, Some(StemModel::DeFormerS)),
            count => (usize::from(count), None),
        }
    }
}
