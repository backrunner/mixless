//! Versioned, checksum-verified artifacts. No audio is sent over the network.
#[cfg(stems_ort)]
use crate::{Error, Progress, Result};
#[cfg(stems_ort)]
use mixless_protocol::{ModelArtifact, STEM_NOTES, STEM_SEPARATORS};
#[cfg(stems_ort)]
use sha2::{Digest, Sha256};
#[cfg(stems_ort)]
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const SEPARATOR_HASH: &str = mixless_protocol::STEM_SEPARATOR_HASH;
pub const NOTES_HASH: &str = mixless_protocol::STEM_NOTES.sha256;

#[cfg(stems_ort)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(stems_ort)]
const READ_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(stems_ort)]
const DOWNLOAD_DISK_HEADROOM: u64 = 64 * 1024 * 1024;
#[cfg(stems_ort)]
const MAX_DOWNLOAD_PASSES: usize = 3;

#[cfg(stems_ort)]
pub struct Paths {
    pub separators: Vec<PathBuf>,
    pub notes: PathBuf,
}

#[cfg(stems_ort)]
pub(super) fn ensure_deformer(
    variant: crate::StemModel,
    dir: &Path,
    bundled: Option<&Path>,
    download: bool,
    progress: &mut impl FnMut(Progress),
    active: &impl Fn() -> bool,
) -> Result<Paths> {
    if !variant.six() {
        return Err(Error::Model("Expected a six-stem model".into()));
    }
    crate::check(active)?;
    std::fs::create_dir_all(dir)?;
    let _lock = crate::lock::acquire(&dir.join(".models.lock"), active)?;
    let separator = artifact(dir, &variant.artifact(), download, progress, active)?;
    let notes = match bundled {
        Some(bundle) => bundled_artifact(bundle, &STEM_NOTES)?,
        None => artifact(dir, &STEM_NOTES, download, progress, active)?,
    };
    Ok(Paths {
        separators: vec![separator],
        notes,
    })
}

/// Fast non-hashing presence check for UI state; checksum validation always
/// runs in `ensure` before any model session is created.
#[cfg(stems_ort)]
pub(super) fn all_present(dir: &Path, bundled: Option<&Path>) -> bool {
    let root = bundled.unwrap_or(dir);
    STEM_SEPARATORS
        .iter()
        .chain(std::iter::once(&STEM_NOTES))
        .all(|model| {
            std::fs::metadata(root.join(model.name))
                .is_ok_and(|meta| meta.is_file() && meta.len() > 0 && meta.len() <= model.max_size)
        })
}

/// Missing offline artifacts cannot become usable by waiting for more RAM.
/// This cheap presence check precedes resource admission; checksum validation
/// still runs in `ensure` before any model session is created.
#[cfg(stems_ort)]
pub(super) fn check_presence(dir: &Path, bundled: Option<&Path>, download: bool) -> Result<()> {
    if bundled.is_none() && download {
        return Ok(());
    }
    let root = bundled.unwrap_or(dir);
    for model in STEM_SEPARATORS.iter().chain(std::iter::once(&STEM_NOTES)) {
        let path = root.join(model.name);
        let present = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.is_file() && metadata.len() > 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if !present {
            return Err(Error::Model(if bundled.is_some() {
                format!(
                    "Bundled model missing or damaged: {}; reinstall the installer with models",
                    model.name
                )
            } else {
                format!("Missing or damaged model: {}", path.display())
            }));
        }
    }
    Ok(())
}

#[cfg(stems_ort)]
pub fn ensure(
    dir: &Path,
    bundled: Option<&Path>,
    download: bool,
    progress: &mut impl FnMut(Progress),
    active: &impl Fn() -> bool,
) -> Result<Paths> {
    crate::check(active)?;
    // Signed app resources are read-only, including on the installer DMG.
    // Never put locks or temporary downloads inside the bundle.
    if let Some(bundled) = bundled {
        return Ok(Paths {
            separators: STEM_SEPARATORS
                .iter()
                .map(|model| bundled_artifact(bundled, model))
                .collect::<Result<_>>()?,
            notes: bundled_artifact(bundled, &STEM_NOTES)?,
        });
    }
    std::fs::create_dir_all(dir)?;
    let _lock = crate::lock::acquire(&dir.join(".models.lock"), active)?;
    Ok(Paths {
        separators: STEM_SEPARATORS
            .iter()
            .map(|model| artifact(dir, model, download, progress, active))
            .collect::<Result<_>>()?,
        notes: artifact(dir, &STEM_NOTES, download, progress, active)?,
    })
}

