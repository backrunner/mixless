//! # QuaAudio (`quaaudio`)
//!
//! Cleanroom high-compression lossless & perceptual binaural spatial VBR audio codec
//! with dual-level solid compression (`.qaa` seekable solid clusters + `.qaab` multi-track solid banks)
//! designed for **QuaEngine**.
//!
//! Lossless mode reproduces 8/16/24/32-bit integer and 32-bit float PCM bit-exactly at any
//! sample rate (see [`lossless`]).

pub mod bank;
pub mod dsp;
pub mod entropy;
pub mod format;
pub mod lossless;
pub(crate) mod lossless_td;
pub mod lossy;
pub(crate) mod parallel;
pub mod simd;
pub mod stream;
pub mod wasm_ffi;
pub mod wav;

pub use bank::{
    build_solid_bank, build_solid_bank_with_level, create_qaar_stub, decode_bank_track,
    list_solid_bank, probe_solid_bank, BankTrackInput, BankTrackMeta, DecodedAudio,
    SolidBankArchive, DEFAULT_SOLID_CHUNK_BUDGET,
};
pub use format::{
    is_qaa, is_qaab, is_qaar, CodecMode, QaaHeader, QaarPointer, QuaAudioError, SamplePrecision,
    QAAB_MAGIC, QAAR_MAGIC, QAA_MAGIC,
};
pub use lossless::{decode_lossless_qaa, encode_lossless_qaa, encode_lossless_qaa_with_level};
pub use lossy::{
    decode_lossy_vbr_qaa, encode_lossy_quality_qaa, encode_lossy_quality_qaa_with_level,
    encode_lossy_vbr_qaa, encode_lossy_vbr_qaa_with_level, quality_to_global_q_db,
};
pub use parallel::{set_background_priority, with_max_threads};
pub use stream::QaaStreamDecoder;
pub use wav::{parse_wav, write_wav_exact, write_wav_pcm16, WavData};

/// Encoder policy only. Both levels use the same bitstream and decoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompressionLevel {
    /// Preserve VBR target accuracy and avoid the extra lossless predictor search.
    #[default]
    Standard,
    /// Spend more build time on smaller files. VBR may exceed its target ratio
    /// without changing the quantized audio.
    High,
}

/// Scale that maps integer PCM of `precision` onto `[-1.0, 1.0)`.
pub(crate) fn int_pcm_scale(precision: SamplePrecision) -> f32 {
    match precision {
        SamplePrecision::Int8 => 1.0 / 128.0,
        SamplePrecision::Int16 => 1.0 / 32_768.0,
        SamplePrecision::Int24 => 1.0 / 8_388_608.0,
        SamplePrecision::Int32 => 1.0 / 2_147_483_648.0,
        // Only used for version 1 lossless files, which stored float input as 24-bit integers.
        SamplePrecision::Float32 => 1.0 / 8_388_608.0,
    }
}

/// Convert decoded PCM into `f32` samples, writing into `out` (`out.len() == pcm.len()`).
///
/// Integer precisions are normalised to `[-1.0, 1.0)`. `Float32` buffers hold exact IEEE-754
/// bit patterns (format version 2) and are reinterpreted without any rounding.
pub fn pcm_i32_to_f32_into(pcm: &[i32], precision: SamplePrecision, out: &mut [f32]) {
    if precision == SamplePrecision::Float32 {
        for (o, &v) in out.iter_mut().zip(pcm) {
            *o = f32::from_bits(v as u32);
        }
    } else {
        simd::pcm_i32_to_f32_into(pcm, int_pcm_scale(precision), out);
    }
}

/// Convert decoded PCM into `f32` samples (see [`pcm_i32_to_f32_into`]).
pub fn pcm_i32_to_f32(pcm: &[i32], precision: SamplePrecision) -> Vec<f32> {
    let mut out = vec![0.0f32; pcm.len()];
    pcm_i32_to_f32_into(pcm, precision, &mut out);
    out
}

