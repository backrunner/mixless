use super::*;

#[test]
#[ignore = "Requires MIXLESS_TEST_BUNDLED_MODELS with real pinned weights; runs native inference offline"]
fn bundled_models_analyze_new_audio_offline_after_download_cache_cleanup() {
    let bundled =
        PathBuf::from(std::env::var_os("MIXLESS_TEST_BUNDLED_MODELS").expect("model directory"));
    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("models");
    let processor = Processor::new(downloads.clone(), dir.path().join("stems"), false)
        .with_bundled_models(Some(bundled.clone()));
    let frames = 44100 * 8;
    let samples = (0..frames)
        .flat_map(|i| {
            let value = (i as f32 * 440. * std::f32::consts::TAU / 44100.).sin() * 0.1;
            [value, value]
        })
        .collect();
    let audio = Arc::new(mixless_engine::AudioBuffer {
        samples,
        frames: frames as u64,
        sample_rate: 44100,
        loudness: Default::default(),
    });
    let mut progress = Vec::new();
    let result = processor
        .analyze(
            "bundled-offline-smoke",
            8.,
            || Ok(audio),
            &mut |p| progress.push(p),
            &|| true,
        )
        .unwrap();
    assert!(crate::is_current(&result));
    assert!(progress.contains(&Progress::Saving));
    assert!(!progress
        .iter()
        .any(|p| matches!(p, Progress::Downloading { .. })));
    assert!(
        !downloads.exists(),
        "bundled inference must not populate downloaded models"
    );
    assert_eq!(processor.clear_models().unwrap(), 0);
    assert!(bundled
        .join(mixless_protocol::STEM_SEPARATORS[0].name)
        .is_file());
    crate::verify_bundled_models(&bundled).unwrap();
}

#[test]
#[ignore = "Requires MIXLESS_TEST_BUNDLED_MODELS with real pinned weights; verifies standard HTTP download, inference and offline reuse"]
fn standard_models_download_over_http_and_analyze_new_audio() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let source =
        PathBuf::from(std::env::var_os("MIXLESS_TEST_BUNDLED_MODELS").expect("model directory"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let serve_dir = source.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop.clone();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    sock.set_nonblocking(false).unwrap();
                    sock.set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut req = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = sock.read(&mut buf) else { break };
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let line = String::from_utf8_lossy(&req)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    let target = line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .trim_start_matches('/');
                    let file_path = serve_dir.join(target);
                    if let Ok(mut file) = std::fs::File::open(&file_path) {
                        let len = file.metadata().unwrap().len();
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                        );
                        if sock.write_all(header.as_bytes()).is_ok() {
                            let _ = std::io::copy(&mut file, &mut sock);
                        }
                    } else {
                        let _ = sock.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("models");
    let cache = dir.path().join("stems");
    let prev_base = std::env::var_os("MIXLESS_MODEL_BASE_URL");
    // SAFETY: This ignored test runs with --test-threads=1 against isolated paths.
    unsafe {
        std::env::set_var("MIXLESS_MODEL_BASE_URL", format!("http://{addr}"));
    }
    let result = (|| -> Result<()> {
        let processor = Processor::new(downloads.clone(), cache.clone(), true);
        assert!(!processor.has_bundled_models());
        assert!(!processor.models_ready());

        let frames = 44100 * 8;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = (i as f32 * 440. * std::f32::consts::TAU / 44100.).sin() * 0.1;
                [value, value]
            })
            .collect();
        let audio = Arc::new(mixless_engine::AudioBuffer {
            samples,
            frames: frames as u64,
            sample_rate: 44100,
            loudness: Default::default(),
        });
        let mut progress = Vec::new();
        let analysis = processor.analyze(
            "standard-download-smoke",
            8.,
            || Ok(audio.clone()),
            &mut |p| progress.push(p),
            &|| true,
        )?;
        assert!(crate::is_current(&analysis));
        assert!(progress
            .iter()
            .any(|p| matches!(p, Progress::Downloading { .. })));
        assert!(processor.models_ready());

        // Verify downloaded models execute through the standard verification helper
        // and remain usable offline after the server stops.
        stop.store(true, std::sync::atomic::Ordering::Release);
        let offline = Processor::new(downloads.clone(), dir.path().join("stems-offline"), false);
        assert!(offline.models_ready());
        let mut offline_progress = Vec::new();
        let analysis2 = offline.analyze(
            "standard-offline-reuse",
            8.,
            || Ok(audio),
            &mut |p| offline_progress.push(p),
            &|| true,
        )?;
        assert!(crate::is_current(&analysis2));
        assert!(!offline_progress
            .iter()
            .any(|p| matches!(p, Progress::Downloading { .. })));

        assert!(offline.clear_models()? > 269_000_000);
        assert!(!offline.models_ready());
        Ok(())
    })();
    stop.store(true, std::sync::atomic::Ordering::Release);
    server.join().unwrap();
    unsafe {
        match prev_base {
            Some(val) => std::env::set_var("MIXLESS_MODEL_BASE_URL", val),
            None => std::env::remove_var("MIXLESS_MODEL_BASE_URL"),
        }
    }
    result.unwrap();
}
