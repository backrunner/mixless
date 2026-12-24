use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::TrackType;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Sym(String),
    #[error("no audio track")]
    NoTrack,
    #[error("empty decode")]
    Empty,
}

impl From<SymError> for DecodeError {
    fn from(e: SymError) -> Self {
        DecodeError::Sym(e.to_string())
    }
}

#[derive(Debug)]
pub struct AudioBuffer {
    /// Source-level normalization, measured once off the playback thread.
    pub loudness: crate::Loudness,
    /// Interleaved stereo f32, pre-touched.
    pub samples: Vec<f32>,
    pub frames: u64,
    pub sample_rate: u32,
}

impl AudioBuffer {
    pub fn stereo_at(&self, frame: f64) -> (f32, f32) {
        if self.frames == 0 {
            return (0.0, 0.0);
        }
        let max = (self.frames - 1) as f64;
        if frame < 0.0 || frame > max {
            return (0.0, 0.0);
        }
        let i0 = frame.floor() as usize;
        let t = (frame - i0 as f64) as f32;
        if t == 0.0 {
            return (self.samples[i0 * 2], self.samples[i0 * 2 + 1]);
        }
        let last = self.frames as usize - 1;
        let im1 = i0.saturating_sub(1) * 2;
        let ip0 = i0 * 2;
        let ip1 = (i0 + 1).min(last) * 2;
        let ip2 = (i0 + 2).min(last) * 2;
        let interpolate = |channel| {
            let before = self.samples[im1 + channel];
            let current = self.samples[ip0 + channel];
            let after = self.samples[ip1 + channel];
            let following = self.samples[ip2 + channel];
            let slope = (after - before) * 0.5;
            let quadratic = before - current * 2.5 + after * 2.0 - following * 0.5;
            let cubic = (following - before) * 0.5 + (current - after) * 1.5;
            ((cubic * t + quadratic) * t + slope) * t + current
        };
        (interpolate(0), interpolate(1))
    }
}

/// Strictly bounded process-local loudness memoization (~32 KiB max).
/// Keyed by full Unix inode + ctime + mtime + size revision so any file edit
/// invalidates immediately without storing PCM or unbounded entries.
const MAX_LOUDNESS_CACHE: usize = 512;

#[cfg(unix)]
type FileRevision = (u64, u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
fn file_revision(path: &Path) -> Option<FileRevision> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

#[cfg(unix)]
fn loudness_cache() -> &'static Mutex<VecDeque<(FileRevision, crate::Loudness)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(FileRevision, crate::Loudness)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(64)))
}

#[cfg(unix)]
fn lookup_loudness(rev: FileRevision) -> Option<crate::Loudness> {
    let mut guard = loudness_cache().lock().ok()?;
    let idx = guard.iter().position(|(r, _)| *r == rev)?;
    let entry = guard.remove(idx)?;
    let loudness = entry.1;
    guard.push_back(entry);
    Some(loudness)
}

#[cfg(unix)]
fn store_loudness(rev: FileRevision, loudness: crate::Loudness) {
    let Ok(mut guard) = loudness_cache().lock() else {
        return;
    };
    guard.retain(|(r, _)| *r != rev);
    guard.push_back((rev, loudness));
    while guard.len() > MAX_LOUDNESS_CACHE {
        guard.pop_front();
    }
}

#[inline]
fn all_finite(slice: &[f32]) -> bool {
    // Bitwise exponent mask check auto-vectorizes cleanly with SIMD on aarch64/x86_64.
    slice
        .iter()
        .all(|&x| (x.to_bits() & 0x7f80_0000) != 0x7f80_0000)
}

fn pretouch(samples: &[f32]) {
    // Touch one float per 4 KiB page (1024 f32s) so the audio callback never page-faults.
    let mut acc = 0.0f32;
    for chunk in samples.chunks(1024) {
        acc += chunk[0];
    }
    std::hint::black_box(acc);
}

pub fn decode_file(path: &Path) -> Result<Arc<AudioBuffer>, DecodeError> {
    decode_file_with_loudness(path, None)
}