/// Convert interleaved PCM directly into planar channel-contiguous `f32` (`[ch0..., ch1...]`).
pub fn pcm_i32_to_planar_f32(pcm: &[i32], channels: usize, precision: SamplePrecision) -> Vec<f32> {
    let ch = channels.max(1);
    if ch == 1 {
        return pcm_i32_to_f32(pcm, precision);
    }
    let frames = pcm.len() / ch;
    let mut out = vec![0.0f32; frames * ch];
    if precision == SamplePrecision::Float32 {
        for i in 0..frames {
            let src_base = i * ch;
            for c in 0..ch {
                out[c * frames + i] = f32::from_bits(pcm[src_base + c] as u32);
            }
        }
    } else {
        let scale = int_pcm_scale(precision);
        for i in 0..frames {
            let src_base = i * ch;
            for c in 0..ch {
                out[c * frames + i] = (pcm[src_base + c] as f32 * scale).clamp(-1.0, 1.0);
            }
        }
    }
    out
}

/// Convert interleaved `f32` PCM into planar channel-contiguous `f32` (`[ch0..., ch1...]`).
pub fn interleaved_f32_to_planar(pcm: &[f32], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    if ch <= 1 {
        return pcm.to_vec();
    }
    let frames = pcm.len() / ch;
    let mut out = vec![0.0f32; frames * ch];
    for i in 0..frames {
        let src_base = i * ch;
        for c in 0..ch {
            out[c * frames + i] = pcm[src_base + c];
        }
    }
    out
}

/// Version 1 lossless files stored `Float32` input as 24-bit integers. Rewrite such samples
/// as IEEE-754 bit patterns so every lossless `Float32` buffer has the same meaning.
pub(crate) fn legacy_float_ints_to_bits(pcm: &mut [i32]) {
    for v in pcm.iter_mut() {
        *v = ((*v as f32) * (1.0 / 8_388_608.0)).to_bits() as i32;
    }
}

/// Parse a RIFF/WAVE file and encode it losslessly. 8/16/24/32-bit integer and 32-bit float
/// PCM are reproduced bit-exactly at any supported sample rate.
pub fn encode_wav_lossless(
    wav_bytes: &[u8],
    level: CompressionLevel,
) -> Result<Vec<u8>, QuaAudioError> {
    let wav = parse_wav(wav_bytes)?;
    encode_lossless_qaa_with_level(
        &wav.pcm_i32,
        wav.channels,
        wav.sample_rate,
        wav.precision,
        true,
        level,
    )
}

/// Decode a `.qaa` file into a RIFF/WAVE buffer. Lossless files come back in their original
/// sample format bit-exactly; lossy files are written as float, 24-bit or 16-bit PCM.
pub fn decode_qaa_to_wav(bytes: &[u8]) -> Result<Vec<u8>, QuaAudioError> {
    let d = decode_qaa(bytes)?;
    Ok(write_wav_exact(
        d.sample_rate,
        d.channels,
        d.precision,
        d.pcm_i32.as_deref(),
        &d.pcm_f32,
    ))
}

/// Unified `.qaa` decoder returning normalized `f32` PCM (plus exact `i32` PCM when `Lossless`).
pub fn decode_qaa(bytes: &[u8]) -> Result<DecodedAudio, QuaAudioError> {
    let header = QaaHeader::decode(bytes)?;
    match header.mode {
        CodecMode::Lossless => {
            let ints = decode_lossless_qaa(bytes, &header)?;
            let floats = pcm_i32_to_f32(&ints, header.precision);
            Ok(DecodedAudio {
                sample_rate: header.sample_rate,
                channels: header.channels,
                precision: header.precision,
                mode: header.mode,
                total_samples: header.total_samples,
                pcm_i32: Some(ints),
                pcm_f32: floats,
            })
        }
        CodecMode::LossyVbr { .. } | CodecMode::LossyQuality { .. } => {
            let floats = decode_lossy_vbr_qaa(bytes, &header)?;
            Ok(DecodedAudio {
                sample_rate: header.sample_rate,
                channels: header.channels,
                precision: header.precision,
                mode: header.mode,
                total_samples: header.total_samples,
                pcm_i32: None,
                pcm_f32: floats,
            })
        }
    }
}

