//! Lossless 24-bit QuaAudio `.qaab` solid bank storage for multi-stem caches.
//! Packs all stems of one track into a single `stems.qaab` file and runs
//! cluster-parallel encode/decode within Mixless's background CPU budget.
use super::codec_error;
use crate::{
    check,
    storage::{MAX_FRAMES, RATE},
    Error, Result,
};
#[cfg(any(stems_ort, test))]
use ::quaaudio::{
    build_solid_bank_with_level, BankTrackInput, CompressionLevel, DEFAULT_SOLID_CHUNK_BUDGET,
};
use ::quaaudio::{
    probe_solid_bank, set_background_priority, with_max_threads, CodecMode, DecodedAudio,
    SamplePrecision, SolidBankArchive,
};
use mixless_protocol::BackgroundWorkers;
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::{Arc, Once},
};

fn init_background_qos() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        set_background_priority(true);
    });
}

fn with_bounded_threads<T>(max_extra: usize, f: impl FnOnce() -> T) -> T {
    init_background_qos();
    let mut permits = Vec::with_capacity(max_extra);
    while permits.len() < max_extra {
        if let Some(permit) = BackgroundWorkers::try_acquire_helper() {
            permits.push(permit);
        } else {
            break;
        }
    }
    let threads = 1 + permits.len();
    with_max_threads(threads, f)
}

#[cfg(any(stems_ort, test))]
fn validate_and_quantize(samples: &[f32], active: &impl Fn() -> bool) -> Result<(f32, Vec<i32>)> {
    check(active)?;
    if samples.is_empty() || samples.len() % 2 != 0 || samples.len() as u64 / 2 > MAX_FRAMES {
        return Err(codec_error("Invalid stem PCM"));
    }
    let mut peak = 0f32;
    for chunk in samples.chunks(65_536) {
        check(active)?;
        for &s in chunk {
            if !s.is_finite() {
                return Err(codec_error("Invalid stem PCM"));
            }
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
    }
    if peak > 64. {
        return Err(codec_error("Invalid stem PCM"));
    }
    // Power-of-two scaling is exactly reversible in f32 and matches FLAC 24-bit headroom.
    let gain = if peak < 1. {
        1.
    } else {
        2f32.powf(peak.log2().floor() + 1.)
    };
    let scale = 8_388_608.0 / gain as f64;
    let mut pcm = Vec::with_capacity(samples.len());
    for chunk in samples.chunks(65_536) {
        check(active)?;
        pcm.extend(
            chunk
                .iter()
                .map(|&s| ((s as f64 * scale).round() as i32).clamp(-8_388_608, 8_388_607)),
        );
    }
    Ok((gain, pcm))
}

#[cfg(any(stems_ort, test))]
pub(crate) fn write_bank(
    path: &Path,
    sources: &[(&str, &[f32])],
    frames: u64,
    active: &impl Fn() -> bool,
) -> Result<(Vec<f32>, u64, String)> {
    use std::io::Write;
    check(active)?;
    if sources.is_empty() || frames == 0 || frames > MAX_FRAMES {
        return Err(codec_error("Invalid stem bank input"));
    }
    let mut gains = Vec::with_capacity(sources.len());
    let mut inputs = Vec::with_capacity(sources.len());
    for &(name, samples) in sources {
        if samples.len() as u64 != frames * 2 {
            return Err(codec_error("Stem bank duration mismatch"));
        }
        let (gain, pcm_i32) = validate_and_quantize(samples, active)?;
        gains.push(gain);
        inputs.push(BankTrackInput {
            key: name.to_string(),
            sample_rate: RATE,
            channels: 2,
            precision: SamplePrecision::Int24,
            mode: CodecMode::Lossless,
            pcm_i32,
            pcm_f32: Vec::new(),
        });
    }
    check(active)?;
    let (bytes, _) = with_bounded_threads(7, || {
        build_solid_bank_with_level(
            &inputs,
            DEFAULT_SOLID_CHUNK_BUDGET,
            CompressionLevel::Standard,
        )
    })
    .map_err(codec_error)?;
    drop(inputs);
    check(active)?;

    let byte_len = bytes.len() as u64;
    let hash = blake3::hash(&bytes).to_hex().to_string();

    // Refuse to publish an encoder output that cannot round-trip with the exact
    // production timing, checksum and PCM contract.
    let keys: Vec<&str> = sources.iter().map(|&(name, _)| name).collect();
    let archive = SolidBankArchive::open(Arc::from(bytes.as_slice())).map_err(codec_error)?;
    let verified =
        with_bounded_threads(7, || archive.decode_tracks_f32_only(&keys)).map_err(codec_error)?;
    check(active)?;
    for (decoded, &gain) in verified.iter().zip(&gains) {
        validate_decoded(decoded, frames, gain)?;
    }
    drop(verified);
    drop(archive);

    let mut file = File::create(path)?;
    for chunk in bytes.chunks(262_144) {
        check(active)?;
        file.write_all(chunk)?;
    }
    file.sync_all()?;
    Ok((gains, byte_len, hash))
}

pub(crate) fn probe_bank(path: &Path, expected_names: &[&str], expected_frames: u64) -> Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let metas = probe_solid_bank(&mut file, len).map_err(codec_error)?;
    if metas.len() != expected_names.len() {
        return Err(codec_error("Stem bank track count mismatch"));
    }
    for &name in expected_names {
        let Some(meta) = metas.iter().find(|m| m.key == name) else {
            return Err(codec_error(format!("Missing stem '{name}' in bank")));
        };
        if meta.mode != CodecMode::Lossless
            || meta.precision != SamplePrecision::Int24
            || meta.channels != 2
            || meta.sample_rate != RATE
            || meta.total_samples != expected_frames
        {
            return Err(codec_error("Unsupported or unaligned stem bank format"));
        }
    }
    Ok(())
}

