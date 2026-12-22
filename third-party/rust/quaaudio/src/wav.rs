//! Cleanroom RIFF/WAVE PCM & IEEE-Float reader and writer (8/16/24/32-bit integer & 32-bit float).

use crate::format::{QuaAudioError, SamplePrecision};

#[derive(Clone, Debug)]
pub struct WavData {
    pub sample_rate: u32,
    pub channels: u8,
    pub precision: SamplePrecision,
    pub pcm_i32: Vec<i32>,
    pub pcm_f32: Vec<f32>,
}

pub fn parse_wav(bytes: &[u8]) -> Result<WavData, QuaAudioError> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(QuaAudioError::InvalidFormat("not a RIFF/WAVE file".into()));
    }

    let mut pos = 12usize;
    let mut fmt_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut valid_bits = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = (pos + chunk_size).min(bytes.len());

        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err(QuaAudioError::InvalidFormat(
                    "WAV fmt chunk too small".into(),
                ));
            }
            fmt_tag = u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap());
            channels = u16::from_le_bytes(bytes[pos + 2..pos + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes(bytes[pos + 14..pos + 16].try_into().unwrap());

            // WAVE_FORMAT_EXTENSIBLE (0xFFFE)
            if fmt_tag == 0xFFFE && chunk_size >= 40 {
                valid_bits = u16::from_le_bytes(bytes[pos + 18..pos + 20].try_into().unwrap());
                fmt_tag = u16::from_le_bytes(bytes[pos + 24..pos + 26].try_into().unwrap());
            }
        } else if chunk_id == b"data" {
            data_slice = Some(&bytes[pos..end]);
            break;
        }

        pos = end + (chunk_size & 1);
    }

    let raw =
        data_slice.ok_or_else(|| QuaAudioError::InvalidFormat("WAV missing data chunk".into()))?;
    if channels == 0 || channels > 8 || sample_rate == 0 {
        return Err(QuaAudioError::Unsupported(format!(
            "unsupported WAV channels={channels} sample_rate={sample_rate}"
        )));
    }

    // `valid_bits` (WAVE_FORMAT_EXTENSIBLE) needs no special handling: padded low bits are
    // zero and the lossless coder strips them as wasted bits.
    let _ = valid_bits;

    match (fmt_tag, bits_per_sample) {
        (1, 8) => {
            let mut pcm_i32 = Vec::with_capacity(raw.len());
            let mut pcm_f32 = Vec::with_capacity(raw.len());
            for &b in raw {
                let s = (b as i32) - 128;
                pcm_i32.push(s);
                pcm_f32.push((s as f32 / 128.0).clamp(-1.0, 1.0));
            }
            Ok(WavData {
                sample_rate,
                channels: channels as u8,
                precision: SamplePrecision::Int8,
                pcm_i32,
                pcm_f32,
            })
        }
        (1, 16) => {
            let n = raw.len() / 2;
            let mut pcm_i32 = Vec::with_capacity(n);
            let mut pcm_f32 = Vec::with_capacity(n);
            for chunk in raw.chunks_exact(2) {
                let s = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
                pcm_i32.push(s);
                pcm_f32.push((s as f32 / 32768.0).clamp(-1.0, 1.0));
            }
            Ok(WavData {
                sample_rate,
                channels: channels as u8,
                precision: SamplePrecision::Int16,
                pcm_i32,
                pcm_f32,
            })
        }
        (1, 24) => {
            let n = raw.len() / 3;
            let mut pcm_i32 = Vec::with_capacity(n);
            let mut pcm_f32 = Vec::with_capacity(n);
            for chunk in raw.chunks_exact(3) {
                let u = (chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16);
                let s = ((u << 8) as i32) >> 8; // sign-extend 24 -> 32
                pcm_i32.push(s);
                pcm_f32.push((s as f32 / 8_388_608.0).clamp(-1.0, 1.0));
            }
            Ok(WavData {
                sample_rate,
                channels: channels as u8,
                precision: SamplePrecision::Int24,
                pcm_i32,
                pcm_f32,
            })
        }
        (1, 32) => {
            let n = raw.len() / 4;
            let mut pcm_i32 = Vec::with_capacity(n);
            let mut pcm_f32 = Vec::with_capacity(n);
            for chunk in raw.chunks_exact(4) {
                let s32 = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                pcm_i32.push(s32);
                pcm_f32.push((s32 as f64 / 2_147_483_648.0) as f32);
            }
            Ok(WavData {
                sample_rate,
                channels: channels as u8,
                precision: SamplePrecision::Int32,
                pcm_i32,
                pcm_f32,
            })
        }
        (3, 32) => {
            // `pcm_i32` keeps the exact IEEE-754 bit patterns for lossless coding; `pcm_f32`
            // is the cleaned signal for lossy coding.
            let n = raw.len() / 4;
            let mut pcm_i32 = Vec::with_capacity(n);
            let mut pcm_f32 = Vec::with_capacity(n);
            for chunk in raw.chunks_exact(4) {
                let bits = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let v = f32::from_bits(bits);
                pcm_i32.push(bits as i32);
                pcm_f32.push(if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
            Ok(WavData {
                sample_rate,
                channels: channels as u8,
                precision: SamplePrecision::Float32,
                pcm_i32,
                pcm_f32,
            })
        }
        _ => Err(QuaAudioError::Unsupported(format!(
            "unsupported WAV format tag={fmt_tag} bits={bits_per_sample}"
        ))),
    }
}

/// Write exact integer WAV (`Int8`, `Int16`, `Int24`, `Int32`) or IEEE Float32 WAV (`Float32`).
///
/// With `pcm_i32` present (lossless decode) the samples are written bit-exactly; `Float32`
/// buffers then hold IEEE-754 bit patterns.
pub fn write_wav_exact(
    sample_rate: u32,
    channels: u8,
    precision: SamplePrecision,
    pcm_i32: Option<&[i32]>,
    pcm_f32: &[f32],
) -> Vec<u8> {
    let ch = channels as u16;
    match (precision, pcm_i32) {
        (SamplePrecision::Int8, Some(ints)) => {
            let data_len = ints.len() as u32;
            let mut out = make_wav_header(1, ch, sample_rate, 8, data_len);
            for &s in ints {
                out.push((s.clamp(-128, 127) + 128) as u8);
            }
            out
        }
        (SamplePrecision::Int16, Some(ints)) => {
            let data_len = (ints.len() * 2) as u32;
            let mut out = make_wav_header(1, ch, sample_rate, 16, data_len);
            for &s in ints {
                let v = s.clamp(-32768, 32767) as i16;
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        }
        (SamplePrecision::Int24, Some(ints)) => {
            let data_len = (ints.len() * 3) as u32;
            let mut out = make_wav_header(1, ch, sample_rate, 24, data_len);
            for &s in ints {
                let v = s.clamp(-8_388_608, 8_388_607);
                let b = v.to_le_bytes();
                out.extend_from_slice(&[b[0], b[1], b[2]]);
            }
            out
        }
        (SamplePrecision::Int32, Some(ints)) => {
            let data_len = (ints.len() * 4) as u32;
            let mut out = make_wav_header(1, ch, sample_rate, 32, data_len);
            for &s in ints {
                out.extend_from_slice(&s.to_le_bytes());
            }
            out
        }
        (SamplePrecision::Float32, Some(bits)) => {
            let data_len = (bits.len() * 4) as u32;
            let mut out = make_wav_header(3, ch, sample_rate, 32, data_len);
            for &b in bits {
                out.extend_from_slice(&b.to_le_bytes());
            }
            out
        }
        (SamplePrecision::Float32, None) => {
            let data_len = (pcm_f32.len() * 4) as u32;
            let mut out = make_wav_header(3, ch, sample_rate, 32, data_len);
            for &v in pcm_f32 {
                out.extend_from_slice(&v.clamp(-1.0, 1.0).to_le_bytes());
            }
            out
        }
        (_, None) => {
            // Lossy decode requested integer precision WAV output (default 16-bit or 24-bit)
            if matches!(precision, SamplePrecision::Int24 | SamplePrecision::Int32) {
                let data_len = (pcm_f32.len() * 3) as u32;
                let mut out = make_wav_header(1, ch, sample_rate, 24, data_len);
                for &v in pcm_f32 {
                    let s = (v.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                    let b = s.to_le_bytes();
                    out.extend_from_slice(&[b[0], b[1], b[2]]);
                }
                out
            } else {
                let data_len = (pcm_f32.len() * 2) as u32;
                let mut out = make_wav_header(1, ch, sample_rate, 16, data_len);
                for &v in pcm_f32 {
                    let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                    out.extend_from_slice(&s.to_le_bytes());
                }
                out
            }
        }
    }
}

fn make_wav_header(
    fmt_tag: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_len: u32,
) -> Vec<u8> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * (block_align as u32);
    let riff_size = 36u32.saturating_add(data_len);
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&fmt_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out
}

/// Serialize any [`crate::DecodedAudio`] to a standard 16-bit PCM RIFF/WAVE buffer
/// compatible with all native engines (Godot AudioStreamWAV, Unity AudioClip, Cocos AudioClip).
pub fn write_wav_pcm16(
    sample_rate: u32,
    channels: u8,
    pcm_i32: Option<&[i32]>,
    pcm_f32: &[f32],
    precision: SamplePrecision,
) -> Vec<u8> {
    let ch = channels as u16;
    if let (Some(ints), SamplePrecision::Int16) = (pcm_i32, precision) {
        let data_len = (ints.len() * 2) as u32;
        let mut out = make_wav_header(1, ch, sample_rate, 16, data_len);
        for &s in ints {
            out.extend_from_slice(&(s.clamp(-32768, 32767) as i16).to_le_bytes());
        }
        return out;
    }
    let data_len = (pcm_f32.len() * 2) as u32;
    let mut out = make_wav_header(1, ch, sample_rate, 16, data_len);
    for &v in pcm_f32 {
        let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}