/// Playback-oriented `.qaa` decoder that drops intermediate lossless `i32` buffers immediately,
/// returning only normalized interleaved `f32` PCM (`pcm_i32: None`).
pub fn decode_qaa_f32_only(bytes: &[u8]) -> Result<DecodedAudio, QuaAudioError> {
    let header = QaaHeader::decode(bytes)?;
    let floats = match header.mode {
        CodecMode::Lossless => {
            let ints = decode_lossless_qaa(bytes, &header)?;
            pcm_i32_to_f32(&ints, header.precision)
        }
        CodecMode::LossyVbr { .. } | CodecMode::LossyQuality { .. } => {
            decode_lossy_vbr_qaa(bytes, &header)?
        }
    };
    Ok(DecodedAudio {
        sample_rate: header.sample_rate,
        channels: header.channels,
        precision: header.precision,
        mode: header.mode,
        total_samples: header.total_samples,
        pcm_i32: None,
        pcm_f32: floats,
    })
}

/// WebAudio-oriented `.qaa` decoder returning planar channel-contiguous `f32` PCM (`[ch0..., ch1...]`)
/// and immediately releasing intermediate `i32` / interleaved buffers (`pcm_i32: None`).
pub fn decode_qaa_planar_f32(bytes: &[u8]) -> Result<DecodedAudio, QuaAudioError> {
    let header = QaaHeader::decode(bytes)?;
    let ch = header.channels as usize;
    let floats = match header.mode {
        CodecMode::Lossless => {
            let ints = decode_lossless_qaa(bytes, &header)?;
            pcm_i32_to_planar_f32(&ints, ch, header.precision)
        }
        CodecMode::LossyVbr { .. } | CodecMode::LossyQuality { .. } => {
            let interleaved = decode_lossy_vbr_qaa(bytes, &header)?;
            if ch <= 1 {
                interleaved
            } else {
                interleaved_f32_to_planar(&interleaved, ch)
            }
        }
    };
    Ok(DecodedAudio {
        sample_rate: header.sample_rate,
        channels: header.channels,
        precision: header.precision,
        mode: header.mode,
        total_samples: header.total_samples,
        pcm_i32: None,
        pcm_f32: floats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::psycho::plan_window_shapes;
    use crate::dsp::transform::{
        float_imdct_overlap_add, float_mdct_frame, int_mdct_cluster_forward,
        int_mdct_cluster_inverse,
    };
    use crate::entropy::lz_solid::{
        solid_compress, solid_compress_multistream, solid_decompress, solid_decompress_multistream,
    };
    use crate::format::FRAME_SAMPLES;
    use std::f32::consts::PI;

    #[test]
    fn reversible_int_mdct_is_bit_exact_on_arbitrary_24bit_signals() {
        let frames = 8;
        let n = frames * FRAME_SAMPLES;
        let mut orig = Vec::with_capacity(n);
        let mut seed = 0x1234_5678u32;
        for i in 0..n {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = ((seed >> 14) as i32) - 131_072;
            let tone = ((2.0 * PI * 440.0 * (i as f32) / 48_000.0).sin() * 2_000_000.0) as i32;
            orig.push(tone + noise);
        }
        let short_flags = [false, false, true, false, true, true, false, false];
        let mut work = orig.clone();
        int_mdct_cluster_forward(&mut work, &short_flags);
        assert_ne!(work, orig);
        int_mdct_cluster_inverse(&mut work, &short_flags);
        assert_eq!(work, orig, "IntMDCT must be 100% bit-exact reversible");
    }

    #[test]
    fn adaptive_float_mdct_window_switching_cancels_aliasing_to_precision_floor() {
        let num_frames = 10;
        let total_len = (num_frames + 1) * FRAME_SAMPLES;
        let mut sig = vec![0.0f32; total_len];
        for i in FRAME_SAMPLES..(total_len - FRAME_SAMPLES) {
            let t = i as f32 / 48_000.0;
            sig[i] = 0.55 * (2.0 * PI * 620.0 * t).sin() + 0.30 * (2.0 * PI * 9400.0 * t).cos();
        }
        let wants_short = [
            false, false, false, true, true, false, false, true, false, false,
        ];
        let shapes = plan_window_shapes(num_frames, &wants_short);

        let mut ola = vec![0.0f32; total_len];
        let mut spec = [0.0f32; FRAME_SAMPLES];
        for f in 0..num_frames {
            float_mdct_frame(
                &sig[f * FRAME_SAMPLES..(f + 2) * FRAME_SAMPLES],
                shapes[f],
                &mut spec,
            );
            float_imdct_overlap_add(
                &spec,
                shapes[f],
                &mut ola[f * FRAME_SAMPLES..(f + 2) * FRAME_SAMPLES],
            );
        }

        let mut max_err = 0.0f32;
        for i in FRAME_SAMPLES..(total_len - FRAME_SAMPLES) {
            max_err = max_err.max((sig[i] - ola[i]).abs());
        }
        assert!(
            max_err < 2e-5,
            "TDAC reconstruction error too large across window switches: {max_err}"
        );
    }

    #[test]
    fn solid_lz_rans_roundtrips_repetitive_and_random_streams() {
        let mut buf = Vec::new();
        for rep in 0..40 {
            for b in 0..32u8 {
                buf.push(b.wrapping_add((rep % 3) as u8));
            }
        }
        let comp = solid_compress(&buf, 65_536);
        assert!(comp.len() < buf.len() / 3);
        let mut pos = 0;
        let dec = solid_decompress(&comp, &mut pos).unwrap();
        assert_eq!(dec, buf);
    }

    #[test]
    fn lossless_qaa_achieves_bit_exact_roundtrip_and_massive_blank_compression() {
        let sr = 48_000u32;
        let ch = 2u8;
        let total = 48_000 * 3; // 3 seconds stereo 16-bit = 576,000 bytes PCM!
        let mut pcm = vec![0i32; total * 2];

        // 0.0s..0.8s: leading digital silence (omitted!)
        // 0.8s..1.4s: rich harmonic stereo chord
        for i in (48_000 * 8 / 10)..(48_000 * 14 / 10) {
            let t = i as f32 / sr as f32;
            let m = ((2.0 * PI * 330.0 * t).sin() * 14000.0
                + (2.0 * PI * 660.0 * t).sin() * 7000.0
                + (2.0 * PI * 1320.0 * t).cos() * 3500.0) as i32;
            let s = ((2.0 * PI * 440.0 * t).sin() * 2000.0) as i32;
            pcm[i * 2] = m + s;
            pcm[i * 2 + 1] = m - s;
        }
        // 1.4s..2.0s: mid-track silent gap (omitted!)
        // 2.0s..2.3s: centered mono-in-stereo voice formant simulation (Side omitted!)
        for i in (48_000 * 2)..(48_000 * 23 / 10) {
            let t = i as f32 / sr as f32;
            let v = ((2.0 * PI * 220.0 * t).sin() * 12000.0 + (2.0 * PI * 880.0 * t).sin() * 4000.0)
                as i32;
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
        }
        // 2.3s..3.0s: trailing digital silence (omitted!)

        let qaa = encode_lossless_qaa(&pcm, ch, sr, SamplePrecision::Int16, true).unwrap();
        let raw_bytes = total * 2 * 2;
        assert!(
            qaa.len() * 6 < raw_bytes,
            "expected >6x lossless compression on sparse/harmonic track, got {} vs {}",
            qaa.len(),
            raw_bytes
        );

        let dec = decode_qaa(&qaa).unwrap();
        assert_eq!(dec.pcm_i32.as_deref().unwrap(), &pcm[..]);
    }

    #[test]
    fn lossy_vbr_preserves_high_frequencies_and_stereo_spatial_pan_and_width() {
        let sr = 48_000u32;
        let n = 48_000 * 2; // 2 seconds stereo
        let mut pcm = vec![0.0f32; n * 2];
        let mut rng = 0xCAFE_BABEu32;

        for i in 0..n {
            let t = i as f32 / sr as f32;
            // Baseband panned left-ish + crisp 14 kHz & 17.5 kHz HF shimmer + wide decorrelated room air
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let air = ((rng as i32) as f32 / 2_147_483_648.0) * 0.04;

            let low = 0.45 * (2.0 * PI * 440.0 * t).sin();
            let hf1 = 0.14 * (2.0 * PI * 14_200.0 * t).sin();
            let hf2 = 0.09 * (2.0 * PI * 17_600.0 * t).cos();
            let wide_side = 0.12 * (2.0 * PI * 5200.0 * t + 1.1).sin() + air;

            pcm[i * 2] = (0.85 * (low + hf1 + hf2) + wide_side).clamp(-1.0, 1.0);
            pcm[i * 2 + 1] = (0.45 * (low + hf1 + hf2) - wide_side).clamp(-1.0, 1.0);
        }

        let target_ratio = 10.0f32;
        let qaa =
            encode_lossy_vbr_qaa(&pcm, 2, sr, SamplePrecision::Int16, target_ratio, true).unwrap();
        let raw_bytes = n * 2 * 2;
        let actual_ratio = raw_bytes as f32 / qaa.len() as f32;
        assert!(
            (actual_ratio - target_ratio).abs() < 3.0,
            "VBR ratio {actual_ratio:.2}x should track target {target_ratio:.2}x"
        );

        let dec = decode_qaa(&qaa).unwrap();
        assert_eq!(dec.pcm_f32.len(), pcm.len());

        // Verify Left > Right spatial energy balance (ILD) is preserved
        let (mut el, mut er, mut dot_lr) = (0.0f64, 0.0f64, 0.0f64);
        for i in 4096..(n - 4096) {
            let l = dec.pcm_f32[i * 2] as f64;
            let r = dec.pcm_f32[i * 2 + 1] as f64;
            el += l * l;
            er += r * r;
            dot_lr += l * r;
        }
        assert!(el > er * 1.4, "Left-panned spatial ILD must be preserved");
        let coherence = dot_lr / (el * er).sqrt();
        assert!(
            coherence < 0.96,
            "Stereo width (IC < 1.0) must not collapse to mono: {coherence}"
        );

        // Verify >12 kHz high-frequency energy is preserved (first-difference HPF check)
        let mut orig_hf = 0.0f64;
        let mut dec_hf = 0.0f64;
        for i in 4096..(n - 4096) {
            let d_orig = (pcm[i * 2] - pcm[(i - 1) * 2]) as f64;
            let d_dec = (dec.pcm_f32[i * 2] - dec.pcm_f32[(i - 1) * 2]) as f64;
            orig_hf += d_orig * d_orig;
            dec_hf += d_dec * d_dec;
        }
        let hf_ratio = dec_hf / orig_hf;
        assert!(
            hf_ratio > 0.55 && hf_ratio < 1.65,
            "High-frequency energy retention out of range: {hf_ratio:.3}"
        );
    }

    #[test]
    fn solid_bank_qaab_compresses_multi_track_voice_set_better_than_separate_files() {
        let sr = 48_000u32;
        let len = 24_000; // 0.5s per voice clip
        let mut tracks = Vec::new();
        let mut separate_sum = 0usize;

        for idx in 0..8 {
            let mut pcm = vec![0i32; len];
            for i in 2000..(len - 3000) {
                let t = i as f32 / sr as f32;
                let f0 = 190.0 + (idx as f32) * 3.0;
                pcm[i] = ((2.0 * PI * f0 * t).sin() * 11_000.0
                    + (2.0 * PI * f0 * 2.0 * t).sin() * 5000.0
                    + (2.0 * PI * f0 * 3.0 * t).cos() * 2200.0) as i32;
            }
            let single = encode_lossless_qaa(&pcm, 1, sr, SamplePrecision::Int16, true).unwrap();
            separate_sum += single.len();

            let pcm_f32 = pcm_i32_to_f32(&pcm, SamplePrecision::Int16);
            tracks.push(BankTrackInput {
                key: format!("voice/ch01/line-{idx:03}.ogg"),
                sample_rate: sr,
                channels: 1,
                precision: SamplePrecision::Int16,
                mode: CodecMode::Lossless,
                pcm_i32: pcm,
                pcm_f32,
            });
        }

        let (bank_bytes, metas) = build_solid_bank(&tracks, DEFAULT_SOLID_CHUNK_BUDGET).unwrap();
        assert_eq!(metas.len(), 8);
        assert!(
            bank_bytes.len() < separate_sum,
            "Solid bank ({}) should be smaller than separate QAA files ({})",
            bank_bytes.len(),
            separate_sum
        );

        for tr in &tracks {
            let dec = decode_bank_track(&bank_bytes, &tr.key).unwrap();
            assert_eq!(dec.pcm_i32.as_deref().unwrap(), &tr.pcm_i32[..]);
        }

        // Verify stateful SolidBankArchive LRU cache + write_wav_pcm16 handoff
        let archive = SolidBankArchive::open(std::sync::Arc::from(bank_bytes)).unwrap();
        for tr in &tracks {
            let dec = archive.decode_track(&tr.key).unwrap();
            assert_eq!(dec.pcm_i32.as_deref().unwrap(), &tr.pcm_i32[..]);
            let wav16 = write_wav_pcm16(
                dec.sample_rate,
                dec.channels,
                dec.pcm_i32.as_deref(),
                &dec.pcm_f32,
                dec.precision,
            );
            let reparsed = parse_wav(&wav16).unwrap();
            assert_eq!(reparsed.pcm_i32, tr.pcm_i32);
        }
    }

    #[test]
    fn solid_lz_3rep_lazy_and_mag8_multistream_roundtrip() {
        let mut s0 = Vec::with_capacity(4096);
        let mut s1 = Vec::with_capacity(4096);
        for i in 0..4096usize {
            // Interleaved 3-stride structure exercises rep0, rep1, rep2 + lazy match choices
            let stride_a = ((i * 7) % 19) as u8;
            let stride_b = if i % 64 < 4 { 0xF4 } else { (i % 9) as u8 };
            s0.push(stride_a ^ ((i / 256) as u8));
            s1.push(if stride_b > 12 {
                stride_b
            } else {
                stride_b / 2
            });
        }
        let s2 = vec![
            0u8, 1, 3, 0, 2, 1, 0, 9, 27, 81, 0, 1, 3, 0, 2, 1, 0, 9, 27, 81, 0, 0, 0, 1,
        ];
        let packed = solid_compress_multistream(&[&s0, &s1, &s2], 65_536);
        assert!(packed.len() < s0.len() + s1.len());
        let mut pos = 0usize;
        let out = solid_decompress_multistream(&packed, &mut pos, 3).unwrap();
        assert_eq!(out[0], s0);
        assert_eq!(out[1], s1);
        assert_eq!(out[2], s2);

        // Also test skewed Mag8 rANS block directly through solid_compress
        let skewed: Vec<u8> = (0..1500)
            .map(|i| match i % 7 {
                0..=3 => 0,
                4 => 1,
                5 => 3,
                _ => ((i * 13) & 31) as u8,
            })
            .collect();
        let comp_m = solid_compress(&skewed, 65_536);
        let mut p = 0;
        let dec_m = solid_decompress(&comp_m, &mut p).unwrap();
        assert_eq!(dec_m, skewed);
    }

    #[test]
    fn lossless_v2_fractional_bin_vibrato_transient_and_24bit_bit_exact() {
        let sr = 48_000u32;
        let total = 48_000 * 2;
        let mut pcm = vec![0i32; total];
        for i in 2048..(total - 2048) {
            let t = i as f32 / sr as f32;
            // Fractional bin fundamental + vibrato sweep + transient impulses in 24-bit range
            let vib = 1.0 + 0.018 * (2.0 * PI * 5.5 * t).sin();
            let f0 = 205.3 * vib;
            let harm = (2.0 * PI * f0 * t).sin() * 2_200_000.0
                + (2.0 * PI * 2.0 * f0 * t).sin() * 950_000.0
                + (2.0 * PI * 3.0 * f0 * t).cos() * 420_000.0;
            let click = if i == 30_000 || i == 62_000 {
                1_500_000.0
            } else {
                0.0
            };
            pcm[i] = (harm + click) as i32;
        }
        let qaa = encode_lossless_qaa(&pcm, 1, sr, SamplePrecision::Int24, true).unwrap();
        let raw_bytes = total * 3;
        assert!(
            qaa.len() * 2 < raw_bytes,
            "expected solid lossless gain on 24-bit vibrato signal: {} vs {}",
            qaa.len(),
            raw_bytes
        );
        let dec = decode_qaa(&qaa).unwrap();
        assert_eq!(dec.pcm_i32.as_deref().unwrap(), &pcm[..]);
    }

    #[test]
    fn solid_bank_qaab_interleaved_characters_uses_acoustic_tsp_ordering() {
        let sr = 48_000u32;
        let len = 24_000;
        let mut tracks = Vec::new();
        // Deliberately interleave Alice (bright 480Hz+harmonics) and Bob (deep 115Hz bass) in filenames
        let defs = [
            ("voice/scene01_alice.wav", 480.0f32, 0.7f32),
            ("voice/scene01_bob.wav", 115.0f32, 0.1f32),
            ("voice/scene02_alice.wav", 485.0f32, 0.7f32),
            ("voice/scene02_bob.wav", 118.0f32, 0.1f32),
            ("voice/scene03_alice.wav", 476.0f32, 0.7f32),
            ("voice/scene03_bob.wav", 112.0f32, 0.1f32),
        ];
        for &(key, f0, bright) in &defs {
            let mut pcm = vec![0i32; len];
            for i in 1500..(len - 1500) {
                let t = i as f32 / sr as f32;
                let s = (2.0 * PI * f0 * t).sin() * 9000.0
                    + (2.0 * PI * (f0 * 4.0) * t).sin() * (8000.0 * bright)
                    + (2.0 * PI * (f0 * 7.0) * t).cos() * (5000.0 * bright);
                pcm[i] = s as i32;
            }
            let pcm_f32 = pcm_i32_to_f32(&pcm, SamplePrecision::Int16);
            tracks.push(BankTrackInput {
                key: key.to_string(),
                sample_rate: sr,
                channels: 1,
                precision: SamplePrecision::Int16,
                mode: CodecMode::Lossless,
                pcm_i32: pcm,
                pcm_f32,
            });
        }

        let (bank_bytes, metas) = build_solid_bank(&tracks, DEFAULT_SOLID_CHUNK_BUDGET).unwrap();
        assert_eq!(metas.len(), defs.len());
        // Verify acoustic TSP grouped the 3 Alice lines or 3 Bob lines consecutively!
        let alice_positions: Vec<usize> = metas
            .iter()
            .enumerate()
            .filter_map(|(pos, m)| m.key.contains("alice").then_some(pos))
            .collect();
        let alice_span =
            alice_positions.iter().max().unwrap() - alice_positions.iter().min().unwrap();
        assert_eq!(
            alice_span, 2,
            "Acoustic TSP should cluster Alice's tracks contiguously, got positions {:?}",
            alice_positions
        );
        for tr in &tracks {
            let dec = decode_bank_track(&bank_bytes, &tr.key).unwrap();
            assert_eq!(dec.pcm_i32.as_deref().unwrap(), &tr.pcm_i32[..]);
        }

        // Verify stateful SolidBankArchive LRU cache + write_wav_pcm16 handoff
        let archive = SolidBankArchive::open(std::sync::Arc::from(bank_bytes)).unwrap();
        for tr in &tracks {
            let dec = archive.decode_track(&tr.key).unwrap();
            assert_eq!(dec.pcm_i32.as_deref().unwrap(), &tr.pcm_i32[..]);
            let wav16 = write_wav_pcm16(
                dec.sample_rate,
                dec.channels,
                dec.pcm_i32.as_deref(),
                &dec.pcm_f32,
                dec.precision,
            );
            let reparsed = parse_wav(&wav16).unwrap();
            assert_eq!(reparsed.pcm_i32, tr.pcm_i32);
        }
    }

    #[test]
    fn lossy_vbr_v2_handles_10x_16x_and_24x_targets() {
        let sr = 48_000u32;
        let n = 48_000 * 2;
        let mut pcm = vec![0.0f32; n * 2];
        let mut rng = 0x1357_9BDFu32;
        for i in 0..n {
            let t = i as f32 / sr as f32;
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let air = ((rng as i32) as f32 / 2_147_483_648.0) * 0.03;
            let body = 0.40 * (2.0 * PI * 330.0 * t).sin() + 0.18 * (2.0 * PI * 660.0 * t).sin();
            let hf = 0.10 * (2.0 * PI * 14_800.0 * t).sin();
            let side = 0.10 * (2.0 * PI * 4400.0 * t + 0.8).sin() + air;
            pcm[i * 2] = (0.85 * (body + hf) + side).clamp(-1.0, 1.0);
            pcm[i * 2 + 1] = (0.45 * (body + hf) - side).clamp(-1.0, 1.0);
        }

        let raw_bytes = (n * 2 * 2) as f32;
        for target_ratio in [10.0f32, 16.0f32, 24.0f32] {
            let qaa = encode_lossy_vbr_qaa(&pcm, 2, sr, SamplePrecision::Int16, target_ratio, true)
                .unwrap();
            let actual_ratio = raw_bytes / (qaa.len() as f32);
            assert!(
                (actual_ratio - target_ratio).abs() / target_ratio < 0.25,
                "VBR target {target_ratio}x drifted too far: got {actual_ratio:.2}x ({} B)",
                qaa.len()
            );
            let dec = decode_qaa(&qaa).unwrap();
            assert_eq!(dec.pcm_f32.len(), pcm.len());
            let (mut el, mut er) = (0.0f64, 0.0f64);
            for i in 4096..(n - 4096) {
                el += (dec.pcm_f32[i * 2] as f64).powi(2);
                er += (dec.pcm_f32[i * 2 + 1] as f64).powi(2);
            }
            assert!(
                el > er * 1.3,
                "Left-panned spatial ILD must hold at {target_ratio}x"
            );
        }
    }

    #[test]
    fn solid_bank_parallel_batch_decode_probe_and_thread_limits_match_bit_for_bit() {
        let sr = 44_100u32;
        let n = 140_000usize; // >2 clusters per track to exercise parallel cluster decode
        let freqs = [110.0f64, 220.0, 440.0, 880.0];
        let keys = ["vocals", "drums", "bass", "keys"];
        let tracks: Vec<BankTrackInput> = keys
            .iter()
            .zip(freqs)
            .map(|(&k, f)| {
                let mut pcm = vec![0i32; n * 2];
                for i in 0..n {
                    let t = i as f64 / sr as f64;
                    let s =
                        ((2.0 * std::f64::consts::PI * f * t).sin() * 4_000_000.0).round() as i32;
                    pcm[i * 2] = s;
                    pcm[i * 2 + 1] = -s / 2;
                }
                BankTrackInput {
                    key: k.to_string(),
                    sample_rate: sr,
                    channels: 2,
                    precision: SamplePrecision::Int24,
                    mode: CodecMode::Lossless,
                    pcm_i32: pcm,
                    pcm_f32: Vec::new(),
                }
            })
            .collect();

        let (bank_par, metas_par) = build_solid_bank(&tracks, DEFAULT_SOLID_CHUNK_BUDGET).unwrap();
        let (bank_ser, metas_ser) = with_max_threads(1, || {
            build_solid_bank(&tracks, DEFAULT_SOLID_CHUNK_BUDGET).unwrap()
        });
        assert_eq!(bank_par, bank_ser);
        assert_eq!(metas_par, metas_ser);

        let probed =
            probe_solid_bank(&mut std::io::Cursor::new(&bank_par), bank_par.len() as u64).unwrap();
        assert_eq!(probed, metas_par);
        assert!(probe_solid_bank(
            &mut std::io::Cursor::new(&bank_par),
            (bank_par.len() - 1) as u64,
        )
        .is_err());

        let archive = SolidBankArchive::open(std::sync::Arc::from(bank_par)).unwrap();
        let batch_full = archive.decode_tracks_f32_only(&keys).unwrap();
        let batch_bounded = with_max_threads(2, || archive.decode_tracks_f32_only(&keys).unwrap());
        let batch_serial = with_max_threads(1, || archive.decode_tracks_f32_only(&keys).unwrap());
        for i in 0..keys.len() {
            let single = archive.decode_track_f32_only(keys[i]).unwrap();
            assert_eq!(batch_full[i].pcm_f32, single.pcm_f32);
            assert_eq!(batch_bounded[i].pcm_f32, single.pcm_f32);
            assert_eq!(batch_serial[i].pcm_f32, single.pcm_f32);
        }
    }
}