fn read_verified_bytes(
    path: &Path,
    expected_bytes: u64,
    expected_blake3: &str,
    six: bool,
    active: &impl Fn() -> bool,
) -> Result<Arc<[u8]>> {
    let corrupt = || {
        if six {
            Error::DamagedAudio
        } else {
            Error::Model("Corrupt stem cache".into())
        }
    };
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len != expected_bytes {
        return Err(corrupt());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    let mut hasher = blake3::Hasher::new();
    let mut block = [0u8; 65_536];
    loop {
        check(active)?;
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        hasher.update(&block[..n]);
        bytes.extend_from_slice(&block[..n]);
    }
    if bytes.len() as u64 != expected_bytes
        || hasher.finalize().to_hex().as_str() != expected_blake3
    {
        return Err(corrupt());
    }
    Ok(Arc::from(bytes))
}

fn validate_decoded(decoded: &DecodedAudio, frames: u64, gain: f32) -> Result<()> {
    if decoded.mode != CodecMode::Lossless
        || decoded.precision != SamplePrecision::Int24
        || decoded.sample_rate != RATE
        || decoded.channels != 2
        || decoded.total_samples != frames
        || decoded.pcm_f32.len() != frames as usize * 2
        || !gain.is_finite()
        || !(1.0..=128.).contains(&gain)
    {
        return Err(codec_error("Stem bank duration or gain mismatch"));
    }
    if decoded.pcm_f32.iter().any(|s| !s.is_finite()) {
        return Err(codec_error("Non-finite stem audio"));
    }
    Ok(())
}

fn apply_gain(mut samples: Vec<f32>, gain: f32) -> Result<Vec<f32>> {
    if gain != 1.0 {
        for s in &mut samples {
            *s *= gain;
            if !s.is_finite() {
                return Err(codec_error("Non-finite stem audio"));
            }
        }
    }
    Ok(samples)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_bank(
    path: &Path,
    names: &[&str],
    frames: u64,
    gains: &[f32],
    expected_bytes: u64,
    expected_blake3: &str,
    six: bool,
    active: &impl Fn() -> bool,
) -> Result<Vec<Vec<f32>>> {
    if names.len() != gains.len() {
        return Err(codec_error("Stem bank gain count mismatch"));
    }
    let bytes = read_verified_bytes(path, expected_bytes, expected_blake3, six, active)?;
    check(active)?;
    let archive = SolidBankArchive::open(bytes).map_err(|e| {
        if six {
            Error::DamagedAudio
        } else {
            codec_error(e)
        }
    })?;
    let decoded =
        with_bounded_threads(7, || archive.decode_tracks_f32_only(names)).map_err(|e| {
            if six {
                Error::DamagedAudio
            } else {
                codec_error(e)
            }
        })?;
    check(active)?;
    let mut out = Vec::with_capacity(decoded.len());
    for (track, &gain) in decoded.into_iter().zip(gains) {
        validate_decoded(&track, frames, gain)?;
        out.push(apply_gain(track.pcm_f32, gain)?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_bank_one(
    path: &Path,
    name: &str,
    frames: u64,
    gain: f32,
    expected_bytes: u64,
    expected_blake3: &str,
    six: bool,
    active: &impl Fn() -> bool,
) -> Result<Vec<f32>> {
    let bytes = read_verified_bytes(path, expected_bytes, expected_blake3, six, active)?;
    check(active)?;
    let archive = SolidBankArchive::open(bytes).map_err(|e| {
        if six {
            Error::DamagedAudio
        } else {
            codec_error(e)
        }
    })?;
    let decoded = with_bounded_threads(7, || archive.decode_track_f32_only(name)).map_err(|e| {
        if six {
            Error::DamagedAudio
        } else {
            codec_error(e)
        }
    })?;
    check(active)?;
    validate_decoded(&decoded, frames, gain)?;
    apply_gain(decoded.pcm_f32, gain)
}
