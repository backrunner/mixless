//! Cleanroom cluster-by-cluster streaming `.qaa` decoder (`QaaStreamDecoder`) with
//! O(1)-memory rolling overlap-add for LossyVbr and O(log C) sample-accurate seeking.

use std::sync::Arc;

use crate::entropy::lz_solid::solid_decompress_multistream;
use crate::format::{
    read_varint, ClusterEntry, CodecMode, QaaHeader, QuaAudioError, FRAME_SAMPLES,
};
use crate::lossless::decode_lossless_cluster;
use crate::lossy::{decode_lossy_cluster_with_offset, LOSSY_CLUSTER_ZERO};

/// Stateful, memory-bounded cluster-streaming decoder for `.qaa` files.
///
/// Opens a `.qaa` payload by parsing only the 48-byte `QaaHeader` and `20 * N`-byte
/// cluster seek table (< 10 us startup), then decodes only the active cluster (~1s window)
/// into normalized interleaved `f32` PCM as playback advances or seeks.
pub struct QaaStreamDecoder {
    bytes: Arc<[u8]>,
    header: QaaHeader,
    entries: Vec<(ClusterEntry, usize)>,
    sample_cursor: u64,
    decoded_cluster_idx: Option<usize>,
    cluster_sample_start: u64,
    cluster_sample_len: usize,
    cluster_pcm_f32: Vec<f32>,
    scratch_i32: Vec<i32>,
    lossy_next_cluster: usize,
    lossy_tail: Vec<Vec<f32>>,
    lossy_ola: Vec<Vec<f32>>,
}