#[cfg(stems_ort)]
fn bundled_artifact(dir: &Path, model: &ModelArtifact) -> Result<PathBuf> {
    let path = dir.join(model.name);
    if !valid(&path, model.sha256, model.max_size)? {
        return Err(Error::Model(format!(
            "Bundled model missing or damaged: {}; reinstall the installer with models",
            model.name
        )));
    }
    Ok(path)
}

#[cfg(stems_ort)]
fn valid(path: &Path, expected: &str, max_size: u64) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if file.metadata()?.len() > max_size {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut block = [0; 65536];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        digest.update(&block[..n]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == expected)
}

#[cfg(stems_ort)]
fn part_path(dir: &Path, model: &ModelArtifact) -> PathBuf {
    let tag = &model.sha256[..model.sha256.len().min(12)];
    dir.join(format!(".{}.{tag}.part", model.name))
}

#[cfg(stems_ort)]
fn cleanup_partials(dir: &Path, name: &str) {
    let prefix = format!(".{name}.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        if text.starts_with(&prefix) && text.ends_with(".part") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(stems_ort)]
fn parse_content_range(header: &str, expected_start: u64) -> Option<Option<u64>> {
    let rest = header
        .trim()
        .strip_prefix("bytes ")
        .or_else(|| header.trim().strip_prefix("BYTES "))?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if start != expected_start || end < start {
        return None;
    }
    let total = total.trim();
    if total == "*" {
        return Some(None);
    }
    let total = total.parse::<u64>().ok()?;
    (total > end).then_some(Some(total))
}

#[cfg(stems_ort)]
fn sleep_cancellable(duration: Duration, active: &impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        crate::check(active)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    crate::check(active)
}

#[cfg(stems_ort)]
enum AttemptOutcome {
    Done(PathBuf),
    Retryable(Error),
    Permanent(Error),
}

#[cfg(stems_ort)]
fn artifact(
    dir: &Path,
    model: &ModelArtifact,
    download: bool,
    progress: &mut impl FnMut(Progress),
    active: &impl Fn() -> bool,
) -> Result<PathBuf> {
    let override_base = std::env::var("MIXLESS_MODEL_BASE_URL").ok();
    let urls = model.resolve_urls(override_base.as_deref());
    artifact_from_urls(dir, model, &urls, download, progress, active)
}

#[cfg(stems_ort)]
fn artifact_from_urls(
    dir: &Path,
    model: &ModelArtifact,
    urls: &[String],
    download: bool,
    progress: &mut impl FnMut(Progress),
    active: &impl Fn() -> bool,
) -> Result<PathBuf> {
    crate::check(active)?;
    let path = dir.join(model.name);
    if valid(&path, model.sha256, model.max_size)? {
        cleanup_partials(dir, model.name);
        return Ok(path);
    }
    if !download {
        return Err(Error::Model(format!(
            "Missing or damaged model: {}",
            path.display()
        )));
    }
    if urls.is_empty() {
        return Err(Error::Model(format!(
            "No download source configured for {}",
            model.name
        )));
    }

    let temp = part_path(dir, model);
    if temp.is_file() {
        if valid(&temp, model.sha256, model.max_size)? {
            std::fs::rename(&temp, &path)?;
            cleanup_partials(dir, model.name);
            return Ok(path);
        }
        if std::fs::metadata(&temp).is_ok_and(|m| m.len() > model.max_size) {
            let _ = std::fs::remove_file(&temp);
        }
    }

    let existing = std::fs::metadata(&temp)
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len());
    let needed = model
        .max_size
        .saturating_sub(existing)
        .saturating_add(DOWNLOAD_DISK_HEADROOM);
    if let Ok(available) = fs2::available_space(dir) {
        if available < needed {
            return Err(Error::Model(
                "Not enough free space to download analysis models; free disk space and retry"
                    .into(),
            ));
        }
    }

    let mut disabled = vec![false; urls.len()];
    let mut last_error: Option<Error> = None;
    let mut last_percent: Option<u8> = None;
    let mut emit_progress = |written: u64, total: u64| {
        let percent = (100u64.saturating_mul(written) / total.max(1)).min(100) as u8;
        if last_percent != Some(percent) {
            last_percent = Some(percent);
            progress(Progress::Downloading {
                model: model.name.into(),
                percent,
            });
        }
    };
    emit_progress(existing, model.max_size);

    for pass in 0..MAX_DOWNLOAD_PASSES {
        if pass > 0 {
            if disabled.iter().all(|&d| d) {
                break;
            }
            sleep_cancellable(Duration::from_secs(pass as u64), active)?;
        }
        for (index, url) in urls.iter().enumerate() {
            if disabled[index] {
                continue;
            }
            crate::check(active)?;
            match download_once(dir, &path, &temp, model, url, &mut emit_progress, active)? {
                AttemptOutcome::Done(ready) => {
                    cleanup_partials(dir, model.name);
                    return Ok(ready);
                }
                AttemptOutcome::Retryable(error) => {
                    tracing::warn!(
                        model = model.name,
                        url,
                        pass = pass + 1,
                        %error,
                        "Model download attempt failed; trying next source"
                    );
                    last_error = Some(error);
                }
                AttemptOutcome::Permanent(error) => {
                    tracing::warn!(
                        model = model.name,
                        url,
                        %error,
                        "Model download source unusable; switching mirror"
                    );
                    disabled[index] = true;
                    last_error = Some(error);
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| Error::Network(format!("Could not download model: {}", model.name))))
}

#[cfg(stems_ort)]
fn download_once(
    dir: &Path,
    final_path: &Path,
    temp: &Path,
    model: &ModelArtifact,
    url: &str,
    emit_progress: &mut impl FnMut(u64, u64),
    active: &impl Fn() -> bool,
) -> Result<AttemptOutcome> {
    // Allow at most one automatic fresh restart per attempt when a resumed
    // partial turns out stale (HTTP 416 or post-resume SHA-256 mismatch).
    'restart: for restart in 0..2 {
        crate::check(active)?;
        let existing = if restart == 0 {
            std::fs::metadata(temp)
                .ok()
                .filter(|m| m.is_file() && m.len() < model.max_size)
                .map_or(0, |m| m.len())
        } else {
            let _ = std::fs::remove_file(temp);
            0
        };

        let user_agent = concat!("mixless/", env!("CARGO_PKG_VERSION"));
        let range_value = (existing > 0).then(|| format!("bytes={existing}-"));
        let mut headers = vec![("User-Agent", user_agent)];
        if let Some(range) = range_value.as_deref() {
            headers.push(("Range", range));
        }

        let response = match mixless_net::open_get(url, &headers, CONNECT_TIMEOUT, READ_TIMEOUT) {
            Ok(response) => response,
            Err(error) => return Ok(AttemptOutcome::Retryable(Error::Network(error))),
        };
        let status = response.status();
        let (mut output, mut written, expected_remaining, total_size, resumed) = match status {
            206 if existing > 0 => {
                let Some(range_total) = response
                    .header("content-range")
                    .and_then(|h| parse_content_range(h, existing))
                else {
                    // Proxy or origin returned an unexpected Content-Range;
                    // discard partial and restart cleanly from byte 0.
                    continue;
                };
                if range_total.is_some_and(|t| t > model.max_size) {
                    let _ = std::fs::remove_file(temp);
                    return Ok(AttemptOutcome::Permanent(Error::Model(
                        "Model exceeds declared size".into(),
                    )));
                }
                let expected = response.content_length();
                if expected.is_some_and(|rem| existing.saturating_add(rem) > model.max_size) {
                    let _ = std::fs::remove_file(temp);
                    return Ok(AttemptOutcome::Permanent(Error::Model(
                        "Model exceeds declared size".into(),
                    )));
                }
                let mut file = OpenOptions::new().write(true).open(temp)?;
                file.seek(SeekFrom::End(0))?;
                let total = range_total
                    .or_else(|| expected.map(|rem| existing.saturating_add(rem)))
                    .unwrap_or(model.max_size)
                    .min(model.max_size);
                (file, existing, expected, total, true)
            }
            200 => {
                let expected = response.content_length();
                if expected.is_some_and(|len| len > model.max_size) {
                    return Ok(AttemptOutcome::Permanent(Error::Model(
                        "Model exceeds declared size".into(),
                    )));
                }
                let file = File::create(temp)?;
                let total = expected.unwrap_or(model.max_size).min(model.max_size);
                (file, 0u64, expected, total, false)
            }
            416 if existing > 0 => {
                // Server rejected our partial offset; restart cleanly from 0.
                continue;
            }
            408 | 429 | 500..=599 => {
                return Ok(AttemptOutcome::Retryable(Error::Network(format!(
                    "HTTP {status} downloading {}",
                    model.name
                ))));
            }
            _ => {
                return Ok(AttemptOutcome::Permanent(Error::Network(format!(
                    "HTTP {status} downloading {}",
                    model.name
                ))));
            }
        };

        emit_progress(written, total_size);
        let mut reader = response.into_reader();
        let mut received = 0u64;
        let mut buf = [0u8; 65536];
        loop {
            if !active() {
                let _ = output.flush();
                return Err(Error::Cancelled);
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    written = written.saturating_add(n as u64);
                    received = received.saturating_add(n as u64);
                    if written > model.max_size {
                        drop(output);
                        let _ = std::fs::remove_file(temp);
                        if resumed {
                            continue 'restart;
                        }
                        return Ok(AttemptOutcome::Permanent(Error::Model(
                            "Model exceeds declared size".into(),
                        )));
                    }
                    output.write_all(&buf[..n])?;
                    emit_progress(written, total_size);
                }
                Err(error) => {
                    let _ = output.flush();
                    return Ok(AttemptOutcome::Retryable(Error::Network(format!(
                        "Download interrupted for {}: {error}",
                        model.name
                    ))));
                }
            }
        }

        output.flush()?;
        output.sync_all()?;
        drop(output);

        if let Some(expected) = expected_remaining {
            if received < expected {
                // Keep partial bytes on disk so the next attempt can resume.
                return Ok(AttemptOutcome::Retryable(Error::Network(format!(
                    "Incomplete model download for {} ({received}/{expected} bytes)",
                    model.name
                ))));
            }
        }

        if valid(temp, model.sha256, model.max_size)? {
            std::fs::rename(temp, final_path)?;
            #[cfg(unix)]
            if let Ok(folder) = File::open(dir) {
                let _ = folder.sync_all();
            }
            emit_progress(model.max_size, model.max_size);
            return Ok(AttemptOutcome::Done(final_path.to_path_buf()));
        }

        let _ = std::fs::remove_file(temp);
        if resumed {
            // The cached partial did not match this mirror; retry once from 0.
            continue;
        }
        return Ok(AttemptOutcome::Permanent(Error::Model(format!(
            "Checksum mismatch: {}",
            model.name
        ))));
    }

    Ok(AttemptOutcome::Retryable(Error::Model(format!(
        "Could not verify model download: {}",
        model.name
    ))))
}

#[cfg(all(test, stems_ort))]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn spawn_http(
        responses: Vec<Vec<u8>>,
    ) -> (
        String,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<Vec<String>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for body in responses {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut req = Vec::new();
                let mut chunk = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&chunk[..n]);
                }
                hits_clone.fetch_add(1, Ordering::SeqCst);
                requests.push(String::from_utf8_lossy(&req).into_owned());
                let _ = sock.write_all(&body);
            }
            requests
        });
        (format!("http://{addr}/model.onnx"), hits, handle)
    }

    #[test]
    fn unavailable_offline_artifacts_fail_presence_checks_without_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(check_presence(&missing, None, false).is_err());
        assert!(!missing.exists());
        assert!(check_presence(&missing, None, true).is_ok());
        assert!(check_presence(dir.path(), Some(&missing), true).is_err());
        assert!(!all_present(dir.path(), None));
        for model in STEM_SEPARATORS.iter().chain(std::iter::once(&STEM_NOTES)) {
            std::fs::write(dir.path().join(model.name), b"not verified weights").unwrap();
        }
        assert!(all_present(dir.path(), None));
        assert!(check_presence(dir.path(), None, false).is_ok());
        // Presence is only an admission prerequisite, never permission to load
        // corrupt weights or skip the existing checksum verification.
        assert!(ensure(dir.path(), None, false, &mut |_| {}, &|| true).is_err());
        std::fs::write(dir.path().join(STEM_NOTES.name), b"").unwrap();
        assert!(!all_present(dir.path(), None));
        assert!(check_presence(dir.path(), None, false).is_err());
    }

    #[test]
    fn four_stem_artifacts_exclude_opt_in_deformer_checkpoints() {
        assert_eq!(mixless_protocol::STEM_SEPARATORS.len(), 1);
        assert_eq!(SEPARATOR_HASH, mixless_protocol::STEM_SEPARATOR.sha256);
        for model in [crate::StemModel::DeFormerM, crate::StemModel::DeFormerS] {
            assert!(!mixless_protocol::STEM_MODELS
                .iter()
                .any(|m| m.sha256 == model.artifact().sha256));
        }
    }

    #[test]
    fn damaged_weights_never_reach_runtime_or_require_network_in_offline_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(mixless_protocol::STEM_SEPARATOR.name),
            b"broken",
        )
        .unwrap();
        assert!(ensure(dir.path(), None, false, &mut |_| {}, &|| true).is_err());
        assert!(matches!(
            ensure(dir.path(), None, true, &mut |_| {}, &|| false),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn bundled_models_are_read_only_and_never_fall_back_to_network() {
        let bundled = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let download_dir = cache.path().join("unused");
        let model = ModelArtifact {
            name: "test.onnx",
            url: "https://invalid.example",
            mirrors: &[],
            max_size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        std::fs::write(bundled.path().join(model.name), b"abc").unwrap();
        assert_eq!(
            bundled_artifact(bundled.path(), &model).unwrap(),
            bundled.path().join(model.name)
        );
        std::fs::write(bundled.path().join(model.name), b"damaged").unwrap();
        assert!(bundled_artifact(bundled.path(), &model).is_err());
        let mut progress = Vec::new();
        assert!(ensure(
            &download_dir,
            Some(bundled.path()),
            true,
            &mut |p| progress.push(p),
            &|| true
        )
        .is_err());
        assert!(progress.is_empty());
        assert!(!download_dir.exists());
        assert!(!bundled.path().join(".models.lock").exists());
    }

    #[test]
    fn download_falls_back_from_corrupt_or_404_primary_to_verified_mirror() {
        let payload = b"verified-model-bytes-0123456789";
        let hash: &'static str = Box::leak(sha256_hex(payload).into_boxed_str());
        let (bad_404, hits_404, h1) = spawn_http(vec![
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let (bad_hash, hits_bad, h2) = spawn_http(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ntamperd".to_vec(),
        ]);
        let mut good_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        good_resp.extend_from_slice(payload);
        let (good_url, hits_good, h3) = spawn_http(vec![good_resp]);

        let dir = tempfile::tempdir().unwrap();
        let model = ModelArtifact {
            name: "test-mirror.onnx",
            url: "https://unused.example/model",
            mirrors: &[],
            max_size: payload.len() as u64,
            sha256: hash,
        };
        let mut progress = Vec::new();
        let ready = artifact_from_urls(
            dir.path(),
            &model,
            &[bad_404, bad_hash, good_url],
            true,
            &mut |p| progress.push(p),
            &|| true,
        )
        .unwrap();
        assert_eq!(std::fs::read(&ready).unwrap(), payload);
        assert_eq!(hits_404.load(Ordering::SeqCst), 1);
        assert_eq!(hits_bad.load(Ordering::SeqCst), 1);
        assert_eq!(hits_good.load(Ordering::SeqCst), 1);
        assert!(!part_path(dir.path(), &model).exists());
        assert!(progress
            .iter()
            .any(|p| matches!(p, Progress::Downloading { percent: 100, .. })));
        h1.join().unwrap();
        h2.join().unwrap();
        h3.join().unwrap();

        // Once downloaded, offline reuse succeeds without touching the network.
        let offline = artifact_from_urls(
            dir.path(),
            &model,
            &[],
            false,
            &mut |_| panic!("cached model should not report download progress"),
            &|| true,
        )
        .unwrap();
        assert_eq!(offline, ready);
    }

    #[test]
    fn download_resumes_truncated_transfer_with_http_range_and_recovers_corrupt_partial() {
        let payload = b"0123456789abcdef-verified-payload";
        let hash: &'static str = Box::leak(sha256_hex(payload).into_boxed_str());
        let split = 10usize;
        // Response 1: claims full Content-Length, truncates after `split` bytes.
        let mut part1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        part1.extend_from_slice(&payload[..split]);
        // Response 2: honors Range header with 206 Partial Content for the remainder.
        let mut part2 = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            split,
            payload.len() - 1,
            payload.len(),
            payload.len() - split
        )
        .into_bytes();
        part2.extend_from_slice(&payload[split..]);

        let (url, _, handle) = spawn_http(vec![part1, part2]);
        let dir = tempfile::tempdir().unwrap();
        let model = ModelArtifact {
            name: "test-resume.onnx",
            url: "https://unused.example/resume",
            mirrors: &[],
            max_size: payload.len() as u64,
            sha256: hash,
        };
        let ready = artifact_from_urls(
            dir.path(),
            &model,
            std::slice::from_ref(&url),
            true,
            &mut |_| {},
            &|| true,
        )
        .unwrap();
        assert_eq!(std::fs::read(&ready).unwrap(), payload);
        let requests = handle.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={split}-")),
            "expected Range resume request, got: {}",
            requests[1]
        );

        // Corrupt partial on disk: 206 finishes with wrong SHA-256, so the
        // downloader discards the partial and retries cleanly from byte 0.
        std::fs::remove_file(&ready).unwrap();
        std::fs::write(part_path(dir.path(), &model), b"BAD-PREFIX").unwrap();
        let mut resumed_tail = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len() - 1,
            payload.len(),
            payload.len() - 10
        )
        .into_bytes();
        resumed_tail.extend_from_slice(&payload[10..]);
        let mut full = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        full.extend_from_slice(payload);
        let (url2, _, handle2) = spawn_http(vec![resumed_tail, full]);
        let recovered =
            artifact_from_urls(dir.path(), &model, &[url2], true, &mut |_| {}, &|| true).unwrap();
        assert_eq!(std::fs::read(&recovered).unwrap(), payload);
        let requests2 = handle2.join().unwrap();
        assert_eq!(requests2.len(), 2);
        assert!(!requests2[1].to_ascii_lowercase().contains("range:"));
    }

    #[test]
    fn cancellation_preserves_partial_download_and_resumes_on_retry() {
        let payload = vec![b'x'; 131_072];
        let hash: &'static str = Box::leak(sha256_hex(&payload).into_boxed_str());
        let mut resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        resp1.extend_from_slice(&payload);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_clone = payload.clone();
        let server = std::thread::spawn(move || {
            // Request 1: stream full body; client cancels after first chunk.
            let (mut sock1, _) = listener.accept().unwrap();
            sock1
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut req1 = Vec::new();
            let mut tmp = [0u8; 1024];
            while !req1.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock1.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                req1.extend_from_slice(&tmp[..n]);
            }
            let _ = sock1.write_all(&resp1);
            drop(sock1);

            // Request 2: honor Range header and send remaining tail.
            let (mut sock2, _) = listener.accept().unwrap();
            sock2
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut req2 = Vec::new();
            while !req2.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock2.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                req2.extend_from_slice(&tmp[..n]);
            }
            let req2_str = String::from_utf8_lossy(&req2).into_owned();
            let offset: usize = req2_str
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    let rest = lower.strip_prefix("range: bytes=")?;
                    rest.strip_suffix('-')?.trim().parse().ok()
                })
                .expect("expected Range resume header after cancellation");
            let mut resp2 = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                offset,
                payload_clone.len() - 1,
                payload_clone.len(),
                payload_clone.len() - offset
            )
            .into_bytes();
            resp2.extend_from_slice(&payload_clone[offset..]);
            let _ = sock2.write_all(&resp2);
            offset
        });

        let dir = tempfile::tempdir().unwrap();
        let model = ModelArtifact {
            name: "test-cancel.onnx",
            url: "https://unused.example/cancel",
            mirrors: &[],
            max_size: payload.len() as u64,
            sha256: hash,
        };
        let url = format!("http://{addr}/cancel.onnx");
        let calls = AtomicUsize::new(0);
        let cancelled = artifact_from_urls(
            dir.path(),
            &model,
            std::slice::from_ref(&url),
            true,
            &mut |_| {},
            &|| calls.fetch_add(1, Ordering::SeqCst) < 4,
        );
        assert!(matches!(cancelled, Err(Error::Cancelled)));
        let partial = part_path(dir.path(), &model);
        assert!(partial.is_file());
        let saved = std::fs::metadata(&partial).unwrap().len();
        assert!(saved > 0 && saved < payload.len() as u64);

        let ready =
            artifact_from_urls(dir.path(), &model, &[url], true, &mut |_| {}, &|| true).unwrap();
        assert_eq!(std::fs::read(&ready).unwrap(), payload);
        assert_eq!(server.join().unwrap(), saved as usize);
    }
}
