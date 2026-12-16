//! Fetch verified native assets for packaging; never invoked by the installed app.
use mixless_protocol::inference_runtime::{ARCHIVES, VERSION};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn valid(path: &Path, expected: &str) -> Result<bool> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == expected)
}

pub fn verify(dir: &Path) -> Result<()> {
    for archive in ARCHIVES {
        for &(name, hash) in archive.files {
            if !valid(&dir.join(name), hash)? {
                return Err(format!("Missing or damaged inference runtime: {}. Run prepare-inference-runtime first.", dir.join(name).display()).into());
            }
        }
    }
    Ok(())
}

/// Verify the packaged `.app` runtime layout. Mach-O `.dylib` binaries are
/// modified by `codesign` when signing a release bundle, so their integrity is
/// enforced by `codesign --verify --deep --strict` while this checks presence
/// and verifies the exact SHA-256 of non-Mach-O Metal kernel resources.
pub fn verify_bundle(app: &Path) -> Result<()> {
    let frameworks = app.join("Contents/Frameworks");
    let resources = app.join("Contents/Resources/inference-runtime");
    if frameworks.join(VERSION).exists() {
        return Err(format!(
            "Unexpected nested runtime version directory in {}",
            frameworks.display()
        )
        .into());
    }
    if frameworks.join("mlx.metallib").exists() {
        return Err(format!(
            "Metal kernels must live in Resources, not {}",
            frameworks.display()
        )
        .into());
    }
    for archive in ARCHIVES {
        for &(name, hash) in archive.files {
            if name.ends_with(".metallib") {
                let target = resources.join(name);
                if !valid(&target, hash)? {
                    return Err(format!(
                        "Missing or damaged Metal runtime resource: {}",
                        target.display()
                    )
                    .into());
                }
            } else {
                let target = frameworks.join(name);
                let ok = fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() > 0);
                if !ok {
                    return Err(
                        format!("Missing bundled inference library: {}", target.display()).into(),
                    );
                }
            }
        }
    }
    Ok(())
}

pub fn prepare(root: &Path) -> Result<()> {
    let dir = root.join(VERSION);
    fs::create_dir_all(&dir)?;
    if verify(&dir).is_ok() {
        return Ok(());
    }
    let user_agent = concat!("mixless-tools/", env!("CARGO_PKG_VERSION"));
    for archive in ARCHIVES {
        if archive
            .files
            .iter()
            .all(|(name, hash)| valid(&dir.join(name), hash).unwrap_or(false))
        {
            continue;
        }
        eprintln!("Preparing native inference runtime: {}", archive.prefix);
        let temp = tempfile::tempdir_in(root)?;
        let download = temp.path().join("archive.zip");
        let mut last_error: Option<String> = None;
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(attempt as u64));
            }
            let res = (|| -> Result<()> {
                let response = mixless_net::open_get(
                    archive.url,
                    &[("User-Agent", user_agent)],
                    Duration::from_secs(20),
                    Duration::from_secs(60),
                )
                .map_err(|e| format!("GET {}: {e}", archive.url))?;
                if response.status() != 200 {
                    return Err(
                        format!("HTTP {} downloading {}", response.status(), archive.url).into(),
                    );
                }
                let mut reader = response.into_reader().take(80 * 1024 * 1024 + 1);
                let mut file = fs::File::create(&download)?;
                let size = std::io::copy(&mut reader, &mut file)?;
                file.flush()?;
                file.sync_all()?;
                if size > 80 * 1024 * 1024 || !valid(&download, archive.sha256)? {
                    return Err("Inference archive size/checksum mismatch".into());
                }
                Ok(())
            })();
            match res {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                }
            }
        }
        if let Some(error) = last_error {
            return Err(error.into());
        }
        let mut zip = zip::ZipArchive::new(fs::File::open(download)?)?;
        for &(name, hash) in archive.files {
            let mut entry = zip.by_name(&format!("{}{name}", archive.prefix))?;
            if entry.size() > 160 * 1024 * 1024 {
                return Err("Oversized inference library".into());
            }
            let extracted = temp.path().join(name);
            let mut output = fs::File::create(&extracted)?;
            std::io::copy(&mut entry, &mut output)?;
            output.sync_all()?;
            if !valid(&extracted, hash)? {
                return Err(format!("Inference library checksum mismatch: {name}").into());
            }
            super::atomic_copy(&extracted, &dir.join(name))?;
        }
    }
    verify(&dir)
}

pub fn bundle(source: &Path, frameworks: &Path, resources: &Path) -> Result<()> {
    verify(source)?;
    // Frameworks accepts dylibs directly, or proper .framework bundles. A loose
    // version subdirectory is treated as an invalid nested bundle by codesign.
    let dest = frameworks;
    fs::create_dir_all(dest)?;
    let old_layout = frameworks.join(VERSION);
    if old_layout.is_dir() {
        fs::remove_dir_all(old_layout)?;
    }
    let metal_dir = resources.join("inference-runtime");
    fs::create_dir_all(&metal_dir)?;
    // Metal libraries are resources, not Mach-O code objects. Keeping one in
    // Frameworks makes codesign reject the enclosing app as unsigned nested code.
    let old_metal = frameworks.join("mlx.metallib");
    if old_metal.is_file() {
        fs::remove_file(old_metal)?;
    }
    for archive in ARCHIVES {
        for &(name, hash) in archive.files {
            let target = if name.ends_with(".metallib") {
                metal_dir.join(name)
            } else {
                dest.join(name)
            };
            super::atomic_copy(&source.join(name), &target)?;
            if !valid(&target, hash)? {
                return Err(format!("Bundled inference library checksum mismatch: {name}").into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_or_damaged_runtime_cannot_be_packaged() {
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        assert!(bundle(
            input.path(),
            &output.path().join("Frameworks"),
            &output.path().join("Resources")
        )
        .is_err());
        for artifact in ARCHIVES {
            for &(name, _) in artifact.files {
                fs::write(input.path().join(name), b"corrupt").unwrap();
            }
        }
        assert!(bundle(
            input.path(),
            &output.path().join("Frameworks"),
            &output.path().join("Resources")
        )
        .is_err());
        assert_eq!(fs::read_dir(output.path()).unwrap().count(), 0);
    }

    #[test]
    fn bundle_runtime_check_rejects_missing_dylibs_and_misplaced_metallib() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Mixless.app");
        let frameworks = app.join("Contents/Frameworks");
        let resources = app.join("Contents/Resources/inference-runtime");
        fs::create_dir_all(&frameworks).unwrap();
        fs::create_dir_all(&resources).unwrap();
        assert!(verify_bundle(&app).is_err());
        for archive in ARCHIVES {
            for &(name, _) in archive.files {
                if name.ends_with(".metallib") {
                    fs::write(resources.join(name), b"wrong").unwrap();
                } else {
                    fs::write(frameworks.join(name), b"dylib").unwrap();
                }
            }
        }
        // Corrupt metallib is rejected by exact SHA-256.
        assert!(verify_bundle(&app).is_err());
        // Loose metallib inside Frameworks is rejected even before hashing.
        fs::write(frameworks.join("mlx.metallib"), b"wrong").unwrap();
        assert!(verify_bundle(&app).is_err());
    }
}
