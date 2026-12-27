//! Playlist selection and cancellable deck preparation.
use super::*;

impl UiState {
    pub fn select_playlist(&mut self, id: Option<i64>) {
        self.library_refresh.initial = false;
        self.track_menu = None;
        if self.automix_active
            && self.playlist_sel != id
            && self.core.settings.get().automix_follow_playlist
        {
            self.automix_playlist = id;
            // Retry only once the newly selected source has finished loading.
            self.automix_tracks.clear();
            self.select_automix_order_source(id);
        }
        self.playlist_sel = id;
        if !self.automix_active {
            self.select_automix_order_source(id);
        }
        if let Err(error) = self.core.settings.update(|s| {
            s.last_playlist = id;
            s.library_selection_saved = true;
        }) {
            self.error = error.into();
        }
        self.track_sel = None;
        self.track_sel_entry = None;
        self.midi_track_cursor = None;
        self.tracks = Arc::new(Vec::new());
        self.playlist_imports.clear();
        self.track_scroll
            .scroll_to_item_strict(0, gpui::ScrollStrategy::Top);
        self.refresh_tracks();
    }

    pub fn load_deck(&mut self, deck: DeckId, track_id: TrackId) {
        self.sync_request = None;
        if self.automix_active {
            self.automix_epoch.fetch_add(1, Ordering::AcqRel);
            self.automix_rx = None;
            self.automix_plan = None;
            self.automix_retry = Some(std::time::Instant::now());
            self.dispatch(Command::StopAutomix);
        }
        let index = deck.index();
        self.pending_play[index] = false;
        let generation = self.deck_load_epoch[index].fetch_add(1, Ordering::AcqRel) + 1;
        let epoch = self.deck_load_epoch.clone();
        let core = self.core.clone();
        let (tx, rx) = channel();
        let (grid_tx, grid_rx) = channel();
        self.deck_load_rx[index] = Some(rx);
        self.core.controller_loading[index].store(true, Ordering::Release);
        self.deck_loading[index] = Some(
            self.tracks
                .iter()
                .find(|t| t.id == track_id)
                .map_or_else(|| "Track".into(), |t| t.title.clone()),
        );
        self.grid_rx[index] = Some(grid_rx);
        self.error = "".into();
        std::thread::spawn(move || {
            let active = || epoch[index].load(Ordering::Acquire) == generation;
            let loaded_hash = match crate::analysis::load_manual(&core, deck, track_id, &active) {
                Ok(Some(hash)) => {
                    let _ = tx.send(Ok(()));
                    core.wake_ui();
                    hash
                }
                Ok(None) => return,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    core.wake_ui();
                    return;
                }
            };
            let grid = (|| {
                let prepared = crate::analysis::prepare(&core, track_id)?;
                let _commit = core
                    .automix_commit
                    .lock()
                    .map_err(|_| "Deck load lock poisoned")?;
                if !active() || prepared.six != core.six_stems() {
                    return Err("Load replaced".into());
                }
                let revision_matches = core
                    .analysis
                    .playback_hash_matches(deck, &prepared.track.content_hash);
                if !revision_matches && prepared.track.content_hash != loaded_hash {
                    return Err("File changed after loading; reload the track".into());
                }
                let already_spectral = core.engine.deck_waveform(deck).is_some_and(|current| {
                    current.columns == prepared.wave.columns && !current.peak_pos.is_empty()
                });
                if !already_spectral {
                    core.engine
                        .set_waveform(deck, track_id, prepared.wave.clone());
                }
                if prepared.analysis.tempo.beats.len() >= 2 {
                    core.engine
                        .set_beat_grid(deck, track_id, prepared.analysis.tempo.clone())
                        .map_err(|e| e.to_string())?;
                }
                core.engine
                    .set_bpm(deck, prepared.analysis.tempo.global_bpm);
                let mut present = [false; 8];
                for cue in core
                    .library
                    .cues_for(track_id, prepared.six)
                    .map_err(|e| e.to_string())?
                {
                    if (cue.index as usize) < 8 {
                        present[cue.index as usize] = true;
                    }
                    core.engine.set_cue_frame(deck, cue.index, cue.frame);
                    let _ = core.engine.dispatch(mixless_protocol::Command::SetCueKind {
                        track_id,
                        index: cue.index,
                        kind: if cue.user_set {
                            cue.kind
                        } else {
                            mixless_protocol::CueKind::Hot
                        },
                    });
                }
                for (slot, keep) in present.into_iter().enumerate() {
                    if !keep {
                        let _ = core.engine.dispatch(mixless_protocol::Command::ClearCue {
                            deck,
                            index: slot as u8,
                        });
                    }
                }
                core.analysis.loaded.lock().expect("loaded analysis")[index] =
                    Some(prepared.clone());
                Ok(prepared.analysis.tempo.clone())
            })();
            if active() {
                let _ = grid_tx.send(grid);
                core.wake_ui();
                crate::analysis::attach_stems(&core, deck, track_id, &loaded_hash);
                core.wake_ui();
                crate::analysis::promote_deep(&core, track_id);
            }
        });
    }
}
