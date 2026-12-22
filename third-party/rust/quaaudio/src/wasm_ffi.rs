//! Zero-dependency C-ABI WebAssembly FFI (`wasm32-unknown-unknown`).
//! Allows `@quajs/quaaudio` to instantiate the exact cleanroom Rust codec in Node, Vite,
//! WebWorkers, and Browser WebAudio with `WebAssembly.instantiate` and zero external JS glue!

use std::cell::RefCell;
use std::sync::Arc;

use crate::bank::{decode_bank_track, DecodedAudio, SolidBankArchive};
use crate::decode_qaa;
use crate::format::{CodecMode, QaaHeader};
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
use crate::{
    build_solid_bank_with_level, encode_lossless_qaa_with_level,
    encode_lossy_quality_qaa_with_level, encode_lossy_vbr_qaa_with_level, BankTrackInput,
    CompressionLevel, SamplePrecision, DEFAULT_SOLID_CHUNK_BUDGET,
};
use crate::{decode_qaa_planar_f32, interleaved_f32_to_planar, QaaStreamDecoder};

struct WasmState {
    last_bytes: Vec<u8>,
    last_f32: Vec<f32>,
    last_i32: Vec<i32>,
    last_error: String,
    sample_rate: u32,
    channels: u32,
    total_samples: u64,
    mode: u32,
    precision: u32,
    has_exact_i32: bool,
    mounted_banks: Vec<(u32, SolidBankArchive)>,
    next_bank_id: u32,
    streams: Vec<(u32, QaaStreamDecoder)>,
    next_stream_id: u32,
}

impl Default for WasmState {
    fn default() -> Self {
        Self {
            last_bytes: Vec::new(),
            last_f32: Vec::new(),
            last_i32: Vec::new(),
            last_error: String::new(),
            sample_rate: 0,
            channels: 0,
            total_samples: 0,
            mode: 0,
            precision: 1,
            has_exact_i32: false,
            mounted_banks: Vec::with_capacity(4),
            next_bank_id: 1,
            streams: Vec::new(),
            next_stream_id: 1,
        }
    }
}

fn store_decoded_audio(dec: DecodedAudio) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.sample_rate = dec.sample_rate;
        st.channels = dec.channels as u32;
        st.total_samples = dec.total_samples;
        st.precision = dec.precision as u32;
        st.mode = match dec.mode {
            CodecMode::Lossless => 0,
            CodecMode::LossyVbr { target_ratio_x100 } => target_ratio_x100,
            CodecMode::LossyQuality { quality_x1000 } => (quality_x1000 as u32).max(100),
        };
        st.last_f32 = dec.pcm_f32;
        if let Some(ints) = dec.pcm_i32 {
            st.last_i32 = ints;
            st.has_exact_i32 = true;
        } else {
            st.last_i32 = Vec::new();
            st.has_exact_i32 = false;
        }
        st.last_error.clear();
    });
}

thread_local! {
    static STATE: RefCell<WasmState> = RefCell::new(WasmState::default());
}

#[no_mangle]
pub extern "C" fn qaa_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn qaa_dealloc(ptr: *mut u8, cap: usize) {
    if !ptr.is_null() && cap > 0 {
        drop(Vec::from_raw_parts(ptr, 0, cap));
    }
}

/// Immediately drop and reclaim internal output vectors (`last_bytes`, `last_f32`, `last_i32`)
/// inside WASM heap once JS has copied out the result, preventing decoded PCM from staying pinned.
#[no_mangle]
pub extern "C" fn qaa_release_last_output() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.last_bytes = Vec::new();
        st.last_f32 = Vec::new();
        st.last_i32 = Vec::new();
        st.has_exact_i32 = false;
    });
}

#[no_mangle]
pub extern "C" fn qaa_last_bytes_ptr() -> *const u8 {
    STATE.with(|s| s.borrow().last_bytes.as_ptr())
}

#[no_mangle]
pub extern "C" fn qaa_last_bytes_len() -> usize {
    STATE.with(|s| s.borrow().last_bytes.len())
}

#[no_mangle]
pub extern "C" fn qaa_last_f32_ptr() -> *const f32 {
    STATE.with(|s| s.borrow().last_f32.as_ptr())
}