pub fn decode_file_with_loudness(
    path: &Path,
    cached_loudness: Option<crate::Loudness>,
) -> Result<Arc<AudioBuffer>, DecodeError> {
    #[cfg(unix)]
    let rev_before = file_revision(path);

    let (samples, sr) = decode_samples(path)?;
    let frames = samples.len() / 2;
    if frames == 0 {
        return Err(DecodeError::Empty);
    }
    pretouch(&samples);

    #[cfg(unix)]
    let rev_after = file_revision(path);
    #[cfg(unix)]
    let stable_rev = match (rev_before, rev_after) {
        (Some(a), Some(b)) if a == b => Some(a),
        _ => None,
    };

    let loudness = if let Some(cached) = cached_loudness {
        #[cfg(unix)]
        if let Some(rev) = stable_rev {
            store_loudness(rev, cached);
        }
        cached
    } else {
        #[cfg(unix)]
        let memo = stable_rev.and_then(lookup_loudness);
        #[cfg(not(unix))]
        let memo: Option<crate::Loudness> = None;

        match memo {
            Some(cached) => cached,
            None => {
                let measured = crate::Loudness::measure(&samples, sr);
                #[cfg(unix)]
                if let Some(rev) = stable_rev {
                    store_loudness(rev, measured);
                }
                measured
            }
        }
    };

    Ok(Arc::new(AudioBuffer {
        loudness,
        samples,
        frames: frames as u64,
        sample_rate: sr,
    }))
}

fn decode_samples(path: &Path) -> Result<(Vec<f32>, u32), DecodeError> {
    #[cfg(target_os = "macos")]
    {
        if let Some(result) = macos_ext_audio::try_decode_lossless(path) {
            return result;
        }
    }
    decode_symphonia(path)
}

fn decode_symphonia(path: &Path) -> Result<(Vec<f32>, u32), DecodeError> {
    let file = File::open(path)?;
    let file_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe().probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(DecodeError::NoTrack)?;
    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or(DecodeError::NoTrack)?;
    // When VBR/headerless MP3s omit `num_frames`, estimate ~10x compression ratio
    // so `samples` avoids ~25 multi-megabyte reallocations during decode.
    let estimated_frames = track
        .num_frames
        .unwrap_or_else(|| (file_bytes.saturating_mul(3)).min(48_000 * 60 * 15))
        .min(48_000 * 60 * 30) as usize;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default().gapless(false))?;

    let mut sr = None;
    let mut samples = Vec::with_capacity(estimated_frames * 2);
    // Reuse one conversion buffer across all packets instead of heap-allocating per packet.
    let mut pcm = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error.into()),
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                let rate = buf.spec().rate();
                let channels = buf.spec().channels().count();
                if rate == 0 || channels == 0 || sr.is_some_and(|previous| previous != rate) {
                    return Err(DecodeError::Sym("invalid or changing audio format".into()));
                }
                sr = Some(rate);
                let count = buf.samples_interleaved();
                if count == 0 {
                    continue;
                }
                pcm.resize(count, 0.0f32);
                buf.copy_to_slice_interleaved(&mut pcm);
                if channels == 2 {
                    if !all_finite(&pcm) {
                        return Err(DecodeError::Sym("non-finite audio samples".into()));
                    }
                    samples.extend_from_slice(&pcm);
                } else if channels == 1 {
                    if !all_finite(&pcm) {
                        return Err(DecodeError::Sym("non-finite audio samples".into()));
                    }
                    samples.reserve(pcm.len() * 2);
                    for &s in &pcm {
                        samples.push(s);
                        samples.push(s);
                    }
                } else {
                    samples.reserve((pcm.len() / channels) * 2);
                    for frame in pcm.chunks_exact(channels) {
                        let l = frame[0];
                        let r = frame[1];
                        if !l.is_finite() || !r.is_finite() {
                            return Err(DecodeError::Sym("non-finite audio samples".into()));
                        }
                        samples.push(l);
                        samples.push(r);
                    }
                }
            }
            Err(SymError::DecodeError(_)) => continue,
            Err(error) => return Err(error.into()),
        }
    }

    let rate = sr.ok_or(DecodeError::Empty)?;
    if samples.is_empty() {
        return Err(DecodeError::Empty);
    }
    Ok((samples, rate))
}

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
mod macos_ext_audio {
    use super::{all_finite, DecodeError};
    use core_foundation_sys::{
        base::{kCFAllocatorDefault, Boolean, CFRelease, OSStatus},
        url::{CFURLCreateFromFileSystemRepresentation, CFURLRef},
    };
    use coreaudio_sys::{
        kAudioFormatAppleLossless, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
        kAudioFormatLinearPCM, AudioBuffer, AudioBufferList, AudioStreamBasicDescription,
    };
    use std::{
        ffi::c_void,
        mem::{size_of, MaybeUninit},
        os::unix::ffi::OsStrExt,
        path::Path,
        ptr,
    };

    type ExtAudioFileRef = *mut c_void;

    const PROP_FILE_DATA_FORMAT: u32 = u32::from_be_bytes(*b"ffmt");
    const PROP_CLIENT_DATA_FORMAT: u32 = u32::from_be_bytes(*b"cfmt");
    const PROP_FILE_LENGTH_FRAMES: u32 = u32::from_be_bytes(*b"#frm");