impl QaaStreamDecoder {
    pub fn new(bytes: Arc<[u8]>) -> Result<Self, QuaAudioError> {
        let header = QaaHeader::decode(&bytes)?;
        let ch = header.channels as usize;
        if bytes.len() < QaaHeader::FIXED_LEN + 4 {
            return Err(QuaAudioError::InvalidFormat(
                "truncated QAA1 cluster count".into(),
            ));
        }
        let mut pos = QaaHeader::FIXED_LEN;
        let num_clusters = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + num_clusters.saturating_mul(20) > bytes.len() {
            return Err(QuaAudioError::InvalidFormat(
                "truncated QAA1 cluster table".into(),
            ));
        }

        let mut raw_entries = Vec::with_capacity(num_clusters);
        for _ in 0..num_clusters {
            let sample_offset = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            let sample_count = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap());
            let compressed_size = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
            let flags = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap());
            pos += 20;
            raw_entries.push(ClusterEntry {
                sample_offset,
                sample_count,
                compressed_size,
                flags,
            });
        }

        let mut entries = Vec::with_capacity(num_clusters);
        for entry in raw_entries {
            let c_len = entry.compressed_size as usize;
            if pos + c_len > bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated QAA1 cluster payload".into(),
                ));
            }
            entries.push((entry, pos));
            pos += c_len;
        }

        let lossy_tail = if header.mode.is_lossy() {
            vec![vec![0.0f32; FRAME_SAMPLES]; ch]
        } else {
            Vec::new()
        };

        Ok(Self {
            bytes,
            header,
            entries,
            sample_cursor: 0,
            decoded_cluster_idx: None,
            cluster_sample_start: 0,
            cluster_sample_len: 0,
            cluster_pcm_f32: Vec::new(),
            scratch_i32: Vec::new(),
            lossy_next_cluster: 0,
            lossy_tail,
            lossy_ola: vec![Vec::new(); ch],
        })
    }

    pub fn header(&self) -> &QaaHeader {
        &self.header
    }

    pub fn sample_cursor(&self) -> u64 {
        self.sample_cursor
    }

    pub fn seek_to_sample(&mut self, sample_idx: u64) -> Result<(), QuaAudioError> {
        let clamped = sample_idx.min(self.header.total_samples);
        self.sample_cursor = clamped;

        let lead = self.header.leading_silent_samples;
        let active_samples = self.header.active_samples();
        let active_end = lead.saturating_add(active_samples);
        if clamped < lead || clamped >= active_end || self.entries.is_empty() {
            return Ok(());
        }

        if let Some(c_start) = Some(self.cluster_sample_start)
            .filter(|_| self.decoded_cluster_idx.is_some())
            .filter(|&s| clamped >= s && clamped < s.saturating_add(self.cluster_sample_len as u64))
        {
            let _ = c_start;
            return Ok(());
        }

        if self.header.mode.is_lossy() {
            let target_c = self.find_lossy_cluster_for_sample(clamped);
            if Some(target_c) == self.decoded_cluster_idx {
                return Ok(());
            }
            if target_c < self.lossy_next_cluster || target_c > self.lossy_next_cluster + 1 {
                for ch_tail in &mut self.lossy_tail {
                    ch_tail.fill(0.0);
                }
                self.lossy_next_cluster = target_c.saturating_sub(1);
                self.decoded_cluster_idx = None;
                self.cluster_sample_len = 0;
            }
            while self.lossy_next_cluster <= target_c {
                let next = self.lossy_next_cluster;
                self.decode_lossy_cluster_step(next)?;
            }
        }

        Ok(())
    }

    /// Read interleaved `f32` PCM samples into `dst` (frame-aligned by `channels`),
    /// returning the number of `f32` values written (`0` at EOF).
    pub fn read_interleaved_f32(&mut self, dst: &mut [f32]) -> Result<usize, QuaAudioError> {
        let ch = self.header.channels as usize;
        if ch == 0 {
            return Ok(0);
        }
        let max_frames = dst.len() / ch;
        if max_frames == 0 || self.sample_cursor >= self.header.total_samples {
            return Ok(0);
        }

        let lead = self.header.leading_silent_samples;
        let active_samples = self.header.active_samples();
        let active_end = lead.saturating_add(active_samples);
        let mut written_frames = 0usize;

        while written_frames < max_frames && self.sample_cursor < self.header.total_samples {
            if self.sample_cursor < lead {
                let take = ((lead - self.sample_cursor) as usize).min(max_frames - written_frames);
                dst[written_frames * ch..(written_frames + take) * ch].fill(0.0);
                self.sample_cursor += take as u64;
                written_frames += take;
                continue;
            }

            if self.sample_cursor >= active_end || self.entries.is_empty() {
                let take = ((self.header.total_samples - self.sample_cursor) as usize)
                    .min(max_frames - written_frames);
                dst[written_frames * ch..(written_frames + take) * ch].fill(0.0);
                self.sample_cursor += take as u64;
                written_frames += take;
                continue;
            }

            let in_cached = self.decoded_cluster_idx.is_some()
                && self.sample_cursor >= self.cluster_sample_start
                && self.sample_cursor
                    < self
                        .cluster_sample_start
                        .saturating_add(self.cluster_sample_len as u64);

            if !in_cached {
                match self.header.mode {
                    CodecMode::Lossless => {
                        let c_idx = self.find_lossless_cluster_for_sample(self.sample_cursor);
                        self.decode_lossless_cluster_idx(c_idx)?;
                    }
                    CodecMode::LossyVbr { .. } | CodecMode::LossyQuality { .. } => {
                        let c_idx = self.find_lossy_cluster_for_sample(self.sample_cursor);
                        if c_idx < self.lossy_next_cluster || c_idx > self.lossy_next_cluster + 1 {
                            for ch_tail in &mut self.lossy_tail {
                                ch_tail.fill(0.0);
                            }
                            self.lossy_next_cluster = c_idx.saturating_sub(1);
                        }
                        while self.lossy_next_cluster <= c_idx {
                            let next = self.lossy_next_cluster;
                            self.decode_lossy_cluster_step(next)?;
                        }
                    }
                }
            }

            if self.cluster_sample_len == 0
                || self.sample_cursor < self.cluster_sample_start
                || self.sample_cursor
                    >= self
                        .cluster_sample_start
                        .saturating_add(self.cluster_sample_len as u64)
            {
                // Defensive guard against malformed cluster boundaries.
                let take =
                    ((active_end - self.sample_cursor) as usize).min(max_frames - written_frames);
                dst[written_frames * ch..(written_frames + take) * ch].fill(0.0);
                self.sample_cursor += take as u64;
                written_frames += take;
                continue;
            }

            let offset = (self.sample_cursor - self.cluster_sample_start) as usize;
            let avail = self.cluster_sample_len - offset;
            let take = avail.min(max_frames - written_frames);
            dst[written_frames * ch..(written_frames + take) * ch]
                .copy_from_slice(&self.cluster_pcm_f32[offset * ch..(offset + take) * ch]);
            self.sample_cursor += take as u64;
            written_frames += take;
        }

        Ok(written_frames * ch)
    }

    fn find_lossless_cluster_for_sample(&self, sample_idx: u64) -> usize {
        let part = self
            .entries
            .partition_point(|(entry, _)| entry.sample_offset <= sample_idx);
        part.saturating_sub(1)
            .min(self.entries.len().saturating_sub(1))
    }

    fn find_lossy_cluster_for_sample(&self, sample_idx: u64) -> usize {
        let active_pos = sample_idx.saturating_sub(self.header.leading_silent_samples) as usize;
        for (idx, (entry, _)) in self.entries.iter().enumerate() {
            let fs = (entry.sample_offset as usize) / FRAME_SAMPLES;
            let frames = (entry.sample_count as usize) / FRAME_SAMPLES;
            let fe = fs + frames;
            let emit_end = if idx + 1 == self.entries.len() {
                usize::MAX
            } else {
                fe.saturating_sub(1) * FRAME_SAMPLES
            };
            if active_pos < emit_end {
                return idx;
            }
        }
        self.entries.len().saturating_sub(1)
    }

    fn decode_lossless_cluster_idx(&mut self, c_idx: usize) -> Result<(), QuaAudioError> {
        let (entry, byte_off) = self.entries[c_idx];
        let ch = self.header.channels as usize;
        let s_cnt = entry.sample_count as usize;
        let total_samples = self.header.total_samples as usize;
        if (entry.sample_offset as usize) + s_cnt > total_samples {
            return Err(QuaAudioError::CorruptedStream(
                "cluster sample bounds exceed total_samples".into(),
            ));
        }

        let needed = s_cnt * ch;
        if self.scratch_i32.len() < needed {
            self.scratch_i32.resize(needed, 0);
        }
        let payload = &self.bytes[byte_off..byte_off + entry.compressed_size as usize];
        decode_lossless_cluster(
            payload,
            entry.flags,
            ch,
            s_cnt,
            &mut self.scratch_i32[..needed],
        )?;
        self.cluster_pcm_f32.resize(needed, 0.0);
        if self.header.precision == crate::format::SamplePrecision::Float32
            && self.header.version < crate::format::FORMAT_VERSION
        {
            crate::simd::pcm_i32_to_f32_into(
                &self.scratch_i32[..needed],
                1.0 / 8_388_608.0,
                &mut self.cluster_pcm_f32[..needed],
            );
        } else {
            crate::pcm_i32_to_f32_into(
                &self.scratch_i32[..needed],
                self.header.precision,
                &mut self.cluster_pcm_f32[..needed],
            );
        }
        self.cluster_sample_start = entry.sample_offset;
        self.cluster_sample_len = s_cnt;
        self.decoded_cluster_idx = Some(c_idx);
        Ok(())
    }

    fn decode_lossy_cluster_step(&mut self, c_idx: usize) -> Result<(), QuaAudioError> {
        let (entry, byte_off) = self.entries[c_idx];
        let ch = self.header.channels as usize;
        let active_samples = self.header.active_samples() as usize;
        let lead = self.header.leading_silent_samples;
        let fs = (entry.sample_offset as usize) / FRAME_SAMPLES;
        let frames_in_cluster = (entry.sample_count as usize) / FRAME_SAMPLES;
        let is_last = c_idx + 1 == self.entries.len();

        let ola_samples = (frames_in_cluster + 1) * FRAME_SAMPLES;
        for c in 0..ch {
            if self.lossy_ola[c].len() < ola_samples {
                self.lossy_ola[c].resize(ola_samples, 0.0);
            } else {
                self.lossy_ola[c][..ola_samples].fill(0.0);
            }
            self.lossy_ola[c][..FRAME_SAMPLES].copy_from_slice(&self.lossy_tail[c]);
        }

        if (entry.flags & LOSSY_CLUSTER_ZERO) == 0 {
            let payload = &self.bytes[byte_off..byte_off + entry.compressed_size as usize];
            let mut p = 0usize;
            let comp_len = read_varint(payload, &mut p)? as usize;
            if p + comp_len > payload.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated lossy multistream block".into(),
                ));
            }
            let mut cpos = 0usize;
            let streams = solid_decompress_multistream(&payload[p..p + comp_len], &mut cpos, 3)?;
            p += comp_len;

            let rem_len = read_varint(payload, &mut p)? as usize;
            if p + rem_len > payload.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated lossy remainder stream".into(),
                ));
            }
            let rem_bytes = &payload[p..p + rem_len];
            decode_lossy_cluster_with_offset(
                entry.flags,
                &streams[0],
                &streams[1],
                &streams[2],
                rem_bytes,
                ch,
                self.header.sample_rate,
                fs,
                fs,
                None,
                &mut self.lossy_ola,
            )?;
        }

        // Save trailing overlap window for next contiguous cluster.
        for c in 0..ch {
            self.lossy_tail[c].copy_from_slice(
                &self.lossy_ola[c][frames_in_cluster * FRAME_SAMPLES..ola_samples],
            );
        }

        let (ola_read_off, active_start, raw_emit_samples) = if fs == 0 {
            let max_end = if is_last {
                active_samples
            } else {
                frames_in_cluster.saturating_sub(1) * FRAME_SAMPLES
            };
            (FRAME_SAMPLES, 0usize, max_end.min(active_samples))
        } else {
            let active_start = (fs - 1) * FRAME_SAMPLES;
            let avail_after = active_samples.saturating_sub(active_start);
            let max_emit = if is_last {
                avail_after
            } else {
                (frames_in_cluster * FRAME_SAMPLES).min(avail_after)
            };
            (0usize, active_start, max_emit)
        };

        self.cluster_pcm_f32.resize(raw_emit_samples * ch, 0.0);
        if ch == 2 {
            crate::simd::interleave_stereo_clamp_f32(
                &self.lossy_ola[0][ola_read_off..ola_read_off + raw_emit_samples],
                &self.lossy_ola[1][ola_read_off..ola_read_off + raw_emit_samples],
                &mut self.cluster_pcm_f32[..raw_emit_samples * 2],
            );
        } else {
            for i in 0..raw_emit_samples {
                let dst_base = i * ch;
                for c in 0..ch {
                    self.cluster_pcm_f32[dst_base + c] =
                        self.lossy_ola[c][ola_read_off + i].clamp(-1.0, 1.0);
                }
            }
        }

        self.cluster_sample_start = lead + active_start as u64;
        self.cluster_sample_len = raw_emit_samples;
        self.decoded_cluster_idx = Some(c_idx);
        self.lossy_next_cluster = c_idx + 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SamplePrecision;
    use crate::{decode_qaa, encode_lossless_qaa, encode_lossy_vbr_qaa};
    use std::f32::consts::PI;

    #[test]
    fn stream_decoder_matches_lossless_full_decode_and_seeks_across_clusters() {
        let sr = 48_000u32;
        let ch = 2usize;
        // > 2 clusters (~150k samples = 3.125s, leading silence + 2 clusters + mid silence + tail)
        let total = 152_000usize;
        let mut pcm = vec![0i32; total * ch];
        for i in 6_000..78_000 {
            let t = i as f32 / sr as f32;
            pcm[i * ch] = ((2.0 * PI * 330.0 * t).sin() * 14_000.0) as i32;
            pcm[i * ch + 1] = ((2.0 * PI * 440.0 * t).cos() * 11_000.0) as i32;
        }
        for i in 90_000..145_000 {
            let t = i as f32 / sr as f32;
            let v = ((2.0 * PI * 523.25 * t).sin() * 12_000.0) as i32;
            pcm[i * ch] = v;
            pcm[i * ch + 1] = -v;
        }

        let qaa = encode_lossless_qaa(&pcm, ch as u8, sr, SamplePrecision::Int16, true).unwrap();
        let full = decode_qaa(&qaa).unwrap();

        let mut stream = QaaStreamDecoder::new(Arc::from(qaa)).unwrap();
        let mut streamed = Vec::with_capacity(pcm.len());
        let mut chunk = vec![0.0f32; 512 * ch];
        loop {
            let n = stream.read_interleaved_f32(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            streamed.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(streamed.len(), full.pcm_f32.len());
        assert_eq!(streamed, full.pcm_f32);

        // Seek across clusters and silence regions
        for &target_sample in &[0u64, 5_999, 6_000, 72_000, 95_000, 148_000] {
            stream.seek_to_sample(target_sample).unwrap();
            let n = stream.read_interleaved_f32(&mut chunk).unwrap();
            assert!(n >= ch);
            for j in 0..(n / ch) {
                let s = target_sample as usize + j;
                for c in 0..ch {
                    assert_eq!(
                        chunk[j * ch + c],
                        full.pcm_f32[s * ch + c],
                        "lossless seek mismatch at sample {s} ch {c}"
                    );
                }
            }
        }
    }

    #[test]
    fn stream_decoder_matches_lossy_vbr_tdac_across_multi_cluster_boundaries() {
        let sr = 48_000u32;
        let ch = 2usize;
        // 3.5 seconds stereo (> 2 clusters @ 65536 samples) with leading/trailing silence
        let total = 168_000usize;
        let mut pcm = vec![0.0f32; total * ch];
        for i in 8_000..158_000 {
            let t = i as f32 / sr as f32;
            let body = 0.45 * (2.0 * PI * 392.0 * t).sin() + 0.20 * (2.0 * PI * 784.0 * t).cos();
            let hf = 0.12 * (2.0 * PI * 14_500.0 * t).sin();
            pcm[i * ch] = (0.85 * (body + hf)).clamp(-1.0, 1.0);
            pcm[i * ch + 1] = (0.45 * (body + hf)).clamp(-1.0, 1.0);
        }

        let qaa =
            encode_lossy_vbr_qaa(&pcm, ch as u8, sr, SamplePrecision::Int16, 10.0, true).unwrap();
        let full = decode_qaa(&qaa).unwrap();

        let mut stream = QaaStreamDecoder::new(Arc::from(qaa)).unwrap();
        let mut streamed = Vec::with_capacity(pcm.len());
        let mut chunk = vec![0.0f32; 777 * ch];
        loop {
            let n = stream.read_interleaved_f32(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            streamed.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(streamed.len(), full.pcm_f32.len());
        let mut max_diff = 0.0f32;
        for (a, b) in streamed.iter().zip(full.pcm_f32.iter()) {
            max_diff = max_diff.max((a - b).abs());
        }
        assert!(
            max_diff < 1e-6,
            "streaming lossy TDAC output differed from full decode by {max_diff}"
        );

        // Seek near cluster boundary (active ~65536 + 8000 = 73536) and compare overlap continuity
        for &target_sample in &[0u64, 72_500, 74_500, 140_000] {
            stream.seek_to_sample(target_sample).unwrap();
            let mut probe = vec![0.0f32; 256 * ch];
            let n = stream.read_interleaved_f32(&mut probe).unwrap();
            assert_eq!(n, probe.len());
            let mut seek_diff = 0.0f32;
            for j in 0..n {
                seek_diff =
                    seek_diff.max((probe[j] - full.pcm_f32[target_sample as usize * ch + j]).abs());
            }
            assert!(
                seek_diff < 1e-6,
                "lossy seek mismatch at {target_sample}: {seek_diff}"
            );
        }
    }
}
