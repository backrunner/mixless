//! Atomic tag writeback preserves audio identity and the analyses derived from it.
use super::*;
use lofty::{config::WriteOptions, tag::Tag};
mod mp4;

impl Library {
    /// Runs on an import/analysis worker. Unsupported/read-only files return an
    /// error without changing the source; callers keep the library metadata.
    pub fn write_track_metadata(&self, id: TrackId) -> Result<bool, LibraryError> {
        let track = self.get_track(id)?;
        let path = Path::new(&track.path);
        let before = self.verified_content_hash(path)?;
        if before != track.content_hash {
            return Err(LibraryError::SourceChanged);
        }
        let key_confident = {
            let conn = self.conn.lock().expect("library mutex");
            conn.query_row(
                "SELECT json_extract(a.payload, '$.key_confidence')
                 FROM track_analysis a
                 WHERE a.track_id=?1 AND a.content_hash=?2",
                params![id.0, before],
                |r| r.get::<_, Option<f64>>(0),
            )
            .ok()
            .flatten()
            .is_none_or(|c| c >= 0.25)
        };
        let mut tagged = Probe::open(path)?.read()?;
        let tag_type = tagged.primary_tag_type();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(tag_type));
        }
        let tag = tagged
            .primary_tag_mut()
            .ok_or_else(|| std::io::Error::other("Audio has no writable tags"))?;
        let has_existing_key = tag
            .get_string(ItemKey::InitialKey)
            .is_some_and(|s| !s.trim().is_empty());
        let mut changed = false;
        let mut text = |key, value: Option<String>| {
            if let Some(value) = value.filter(|s| !s.trim().is_empty()) {
                if tag.get_string(key) != Some(value.as_str()) {
                    tag.insert_text(key, value);
                    changed = true;
                }
            }
        };
        // Never manufacture tags from a fallback filename or Unknown artist.
        let fallback = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        text(
            ItemKey::TrackTitle,
            (track.title != fallback).then(|| track.title.clone()),
        );
        text(
            ItemKey::TrackArtist,
            (track.artist != "Unknown").then(|| track.artist.clone()),
        );
        text(ItemKey::AlbumTitle, track.album.clone());
        text(ItemKey::Isrc, track.isrc.clone());
        if tag_type == lofty::tag::TagType::Id3v2 {
            text(
                ItemKey::IntegerBpm,
                track
                    .bpm
                    .filter(|b| b.is_finite() && *b > 0.)
                    .map(|b| format!("{b:.0}")),
            );
        }
        if tag_type != lofty::tag::TagType::Id3v2 {
            text(
                ItemKey::Bpm,
                track
                    .bpm
                    .filter(|b| b.is_finite() && *b > 0.)
                    .map(|b| format!("{b:.2}")),
            );
        }
        if !has_existing_key && key_confident {
            text(
                ItemKey::InitialKey,
                track.key.as_deref().map(|key| {
                    if let Some(root) = key.strip_suffix(" major") {
                        root.to_owned()
                    } else if let Some(root) = key.strip_suffix(" minor") {
                        format!("{root}m")
                    } else {
                        key.to_owned()
                    }
                }),
            );
        }
        // Generic Tag -> MP4 conversion writes text items as UTF-8, even for
        // IntegerBpm. Keep the format-specific integer and opaque DJ atoms.
        let mp4 = (tag_type == lofty::tag::TagType::Mp4Ilst).then(|| {
            let (ilst, repaired) = mp4::with_tempo(tag.clone(), track.bpm);
            changed |= repaired;
            ilst
        });
        if !changed {
            return Ok(false);
        }
        if fs::metadata(path)?.permissions().readonly() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Audio file is read-only",
            )
            .into());
        }
        let audio_hash = self.stem_hash(path)?;
        // Compare source bytes with the current identity algorithm while
        // retaining an existing cache identity from an older algorithm.
        let verified_audio = stem_content_hash(path)?;
        // Keep existing container fields, pictures, and unrelated DJ tags.
        let staged = tempfile::Builder::new()
            .prefix(".mixless-tags-")
            .suffix(&format!(
                ".{}",
                path.extension().and_then(|s| s.to_str()).unwrap_or("audio")
            ))
            .tempfile_in(path.parent().unwrap_or(Path::new(".")))?;
        fs::copy(path, staged.path())?;
        if let Some(ilst) = mp4 {
            use lofty::prelude::TagExt;
            ilst.save_to_path(staged.path(), WriteOptions::default())?;
        } else {
            tagged.save_to_path(staged.path(), WriteOptions::default())?;
        }
        fs::File::open(staged.path())?.sync_all()?;
        if stem_content_hash(staged.path())? != verified_audio {
            return Err(std::io::Error::other("Tag writer changed the audio stream").into());
        }
        let after = content_hash(staged.path())?;
        let mut conn = self.conn.lock().expect("library mutex");
        let tx = conn.transaction()?;
        let current: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM tracks WHERE id=?1 AND path=?2 AND content_hash=?3 AND title=?4 AND artist=?5 AND album IS ?6 AND isrc IS ?7 AND bpm IS ?8 AND key IS ?9)",params![id.0,track.path,before,track.title,track.artist,track.album,track.isrc,track.bpm,track.key],|r|r.get(0))?;
        if !current || content_hash(path)? != before {
            return Err(LibraryError::SourceChanged);
        }
        fs::rename(staged.path(), path)?;
        tx.execute(
            "UPDATE tracks SET content_hash=?2 WHERE id=?1",
            params![id.0, after],
        )?;
        for table in ["track_analysis", "track_analysis_six", "track_waveforms"] {
            tx.execute(
                &format!(
                    "UPDATE {table} SET content_hash=?2 WHERE track_id=?1 AND content_hash=?3"
                ),
                params![id.0, after, before],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO stem_identities(file_hash,audio_hash) VALUES (?1,?2)",
            params![after, audio_hash],
        )?;
        // Preserve the new file revision/size hint so later rename recovery
        // can find these exact bytes even before another playback verification.
        if let Some(fingerprint) = crate::verification::fingerprint(path)? {
            tx.execute("INSERT OR REPLACE INTO file_verification(path,fingerprint,content_hash) VALUES (?1,?2,?3)",params![track.path,fingerprint,after])?;
        } else {
            tx.execute("DELETE FROM file_verification WHERE path=?1", [track.path])?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn write_track_metadata_if_possible(&self, id: TrackId) {
        if let Err(error) = self.write_track_metadata(id) {
            tracing::warn!(?id,%error,"Could not write audio metadata");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn writes_tags_atomically_preserves_audio_cues_analysis_and_unrelated_tags() {
        for legacy in [false, true] {
            verify_metadata_write(legacy);
        }
    }

    fn verify_metadata_write(legacy: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.wav");
        let mut wav = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 2,
                sample_rate: 44100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..8820 {
            wav.write_sample::<i16>((i % 300) as i16).unwrap();
        }
        wav.finalize().unwrap();
        use lofty::prelude::TagExt;
        let mut tag = Tag::new(lofty::tag::TagType::Id3v2);
        tag.insert_text(ItemKey::Comment, "Keep this DJ note".into());
        tag.save_to_path(&path, WriteOptions::default()).unwrap();
        let lib = Library::open(&dir.path().join("library.db")).unwrap();
        let id = lib.import_file(&path).unwrap();
        let audio = lib.stem_hash(&path).unwrap();
        if legacy {
            lib.conn.lock().unwrap().execute(
                "UPDATE stem_identities SET audio_hash='audio-v1-existing-cache' WHERE audio_hash=?1",
                [&audio],
            ).unwrap();
        }
        let audio = lib.stem_hash(&path).unwrap();
        lib.set_recording_metadata(id, "Known song", "Known artist", Some("USABC1234567"))
            .unwrap();
        lib.set_analysis_meta(id, Some(128.), Some("Am"), Some("8A"))
            .unwrap();
        lib.set_cue(id, 0, 1200, CueKind::Hot, true).unwrap();
        let hash = lib.get_track(id).unwrap().content_hash;
        lib.conn.lock().unwrap().execute("INSERT INTO track_analysis(track_id,content_hash,version,payload) VALUES (?1,?2,22,'{}')",params![id.0,hash]).unwrap();
        assert!(lib.write_track_metadata(id).unwrap());
        assert_eq!(audio, lib.stem_hash(&path).unwrap());
        let track = lib.get_track(id).unwrap();
        assert_ne!(hash, track.content_hash);
        assert_eq!(track.content_hash, content_hash(&path).unwrap());
        let saved: String = lib
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT content_hash FROM track_analysis WHERE track_id=?1",
                [id.0],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, track.content_hash);
        let tagged = Probe::open(&path).unwrap().read().unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.get_string(ItemKey::Comment), Some("Keep this DJ note"));
        assert_eq!(tag.title().as_deref(), Some("Known song"));
        assert_eq!(tag.artist().as_deref(), Some("Known artist"));
        assert_eq!(tag.get_string(ItemKey::InitialKey), Some("Am"));
        assert_eq!(tag.get_string(ItemKey::IntegerBpm), Some("128"));
        assert_eq!(lib.cues(id).unwrap()[0].frame, 1200);
        assert!(!lib.write_track_metadata(id).unwrap());
        fs::write(&path, b"different audio").unwrap();
        assert!(matches!(
            lib.write_track_metadata(id),
            Err(LibraryError::SourceChanged)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"different audio");
    }

    #[test]
    fn preserves_existing_user_initial_key_and_skips_low_confidence_key_writeback() {
        use lofty::prelude::TagExt;
        let dir = tempfile::tempdir().unwrap();
        let make_wav = |name: &str, existing_key: Option<&str>| {
            let path = dir.path().join(name);
            let mut wav = hound::WavWriter::create(
                &path,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 44100,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for i in 0..8820 {
                wav.write_sample::<i16>((i % 250) as i16).unwrap();
            }
            wav.finalize().unwrap();
            let mut tag = Tag::new(lofty::tag::TagType::Id3v2);
            if let Some(k) = existing_key {
                tag.insert_text(ItemKey::InitialKey, k.into());
            }
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
            path
        };

        let lib = Library::open(&dir.path().join("library.db")).unwrap();

        // 1. Existing user InitialKey tag ("Em") must not be overwritten.
        let p1 = make_wav("existing.wav", Some("Em"));
        let id1 = lib.import_file(&p1).unwrap();
        lib.set_analysis_meta(id1, Some(126.), Some("A minor"), Some("8A"))
            .unwrap();
        let h1 = lib.get_track(id1).unwrap().content_hash;
        lib.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO track_analysis(track_id,content_hash,version,payload) VALUES (?1,?2,32,'{\"key_confidence\":0.92}')",
                params![id1.0, h1],
            )
            .unwrap();
        assert!(lib.write_track_metadata(id1).unwrap());
        let t1 = Probe::open(&p1).unwrap().read().unwrap();
        assert_eq!(
            t1.primary_tag().unwrap().get_string(ItemKey::InitialKey),
            Some("Em")
        );

        // 2. Untagged file with low key_confidence (< 0.25) skips InitialKey writeback.
        let p2 = make_wav("lowconf.wav", None);
        let id2 = lib.import_file(&p2).unwrap();
        lib.set_analysis_meta(id2, Some(130.), Some("F# minor"), Some("11A"))
            .unwrap();
        let h2 = lib.get_track(id2).unwrap().content_hash;
        lib.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO track_analysis(track_id,content_hash,version,payload) VALUES (?1,?2,32,'{\"key_confidence\":0.12}')",
                params![id2.0, h2],
            )
            .unwrap();
        assert!(lib.write_track_metadata(id2).unwrap());
        let t2 = Probe::open(&p2).unwrap().read().unwrap();
        assert_eq!(
            t2.primary_tag().unwrap().get_string(ItemKey::InitialKey),
            None
        );
        assert_eq!(
            t2.primary_tag().unwrap().get_string(ItemKey::IntegerBpm),
            Some("130")
        );
    }
}
