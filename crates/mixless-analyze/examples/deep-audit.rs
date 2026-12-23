//! Upgrade audited source tracks using the same native inference as the desktop.
use std::{path::Path, time::Instant};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: first operation in main, before any worker threads.
    unsafe { mixless_stems::disable_inference_telemetry() };
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(5..=6).contains(&args.len()) {
        return Err("deep-audit ANALYSES PATHS MODEL_DIR CACHE_DIR OUTPUT [four|m|s]".into());
    }
    let mut tracks: Vec<mixless_protocol::TrackAnalysis> =
        serde_json::from_slice(&std::fs::read(&args[0])?)?;
    let paths: Vec<String> = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    if tracks.len() != paths.len() {
        return Err("Mismatched track count".into());
    }
    use mixless_protocol::StemModel;
    let model = match args.get(5).map(String::as_str) {
        None | Some("four") => StemModel::Four,
        Some("m") => StemModel::DeFormerM,
        Some("s") => StemModel::DeFormerS,
        _ => return Err("Expected four, m or s".into()),
    };
    let processor =
        mixless_stems::Processor::new((&args[2]).into(), (&args[3]).into(), !model.six())
            .select(model);
    processor.set_six_stem_fast(std::env::var("MIXLESS_DEFORMER_FAST").as_deref() == Ok("1"));
    for (track, path) in tracks.iter_mut().zip(paths) {
        let start = Instant::now();
        // Never blend a second set of estimates into bars weighted by a previous model.
        if track.stems.is_some() {
            *track =
                mixless_analyze::Analyzer::new().analyze_track(track.track_id, Path::new(&path))?;
        }
        let hash = mixless_library::stem_content_hash(Path::new(&path))?;
        let stems = processor.analyze(
            &hash,
            track.duration_sec,
            || {
                mixless_engine::decode_file(Path::new(&path))
                    .map_err(|e| mixless_stems::Error::Model(e.to_string()))
            },
            &mut |_| {},
            &|| true,
        )?;
        if stems.separator_sha256 != model.artifact().sha256 {
            return Err("Cached checkpoint differs from requested model".into());
        }
        let note_count = stems.notes.len();
        if !mixless_analyze::Analyzer::apply_stems(track, stems) {
            return Err("Evidence did not cover source audio".into());
        }
        eprintln!(
            "Track {}: {note_count} notes, {:.2}s, {}",
            track.track_id.0,
            start.elapsed().as_secs_f64(),
            processor.cache_path(&hash).display()
        );
    }
    std::fs::write(&args[4], serde_json::to_vec(&tracks)?)?;
    Ok(())
}