    extern "C" {
        fn ExtAudioFileOpenURL(
            in_url: CFURLRef,
            out_ext_audio_file: *mut ExtAudioFileRef,
        ) -> OSStatus;
        fn ExtAudioFileDispose(in_ext_audio_file: ExtAudioFileRef) -> OSStatus;
        fn ExtAudioFileGetProperty(
            in_ext_audio_file: ExtAudioFileRef,
            in_property_id: u32,
            io_property_data_size: *mut u32,
            out_property_data: *mut c_void,
        ) -> OSStatus;
        fn ExtAudioFileSetProperty(
            in_ext_audio_file: ExtAudioFileRef,
            in_property_id: u32,
            in_property_data_size: u32,
            in_property_data: *const c_void,
        ) -> OSStatus;
        fn ExtAudioFileRead(
            in_ext_audio_file: ExtAudioFileRef,
            io_number_frames: *mut u32,
            io_data: *mut AudioBufferList,
        ) -> OSStatus;
    }

    struct CfUrlGuard(CFURLRef);
    impl Drop for CfUrlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0.cast()) };
            }
        }
    }

    struct ExtFileGuard(ExtAudioFileRef);
    impl Drop for ExtFileGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = ExtAudioFileDispose(self.0);
                }
            }
        }
    }

    fn candidate_extension(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "wav" | "wave" | "aif" | "aiff" | "aifc" | "caf" | "m4a" | "alac"
        )
    }

    /// Native AudioToolbox fast path for sample-exact PCM/WAV/AIFF/CAF and ALAC.
    /// FLAC stays on Symphonia's faster pure-Rust decoder, and lossy MP3/AAC stay on
    /// Symphonia `.gapless(false)` so frame counts and existing cue/stem alignments
    /// never shift by encoder priming frames.
    pub(super) fn try_decode_lossless(path: &Path) -> Option<Result<(Vec<f32>, u32), DecodeError>> {
        if !candidate_extension(path) {
            return None;
        }
        if !path.exists() {
            return None;
        }
        let raw = path.as_os_str().as_bytes();
        if raw.is_empty() {
            return None;
        }
        let url = unsafe {
            CFURLCreateFromFileSystemRepresentation(
                kCFAllocatorDefault,
                raw.as_ptr(),
                raw.len() as isize,
                0 as Boolean,
            )
        };
        if url.is_null() {
            return None;
        }
        let _url_guard = CfUrlGuard(url);

        let mut ext_file: ExtAudioFileRef = ptr::null_mut();
        if unsafe { ExtAudioFileOpenURL(url, &mut ext_file) } != 0 || ext_file.is_null() {
            return None;
        }
        let _file_guard = ExtFileGuard(ext_file);

        let mut file_fmt = MaybeUninit::<AudioStreamBasicDescription>::uninit();
        let mut size = size_of::<AudioStreamBasicDescription>() as u32;
        if unsafe {
            ExtAudioFileGetProperty(
                ext_file,
                PROP_FILE_DATA_FORMAT,
                &mut size,
                file_fmt.as_mut_ptr().cast(),
            )
        } != 0
            || size as usize != size_of::<AudioStreamBasicDescription>()
        {
            return None;
        }
        let file_fmt = unsafe { file_fmt.assume_init() };

        // Restrict to lossless codecs with deterministic sample-zero timing, and 1 or 2
        // channels (>2 channels falls back to Symphonia's exact channel-0/1 selection).
        if !matches!(
            file_fmt.mFormatID,
            kAudioFormatLinearPCM | kAudioFormatAppleLossless
        ) || !matches!(file_fmt.mChannelsPerFrame, 1 | 2)
        {
            return None;
        }
        if !file_fmt.mSampleRate.is_finite()
            || file_fmt.mSampleRate < 1.0
            || file_fmt.mSampleRate > 384_000.0
        {
            return None;
        }
        let sr = file_fmt.mSampleRate.round() as u32;
        if (sr as f64 - file_fmt.mSampleRate).abs() > 0.01 {
            return None;
        }
        let channels = file_fmt.mChannelsPerFrame as usize;

        let mut total_frames: i64 = 0;
        let mut len_size = size_of::<i64>() as u32;
        let _ = unsafe {
            ExtAudioFileGetProperty(
                ext_file,
                PROP_FILE_LENGTH_FRAMES,
                &mut len_size,
                (&mut total_frames as *mut i64).cast(),
            )
        };
        let reserve_frames = (total_frames.max(0) as usize).min(48_000 * 60 * 30);

        let client_fmt = AudioStreamBasicDescription {
            mSampleRate: file_fmt.mSampleRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: (channels * size_of::<f32>()) as u32,
            mFramesPerPacket: 1,
            mBytesPerFrame: (channels * size_of::<f32>()) as u32,
            mChannelsPerFrame: channels as u32,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        if unsafe {
            ExtAudioFileSetProperty(
                ext_file,
                PROP_CLIENT_DATA_FORMAT,
                size_of::<AudioStreamBasicDescription>() as u32,
                (&client_fmt as *const AudioStreamBasicDescription).cast(),
            )
        } != 0
        {
            return None;
        }

        const CHUNK_FRAMES: usize = 65_536;
        let mut samples = Vec::with_capacity(reserve_frames.saturating_mul(2));

        if channels == 2 {
            // Decode into a reusable L2-resident 512 KiB chunk so destination pages
            // are written once instead of zero-filled and immediately overwritten.
            let mut stereo_chunk = vec![0.0f32; CHUNK_FRAMES * 2];
            loop {
                let mut io_frames = CHUNK_FRAMES as u32;
                let mut abl = AudioBufferList {
                    mNumberBuffers: 1,
                    mBuffers: [AudioBuffer {
                        mNumberChannels: 2,
                        mDataByteSize: (CHUNK_FRAMES * 2 * size_of::<f32>()) as u32,
                        mData: stereo_chunk.as_mut_ptr().cast(),
                    }],
                };
                let status = unsafe { ExtAudioFileRead(ext_file, &mut io_frames, &mut abl) };
                if status != 0 {
                    // Any mid-stream container/codec anomaly falls back to Symphonia.
                    return None;
                }
                let got = io_frames as usize;
                if got == 0 {
                    break;
                }
                let slice = &stereo_chunk[..got * 2];
                if !all_finite(slice) {
                    return Some(Err(DecodeError::Sym("non-finite audio samples".into())));
                }
                samples.extend_from_slice(slice);
            }
        } else {
            let mut mono = vec![0.0f32; CHUNK_FRAMES];
            loop {
                let mut io_frames = CHUNK_FRAMES as u32;
                let mut abl = AudioBufferList {
                    mNumberBuffers: 1,
                    mBuffers: [AudioBuffer {
                        mNumberChannels: 1,
                        mDataByteSize: (CHUNK_FRAMES * size_of::<f32>()) as u32,
                        mData: mono.as_mut_ptr().cast(),
                    }],
                };
                let status = unsafe { ExtAudioFileRead(ext_file, &mut io_frames, &mut abl) };
                if status != 0 {
                    return None;
                }
                let got = io_frames as usize;
                if got == 0 {
                    break;
                }
                let slice = &mono[..got];
                if !all_finite(slice) {
                    return Some(Err(DecodeError::Sym("non-finite audio samples".into())));
                }
                samples.reserve(got * 2);
                for &s in slice {
                    samples.push(s);
                    samples.push(s);
                }
            }
        }

        if samples.is_empty() {
            return Some(Err(DecodeError::Empty));
        }
        Some(Ok((samples, sr)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_decode_matches_symphonia_frames_and_detects_non_finite_float_wav() {
        let dir = tempfile::tempdir().unwrap();
        for channels in [1u16, 2u16] {
            let path = dir.path().join(format!("fixture-{channels}ch.wav"));
            let mut writer = hound::WavWriter::create(
                &path,
                hound::WavSpec {
                    channels,
                    sample_rate: 44_100,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for i in 0..8192 {
                let l = ((i as f32 * 0.05).sin() * 16000.0) as i16;
                writer.write_sample(l).unwrap();
                if channels == 2 {
                    writer.write_sample(-l).unwrap();
                }
            }
            writer.finalize().unwrap();

            let fast = decode_file(&path).unwrap();
            let (sym_samples, sym_sr) = decode_symphonia(&path).unwrap();
            assert_eq!(fast.sample_rate, sym_sr);
            assert_eq!(fast.frames as usize * 2, sym_samples.len());
            for (a, b) in fast.samples.iter().zip(&sym_samples) {
                assert!((a - b).abs() <= 1e-4, "mismatch {a} vs {b}");
            }
        }

        let bad_path = dir.path().join("nan.wav");
        let mut raw = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut raw);
            let mut w = hound::WavWriter::new(
                &mut cursor,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 48_000,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            for _ in 0..64 {
                w.write_sample(0.25f32).unwrap();
                w.write_sample(-0.25f32).unwrap();
            }
            w.finalize().unwrap();
        }
        // Overwrite one float32 sample in the `data` chunk with quiet NaN bits.
        let data_pos = raw.windows(4).position(|w| w == b"data").unwrap() + 8;
        raw[data_pos..data_pos + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        std::fs::write(&bad_path, raw).unwrap();
        assert!(decode_file(&bad_path).is_err());
    }
}
