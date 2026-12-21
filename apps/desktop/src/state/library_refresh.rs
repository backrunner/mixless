//! Coalesced library reads. No SQLite waits in a display frame or pointer handler.
use super::*;

struct LibraryRows {
    selection: Option<i64>,
    mix_selection: Option<i64>,
    mix_tracks: Vec<TrackId>,
    order_revision: u64,
    tracks: Vec<Track>,
    playlists: Vec<mixless_library::PlaylistSummary>,
    imports: Vec<mixless_library::ImportItem>,
}

#[cfg(test)]
#[path = "library_refresh/tests.rs"]
mod tests;

pub(super) struct LibraryRefresh {
    rx: Option<Receiver<Result<LibraryRows, String>>>,
    again: bool,
    pub initial: bool,
}
impl Default for LibraryRefresh {
    fn default() -> Self {
        Self {
            rx: None,
            again: false,
            initial: true,
        }
    }
}

impl UiState {
    pub fn refresh_playlists(&mut self) {
        self.refresh_tracks();
    }

    pub fn refresh_tracks(&mut self) {
        self.artwork_fetch.refresh();
        self.album_fetch.refresh();
        if self.library_refresh.rx.is_some() {
            self.library_refresh.again = true;
            return;
        }
        let selection = self.playlist_sel;
        let mix_selection = self.mix_playlist();
        let order_revision = self.library_order.revision;
        let core = self.core.clone();
        let (tx, rx) = channel();
        self.library_refresh.rx = Some(rx);
        std::thread::spawn(move || {
            let result = (|| {
                let playlists = core.library.list_playlists().map_err(|e| e.to_string())?;
                let (tracks, imports) = match selection {
                    Some(id) => core.library.playlist_content(PlaylistId(id)),
                    None => core
                        .library
                        .list_tracks()
                        .map(|tracks| (tracks, Vec::new())),
                }
                .map_err(|e| e.to_string())?;
                let mix_tracks = if mix_selection == selection {
                    tracks.iter().map(|track| track.id).collect()
                } else {
                    match mix_selection {
                        Some(id) => core.library.playlist_tracks(PlaylistId(id)),
                        None => core.library.list_tracks(),
                    }
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|track| track.id)
                    .collect()
                };
                Ok(LibraryRows {
                    selection,
                    mix_selection,
                    mix_tracks,
                    order_revision,
                    tracks,
                    playlists,
                    imports,
                })
            })();
            let _ = tx.send(result);
        });
    }

    pub(super) fn poll_library(&mut self) -> bool {
        let Some(rx) = self.library_refresh.rx.take() else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(mut rows)) => {
                self.playlists = Arc::new(rows.playlists);
                if self.library_refresh.initial {
                    self.library_refresh.initial = false;
                    let saved = self.core.settings.get();
                    if !saved.library_selection_saved {
                        if let Some(id) = self.playlists.first().map(|pl| pl.id) {
                            self.select_playlist(Some(id));
                        }
                    } else if saved
                        .last_playlist
                        .is_some_and(|id| !self.playlists.iter().any(|pl| pl.id == id))
                    {
                        self.select_playlist(None);
                    }
                }
                if rows.mix_selection == self.mix_playlist()
                    && rows.order_revision == self.library_order.revision
                    && !self.library_order.is_pending()
                {
                    self.prepare_mix_playlist(rows.mix_tracks);
                } else {
                    self.library_refresh.again = true;
                }
                if rows.selection == self.playlist_sel
                    && rows.order_revision == self.library_order.revision
                    && !self.library_order.is_pending()
                {
                    // Analysis can finish after this query starts. Do not
                    // replace fresh row metadata with an older query result.
                    if let Ok(latest) = self.core.analysis.latest.lock() {
                        for track in &mut rows.tracks {
                            if let Some(updated) = latest.get(&track.id).filter(|updated| {
                                (!track.analyzed || self.core.six_stems())
                                    && (track.content_hash.is_empty()
                                        || track.content_hash == updated.content_hash)
                            }) {
                                if self.core.six_stems() && !track.content_hash.is_empty() {
                                    track.analyzed = updated.analyzed;
                                    track.bpm = updated.bpm;
                                    track.key = updated.key.clone();
                                    track.camelot = updated.camelot.clone();
                                    track.duration_ms = updated.duration_ms;
                                } else {
                                    *track = updated.clone();
                                }
                            }
                        }
                    }
                    crate::analysis::schedule(&self.core, &rows.tracks);
                    self.tracks = Arc::new(rows.tracks);
                    self.playlist_imports = rows.imports;
                } else {
                    self.library_refresh.again = true;
                }
            }
            Ok(Err(error)) => self.error = error.into(),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.library_refresh.rx = Some(rx);
                return false;
            }
            Err(_) => self.error = "Library refresh failed".into(),
        }
        if std::mem::take(&mut self.library_refresh.again) {
            self.refresh_tracks();
        }
        true
    }
}
