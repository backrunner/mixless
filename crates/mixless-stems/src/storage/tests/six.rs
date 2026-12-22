use crate::storage::*;
use crate::{cache, Processor};
use crate::{
    six::Stems,
    StemModel::{DeFormerM, DeFormerS},
};
use std::fs;

fn fixture(frames: usize) -> Stems {
    let lane = |frequency: f32| {
        (0..frames)
            .flat_map(|i| {
                let s = 0.12 * (std::f32::consts::TAU * frequency * i as f32 / RATE as f32).sin();
                [s, s * 0.7]
            })
            .collect()
    };
    Stems {
        audio: [
            lane(331.),
            lane(127.),
            lane(719.),
            lane(53.),
            lane(520.),
            lane(6050.),
        ],
        residual_rms: 0.,
    }
}

#[test]
fn cache_modes_play_resample_transfer_and_reject_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let p = Processor::new(dir.path().join("models"), dir.path().join("cache"), false)
        .select(DeFormerM);
    let stems = fixture(44100 * 3 + 317);
    let analysis = crate::six::extract(DeFormerM, &stems, vec![]);
    for format in [
        StorageFormat::QuaAudio,
        StorageFormat::Flac,
        StorageFormat::Wav,
        StorageFormat::Mp3,
    ] {
        let hash = format!("{format:?}");
        let path = p.cache_path(&hash);
        cache::save_as(&path, &stems, &analysis, format, &|| true).unwrap();
        let manifest = cache::manifest(&path).unwrap();
        let frames = manifest.storage.as_ref().unwrap().frames;
        for rate in [44100, 48000] {
            let n = (frames as f64 * rate as f64 / RATE as f64).round() as u64;
            let loaded = p.playback(&hash, n, rate).unwrap().unwrap();
            assert_eq!(loaded.bytes(), n as usize * 40);
            assert!(loaded.has_bass());
            assert!(loaded.has_six());
        }
        let imported = Processor::new(
            dir.path().join("models"),
            dir.path().join("imported"),
            false,
        )
        .select(DeFormerS);
        imported
            .install_portable_cache(&hash, analysis.duration_sec, &path, &|| true)
            .unwrap();
        assert!(imported.playback(&hash, frames, RATE).unwrap().is_some());
        p.set_storage_format(StorageFormat::Wav);
        p.analyze(
            &hash,
            analysis.duration_sec,
            || panic!("existing caches must be reused"),
            &mut |_| {},
            &|| true,
        )
        .unwrap();
        assert_eq!(cache::manifest(&path).unwrap().format(), format);
        // Cancellation cannot replace a published entry or leave partial output.
        let before = fs::read(path.join("analysis.json")).unwrap();
        let checks = std::cell::Cell::new(0);
        assert!(cache::save_as(&path, &stems, &analysis, format, &|| {
            checks.set(checks.get() + 1);
            checks.get() < 10
        })
        .is_err());
        assert_eq!(fs::read(path.join("analysis.json")).unwrap(), before);
        assert!(!fs::read_dir(&p.cache)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".partial")));
        let audio = path.join(&manifest.files()[1]);
        let mut damaged = fs::read(&audio).unwrap();
        let index = damaged.len() / 2;
        damaged[index] ^= 0x80;
        fs::write(&audio, damaged).unwrap();
        assert!(p.playback(&hash, frames, RATE).is_err());
        assert!(
            Processor::validate_portable_cache(&path, analysis.duration_sec, &|| true).is_err()
        );
    }
}

#[test]
fn failed_six_stem_checksum_cannot_block_repair_or_replace_another_model() {
    let root = tempfile::tempdir().unwrap();
    let m = Processor::new(root.path().join("models"), root.path().join("cache"), false)
        .select(DeFormerM);
    let hash = "recording";
    let pcm = fixture(4410);
    let evidence = crate::six::extract(DeFormerM, &pcm, vec![]);
    let measured = m.for_evidence(Some(&evidence)).unwrap();
    let small = m.select(DeFormerS);
    let other = small.cache_path(hash);
    let backup = root.path().join("backup");
    cache::save(&backup, &pcm, &evidence).unwrap();
    cache::save(&other, &pcm, &crate::six::extract(DeFormerS, &pcm, vec![])).unwrap();
    let prior = fs::read(other.join("analysis.json")).unwrap();
    let restore = || {
        m.install_portable_cache(hash, 0.1, &backup, &|| true)
            .unwrap()
    };
    restore();
    let keys = measured.cache_path(hash).join("keys.wav");
    let good = fs::read(&keys).unwrap();
    let mut damaged = good.clone();
    let n = damaged.len() / 2;
    damaged[n] ^= 1;
    fs::write(&keys, &damaged).unwrap();
    // Header, duration and size are unchanged. Only playback has read all
    // the samples and discovered that the stored checksum no longer matches.
    assert!(measured.playback(hash, 4410, RATE).is_err());
    assert!(measured.cached(hash, 0.1).unwrap().is_none());
    assert_eq!(
        m.cached(hash, 0.1).unwrap().unwrap().separator_sha256,
        DeFormerS.artifact().sha256
    );
    assert!(measured
        .with_portable_cache(hash, 0.1, &|| true, |_| ())
        .unwrap()
        .is_none());
    // A concurrent repair must remain readable even if the old error
    // arrived late. An ordinary re-import also repairs the damaged entry.
    fs::write(&keys, &good).unwrap();
    assert!(measured.cached(hash, 0.1).unwrap().is_some());
    fs::write(&keys, &damaged).unwrap();
    restore();
    assert_eq!(fs::read(&keys).unwrap(), good);
    assert_eq!(fs::read(other.join("analysis.json")).unwrap(), prior);
    assert_eq!(
        measured
            .playback(hash, 4410, RATE)
            .unwrap()
            .unwrap()
            .six_stem_model(),
        Some(DeFormerM)
    );
}