#[no_mangle]
pub extern "C" fn qaa_last_f32_len() -> usize {
    STATE.with(|s| s.borrow().last_f32.len())
}

#[no_mangle]
pub extern "C" fn qaa_last_i32_ptr() -> *const i32 {
    STATE.with(|s| s.borrow().last_i32.as_ptr())
}

#[no_mangle]
pub extern "C" fn qaa_last_i32_len() -> usize {
    STATE.with(|s| s.borrow().last_i32.len())
}

#[no_mangle]
pub extern "C" fn qaa_last_has_exact_i32() -> u32 {
    STATE.with(|s| u32::from(s.borrow().has_exact_i32))
}

#[no_mangle]
pub extern "C" fn qaa_last_sample_rate() -> u32 {
    STATE.with(|s| s.borrow().sample_rate)
}

#[no_mangle]
pub extern "C" fn qaa_last_channels() -> u32 {
    STATE.with(|s| s.borrow().channels)
}

#[no_mangle]
pub extern "C" fn qaa_last_total_samples_lo() -> u32 {
    STATE.with(|s| s.borrow().total_samples as u32)
}

#[no_mangle]
pub extern "C" fn qaa_last_total_samples_hi() -> u32 {
    STATE.with(|s| (s.borrow().total_samples >> 32) as u32)
}

#[no_mangle]
pub extern "C" fn qaa_last_mode() -> u32 {
    STATE.with(|s| s.borrow().mode)
}

#[no_mangle]
pub extern "C" fn qaa_last_precision() -> u32 {
    STATE.with(|s| s.borrow().precision)
}

#[no_mangle]
pub extern "C" fn qaa_last_error_ptr() -> *const u8 {
    STATE.with(|s| s.borrow().last_error.as_ptr())
}

#[no_mangle]
pub extern "C" fn qaa_last_error_len() -> usize {
    STATE.with(|s| s.borrow().last_error.len())
}

fn set_err(msg: impl Into<String>) -> i32 {
    STATE.with(|s| {
        s.borrow_mut().last_error = msg.into();
    });
    -1
}

#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
fn compression_level(code: u32) -> Option<CompressionLevel> {
    match code {
        0 => Some(CompressionLevel::Standard),
        1 => Some(CompressionLevel::High),
        _ => None,
    }
}

/// Encode integer PCM (`i32` little-endian array) into lossless `.qaa`.
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_lossless_pcm_i32(
    pcm_ptr: *const i32,
    sample_values_len: usize,
    channels: u32,
    sample_rate: u32,
    precision_code: u32,
    solid_clusters: u32,
) -> i32 {
    qaa_encode_lossless_pcm_i32_with_level(
        pcm_ptr,
        sample_values_len,
        channels,
        sample_rate,
        precision_code,
        solid_clusters,
        0,
    )
}

