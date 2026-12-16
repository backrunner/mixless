//! Release model preparation uses the same pinned identities and mirrors as inference.
use mixless_protocol::{ModelArtifact, STEM_MODELS};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_PASSES: usize = 3;

fn valid(dir: &Path, model: &ModelArtifact) -> Result<bool> {
    let mut file = match fs::File::open(dir.join(model.name)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > model.max_size {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == model.sha256)
}

pub fn verify(dir: &Path) -> Result<()> {
    for model in &STEM_MODELS {
        if !valid(dir, model)? {
            return Err(format!(
                "Missing or damaged model: {}",
                dir.join(model.name).display()
            )
            .into());
        }
    }
    Ok(())
}

pub fn download(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let override_base = std::env::var("MIXLESS_MODEL_BASE_URL").ok();
    for model in &STEM_MODELS {
        if valid(dir, model)? {
            continue;
        }
        let urls = model.resolve_urls(override_base.as_deref());
        download_from_urls(dir, model, &urls)?;
    }
    verify(dir)
}

fn download_from_urls(dir: &Path, model: &ModelArtifact, urls: &[String]) -> Result<()> {
    if urls.is_empty() {
        return Err(format!("No download source configured for {}", model.name).into());
    }
    let mut last_error: Option<String> = None;
    let user_agent = concat!("mixless-tools/", env!("CARGO_PKG_VERSION"));
    for pass in 0..MAX_PASSES {
        if pass > 0 {
            std::thread::sleep(Duration::from_secs(pass as u64));
        }
        for url in urls {
            eprintln!("Downloading {} from {}", model.name, url);
            let temp_dir = dir.join(format!(".download-{}", std::process::id()));
            fs::create_dir_all(&temp_dir)?;
            let attempt = (|| -> Result<()> {
                let response = mixless_net::open_get(
                    url,
                    &[("User-Agent", user_agent)],
                    CONNECT_TIMEOUT,
                    READ_TIMEOUT,
                )
                .map_err(|e| format!("GET {url}: {e}"))?;
                let status = response.status();
                if status != 200 {
                    return Err(format!("HTTP {status} from {url}").into());
                }
                if response
                    .content_length()
                    .is_some_and(|len| len > model.max_size)
                {
                    return Err(format!("Model size exceeds limit from {url}").into());
                }
                let mut reader = response.into_reader().take(model.max_size + 1);
                let mut file = fs::File::create(temp_dir.join(model.name))?;
                let written = std::io::copy(&mut reader, &mut file)?;
                file.flush()?;
                file.sync_all()?;
                if written > model.max_size || !valid(&temp_dir, model)? {
                    return Err(format!("Model size or checksum mismatch: {}", model.name).into());
                }
                fs::rename(temp_dir.join(model.name), dir.join(model.name))?;
                Ok(())
            })();
            let _ = fs::remove_dir_all(&temp_dir);
            match attempt {
                Ok(()) => return Ok(()),
                Err(error) => {
                    eprintln!("Attempt failed for {}: {error}", model.name);
                    last_error = Some(error.to_string());
                }
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| format!("Failed to download {}", model.name))
        .into())
}

pub fn bundle(source: Option<&Path>, dest: &Path) -> Result<()> {
    if let Some(source) = source {
        verify(source)?;
        fs::create_dir_all(dest)?;
        for model in &STEM_MODELS {
            super::atomic_copy(&source.join(model.name), &dest.join(model.name))?;
        }
        verify(dest)?;
    } else if dest.exists() {
        // Reusing an output directory must not accidentally turn standard into bundled.
        fs::remove_dir_all(dest)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn packaging_rejects_partial_or_corrupt_models_and_standard_removes_old_weights() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let dest = output.path().join("models");
        assert!(bundle(Some(source.path()), &dest).is_err());
        assert!(!dest.exists());
        for model in &STEM_MODELS {
            fs::write(source.path().join(model.name), b"corrupt").unwrap();
        }
        assert!(bundle(Some(source.path()), &dest).is_err());
        assert!(!dest.exists());
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join(STEM_MODELS[0].name), b"old").unwrap();
        bundle(None, &dest).unwrap();
        assert!(!dest.exists());
    }

    #[test]
    fn tool_download_falls_back_to_verified_mirror() {
        let payload = b"tool-verified-model";
        let hash: &'static str = Box::leak(
            Sha256::digest(payload)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                .into_boxed_str(),
        );
        let serve = |resp: Vec<u8>| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(&resp);
            });
            (format!("http://{addr}/m.onnx"), handle)
        };
        let (bad, h1) = serve(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let mut ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        ok_resp.extend_from_slice(payload);
        let (good, h2) = serve(ok_resp);

        let dir = tempfile::tempdir().unwrap();
        let model = ModelArtifact {
            name: "m.onnx",
            url: "https://unused.example/m.onnx",
            mirrors: &[],
            sha256: hash,
            max_size: payload.len() as u64,
        };
        download_from_urls(dir.path(), &model, &[bad, good]).unwrap();
        assert_eq!(fs::read(dir.path().join("m.onnx")).unwrap(), payload);
        h1.join().unwrap();
        h2.join().unwrap();
    }
}
