//! Six-stem analysis is a sibling of the original, including basic-only
//! preparations. A single recording retains its manual cues, identity and waveform.
//! Replacing or clearing either analysis never reweights the other.
use super::*;

// Basic analysis can exist before separation in either partition. Once
// measured stems exist, a crossed payload must never overwrite a valid row
// or reach the planner through a cached record or a playlist package.
fn check(a: &TrackAnalysis, six: bool) -> Result<(), LibraryError> {
    if a.stems.as_ref().is_some_and(|s| s.six_lanes() != six) {
        return Err(LibraryError::StemLayout);
    }
    Ok(())
}

pub(super) fn encode(a: &TrackAnalysis, six: bool) -> Result<String, LibraryError> {
    check(a, six)?;
    Ok(serde_json::to_string(a)?)
}

pub(super) fn decode(payload: &str, six: bool) -> Result<TrackAnalysis, LibraryError> {
    let analysis = serde_json::from_str(payload)?;
    check(&analysis, six)?;
    Ok(analysis)
}

impl Library {
    pub fn load_analysis_for(
        &self,
        id: TrackId,
        version: u32,
        six: bool,
    ) -> Result<Option<TrackAnalysis>, LibraryError> {
        if !six {
            return self.load_analysis(id, version);
        }
        let payload: Option<String> = self
            .conn
            .lock()
            .expect("library mutex")
            .query_row(
                "SELECT a.payload FROM track_analysis_six a JOIN tracks t ON t.id=a.track_id
                WHERE a.track_id=?1 AND a.version=?2 AND a.content_hash=t.content_hash",
                params![id.0, version],
                |r| r.get(0),
            )
            .optional()?;
        payload.map(|s| decode(&s, true)).transpose()
    }

    pub fn finish_analysis_for(
        &self,
        a: &TrackAnalysis,
        hash: &str,
        version: u32,
        six: bool,
    ) -> Result<(), LibraryError> {
        if !six {
            return self.finish_analysis(a, hash, version);
        }
        let payload = encode(a, true)?;
        // The legacy tracks.analyzed, bpm, key and camelot columns are
        // owned by four-stem analysis. Display six-stem metadata from its
        // own payload, including when the song is new or four was cleared.
        let conn = self.conn.lock().expect("library mutex");
        let id = a.track_id.0;
        let changed=conn.execute(
            "INSERT INTO track_analysis_six(track_id,content_hash,version,payload)
             SELECT id,content_hash,?3,?4 FROM tracks WHERE id=?1 AND content_hash=?2
             ON CONFLICT(track_id) DO UPDATE SET content_hash=excluded.content_hash,version=excluded.version,payload=excluded.payload",
            params![id,hash,version,payload])?;
        if changed != 1 {
            return Err(LibraryError::NotFound);
        }
        Ok(())
    }

    pub fn reset_analysis_for(
        &self,
        id: TrackId,
        clear_cues: bool,
        six: bool,
    ) -> Result<(), LibraryError> {
        if !six {
            return self.reset_analysis(id, clear_cues);
        }
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM track_analysis_six WHERE track_id=?1", [id.0])?;
        tx.execute("DELETE FROM cue_versions_six WHERE track_id=?1", [id.0])?;
        if clear_cues {
            tx.execute("DELETE FROM cues WHERE track_id=?1 AND user_set=1", [id.0])?;
        }
        tx.commit()?;
        Ok(())
    }
}