/// As above, with an explicit encoding level (0 = standard, 1 = high).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_lossless_pcm_i32_with_level(
    pcm_ptr: *const i32,
    sample_values_len: usize,
    channels: u32,
    sample_rate: u32,
    precision_code: u32,
    solid_clusters: u32,
    level: u32,
) -> i32 {
    let Some(level) = compression_level(level) else {
        return set_err("invalid compression level");
    };
    let pcm = std::slice::from_raw_parts(pcm_ptr, sample_values_len);
    let prec = match SamplePrecision::from_u8(precision_code as u8) {
        Ok(p) => p,
        Err(e) => return set_err(e.to_string()),
    };
    match encode_lossless_qaa_with_level(
        pcm,
        channels as u8,
        sample_rate,
        prec,
        solid_clusters != 0,
        level,
    ) {
        Ok(bytes) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_bytes = bytes;
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Encode float32 PCM (`[-1.0, 1.0]`) into Lossy VBR `.qaa` with `target_ratio`.
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_lossy_pcm_f32(
    pcm_ptr: *const f32,
    sample_values_len: usize,
    channels: u32,
    sample_rate: u32,
    precision_code: u32,
    target_ratio: f32,
    solid_clusters: u32,
) -> i32 {
    qaa_encode_lossy_pcm_f32_with_level(
        pcm_ptr,
        sample_values_len,
        channels,
        sample_rate,
        precision_code,
        target_ratio,
        solid_clusters,
        0,
    )
}

/// As above, with an explicit encoding level (0 = standard, 1 = high).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_lossy_pcm_f32_with_level(
    pcm_ptr: *const f32,
    sample_values_len: usize,
    channels: u32,
    sample_rate: u32,
    precision_code: u32,
    target_ratio: f32,
    solid_clusters: u32,
    level: u32,
) -> i32 {
    let Some(level) = compression_level(level) else {
        return set_err("invalid compression level");
    };
    let pcm = std::slice::from_raw_parts(pcm_ptr, sample_values_len);
    let prec = SamplePrecision::from_u8(precision_code as u8).unwrap_or(SamplePrecision::Int16);
    match encode_lossy_vbr_qaa_with_level(
        pcm,
        channels as u8,
        sample_rate,
        prec,
        target_ratio,
        solid_clusters != 0,
        level,
    ) {
        Ok(bytes) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_bytes = bytes;
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Encode float32 PCM (`[-1.0, 1.0]`) into Constant-Perceptual-Quality VBR `.qaa` (`quality` in `0.0..=1.0`).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_lossy_quality_pcm_f32_with_level(
    pcm_ptr: *const f32,
    sample_values_len: usize,
    channels: u32,
    sample_rate: u32,
    precision_code: u32,
    quality: f32,
    solid_clusters: u32,
    level: u32,
) -> i32 {
    let Some(level) = compression_level(level) else {
        return set_err("invalid compression level");
    };
    let pcm = std::slice::from_raw_parts(pcm_ptr, sample_values_len);
    let prec = SamplePrecision::from_u8(precision_code as u8).unwrap_or(SamplePrecision::Int16);
    match encode_lossy_quality_qaa_with_level(
        pcm,
        channels as u8,
        sample_rate,
        prec,
        quality,
        solid_clusters != 0,
        level,
    ) {
        Ok(bytes) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_bytes = bytes;
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Encode a WAV byte buffer directly into `.qaa` (`mode: 0 = lossless, 1 = lossy VBR`).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_wav_bytes(
    wav_ptr: *const u8,
    wav_len: usize,
    mode: u32,
    target_ratio: f32,
    solid_clusters: u32,
) -> i32 {
    qaa_encode_wav_bytes_with_level(wav_ptr, wav_len, mode, target_ratio, solid_clusters, 0)
}

/// As above, with an explicit encoding level (0 = standard, 1 = high).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_encode_wav_bytes_with_level(
    wav_ptr: *const u8,
    wav_len: usize,
    mode: u32,
    target_ratio: f32,
    solid_clusters: u32,
    level: u32,
) -> i32 {
    let Some(level) = compression_level(level) else {
        return set_err("invalid compression level");
    };
    let wav_bytes = std::slice::from_raw_parts(wav_ptr, wav_len);
    let wav = match crate::wav::parse_wav(wav_bytes) {
        Ok(w) => w,
        Err(e) => return set_err(e.to_string()),
    };
    let res = if mode == 0 {
        // Float32 WAV keeps its exact IEEE-754 bit patterns in `pcm_i32` (format v2).
        encode_lossless_qaa_with_level(
            &wav.pcm_i32,
            wav.channels,
            wav.sample_rate,
            wav.precision,
            solid_clusters != 0,
            level,
        )
    } else if mode == 2 {
        encode_lossy_quality_qaa_with_level(
            &wav.pcm_f32,
            wav.channels,
            wav.sample_rate,
            wav.precision,
            target_ratio,
            solid_clusters != 0,
            level,
        )
    } else {
        encode_lossy_vbr_qaa_with_level(
            &wav.pcm_f32,
            wav.channels,
            wav.sample_rate,
            wav.precision,
            target_ratio,
            solid_clusters != 0,
            level,
        )
    };
    match res {
        Ok(bytes) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.sample_rate = wav.sample_rate;
                st.channels = wav.channels as u32;
                st.total_samples = (wav.pcm_f32.len() / wav.channels as usize) as u64;
                st.precision = wav.precision as u32;
                st.mode = mode;
                st.last_bytes = bytes;
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Inspect `.qaa` header without decoding samples.
#[no_mangle]
pub unsafe extern "C" fn qaa_inspect_header(ptr: *const u8, len: usize) -> i32 {
    let bytes = std::slice::from_raw_parts(ptr, len);
    match QaaHeader::decode(bytes) {
        Ok(h) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.sample_rate = h.sample_rate;
                st.channels = h.channels as u32;
                st.total_samples = h.total_samples;
                st.precision = h.precision as u32;
                st.mode = match h.mode {
                    CodecMode::Lossless => 0,
                    CodecMode::LossyVbr { target_ratio_x100 } => target_ratio_x100,
                    CodecMode::LossyQuality { quality_x1000 } => (quality_x1000 as u32).max(100),
                };
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Decode `.qaa` bytes into `last_f32` (and `last_i32` when lossless).
#[no_mangle]
pub unsafe extern "C" fn qaa_decode_bytes(ptr: *const u8, len: usize) -> i32 {
    let bytes = std::slice::from_raw_parts(ptr, len);
    match decode_qaa(bytes) {
        Ok(dec) => {
            store_decoded_audio(dec);
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Decode `.qaa` bytes directly into planar channel-contiguous `last_f32` (`[ch0..., ch1...]`)
/// without retaining `last_i32`, tailored for zero-copy WebAudio `AudioBuffer` population.
#[no_mangle]
pub unsafe extern "C" fn qaa_decode_bytes_planar_f32(ptr: *const u8, len: usize) -> i32 {
    let bytes = std::slice::from_raw_parts(ptr, len);
    match decode_qaa_planar_f32(bytes) {
        Ok(dec) => {
            store_decoded_audio(dec);
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Decode a named track from a `.qaab` solid bank into `last_f32` (and `last_i32` if lossless).
#[no_mangle]
pub unsafe extern "C" fn qaa_decode_bank_track(
    bank_ptr: *const u8,
    bank_len: usize,
    key_ptr: *const u8,
    key_len: usize,
) -> i32 {
    let bank = std::slice::from_raw_parts(bank_ptr, bank_len);
    let key = match std::str::from_utf8(std::slice::from_raw_parts(key_ptr, key_len)) {
        Ok(k) => k,
        Err(_) => return set_err("invalid UTF-8 track key"),
    };
    match decode_bank_track(bank, key) {
        Ok(dec) => {
            store_decoded_audio(dec);
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}

/// Mount a `.qaab` solid bank once into WASM memory (with bounded 4-slot LRU & 2-chunk cache)
/// and return a positive `bank_id` handle so subsequent track decodes avoid re-copying and CRC-32.
#[no_mangle]
pub unsafe extern "C" fn qaa_mount_bank(bank_ptr: *const u8, bank_len: usize) -> i32 {
    let bank_bytes = Arc::<[u8]>::from(std::slice::from_raw_parts(bank_ptr, bank_len));
    let archive = match SolidBankArchive::open(bank_bytes) {
        Ok(a) => a,
        Err(e) => return set_err(e.to_string()),
    };
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let id = st.next_bank_id;
        st.next_bank_id = st.next_bank_id.wrapping_add(1).max(1);
        if st.mounted_banks.len() >= 4 {
            st.mounted_banks.remove(0);
        }
        st.mounted_banks.push((id, archive));
        st.last_error.clear();
        id as i32
    })
}

#[no_mangle]
pub extern "C" fn qaa_unmount_bank(bank_id: u32) {
    STATE.with(|s| {
        s.borrow_mut()
            .mounted_banks
            .retain(|(id, _)| *id != bank_id);
    });
}

/// Decode a track from an already-mounted `.qaab` solid bank handle.
/// Returns `0` on success, `-2` if `bank_id` was evicted/unknown (caller may re-mount), `-1` on error.
#[no_mangle]
pub unsafe extern "C" fn qaa_decode_mounted_bank_track(
    bank_id: u32,
    key_ptr: *const u8,
    key_len: usize,
) -> i32 {
    let key = match std::str::from_utf8(std::slice::from_raw_parts(key_ptr, key_len)) {
        Ok(k) => k,
        Err(_) => return set_err("invalid UTF-8 track key"),
    };
    let result = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some(pos) = st.mounted_banks.iter().position(|(id, _)| *id == bank_id) else {
            return Err(-2);
        };
        let entry = st.mounted_banks.remove(pos);
        let decoded = entry.1.decode_track(key);
        st.mounted_banks.push(entry);
        match decoded {
            Ok(dec) => Ok(dec),
            Err(e) => {
                st.last_error = e.to_string();
                Err(-1)
            }
        }
    });
    match result {
        Ok(dec) => {
            store_decoded_audio(dec);
            0
        }
        Err(code) => code,
    }
}

/// Decode a track from a mounted `.qaab` solid bank directly into planar `last_f32` (`[ch0..., ch1...]`)
/// while dropping intermediate `i32` buffers immediately.
#[no_mangle]
pub unsafe extern "C" fn qaa_decode_mounted_bank_track_planar_f32(
    bank_id: u32,
    key_ptr: *const u8,
    key_len: usize,
) -> i32 {
    let key = match std::str::from_utf8(std::slice::from_raw_parts(key_ptr, key_len)) {
        Ok(k) => k,
        Err(_) => return set_err("invalid UTF-8 track key"),
    };
    let result = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some(pos) = st.mounted_banks.iter().position(|(id, _)| *id == bank_id) else {
            return Err(-2);
        };
        let entry = st.mounted_banks.remove(pos);
        let decoded = entry.1.decode_track_planar_f32(key);
        st.mounted_banks.push(entry);
        match decoded {
            Ok(dec) => Ok(dec),
            Err(e) => {
                st.last_error = e.to_string();
                Err(-1)
            }
        }
    });
    match result {
        Ok(dec) => {
            store_decoded_audio(dec);
            0
        }
        Err(code) => code,
    }
}

/// Open a memory-bounded cluster-streaming `.qaa` decoder inside WASM (`O(1)` cluster working set).
/// Populates header metadata (`qaa_last_sample_rate`, `qaa_last_channels`, `qaa_last_total_samples_*`)
/// and returns a positive `stream_id`, or `-1` on error.
#[no_mangle]
pub unsafe extern "C" fn qaa_stream_open(ptr: *const u8, len: usize) -> i32 {
    let raw = Arc::<[u8]>::from(std::slice::from_raw_parts(ptr, len));
    let decoder = match QaaStreamDecoder::new(raw) {
        Ok(d) => d,
        Err(e) => return set_err(e.to_string()),
    };
    let h = decoder.header().clone();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let id = st.next_stream_id;
        st.next_stream_id = st.next_stream_id.wrapping_add(1).max(1);
        st.sample_rate = h.sample_rate;
        st.channels = h.channels as u32;
        st.total_samples = h.total_samples;
        st.precision = h.precision as u32;
        st.mode = match h.mode {
            CodecMode::Lossless => 0,
            CodecMode::LossyVbr { target_ratio_x100 } => target_ratio_x100,
            CodecMode::LossyQuality { quality_x1000 } => (quality_x1000 as u32).max(100),
        };
        st.streams.push((id, decoder));
        st.last_error.clear();
        id as i32
    })
}

#[no_mangle]
pub extern "C" fn qaa_stream_seek(stream_id: u32, sample_lo: u32, sample_hi: u32) -> i32 {
    let target = ((sample_hi as u64) << 32) | (sample_lo as u64);
    let res = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some((_, dec)) = st.streams.iter_mut().find(|(id, _)| *id == stream_id) else {
            return Err("unknown QaaStreamDecoder handle".to_string());
        };
        dec.seek_to_sample(target).map_err(|e| e.to_string())
    });
    match res {
        Ok(()) => 0,
        Err(msg) => set_err(msg),
    }
}

/// Read up to `max_frames` frames from `stream_id` into planar `last_f32` (`[ch0..., ch1...]`).
/// Returns the number of frames read (`0` at EOF), or `-1` on error.
#[no_mangle]
pub extern "C" fn qaa_stream_read_planar_f32(stream_id: u32, max_frames: usize) -> i32 {
    if max_frames == 0 {
        STATE.with(|s| s.borrow_mut().last_f32.clear());
        return 0;
    }
    let res = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let Some((_, dec)) = st.streams.iter_mut().find(|(id, _)| *id == stream_id) else {
            return Err("unknown QaaStreamDecoder handle".to_string());
        };
        let ch = (dec.header().channels as usize).max(1);
        let sr = dec.header().sample_rate;
        let mut interleaved = vec![0.0f32; max_frames.saturating_mul(ch)];
        let vals = dec
            .read_interleaved_f32(&mut interleaved)
            .map_err(|e| e.to_string())?;
        let frames = vals / ch;
        interleaved.truncate(frames * ch);
        let planar = if ch <= 1 {
            interleaved
        } else {
            interleaved_f32_to_planar(&interleaved, ch)
        };
        st.channels = ch as u32;
        st.sample_rate = sr;
        st.last_f32 = planar;
        st.last_i32 = Vec::new();
        st.has_exact_i32 = false;
        st.last_error.clear();
        Ok(frames as i32)
    });
    match res {
        Ok(frames) => frames,
        Err(msg) => set_err(msg),
    }
}

#[no_mangle]
pub extern "C" fn qaa_stream_close(stream_id: u32) {
    STATE.with(|s| {
        s.borrow_mut().streams.retain(|(id, _)| *id != stream_id);
    });
}

/// Build a `.qaab` solid bank from packed WAV inputs:
/// Binary wire format of `packed_ptr`:
/// `[track_count: u32 LE]`, followed by `track_count` records of:
/// `[key_len: u32 LE][key_utf8][mode: u32 LE (0=lossless, >0=target_ratio_x100)][wav_len: u32 LE][wav_bytes]`
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_build_solid_bank_from_wavs(
    packed_ptr: *const u8,
    packed_len: usize,
    chunk_budget: usize,
) -> i32 {
    qaa_build_solid_bank_from_wavs_with_level(packed_ptr, packed_len, chunk_budget, 0)
}

/// As above, with an explicit encoding level (0 = standard, 1 = high).
#[cfg(any(not(target_arch = "wasm32"), feature = "wasm-encoder"))]
#[no_mangle]
pub unsafe extern "C" fn qaa_build_solid_bank_from_wavs_with_level(
    packed_ptr: *const u8,
    packed_len: usize,
    chunk_budget: usize,
    level: u32,
) -> i32 {
    let Some(level) = compression_level(level) else {
        return set_err("invalid compression level");
    };
    let buf = std::slice::from_raw_parts(packed_ptr, packed_len);
    if buf.len() < 4 {
        return set_err("packed bank input too short");
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut pos = 4usize;
    let mut inputs = Vec::with_capacity(count);

    for _ in 0..count {
        if pos + 12 > buf.len() {
            return set_err("truncated packed bank record");
        }
        let klen = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + klen + 8 > buf.len() {
            return set_err("truncated packed bank key");
        }
        let key = match std::str::from_utf8(&buf[pos..pos + klen]) {
            Ok(s) => s.to_string(),
            Err(_) => return set_err("bank key not UTF-8"),
        };
        pos += klen;
        let mode_code = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let wlen = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + wlen > buf.len() {
            return set_err("truncated packed bank WAV bytes");
        }
        let wav = match crate::wav::parse_wav(&buf[pos..pos + wlen]) {
            Ok(w) => w,
            Err(e) => return set_err(format!("{key}: {e}")),
        };
        pos += wlen;
        let mode = if mode_code == 0 {
            CodecMode::Lossless
        } else if (mode_code & 0x8000_0000) != 0 {
            CodecMode::LossyQuality {
                quality_x1000: ((mode_code & 0x7FFF_FFFF).min(1000)) as u16,
            }
        } else {
            CodecMode::LossyVbr {
                target_ratio_x100: mode_code,
            }
        };
        inputs.push(BankTrackInput {
            key,
            sample_rate: wav.sample_rate,
            channels: wav.channels,
            precision: wav.precision,
            mode,
            pcm_i32: wav.pcm_i32,
            pcm_f32: wav.pcm_f32,
        });
    }

    let budget = if chunk_budget == 0 {
        DEFAULT_SOLID_CHUNK_BUDGET
    } else {
        chunk_budget
    };
    match build_solid_bank_with_level(&inputs, budget, level) {
        Ok((bank_bytes, _metas)) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_bytes = bank_bytes;
                st.last_error.clear();
            });
            0
        }
        Err(e) => set_err(e.to_string()),
    }
}
