use super::*;
/// Stored automatic cue layout, independent of the musical analysis version.
pub const AUTO_CUE_VERSION: u32 = 1;
// User cues follow the source. Each planner exclusively sees its own
// automatically generated markers and its own cleared slots.
pub(super) fn read(
    conn: &rusqlite::Connection,
    id: TrackId,
    six: bool,
) -> Result<Vec<Cue>, LibraryError> {
    let sql = if six {
        "SELECT idx,frame,kind,1 FROM cues WHERE track_id=?1 AND user_set=1
         UNION ALL SELECT idx,frame,kind,0 FROM cues_six s WHERE track_id=?1 AND NOT EXISTS
            (SELECT 1 FROM cues c WHERE c.track_id=?1 AND c.idx=s.idx AND c.user_set=1)
         ORDER BY idx"
    } else {
        "SELECT idx,frame,kind,user_set FROM cues WHERE track_id=?1 ORDER BY idx"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([id.0], |row| {
        Ok(Cue {
            index: row.get(0)?,
            frame: row.get::<_, i64>(1)? as u64,
            kind: match row.get::<_, String>(2)?.as_str() {
                "in" => CueKind::In,
                "out" => CueKind::Out,
                _ => CueKind::Hot,
            },
            user_set: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

impl Library {
    pub fn cues_for(&self, id: TrackId, six: bool) -> Result<Vec<Cue>, LibraryError> {
        read(&self.conn.lock().expect("library mutex"), id, six)
    }

    /// Read only the source clock needed to position cached cue markers.
    pub fn cue_sample_rate(&self, id: TrackId) -> Result<Option<u32>, LibraryError> {
        Ok(self.conn.lock().expect("library mutex").query_row(
            "SELECT json_extract(a.payload, '$.sample_rate') FROM track_analysis a JOIN tracks t ON t.id=a.track_id WHERE a.track_id=?1 AND a.content_hash=t.content_hash
            UNION ALL SELECT json_extract(a.payload, '$.sample_rate') FROM track_analysis_six a JOIN tracks t ON t.id=a.track_id WHERE a.track_id=?1 AND a.content_hash=t.content_hash LIMIT 1",
            params![id.0], |r|r.get(0)).optional()?)
    }

    /// Replace only generated slots, in one transaction. User edits survive
    /// reanalysis and cannot be overwritten by an in-flight analysis worker.
    pub fn replace_auto_cues(&self, id: TrackId, cues: &[Cue]) -> Result<(), LibraryError> {
        self.replace_auto_cues_for(id, cues, false)
    }

    pub fn replace_auto_cues_for(
        &self,
        id: TrackId,
        cues: &[Cue],
        six: bool,
    ) -> Result<(), LibraryError> {
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        if six {
            tx.execute("DELETE FROM cue_versions_six WHERE track_id=?1", [id.0])?;
            tx.execute(
                "INSERT INTO cue_versions_six(track_id,version) VALUES (?1,?2)",
                params![id.0, AUTO_CUE_VERSION],
            )?;
        } else {
            tx.execute("DELETE FROM cues WHERE track_id=?1 AND user_set=0", [id.0])?;
            tx.execute("INSERT INTO cue_versions(track_id,version) VALUES (?1,?2) ON CONFLICT(track_id) DO UPDATE SET version=excluded.version",params![id.0,AUTO_CUE_VERSION])?;
        }
        for cue in cues.iter().filter(|c| c.index < 8 && !c.user_set) {
            let kind = match cue.kind {
                CueKind::In => "in",
                CueKind::Out => "out",
                CueKind::Hot => "hot",
            };
            let sql = if six {
                "INSERT OR IGNORE INTO cues_six(track_id,idx,frame,kind)
                 SELECT ?1,?2,?3,?4 WHERE NOT EXISTS(SELECT 1 FROM cues WHERE track_id=?1 AND idx=?2 AND user_set=1)"
            } else {
                "INSERT OR IGNORE INTO cues(track_id,idx,frame,kind,user_set) VALUES (?1,?2,?3,?4,0)"
            };
            tx.execute(sql, params![id.0, cue.index as i64, cue.frame as i64, kind])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn automatic_cues_current(&self, id: TrackId) -> Result<bool, LibraryError> {
        self.automatic_cues_current_for(id, false)
    }

    pub fn automatic_cues_current_for(&self, id: TrackId, six: bool) -> Result<bool, LibraryError> {
        Ok(self
            .conn
            .lock()
            .expect("library mutex")
            .query_row(
                if six {
                    "SELECT version=?2 FROM cue_versions_six WHERE track_id=?1"
                } else {
                    "SELECT version=?2 FROM cue_versions WHERE track_id=?1"
                },
                params![id.0, AUTO_CUE_VERSION],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }
    pub fn clear_cue(&self, id: TrackId, index: u8) -> Result<(), LibraryError> {
        self.clear_cue_for(id, index, false)
    }

    pub fn clear_cue_for(&self, id: TrackId, index: u8, six: bool) -> Result<(), LibraryError> {
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM cues_six WHERE track_id=?1 AND idx=?2 AND (?3 OR EXISTS
                    (SELECT 1 FROM cues WHERE track_id=?1 AND idx=?2 AND user_set=1))",
            params![id.0, index, six],
        )?;
        tx.execute(
            "DELETE FROM cues WHERE track_id=?1 AND idx=?2 AND (NOT ?3 OR user_set=1)",
            params![id.0, index, six],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_cues_follow_the_planner_and_manual_edits_follow_the_song() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.wav");
        std::fs::write(&path, b"fixture").unwrap();
        let lib = Library::open(&dir.path().join("library.db")).unwrap();
        let id = lib.import_file(&path).unwrap();
        let generated = |frame| {
            [Cue {
                index: 1,
                frame,
                kind: CueKind::In,
                user_set: false,
            }]
        };
        lib.replace_auto_cues(id, &generated(41)).unwrap();
        assert!(!lib.automatic_cues_current_for(id, true).unwrap());
        lib.replace_auto_cues_for(id, &generated(61), true).unwrap();
        let check = |six: bool| lib.cues_for(id, six).unwrap().first().map(|c| c.frame);
        assert_eq!((check(false), check(true)), (Some(41), Some(61)));
        let track = lib.get_track(id).unwrap();
        assert_eq!(
            lib.portable_track_for(&track, true).unwrap().cues[0].frame,
            61
        );
        assert_eq!(
            lib.portable_track_for(&track, false).unwrap().cues[0].frame,
            41
        );
        lib.clear_cue_for(id, 1, true).unwrap();
        assert!(lib.automatic_cues_current_for(id, true).unwrap());
        assert_eq!((check(false), check(true)), (Some(41), None));
        lib.replace_auto_cues_for(id, &generated(62), true).unwrap();
        lib.reset_analysis_for(id, false, false).unwrap();
        assert_eq!((check(false), check(true)), (None, Some(62)));
        lib.replace_auto_cues(id, &generated(42)).unwrap();
        lib.reset_analysis_for(id, false, true).unwrap();
        assert_eq!((check(false), check(true)), (Some(42), None));
        lib.replace_auto_cues_for(id, &generated(63), true).unwrap();
        lib.set_cue(id, 1, 300, CueKind::Out, true).unwrap();
        assert_eq!((check(false), check(true)), (Some(300), Some(300)));
        lib.clear_cue(id, 1).unwrap();
        assert_eq!((check(false), check(true)), (None, None));
    }

    #[test]
    fn automatic_refresh_never_overwrites_manual_hot_or_mix_cues() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.wav");
        std::fs::write(&path, b"fixture").unwrap();
        let lib = Library::open(&dir.path().join("library.db")).unwrap();
        let id = lib.import_file(&path).unwrap();
        lib.set_cue(id, 0, 200, CueKind::In, true).unwrap();
        let auto = vec![
            Cue {
                index: 0,
                frame: 0,
                kind: CueKind::Hot,
                user_set: false,
            },
            Cue {
                index: 1,
                frame: 100,
                kind: CueKind::Out,
                user_set: false,
            },
        ];
        lib.replace_auto_cues(id, &auto).unwrap();
        lib.replace_auto_cues(id, &auto).unwrap();
        let cues = lib.cues(id).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].frame, 200);
        assert!(cues[0].user_set);
        lib.clear_cue(id, 0).unwrap();
        assert_eq!(lib.cues(id).unwrap().len(), 1);
    }
}