#[test]
fn four_and_six_never_substitute_each_other_or_erase_the_other_family() {
    let root = tempfile::tempdir().unwrap();
    let four = Processor::new(root.path().join("models"), root.path().join("cache"), false);
    let m = four.select(DeFormerM);
    let s = four.select(DeFormerS);
    let hash = "same-recording";
    let legacy = super::fixture(4410);
    let a = crate::evidence::extract(&legacy, vec![]);
    cache::save(&four.cache_path(hash), &legacy, &a).unwrap();
    assert_eq!(
        four.cache_path(hash),
        four.cache.join(cache::key_version(hash, 2))
    );
    assert!(
        m.cached(hash, 0.1).unwrap().is_none() && s.playback(hash, 4410, RATE).unwrap().is_none()
    );
    let six = fixture(4410);
    for selected in [&s, &m] {
        let b = crate::six::extract(selected.model(), &six, vec![]);
        cache::save(&selected.cache_path(hash), &six, &b).unwrap();
        assert!(four
            .playback(hash, 4410, RATE)
            .unwrap()
            .is_some_and(|stems| !stems.has_six()));
        assert_eq!(
            four.cached(hash, 0.1).unwrap().unwrap().separator_sha256,
            mixless_protocol::STEM_SEPARATOR_HASH
        );
        assert!(m
            .playback(hash, 4410, RATE)
            .unwrap()
            .is_some_and(|stems| stems.has_six()));
        assert_eq!(
            selected
                .cached(hash, 0.1)
                .unwrap()
                .unwrap()
                .separator_sha256,
            selected.model().artifact().sha256
        );
    }
    assert_ne!(s.cache_path(hash), m.cache_path(hash));
    assert_eq!(
        s.playback(hash, 4410, RATE)
            .unwrap()
            .unwrap()
            .six_stem_model(),
        Some(DeFormerS)
    );
    assert_eq!(
        m.playback(hash, 4410, RATE)
            .unwrap()
            .unwrap()
            .six_stem_model(),
        Some(DeFormerM)
    );
    let measured = m.cached(hash, 0.1).unwrap().unwrap();
    assert!(four.for_evidence(Some(&measured)).is_none());
    let pinned = s.for_evidence(Some(&measured)).unwrap();
    assert_eq!(
        pinned.cached(hash, 0.1).unwrap().unwrap().separator_sha256,
        measured.separator_sha256
    );
    assert!(s.for_evidence(Some(&a)).is_none());
    assert!(m.for_evidence(None).is_none());
    let small = fs::read(s.cache_path(hash).join("analysis.json")).unwrap();
    fs::write(m.cache_path(hash).join("analysis.json"), &small).unwrap();
    assert!(m
        .identity()
        .read(&m.cache_path(hash), 0.1)
        .unwrap()
        .is_none());
    assert_eq!(
        m.cached(hash, 0.1).unwrap().unwrap().separator_sha256,
        DeFormerS.artifact().sha256
    );
    assert!(pinned.playback(hash, 4410, RATE).unwrap().is_none());
    assert_eq!(
        m.playback(hash, 4410, RATE)
            .unwrap()
            .unwrap()
            .six_stem_model(),
        Some(DeFormerS)
    );
    let expected = four.cache_usage(Some(&[hash.into()]));
    assert_eq!(four.clear_cache(None).unwrap(), expected);
    assert!(m.cached(hash, 0.1).unwrap().is_some());
    assert!(four.cached(hash, 0.1).unwrap().is_none());
    cache::save(&four.cache_path(hash), &legacy, &a).unwrap();
    assert!(m.clear_cache(None).unwrap() > 0);
    assert!(s.cached(hash, 0.1).unwrap().is_none());
    assert!(four.cached(hash, 0.1).unwrap().is_some());
}

