//! Blocking HTTP and digest work, used only on the updater worker.
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const JSON_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

fn user_agent() -> String {
    format!("mixless/{}", env!("CARGO_PKG_VERSION"))
}

pub(super) fn get_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let ua = user_agent();
    let response = mixless_net::open_get(
        url,
        &[("User-Agent", ua.as_str())],
        CONNECT_TIMEOUT,
        JSON_READ_TIMEOUT,
    )
    .map_err(|e| format!("GET {url}: {e}"))?;
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("GET {url}: HTTP {status}"));
    }
    let bytes = response
        .read_to_vec(MAX_JSON_BYTES)
        .map_err(|e| format!("GET {url}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("GET {url}: {e}"))
}

pub(super) fn download(url: &str, dest: &Path, progress: impl Fn(u8)) -> Result<(), String> {
    progress(0);
    let mut last_percent = 0;
    let ua = user_agent();
    let response = mixless_net::open_get(
        url,
        &[("User-Agent", ua.as_str())],
        CONNECT_TIMEOUT,
        DOWNLOAD_READ_TIMEOUT,
    )
    .map_err(|e| format!("Download failed: {e}"))?;
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("Download failed: HTTP {status}"));
    }
    let total = response.content_length().unwrap_or(0);
    let mut reader = response.into_reader();
    let mut file =
        fs::File::create(dest).map_err(|e| format!("Cannot write {}: {e}", dest.display()))?;
    let mut written = 0u64;
    let mut buf = [0u8; 262144];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("Cannot write {}: {e}", dest.display()))?;
        written += n as u64;
        if total > 0 {
            let percent = (written.saturating_mul(100) / total).min(99) as u8;
            if percent != last_percent {
                progress(percent);
                last_percent = percent;
            }
        }
    }
    if total > 0 && written != total {
        return Err("Download truncated".into());
    }
    file.sync_all()
        .map_err(|e| format!("Cannot flush download: {e}"))?;
    progress(100);
    Ok(())
}

pub(super) fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buf = [0u8; 262144];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    let actual = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if actual != expected.to_ascii_lowercase() {
        return Err("Update checksum mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
