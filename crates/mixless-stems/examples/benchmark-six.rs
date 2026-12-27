//! Same native models and preprocessing as the desktop, bypassing audio caches.
#[cfg(stems_ort)]
#[path = "benchmark-six/reference.rs"]
mod reference;

#[cfg(stems_ort)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: first operation in main, before any worker threads.
    unsafe { mixless_stems::disable_inference_telemetry() };
    use std::{path::PathBuf, time::Instant};
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        return Err("Usage: benchmark-six AUDIO SIX_MODEL_DIR OUTPUT_DIR [START_SECONDS DURATION_SECONDS RUNS]\nSet MIXLESS_DEFORMER=m|s, MIXLESS_STEMS_BACKEND=auto|mlx|cpu, MIXLESS_ORT_THREADS, and optional MIXLESS_ORT_PROFILE_DIR. Use MIXLESS_BENCH_MLX_F32=1 for a full-precision MLX reference.".into());
    }
    let start: f64 = args.get(3).map(|s| s.parse()).transpose()?.unwrap_or(0.);
    let duration: f64 = args.get(4).map(|s| s.parse()).transpose()?.unwrap_or(30.);
    let runs: usize = args.get(5).map(|s| s.parse()).transpose()?.unwrap_or(3);
    if !start.is_finite() || !duration.is_finite() || start < 0. || duration <= 0. || runs == 0 {
        return Err("Invalid benchmark interval or run count".into());
    }
    let audio = mixless_engine::decode_file(std::path::Path::new(&args[0]))?;
    let first = (start * audio.sample_rate as f64) as usize * 2;
    let end =
        (((start + duration) * audio.sample_rate as f64) as usize * 2).min(audio.samples.len());
    let samples = audio
        .samples
        .get(first..end)
        .filter(|s| !s.is_empty())
        .ok_or("Empty interval")?;
    let output = PathBuf::from(&args[2]);
    std::fs::create_dir_all(&output)?;
    let at = Instant::now();
    // A benchmark always uses already downloaded, checksum-verified models.
    let model = match std::env::var("MIXLESS_DEFORMER").as_deref() {
        Ok("s") => mixless_stems::StemModel::DeFormerS,
        Ok("m") | Err(_) => mixless_stems::StemModel::DeFormerM,
        _ => return Err("MIXLESS_DEFORMER must be m or s".into()),
    };
    let dir = std::path::Path::new(&args[1]);
    let fast = std::env::var("MIXLESS_DEFORMER_FAST").as_deref() == Ok("1");
    let mut inference = match std::env::var("MIXLESS_BENCH_MLX_F32").as_deref() {
        Ok("1") => mixless_stems::six::Inference::load_mlx_reference(model, dir)?,
        Ok("0") | Err(std::env::VarError::NotPresent) => {
            mixless_stems::six::Inference::load_with_fast(
                model,
                dir,
                None,
                false,
                fast,
                &mut |_| {},
                &|| true,
            )?
        }
        _ => return Err("MIXLESS_BENCH_MLX_F32 must be 0 or 1".into()),
    };
    let load = at.elapsed().as_secs_f64();
    let reference = std::env::var_os("MIXLESS_BENCH_REFERENCE_DIR")
        .map(|root| {
            let root = PathBuf::from(root);
            if root.canonicalize()? == output.canonicalize()? {
                return Err("Use a separate output directory for the candidate".into());
            }
            reference::load(&root)
        })
        .transpose()?;
    let mut failure = None;
    let mut results = Vec::new();
    for run in 0..runs {
        let at = Instant::now();
        let stems = inference.separate(samples, audio.sample_rate, &mut |_| {}, &|| true)?;
        let separation = at.elapsed().as_secs_f64();
        let at = Instant::now();
        let vocals = inference.transcribe(&stems.audio[0], "vocals", &mut |_| {}, &|| true)?;
        let other = inference.transcribe(&stems.audio[2], "other", &mut |_| {}, &|| true)?;
        let bass = inference.transcribe(&stems.audio[3], "bass", &mut |_| {}, &|| true)?;
        let keys = inference.transcribe(&stems.audio[4], "keys", &mut |_| {}, &|| true)?;
        let notes = at.elapsed().as_secs_f64();
        let comparison = reference
            .as_ref()
            .map(|r| reference::compare(r, &stems.audio))
            .transpose()?;
        let peak = comparison.as_ref().map(|c| c.max_abs);
        if let Some(delta) = peak.filter(|&d| d >= reference::PEAK_LIMIT) {
            // Preserve the failing audio and measurements before returning
            // nonzero. A quiet lane may dominate the relative error.
            failure = Some(format!(
                "Reference difference {delta} reached the 1e-3 peak limit on run {run}"
            ));
        }
        let result = serde_json::json!({
            "run": run,
            "separation_sec": separation,
            "notes_sec": notes,
            "total_sec": separation + notes,
            "notes": vocals.len() + other.len() + bass.len() + keys.len(),
            "residual_rms": stems.residual_rms,
            "reference_max_abs": peak,
            "reference": comparison
        });
        eprintln!("{result}");
        results.push(result);
        if run + 1 == runs || failure.is_some() {
            for (name, samples) in reference::NAMES.into_iter().zip(&stems.audio) {
                let mut wav = hound::WavWriter::create(
                    output.join(format!("{name}.wav")),
                    hound::WavSpec {
                        channels: 2,
                        sample_rate: 44100,
                        bits_per_sample: 32,
                        sample_format: hound::SampleFormat::Float,
                    },
                )?;
                for &sample in samples {
                    wav.write_sample(sample)?;
                }
                wav.finalize()?;
            }
            std::fs::write(
                output.join("notes.json"),
                serde_json::to_vec(
                    &serde_json::json!({"vocals":vocals,"other":other,"keys":keys,"bass":bass}),
                )?,
            )?;
            break;
        }
    }
    let profiles = inference.finish_profiling()?;
    let result = serde_json::json!({"backends":inference.backends(),"load_sec":load,"audio_sec":samples.len() as f64/2./audio.sample_rate as f64,"runs":results,"profiles":profiles});
    std::fs::write(
        output.join("benchmark.json"),
        serde_json::to_vec_pretty(&result)?,
    )?;
    println!("{result}");
    if let Some(error) = failure {
        return Err(error.into());
    }
    Ok(())
}
#[cfg(not(stems_ort))]
fn main() {
    eprintln!("Native model inference is unavailable on this target");
    std::process::exit(1);
}