#[test]
fn clearing_downloads_never_counts_or_deletes_the_inactive_layout() {
    let root = tempfile::tempdir().unwrap();
    let four = Processor::new(root.path().join("models"), root.path().join("cache"), false);
    let m = four.select(DeFormerM);
    let s = m.select(DeFormerS);
    fs::create_dir_all(m.model_dir()).unwrap();
    assert_eq!(m.model_dir(), s.model_dir());
    assert_eq!(s.select(four.model()).model_dir(), four.model_dir());
    let checkpoint = |p: &Processor| p.model_dir().join(p.model().artifact().name);
    let notes = |p: &Processor| p.model_dir().join(mixless_protocol::STEM_NOTES.name);
    for (p, bytes) in [(&four, 11), (&m, 19), (&s, 7)] {
        fs::write(checkpoint(p), vec![0; bytes]).unwrap();
        fs::write(notes(p), [0; 3]).unwrap();
    }
    // A custom model root can contain other weights, including a local
    // DeFormer copy outside the six-stem directory.
    let foreign = [
        four.model_dir().join(DeFormerM.artifact().name),
        four.model_dir().join(".deformer_s.pt.123.part"),
        m.model_dir().join(four.model().artifact().name),
        m.model_dir().join("reference.pt"),
    ];
    for path in &foreign {
        fs::write(path, b"preserve").unwrap();
    }
    assert_eq!(four.model_usage(), 14);
    assert_eq!(s.model_usage(), 29);
    assert_eq!(four.clear_models().unwrap(), 14);
    assert!(checkpoint(&m).is_file() && checkpoint(&s).is_file() && notes(&s).is_file());
    fs::write(checkpoint(&four), [1; 11]).unwrap();
    fs::write(notes(&four), [2; 3]).unwrap();
    assert_eq!(m.clear_models().unwrap(), 29);
    assert_eq!(s.model_usage(), 0);
    assert_eq!(fs::read(checkpoint(&four)).unwrap(), [1; 11]);
    assert_eq!(fs::read(notes(&four)).unwrap(), [2; 3]);
    for path in foreign {
        assert_eq!(fs::read(path).unwrap(), b"preserve");
    }
    let part = m.model_dir().join(".deformer_s.pt.abc123.part");
    fs::write(&part, [1; 16]).unwrap();
    assert_eq!(s.model_usage(), 16);
    assert_eq!(s.clear_models().unwrap(), 16);
    assert!(!part.exists());
}

#[test]
fn portable_reader_locks_the_selected_cache_even_when_the_preference_changed() {
    let root = tempfile::tempdir().unwrap();
    let m = Processor::new(root.path().join("models"), root.path().join("cache"), false)
        .select(DeFormerM);
    let s = m.select(DeFormerS);
    let hash = "only-s-is-cached";
    let pcm = fixture(4410);
    let analysis = crate::six::extract(DeFormerS, &pcm, vec![]);
    cache::save(&s.cache_path(hash), &pcm, &analysis).unwrap();
    let busy = m
        .with_portable_cache(hash, 0.1, &|| true, |path| {
            assert_eq!(path, s.cache_path(hash));
            let key = s.identity().key(hash);
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(s.cache.join(format!(".{key}.lock")))
                .unwrap();
            fs2::FileExt::try_lock_exclusive(&lock).unwrap_err().kind()
        })
        .unwrap();
    assert_eq!(busy, Some(std::io::ErrorKind::WouldBlock));
}

#[test]
fn high_rate_six_stem_playback_trims_only_the_exact_resampling_tail() {
    let dir = tempfile::tempdir().unwrap();
    let models = Processor::new(dir.path().join("models"), dir.path().join("cache"), false);
    // Both rate conversions round the frame count up. These source
    // lengths produce three or five extra frames on the return trip.
    for (model, rate, frames, extra) in [
        (DeFormerM, 96000, 96011_u64, 3),
        (DeFormerS, 176400, 176401, 3),
        (DeFormerM, 192000, 192009, 5),
    ] {
        let p = models.select(model);
        let hash = format!("clock-{rate}");
        let dry = vec![0.; frames as usize * 2];
        let input = crate::resample::convert(&dry, 2, rate, RATE);
        let stems = fixture(input.len() / 2);
        let returned = crate::resample::convert(&stems.audio[0], 2, RATE, rate);
        assert_eq!(returned.len() as u64, (frames + extra) * 2);
        let evidence = crate::six::extract(model, &stems, vec![]);
        cache::save(&p.cache_path(&hash), &stems, &evidence).unwrap();
        // One fewer original frame would have produced a shorter cache.
        // Keep rejecting a real mismatch even inside the 50 ms metadata tolerance.
        assert!(matches!(
            p.playback(&hash, frames - 1, rate),
            Err(crate::Error::Model(_))
        ));
        let loaded = p.playback(&hash, frames, rate).unwrap().unwrap();
        assert_eq!(loaded.six_stem_model(), Some(model));
        assert_eq!(loaded.bytes(), frames as usize * 40);
    }
}
