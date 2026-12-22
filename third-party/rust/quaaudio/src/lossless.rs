//! Lossless codec (`CodecMode::Lossless`, default mode): container, cluster dispatch and the
//! version-1 reversible spectral cluster coder.
//!
//! Format version 2 codes clusters with the time-domain coder in `lossless_td`
//! (`CLUSTER_FLAG_TD`), which handles every precision (8/16/24/32-bit integers and bit-exact
//! `Float32`). The spectral coder below still decodes version-1 files, competes per cluster
//! for 8..24-bit PCM at `CompressionLevel::High`, and drives the pooled `High` bank trial.
//!
//! Spectral coder mechanisms:
//! 1. Exact leading & trailing digital silence trimming (`leading_silent_samples`, `trailing_silent_samples`).
//! 2. Per-cluster blank-cluster & constant-channel skipping, wasted-LSB shift stripping, and
//!    reversible Mid/Side integer lifting (`S = L - R`, `M = R + (S >> 1)`) with 1-bit Side-channel elision.
//! 3. Homogeneous 3-stream demultiplexing (`meta`, `quot`, `micro`) + packed uniform `rem`:
//!    separating headers/bitmaps/masks, Rice quotients, and Base-3/Base-5 tuplets eliminates
//!    cross-syntax pollution inside rANS and Lazy LZ77 solid windows.
//! 4. Exact compressed-size competition across:
//!    - Direct Lapped `IntMDCT` (`CH_MODE_SPECTRAL`)
//!    - Reversible 2-Tap Pre-Emphasized `IntMDCT` (`CH_MODE_PREEMPH_SPECTRAL`)
//!    - Adaptive Order-8 Integer Levinson-Durbin LPC Time-Domain Coder (`CH_MODE_WAVE_DELTA`)
//! 5. Per-band spectral predictors: `Raw`, `Lag-1`, `Lag-2 Phase-Inverted`, Deterministic Pure-Integer
//!    Backward-Adaptive Per-Bin Sinusoidal `AR(2)`, `Scaled Lag-2`, `Forward Band AR(2)`, and
//!    `Pitch-Warped Lag-2` (`prev2[k + delta_k]`), plus All-Zero Residual Elision, Base-3 Quintets,
//!    and Base-5 Triplets.

use std::f64::consts::PI;
use std::sync::OnceLock;

use crate::dsp::psycho::{LONG_BAND_EDGES, NUM_BANDS};
use crate::dsp::spatial::{lossless_ms_forward, lossless_ms_inverse};
use crate::dsp::transform::{int_mdct_cluster_forward, int_mdct_cluster_inverse};
use crate::entropy::lz_solid::{
    cluster_payload, cluster_payload_len, compress_pooled_quotients,
    estimate_multistream_entropy_bytes, solid_compress, solid_compress_multistream,
    solid_compress_multistream_cost_fast, solid_decompress_multistream,
};
use crate::entropy::rans::{
    optimal_rice_k, pack_base3_quintets, pack_base5_triplets, split_rice_band,
    unpack_base3_quintets, unpack_base5_triplets, unsplit_rice_band,
};
use crate::format::{
    crc32_i32_samples, read_varint, write_varint, zigzag_decode, zigzag_encode, BitReader,
    BitWriter, ClusterEntry, CodecMode, QaaHeader, QuaAudioError, SamplePrecision,
    DEFAULT_CLUSTER_FRAMES, FORMAT_VERSION, FRAME_SAMPLES, SHORT_BLOCKS_PER_FRAME, SHORT_SAMPLES,
};
use crate::lossless_td::{self, CLUSTER_FLAG_TD};
use crate::parallel::{par_collect, par_for, par_join3};
use crate::simd::{
    ar2_l1_norm_q7_simd, autocorr_lpc8_f64, band_ar2_stats_f64_simd, deinterleave_stereo_i32,
    dot_and_den_i32_simd, interleave_stereo_i32, lpc8_decode_block_simd, lpc8_dot_i32,
    lpc8_encode_block_simd, sad_i32_diff, sad_i32_sum, scaled_l1_norm_q6_simd,
};
use crate::CompressionLevel;

const CLUSTER_FLAG_ALL_ZERO: u32 = 0x01;
const CLUSTER_FLAG_MS_STEREO: u32 = 0x02;

const CH_MODE_ZERO: u8 = 0;
const CH_MODE_CONSTANT: u8 = 1;
const CH_MODE_SPECTRAL: u8 = 2;
const CH_MODE_WAVE_DELTA: u8 = 3;
const CH_MODE_PREEMPH_SPECTRAL: u8 = 4;

#[derive(Clone, Default)]
pub(crate) struct LosslessClusterParts {
    pub flags: u32,
    pub meta: Vec<u8>,
    pub quot: Vec<u8>,
    pub micro: Vec<u8>,
    pub rem: Vec<u8>,
}

#[derive(Clone, Default)]
struct CandStreams {
    meta: Vec<u8>,
    quot: Vec<u8>,
    micro: Vec<u8>,
    rem: Vec<u8>,
}

impl CandStreams {
    fn entropy_estimate(&self) -> usize {
        estimate_multistream_entropy_bytes(&[&self.meta, &self.quot, &self.micro]) + self.rem.len()
    }

    fn compressed_cost(&self) -> usize {
        solid_compress_multistream_cost_fast(&[&self.meta, &self.quot, &self.micro], 16_384)
            + self.rem.len()
    }
}

pub fn encode_lossless_qaa(
    interleaved_pcm: &[i32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    solid_clusters: bool,
) -> Result<Vec<u8>, QuaAudioError> {
    encode_lossless_qaa_with_level(
        interleaved_pcm,
        channels,
        sample_rate,
        precision,
        solid_clusters,
        CompressionLevel::Standard,
    )
}

/// Select the encoder's compression policy without changing the decoder contract.
pub fn encode_lossless_qaa_with_level(
    interleaved_pcm: &[i32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    solid_clusters: bool,
    level: CompressionLevel,
) -> Result<Vec<u8>, QuaAudioError> {
    let ch = channels as usize;
    if ch == 0 || ch > 8 {
        return Err(QuaAudioError::Unsupported(format!(
            "unsupported channel count {ch}"
        )));
    }
    if interleaved_pcm.len() % ch != 0 {
        return Err(QuaAudioError::InvalidFormat(
            "interleaved_pcm length not divisible by channels".into(),
        ));
    }
    let total_samples = (interleaved_pcm.len() / ch) as u64;
    let audio_crc32 = crc32_i32_samples(interleaved_pcm);

    // 1. Exact leading & trailing digital silence trimming
    let mut lead = 0usize;
    let total_frames_samples = total_samples as usize;
    while lead < total_frames_samples {
        let base = lead * ch;
        if interleaved_pcm[base..base + ch].iter().any(|&x| x != 0) {
            break;
        }
        lead += 1;
    }

    let mut trail = 0usize;
    if lead < total_frames_samples {
        while trail < total_frames_samples - lead {
            let idx = total_frames_samples - 1 - trail;
            let base = idx * ch;
            if interleaved_pcm[base..base + ch].iter().any(|&x| x != 0) {
                break;
            }
            trail += 1;
        }
    }

    let active_len = total_frames_samples - lead - trail;
    let cluster_frames = DEFAULT_CLUSTER_FRAMES as u16;
    let cluster_samples = (cluster_frames as usize) * FRAME_SAMPLES;

    let header = QaaHeader {
        version: FORMAT_VERSION,
        mode: CodecMode::Lossless,
        solid_clusters,
        precision,
        channels,
        sample_rate,
        total_samples,
        leading_silent_samples: lead as u64,
        trailing_silent_samples: trail as u64,
        cluster_frames,
        audio_crc32,
    };

    let num_clusters = active_len.div_ceil(cluster_samples);
    let active_pcm = &interleaved_pcm[lead * ch..(lead + active_len) * ch];
    let mut payloads: Vec<(u32, Vec<u8>)> = par_collect(num_clusters, |c_idx| {
        let s_off = c_idx * cluster_samples;
        let s_cnt = (active_len - s_off).min(cluster_samples);
        let slice = &active_pcm[s_off * ch..(s_off + s_cnt) * ch];
        if slice.iter().all(|&v| v == 0) {
            (CLUSTER_FLAG_ALL_ZERO, Vec::new())
        } else {
            (
                CLUSTER_FLAG_TD,
                lossless_td::encode_cluster(slice, ch, s_cnt, precision, sample_rate, level),
            )
        }
    });
    if legacy_competes(precision, level) {
        let legacy = legacy_cluster_payloads(
            active_pcm,
            ch,
            active_len,
            cluster_samples,
            solid_clusters,
            level,
        );
        for (cur, alt) in payloads.iter_mut().zip(legacy) {
            if cur.0 & CLUSTER_FLAG_ALL_ZERO == 0 && alt.1.len() < cur.1.len() {
                *cur = alt;
            }
        }
    }

    let mut entries = Vec::with_capacity(num_clusters);
    for (c_idx, (flags, payload)) in payloads.iter().enumerate() {
        let s_off = c_idx * cluster_samples;
        entries.push(ClusterEntry {
            sample_offset: (lead + s_off) as u64,
            sample_count: (active_len - s_off).min(cluster_samples) as u32,
            compressed_size: payload.len() as u32,
            flags: *flags,
        });
    }

    let mut out = Vec::new();
    header.encode(&mut out);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries {
        out.extend_from_slice(&e.sample_offset.to_le_bytes());
        out.extend_from_slice(&e.sample_count.to_le_bytes());
        out.extend_from_slice(&e.compressed_size.to_le_bytes());
        out.extend_from_slice(&e.flags.to_le_bytes());
    }
    for (_, p) in &payloads {
        out.extend_from_slice(p);
    }
    Ok(out)
}

/// Whether the version-1 spectral/LPC-8 cluster coder is tried next to the time-domain coder.
/// It only handles `Int8`..`Int24` and is kept as an extra candidate for `High`.
fn legacy_competes(precision: SamplePrecision, level: CompressionLevel) -> bool {
    level == CompressionLevel::High
        && matches!(
            precision,
            SamplePrecision::Int8 | SamplePrecision::Int16 | SamplePrecision::Int24
        )
}

/// Version-1 cluster payloads (`IntMDCT` spectral, pre-emphasised spectral, LPC-8), returned
/// as `(flags, payload)` per cluster.
fn legacy_cluster_payloads(
    active_pcm: &[i32],
    ch: usize,
    active_len: usize,
    cluster_samples: usize,
    solid_clusters: bool,
    level: CompressionLevel,
) -> Vec<(u32, Vec<u8>)> {
    let num_clusters = active_len.div_ceil(cluster_samples);
    let window = if solid_clusters { 262_144 } else { 4096 };

    // 1. Deinterleave & M/S lift every cluster into prepared channel buffers (fast, parallel over clusters)
    struct PrepCluster {
        s_cnt: usize,
        flags: u32,
        chans: Vec<PreparedChannel>,
    }

    let prep_clusters: Vec<PrepCluster> = par_collect(num_clusters, |c_idx| {
        let s_off = c_idx * cluster_samples;
        let s_cnt = (active_len - s_off).min(cluster_samples);
        let slice = &active_pcm[s_off * ch..(s_off + s_cnt) * ch];
        let (flags, chans_raw) = prepare_cluster_channels(slice, ch, s_cnt);
        let chans = chans_raw
            .into_iter()
            .map(|c| prepare_channel_work(&c))
            .collect();
        PrepCluster {
            s_cnt,
            flags,
            chans,
        }
    });

    // 2. Flatten ALL (cluster, channel, candidate_mode) tasks into a single parallel fan-out
    //    so even short 4s stereo audio saturates multi-core CPUs cleanly with deterministic results!
    #[derive(Clone, Copy)]
    struct CandJob {
        c_idx: usize,
        ch_idx: usize,
        mode: u8,
    }
    let mut cand_jobs = Vec::with_capacity(num_clusters * ch * 3);
    for (c_idx, pc) in prep_clusters.iter().enumerate() {
        if (pc.flags & CLUSTER_FLAG_ALL_ZERO) != 0 {
            continue;
        }
        for (ch_idx, pch) in pc.chans.iter().enumerate() {
            if let PreparedChannel::Active { c1_q6, c2_q6, .. } = pch {
                cand_jobs.push(CandJob {
                    c_idx,
                    ch_idx,
                    mode: CH_MODE_SPECTRAL,
                });
                if *c1_q6 != 0 || *c2_q6 != 0 {
                    cand_jobs.push(CandJob {
                        c_idx,
                        ch_idx,
                        mode: CH_MODE_PREEMPH_SPECTRAL,
                    });
                }
                cand_jobs.push(CandJob {
                    c_idx,
                    ch_idx,
                    mode: CH_MODE_WAVE_DELTA,
                });
            }
        }
    }

    let cand_results: Vec<(CandStreams, usize)> = par_collect(cand_jobs.len(), |j| {
        let job = cand_jobs[j];
        let pch = &prep_clusters[job.c_idx].chans[job.ch_idx];
        let cs = run_channel_candidate(pch, job.mode);
        let est = cs.entropy_estimate();
        (cs, est)
    });

    // Group candidate results back per (cluster, channel) and run fast LZ77 tie-breakers in parallel
    let mut grouped: Vec<Vec<Vec<(u8, CandStreams, usize)>>> = prep_clusters
        .iter()
        .map(|pc| (0..pc.chans.len()).map(|_| Vec::with_capacity(3)).collect())
        .collect();
    for (job, (cs, est)) in cand_jobs.into_iter().zip(cand_results.into_iter()) {
        grouped[job.c_idx][job.ch_idx].push((job.mode, cs, est));
    }

    // Collect contenders needing LZ77 tie-breaking
    let mut tie_indices: Vec<(usize, usize, usize)> = Vec::new();
    for (c_idx, pc_groups) in grouped.iter_mut().enumerate() {
        for (ch_idx, cands) in pc_groups.iter_mut().enumerate() {
            if cands.len() <= 1 {
                continue;
            }
            let min_est = cands.iter().map(|x| x.2).min().unwrap_or(0);
            let thresh = min_est + (min_est * 14) / 100 + 64;
            cands.retain(|x| x.2 <= thresh);
            if cands.len() > 1 {
                for k in 0..cands.len() {
                    tie_indices.push((c_idx, ch_idx, k));
                }
            }
        }
    }

    let tie_costs: Vec<usize> = par_collect(tie_indices.len(), |i| {
        let (c_idx, ch_idx, k) = tie_indices[i];
        grouped[c_idx][ch_idx][k].1.compressed_cost()
    });
    for ((c_idx, ch_idx, k), cost) in tie_indices.into_iter().zip(tie_costs.into_iter()) {
        grouped[c_idx][ch_idx][k].2 = cost;
    }

    // Assemble LosslessClusterParts per cluster
    let mut cluster_parts: Vec<LosslessClusterParts> = Vec::with_capacity(num_clusters);
    for (c_idx, pc) in prep_clusters.iter().enumerate() {
        let mut parts = LosslessClusterParts {
            flags: pc.flags,
            ..Default::default()
        };
        if (pc.flags & CLUSTER_FLAG_ALL_ZERO) == 0 {
            for (ch_idx, pch) in pc.chans.iter().enumerate() {
                match pch {
                    PreparedChannel::Zero => {
                        parts.meta.push(CH_MODE_ZERO);
                    }
                    PreparedChannel::Constant(v) => {
                        parts.meta.push(CH_MODE_CONSTANT);
                        write_varint(&mut parts.meta, zigzag_encode(*v) as u64);
                    }
                    PreparedChannel::Active { .. } => {
                        let cands = std::mem::take(&mut grouped[c_idx][ch_idx]);
                        let mut iter = cands.into_iter();
                        let (mut best_m, mut best_c, mut best_cost) = iter.next().unwrap();
                        for (m, c, cost) in iter {
                            if cost < best_cost {
                                best_cost = cost;
                                best_m = m;
                                best_c = c;
                            }
                        }
                        parts.meta.push(best_m);
                        write_varint(&mut parts.meta, best_c.rem.len() as u64);
                        parts.meta.extend_from_slice(&best_c.meta);
                        parts.quot.extend_from_slice(&best_c.quot);
                        parts.micro.extend_from_slice(&best_c.micro);
                        parts.rem.extend_from_slice(&best_c.rem);
                    }
                }
            }
        }
        cluster_parts.push(parts);
    }

    // 3. Compress ALL (cluster, sub_stream) across ALL clusters in ONE parallel fan-out!
    let mut comp_jobs: Vec<(usize, u8)> = Vec::with_capacity(num_clusters * 3);
    for (c_idx, parts) in cluster_parts.iter().enumerate() {
        if (parts.flags & CLUSTER_FLAG_ALL_ZERO) == 0 {
            comp_jobs.push((c_idx, 0));
            comp_jobs.push((c_idx, 1));
            comp_jobs.push((c_idx, 2));
        }
    }
    let comp_results: Vec<Vec<u8>> = par_collect(comp_jobs.len(), |j| {
        let (c_idx, stream_id) = comp_jobs[j];
        let parts = &cluster_parts[c_idx];
        let src: &[u8] = match stream_id {
            0 => &parts.meta,
            1 => &parts.quot,
            _ => &parts.micro,
        };
        solid_compress(src, window)
    });

    let mut comp_per_cluster: Vec<[Vec<u8>; 3]> = (0..num_clusters)
        .map(|_| [Vec::new(), Vec::new(), Vec::new()])
        .collect();
    for ((c_idx, sid), bytes) in comp_jobs.into_iter().zip(comp_results.into_iter()) {
        comp_per_cluster[c_idx][sid as usize] = bytes;
    }

    // Compare complete serialized clusters. Keep the default path free of
    // additional prediction and avoid retaining two full tracks of payloads.
    let pack = |i: usize| {
        let pc = &prep_clusters[i];
        if pc.flags & CLUSTER_FLAG_ALL_ZERO != 0 {
            return Vec::new();
        }
        let [c0, c1, c2] = &comp_per_cluster[i];
        let streams = [c0.as_slice(), c1.as_slice(), c2.as_slice()];
        let rem = &cluster_parts[i].rem;
        if level == CompressionLevel::High && pc.s_cnt >= 512 {
            let alt = pooled_parts(pc.flags, &pc.chans);
            let meta = solid_compress(&alt.meta, window);
            let quot = compress_pooled_quotients(&alt.quot, window);
            let micro = solid_compress(&alt.micro, window);
            let trial = [meta.as_slice(), quot.as_slice(), micro.as_slice()];
            if cluster_payload_len(trial, &alt.rem) < cluster_payload_len(streams, rem) {
                return cluster_payload(trial, &alt.rem);
            }
        }
        cluster_payload(streams, rem)
    };
    let payloads = if level == CompressionLevel::High {
        par_collect(num_clusters, pack)
    } else {
        (0..num_clusters).map(pack).collect()
    };
    prep_clusters
        .iter()
        .zip(payloads)
        .map(|(pc, p)| (pc.flags, p))
        .collect()
}

fn prepare_cluster_channels(
    interleaved_slice: &[i32],
    ch: usize,
    sample_count: usize,
) -> (u32, Vec<Vec<i32>>) {
    let mut chans = vec![vec![0i32; sample_count]; ch];
    let any_nonzero = if ch == 2 {
        let (c0, c1) = chans.split_at_mut(1);
        deinterleave_stereo_i32(interleaved_slice, &mut c0[0], &mut c1[0])
    } else if ch == 1 {
        chans[0].copy_from_slice(interleaved_slice);
        chans[0].iter().any(|&v| v != 0)
    } else {
        let mut nz = false;
        for i in 0..sample_count {
            let base = i * ch;
            for c in 0..ch {
                let v = interleaved_slice[base + c];
                if v != 0 {
                    nz = true;
                }
                chans[c][i] = v;
            }
        }
        nz
    };

    if !any_nonzero {
        return (CLUSTER_FLAG_ALL_ZERO, Vec::new());
    }

    let mut flags = 0u32;
    if ch >= 2 {
        let raw_cost: u64 = chans[0]
            .iter()
            .zip(chans[1].iter())
            .step_by(4)
            .map(|(&l, &r)| (l as i64).unsigned_abs() + (r as i64).unsigned_abs())
            .sum();
        let ms_cost: u64 = chans[0]
            .iter()
            .zip(chans[1].iter())
            .step_by(4)
            .map(|(&l, &r)| {
                let s = (l as i64) - (r as i64);
                let m = (r as i64) + (s >> 1);
                m.unsigned_abs() + s.unsigned_abs()
            })
            .sum();
        if ms_cost <= raw_cost + (raw_cost >> 5) {
            let (left, right) = chans.split_at_mut(1);
            lossless_ms_forward(&mut left[0], &mut right[0]);
            flags |= CLUSTER_FLAG_MS_STEREO;
        }
    }

    (flags, chans)
}

enum PreparedChannel {
    Zero,
    Constant(i32),
    Active {
        n: usize,
        lsb_shift: u8,
        c1_q6: i32,
        c2_q6: i32,
        work: Vec<i32>,
    },
}

fn prepare_channel_work(chan: &[i32]) -> PreparedChannel {
    let n = chan.len();
    if chan.iter().all(|&x| x == 0) {
        return PreparedChannel::Zero;
    }
    let first = chan[0];
    if chan.iter().all(|&x| x == first) {
        return PreparedChannel::Constant(first);
    }

    let mut or_bits = 0u32;
    for &v in chan {
        or_bits |= v.unsigned_abs();
    }
    let lsb_shift = if or_bits == 0 {
        0u8
    } else {
        or_bits.trailing_zeros().min(24) as u8
    };

    let num_frames = (n + FRAME_SAMPLES - 1) / FRAME_SAMPLES;
    let padded_len = num_frames * FRAME_SAMPLES;
    let mut work = vec![0i32; padded_len];
    if lsb_shift == 0 {
        work[..n].copy_from_slice(chan);
    } else {
        for (dst, &src) in work[..n].iter_mut().zip(chan.iter()) {
            *dst = src >> lsb_shift;
        }
    }

    let (mut c1_q6, mut c2_q6) = (0i32, 0i32);
    {
        let mut r0 = 0.0f64;
        let mut r1 = 0.0f64;
        let mut r2 = 0.0f64;
        for i in 2..n.min(16_384) {
            let x0 = work[i] as f64;
            let x1 = work[i - 1] as f64;
            let x2 = work[i - 2] as f64;
            r0 += x0 * x0;
            r1 += x0 * x1;
            r2 += x0 * x2;
        }
        if r0 > 1e-6 {
            let det = r0 * r0 - r1 * r1;
            if det > 1e-6 * r0 * r0 {
                let a1 = (r0 * r1 - r1 * r2) / det;
                let a2 = (r0 * r2 - r1 * r1) / det;
                c1_q6 = (a1 * 64.0).round().clamp(-120.0, 120.0) as i32;
                c2_q6 = (a2 * 64.0).round().clamp(-96.0, 96.0) as i32;
            }
        }
    }

    PreparedChannel::Active {
        n,
        lsb_shift,
        c1_q6,
        c2_q6,
        work,
    }
}

fn run_channel_candidate(pch: &PreparedChannel, mode: u8) -> CandStreams {
    let PreparedChannel::Active {
        n,
        lsb_shift,
        c1_q6,
        c2_q6,
        work,
    } = pch
    else {
        return CandStreams::default();
    };
    let mut cand = CandStreams::default();
    cand.meta.push(*lsb_shift);
    match mode {
        CH_MODE_SPECTRAL => {
            encode_spectral_frames_payload(work, &mut cand);
        }
        CH_MODE_PREEMPH_SPECTRAL => {
            let mut pre_work = vec![0i32; work.len()];
            let mut x1 = 0i64;
            let mut x2 = 0i64;
            let c1 = *c1_q6 as i64;
            let c2 = *c2_q6 as i64;
            for i in 0..*n {
                let cur = work[i] as i64;
                let pred = (c1 * x1 + c2 * x2 + 32) >> 6;
                pre_work[i] = (cur - pred) as i32;
                x2 = x1;
                x1 = cur;
            }
            cand.meta.push(zigzag_encode(*c1_q6) as u8);
            cand.meta.push(zigzag_encode(*c2_q6) as u8);
            encode_spectral_frames_payload(&pre_work, &mut cand);
        }
        _ => {
            encode_wave_delta_channel(&work[..*n], &mut cand, false);
        }
    }
    cand
}

fn pooled_parts(flags: u32, channels: &[PreparedChannel]) -> LosslessClusterParts {
    let mut parts = LosslessClusterParts {
        flags,
        ..Default::default()
    };
    for chan in channels {
        match chan {
            PreparedChannel::Zero => parts.meta.push(CH_MODE_ZERO),
            PreparedChannel::Constant(value) => {
                parts.meta.push(CH_MODE_CONSTANT);
                write_varint(&mut parts.meta, zigzag_encode(*value) as u64);
            }
            PreparedChannel::Active {
                work, n, lsb_shift, ..
            } => {
                let mut cand = CandStreams::default();
                encode_wave_delta_channel(&work[..*n], &mut cand, true);
                parts.meta.push(CH_MODE_WAVE_DELTA);
                write_varint(&mut parts.meta, cand.rem.len() as u64);
                parts.meta.push(*lsb_shift);
                parts.meta.extend_from_slice(&cand.meta);
                parts.quot.extend_from_slice(&cand.quot);
                parts.micro.extend_from_slice(&cand.micro);
                parts.rem.extend_from_slice(&cand.rem);
            }
        }
    }
    parts
}

pub(crate) fn pooled_cluster(pcm: &[i32], ch: usize, n: usize) -> LosslessClusterParts {
    let (flags, channels) = prepare_cluster_channels(pcm, ch, n);
    let preps: Vec<_> = channels.iter().map(|c| prepare_channel_work(c)).collect();
    pooled_parts(flags, &preps)
}

/// Time-domain cluster for `.qaab` banks: the whole payload travels in `rem`.
pub(crate) fn encode_td_cluster_parts(
    interleaved_slice: &[i32],
    ch: usize,
    sample_count: usize,
    precision: SamplePrecision,
    sample_rate: u32,
    level: CompressionLevel,
) -> LosslessClusterParts {
    if interleaved_slice.iter().all(|&v| v == 0) {
        return LosslessClusterParts {
            flags: CLUSTER_FLAG_ALL_ZERO,
            ..Default::default()
        };
    }
    LosslessClusterParts {
        flags: CLUSTER_FLAG_TD,
        rem: lossless_td::encode_cluster(
            interleaved_slice,
            ch,
            sample_count,
            precision,
            sample_rate,
            level,
        ),
        ..Default::default()
    }
}

/// Encode a single cluster into separated `(meta, quot, micro, rem)` sub-streams so `.qaab`
/// solid banks can concatenate homogeneous streams across tracks before solid compression.
pub(crate) fn encode_lossless_cluster_parts(
    interleaved_slice: &[i32],
    ch: usize,
    sample_count: usize,
) -> LosslessClusterParts {
    let (flags, chans) = prepare_cluster_channels(interleaved_slice, ch, sample_count);
    if (flags & CLUSTER_FLAG_ALL_ZERO) != 0 {
        return LosslessClusterParts {
            flags: CLUSTER_FLAG_ALL_ZERO,
            ..Default::default()
        };
    }

    let mut parts = LosslessClusterParts {
        flags,
        ..Default::default()
    };
    if chans.len() == 1 {
        encode_channel_cluster(&chans[0], &mut parts);
    } else {
        let per_ch: Vec<LosslessClusterParts> = par_collect(chans.len(), |c| {
            let mut p = LosslessClusterParts::default();
            encode_channel_cluster(&chans[c], &mut p);
            p
        });
        for p in per_ch {
            parts.meta.extend_from_slice(&p.meta);
            parts.quot.extend_from_slice(&p.quot);
            parts.micro.extend_from_slice(&p.micro);
            parts.rem.extend_from_slice(&p.rem);
        }
    }
    parts
}

#[allow(dead_code)]
fn encode_lossless_cluster(
    interleaved_slice: &[i32],
    ch: usize,
    sample_count: usize,
    solid_clusters: bool,
) -> (u32, Vec<u8>) {
    let parts = encode_lossless_cluster_parts(interleaved_slice, ch, sample_count);
    if (parts.flags & CLUSTER_FLAG_ALL_ZERO) != 0 {
        return (parts.flags, Vec::new());
    }
    let window = if solid_clusters { 262_144 } else { 4096 };
    let comp_streams =
        solid_compress_multistream(&[&parts.meta, &parts.quot, &parts.micro], window);
    let mut payload = Vec::with_capacity(comp_streams.len() + parts.rem.len() + 10);
    write_varint(&mut payload, comp_streams.len() as u64);
    payload.extend_from_slice(&comp_streams);
    write_varint(&mut payload, parts.rem.len() as u64);
    payload.extend_from_slice(&parts.rem);
    (parts.flags, payload)
}

fn encode_channel_cluster(chan: &[i32], out_parts: &mut LosslessClusterParts) {
    let pch = prepare_channel_work(chan);
    match &pch {
        PreparedChannel::Zero => {
            out_parts.meta.push(CH_MODE_ZERO);
            return;
        }
        PreparedChannel::Constant(first) => {
            out_parts.meta.push(CH_MODE_CONSTANT);
            write_varint(&mut out_parts.meta, zigzag_encode(*first) as u64);
            return;
        }
        PreparedChannel::Active { c1_q6, c2_q6, .. } => {
            let has_pre = *c1_q6 != 0 || *c2_q6 != 0;
            let ((cand_a, est_a), cand_b_opt, (cand_c, est_c)) = par_join3(
                || {
                    let c = run_channel_candidate(&pch, CH_MODE_SPECTRAL);
                    let e = c.entropy_estimate();
                    (c, e)
                },
                || {
                    if has_pre {
                        let c = run_channel_candidate(&pch, CH_MODE_PREEMPH_SPECTRAL);
                        let e = c.entropy_estimate();
                        Some((c, e))
                    } else {
                        None
                    }
                },
                || {
                    let c = run_channel_candidate(&pch, CH_MODE_WAVE_DELTA);
                    let e = c.entropy_estimate();
                    (c, e)
                },
            );

            let mut min_est = est_a.min(est_c);
            if let Some((_, eb)) = &cand_b_opt {
                min_est = min_est.min(*eb);
            }
            let thresh = min_est + (min_est * 14) / 100 + 64;
            let mut contenders: Vec<(u8, CandStreams, usize)> = Vec::with_capacity(3);
            if est_a <= thresh {
                contenders.push((CH_MODE_SPECTRAL, cand_a, est_a));
            }
            if let Some((cb, eb)) = cand_b_opt {
                if eb <= thresh {
                    contenders.push((CH_MODE_PREEMPH_SPECTRAL, cb, eb));
                }
            }
            if est_c <= thresh {
                contenders.push((CH_MODE_WAVE_DELTA, cand_c, est_c));
            }

            let (best_mode, best_cand) = if contenders.len() == 1 {
                let (m, c, _) = contenders.into_iter().next().unwrap();
                (m, c)
            } else {
                let costs = par_collect(contenders.len(), |i| contenders[i].1.compressed_cost());
                let mut best_idx = 0;
                for i in 1..costs.len() {
                    if costs[i] < costs[best_idx] {
                        best_idx = i;
                    }
                }
                let (m, c, _) = contenders.swap_remove(best_idx);
                (m, c)
            };

            out_parts.meta.push(best_mode);
            write_varint(&mut out_parts.meta, best_cand.rem.len() as u64);
            out_parts.meta.extend_from_slice(&best_cand.meta);
            out_parts.quot.extend_from_slice(&best_cand.quot);
            out_parts.micro.extend_from_slice(&best_cand.micro);
            out_parts.rem.extend_from_slice(&best_cand.rem);
        }
    }
}

/// Pure-integer backward-adaptive 2nd-order sinusoidal predictor across previous active frames.
/// Models non-bin-centered harmonics and exponentially damped/swelling partials using exact 2x2
/// integer regularized normal equations over `(k-1..=k+1)` with zero floating-point operations.
#[inline]
fn predict_bin_backward_ar2(
    k: usize,
    active_run_len: usize,
    prev1: &[i32; FRAME_SAMPLES],
    prev2: &[i32; FRAME_SAMPLES],
    prev3: &[i32; FRAME_SAMPLES],
    prev4: &[i32; FRAME_SAMPLES],
) -> i32 {
    if active_run_len == 0 {
        return 0;
    }
    if active_run_len == 1 {
        return prev1[k];
    }
    if active_run_len == 2 {
        return prev2[k].wrapping_neg();
    }

    let lo = k.saturating_sub(1);
    let hi = (k + 1).min(FRAME_SAMPLES - 1);

    let mut peak = 0u32;
    if active_run_len >= 4 {
        for j in lo..=hi {
            peak = peak
                .max(prev1[j].unsigned_abs())
                .max(prev2[j].unsigned_abs())
                .max(prev3[j].unsigned_abs())
                .max(prev4[j].unsigned_abs());
        }
    } else {
        for j in lo..=hi {
            peak = peak
                .max(prev1[j].unsigned_abs())
                .max(prev2[j].unsigned_abs())
                .max(prev3[j].unsigned_abs());
        }
    }
    if peak == 0 {
        return 0;
    }

    let bit_width = 32 - peak.leading_zeros();
    let shift = bit_width.saturating_sub(13);

    // Since |y|, |u|, |v| <= 8192 (2^13), sums over <= 3 bins with weight <= 3 are <= 6.04e8 < 2^30.
    // All products & det stay strictly within signed i64 (<= 7.42e17 < 9.22e18)!
    let mut suu: i64 = 0;
    let mut svv: i64 = 0;
    let mut suv: i64 = 0;
    let mut syu: i64 = 0;
    let mut syv: i64 = 0;

    if active_run_len >= 4 {
        for j in lo..=hi {
            let y = (prev1[j] >> shift) as i64;
            let u = (prev2[j] >> shift) as i64;
            let v = (prev3[j] >> shift) as i64;
            let w = (prev4[j] >> shift) as i64;
            suu += u * u * 2 + v * v;
            svv += v * v * 2 + w * w;
            suv += u * v * 2 + v * w;
            syu += y * u * 2 + u * v;
            syv += y * v * 2 + u * w;
        }
    } else {
        for j in lo..=hi {
            let y = (prev1[j] >> shift) as i64;
            let u = (prev2[j] >> shift) as i64;
            let v = (prev3[j] >> shift) as i64;
            suu += u * u * 2;
            svv += v * v * 2;
            suv += u * v * 2;
            syu += y * u * 2;
            syv += y * v * 2;
        }
    }

    let reg = ((suu + svv) >> 8).max(16);
    let suu_r = suu + reg;
    let svv_r = svv + reg;
    let det = suu_r * svv_r - suv * suv;
    if det <= 0 {
        return prev2[k].wrapping_neg();
    }

    let num1 = syu * svv_r - syv * suv;
    let num2 = suu_r * syv - suv * syu;

    // Fast hardware 64-bit sdiv whenever |num| < 2^55 (99.99%+ of bins); exact i128 fallback otherwise.
    const SHIFT8_SAFE: u64 = 1u64 << 55;
    let a1_q8 = if num1.unsigned_abs() < SHIFT8_SAFE {
        ((num1 << 8) / det).clamp(-560, 560)
    } else {
        ((((num1 as i128) << 8) / (det as i128)).clamp(-560, 560)) as i64
    };
    let a2_q8 = if num2.unsigned_abs() < SHIFT8_SAFE {
        ((num2 << 8) / det).clamp(-320, 320)
    } else {
        ((((num2 as i128) << 8) / (det as i128)).clamp(-320, 320)) as i64
    };
    (((a1_q8 * (prev1[k] as i64) + a2_q8 * (prev2[k] as i64)) + 128) >> 8) as i32
}

/// Band-level bit-exact backward-adaptive AR(2) predictor: when all bins in the band's 1-bin-halo
/// have magnitude `< 8192` (`shift == 0`, true for most bands), computes per-bin quadratic terms
/// ONCE and sums the 3-bin neighborhood `(j-1, j, j+1)` — 3x fewer multiplications and 100% bit-exact.
#[allow(clippy::too_many_arguments)]
fn predict_band_backward_ar2(
    s: usize,
    e: usize,
    active_run_len: usize,
    prev1: &[i32; FRAME_SAMPLES],
    prev2: &[i32; FRAME_SAMPLES],
    prev3: &[i32; FRAME_SAMPLES],
    prev4: &[i32; FRAME_SAMPLES],
    out: &mut [i32],
) {
    let len = e - s;
    if active_run_len >= 4 && len <= 128 {
        let lo_b = s.saturating_sub(1);
        let hi_b = e.min(FRAME_SAMPLES - 1);
        let halo = hi_b - lo_b + 1;
        let mut or_mag = 0u32;
        for j in lo_b..=hi_b {
            let a = prev1[j];
            let b = prev2[j];
            let c = prev3[j];
            let d = prev4[j];
            or_mag |=
                ((a ^ (a >> 31)) | (b ^ (b >> 31)) | (c ^ (c >> 31)) | (d ^ (d >> 31))) as u32;
        }
        // If every bin in the band halo fits in 13 bits (< 8192), `shift == 0` everywhere!
        if or_mag < 8192 {
            let mut tuu = [0i64; 130];
            let mut tvv = [0i64; 130];
            let mut tuv = [0i64; 130];
            let mut tyu = [0i64; 130];
            let mut tyv = [0i64; 130];
            for idx in 0..halo {
                let j = lo_b + idx;
                let y = prev1[j] as i64;
                let u = prev2[j] as i64;
                let v = prev3[j] as i64;
                let w = prev4[j] as i64;
                let uu = u * u;
                let vv = v * v;
                tuu[idx] = uu * 2 + vv;
                tvv[idx] = vv * 2 + w * w;
                tuv[idx] = u * v * 2 + v * w;
                tyu[idx] = y * u * 2 + u * v;
                tyv[idx] = y * v * 2 + u * w;
            }
            const SHIFT8_SAFE: u64 = 1u64 << 55;
            for i in 0..len {
                let k = s + i;
                let (suu, svv, suv, syu, syv) = if k > 0 && k + 1 < FRAME_SAMPLES {
                    let c = k - lo_b;
                    (
                        tuu[c - 1] + tuu[c] + tuu[c + 1],
                        tvv[c - 1] + tvv[c] + tvv[c + 1],
                        tuv[c - 1] + tuv[c] + tuv[c + 1],
                        tyu[c - 1] + tyu[c] + tyu[c + 1],
                        tyv[c - 1] + tyv[c] + tyv[c + 1],
                    )
                } else if k == 0 {
                    (
                        tuu[0] + tuu[1],
                        tvv[0] + tvv[1],
                        tuv[0] + tuv[1],
                        tyu[0] + tyu[1],
                        tyv[0] + tyv[1],
                    )
                } else {
                    let c = k - lo_b;
                    (
                        tuu[c - 1] + tuu[c],
                        tvv[c - 1] + tvv[c],
                        tuv[c - 1] + tuv[c],
                        tyu[c - 1] + tyu[c],
                        tyv[c - 1] + tyv[c],
                    )
                };
                if suu == 0 && svv == 0 {
                    out[i] = 0;
                    continue;
                }
                let reg = ((suu + svv) >> 8).max(16);
                let suu_r = suu + reg;
                let svv_r = svv + reg;
                let det = suu_r * svv_r - suv * suv;
                if det <= 0 {
                    out[i] = prev2[k].wrapping_neg();
                    continue;
                }
                let num1 = syu * svv_r - syv * suv;
                let num2 = suu_r * syv - suv * syu;
                let a1_q8 = if num1.unsigned_abs() < SHIFT8_SAFE {
                    ((num1 << 8) / det).clamp(-560, 560)
                } else {
                    ((((num1 as i128) << 8) / (det as i128)).clamp(-560, 560)) as i64
                };
                let a2_q8 = if num2.unsigned_abs() < SHIFT8_SAFE {
                    ((num2 << 8) / det).clamp(-320, 320)
                } else {
                    ((((num2 as i128) << 8) / (det as i128)).clamp(-320, 320)) as i64
                };
                out[i] =
                    (((a1_q8 * (prev1[k] as i64) + a2_q8 * (prev2[k] as i64)) + 128) >> 8) as i32;
            }
            return;
        }
    }

    for (i, k) in (s..e).enumerate() {
        out[i] = predict_bin_backward_ar2(k, active_run_len, prev1, prev2, prev3, prev4);
    }
}

#[derive(Clone, Copy)]
enum SpecPred {
    Base(u8),              // 0=Raw, 1=prev1, 2=-prev2, 3=backward_ar2
    ScaledLag2(i8),        // 0xF4, gq in -96..=96
    ForwardAr2(i16, i16),  // 0xF5, (a1_q7, a2_q7)
    WarpedLag2(isize, i8), // 0xF6, (dk in -3..=3, gq in -96..=96)
}

fn encode_spectral_frames_payload(padded_work: &[i32], out: &mut CandStreams) {
    let num_frames = padded_work.len() / FRAME_SAMPLES;
    let mut spec_buf = padded_work.to_vec();
    let mut frame_active = vec![false; num_frames];
    let mut short_flags = vec![false; num_frames];

    for f in 0..num_frames {
        let slice = &spec_buf[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES];
        if slice.iter().any(|&x| x != 0) {
            frame_active[f] = true;
            let mut max_sub = 0u64;
            let mut sum_sub = 1u64;
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                let sub = &slice[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES];
                let e: u64 = sub.iter().map(|&x| x.unsigned_abs() as u64).sum();
                if e > max_sub {
                    max_sub = e;
                }
                sum_sub += e;
            }
            if max_sub * 8 > sum_sub * 5 {
                short_flags[f] = true;
            }
        }
    }

    let mut run_start = None;
    for f in 0..=num_frames {
        let active = f < num_frames && frame_active[f];
        match (run_start, active) {
            (None, true) => run_start = Some(f),
            (Some(s), false) => {
                int_mdct_cluster_forward(
                    &mut spec_buf[s * FRAME_SAMPLES..f * FRAME_SAMPLES],
                    &short_flags[s..f],
                );
                run_start = None;
            }
            _ => {}
        }
    }

    write_varint(&mut out.meta, num_frames as u64);

    let bitmap_bytes = (num_frames + 7) / 8;
    let mut active_bmp = vec![0u8; bitmap_bytes];
    let mut short_bits = Vec::new();
    for f in 0..num_frames {
        if frame_active[f] {
            active_bmp[f >> 3] |= 1 << (f & 7);
            short_bits.push(u8::from(short_flags[f]));
        }
    }
    out.meta.extend_from_slice(&active_bmp);

    let short_bmp_len = (short_bits.len() + 7) / 8;
    let mut short_bmp = vec![0u8; short_bmp_len];
    for (i, &b) in short_bits.iter().enumerate() {
        if b != 0 {
            short_bmp[i >> 3] |= 1 << (i & 7);
        }
    }
    out.meta.extend_from_slice(&short_bmp);

    let mut rem_writer = BitWriter::with_capacity(padded_work.len() / 3);
    // Rotating 4-frame history ring (avoids 16 KiB copy per frame)
    let mut prev_ring = [[0i32; FRAME_SAMPLES]; 4];
    let mut head_idx = 0usize; // prev1 = head_idx, prev2 = (head+3)&3, prev3 = (head+2)&3, prev4 = (head+1)&3
    let mut active_run_len = 0usize;
    let mut zz_tmp = Vec::with_capacity(128);
    let mut ar2_cache = [0i32; 128];

    for f in 0..num_frames {
        if !frame_active[f] {
            if active_run_len > 0 {
                prev_ring = [[0i32; FRAME_SAMPLES]; 4];
                active_run_len = 0;
            }
            continue;
        }
        let frame = &spec_buf[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES];
        let prev1 = &prev_ring[head_idx];
        let prev2 = &prev_ring[(head_idx + 3) & 3];
        let prev3 = &prev_ring[(head_idx + 2) & 3];
        let prev4 = &prev_ring[(head_idx + 1) & 3];

        // 32-bit band activity bitmap (empty bands omitted)
        let mut band_mask = 0u32;
        for b in 0..NUM_BANDS {
            let s = LONG_BAND_EDGES[b];
            let e = LONG_BAND_EDGES[b + 1];
            if frame[s..e].iter().any(|&v| v != 0) {
                band_mask |= 1u32 << b;
            }
        }
        out.meta.extend_from_slice(&band_mask.to_le_bytes());

        for b in 0..NUM_BANDS {
            if (band_mask & (1u32 << b)) == 0 {
                continue;
            }
            let s = LONG_BAND_EDGES[b];
            let e = LONG_BAND_EDGES[b + 1];
            let len = e - s;
            let f_band = &frame[s..e];

            let mut best_pred = SpecPred::Base(0);
            let mut best_norm: u64 = f_band.iter().map(|&x| x.unsigned_abs() as u64).sum();

            if !short_flags[f] && active_run_len >= 1 {
                let norm1 = sad_i32_diff(f_band, &prev1[s..e]);
                if norm1 + 6 < best_norm {
                    best_norm = norm1;
                    best_pred = SpecPred::Base(1);
                }

                if active_run_len >= 2 {
                    let norm2 = sad_i32_sum(f_band, &prev2[s..e]);
                    if norm2 + 6 < best_norm {
                        best_norm = norm2;
                        best_pred = SpecPred::Base(2);
                    }
                }

                // Deterministic pure-integer backward-adaptive AR(2) (zero extra header bits!)
                if active_run_len >= 3 && best_norm > 6 {
                    predict_band_backward_ar2(
                        s,
                        e,
                        active_run_len,
                        prev1,
                        prev2,
                        prev3,
                        prev4,
                        &mut ar2_cache[..len],
                    );
                    let norm3 = sad_i32_diff(f_band, &ar2_cache[..len]);
                    if norm3 + 6 < best_norm {
                        best_norm = norm3;
                        best_pred = SpecPred::Base(3);
                    }
                }

                // Scaled Lag-2 (0xF4)
                if active_run_len >= 2 && best_norm > 14 {
                    let p2_band = &prev2[s..e];
                    let (dot, den) = dot_and_den_i32_simd(f_band, p2_band);
                    if den > 64 {
                        let gq = scaled_gain_q6(dot, den);
                        if gq != 0 && gq != -64 {
                            let norm_g = scaled_l1_norm_q6_simd(f_band, p2_band, gq);
                            if norm_g + 14 < best_norm {
                                best_norm = norm_g;
                                best_pred = SpecPred::ScaledLag2(gq);
                            }
                        }
                    }
                }

                // Forward Band AR(2) (0xF5)
                if active_run_len >= 2 && len >= 4 && best_norm > 24 {
                    let p1_band = &prev1[s..e];
                    let p2_band = &prev2[s..e];
                    let (suu, svv, suv, syu, syv) =
                        band_ar2_stats_f64_simd(f_band, p1_band, p2_band);
                    let reg = 1e-3 * (suu + svv) + 1.0;
                    let suu_r = suu + reg;
                    let svv_r = svv + reg;
                    let det = suu_r * svv_r - suv * suv;
                    if det > 1e-6 * (suu + 1.0) * (svv + 1.0) {
                        let a1 = (syu * svv_r - syv * suv) / det;
                        let a2 = (suu_r * syv - suv * syu) / det;
                        let a1_q7 = (a1 * 128.0).round().clamp(-320.0, 320.0) as i16;
                        let a2_q7 = (a2 * 128.0).round().clamp(-192.0, 192.0) as i16;
                        let norm_f = ar2_l1_norm_q7_simd(f_band, p1_band, p2_band, a1_q7, a2_q7);
                        if norm_f + 24 < best_norm {
                            best_norm = norm_f;
                            best_pred = SpecPred::ForwardAr2(a1_q7, a2_q7);
                        }
                    }
                }

                // Pitch-Warped Lag-2 (0xF6): track vibrato/intonation sweeps prev2[k + dk]
                if b < 22 && active_run_len >= 2 && best_norm > 24 {
                    let interior = s >= 3 && e + 3 <= FRAME_SAMPLES;
                    for dk in [-3isize, -2, -1, 1, 2, 3] {
                        if interior {
                            let ws = (s as isize + dk) as usize;
                            let w_band = &prev2[ws..ws + len];
                            let (dot, den) = dot_and_den_i32_simd(f_band, w_band);
                            if den > 64 {
                                let gq = scaled_gain_q6(dot, den);
                                let norm_w = scaled_l1_norm_q6_simd(f_band, w_band, gq);
                                if norm_w + 24 < best_norm {
                                    best_norm = norm_w;
                                    best_pred = SpecPred::WarpedLag2(dk, gq);
                                }
                            }
                        } else {
                            let mut dot: i128 = 0;
                            let mut den: i128 = 0;
                            for k in s..e {
                                let sk = ((k as isize) + dk).clamp(0, FRAME_SAMPLES as isize - 1)
                                    as usize;
                                let p2 = prev2[sk] as i128;
                                dot += (frame[k] as i128) * p2;
                                den += p2 * p2;
                            }
                            if den > 64 {
                                let gq = scaled_gain_q6(dot, den);
                                let gi = gq as i64;
                                let mut norm_w = 0u64;
                                for k in s..e {
                                    let sk = ((k as isize) + dk)
                                        .clamp(0, FRAME_SAMPLES as isize - 1)
                                        as usize;
                                    let p = (gi * (prev2[sk] as i64) + 32) >> 6;
                                    norm_w += ((frame[k] as i64) - p).unsigned_abs();
                                }
                                if norm_w + 24 < best_norm {
                                    best_norm = norm_w;
                                    best_pred = SpecPred::WarpedLag2(dk, gq);
                                }
                            }
                        }
                    }
                }
            }

            zz_tmp.clear();
            let mut max_zz = 0u32;
            match best_pred {
                SpecPred::Base(3) => {
                    for (i, k) in (s..e).enumerate() {
                        let zz = zigzag_encode(frame[k].wrapping_sub(ar2_cache[i]));
                        max_zz = max_zz.max(zz);
                        zz_tmp.push(zz);
                    }
                }
                SpecPred::Base(p) => {
                    for k in s..e {
                        let res = match p {
                            1 => frame[k].wrapping_sub(prev1[k]),
                            2 => frame[k].wrapping_add(prev2[k]),
                            _ => frame[k],
                        };
                        let zz = zigzag_encode(res);
                        max_zz = max_zz.max(zz);
                        zz_tmp.push(zz);
                    }
                }
                SpecPred::ScaledLag2(gq) => {
                    let gi = gq as i64;
                    for k in s..e {
                        let p = ((gi * (prev2[k] as i64) + 32) >> 6) as i32;
                        let zz = zigzag_encode(frame[k].wrapping_sub(p));
                        max_zz = max_zz.max(zz);
                        zz_tmp.push(zz);
                    }
                }
                SpecPred::ForwardAr2(a1_q7, a2_q7) => {
                    let a1i = a1_q7 as i64;
                    let a2i = a2_q7 as i64;
                    for k in s..e {
                        let p =
                            ((a1i * (prev1[k] as i64) + a2i * (prev2[k] as i64) + 64) >> 7) as i32;
                        let zz = zigzag_encode(frame[k].wrapping_sub(p));
                        max_zz = max_zz.max(zz);
                        zz_tmp.push(zz);
                    }
                }
                SpecPred::WarpedLag2(dk, gq) => {
                    let gi = gq as i64;
                    for k in s..e {
                        let sk = ((k as isize) + dk).clamp(0, FRAME_SAMPLES as isize - 1) as usize;
                        let p = ((gi * (prev2[sk] as i64) + 32) >> 6) as i32;
                        let zz = zigzag_encode(frame[k].wrapping_sub(p));
                        max_zz = max_zz.max(zz);
                        zz_tmp.push(zz);
                    }
                }
            }

            match best_pred {
                SpecPred::Base(p) => {
                    if max_zz == 0 {
                        out.meta.push(0xF0 | (p & 0x03));
                    } else if max_zz <= 2 {
                        out.meta.push(0xF8 | (p & 0x03));
                        pack_base3_quintets(&zz_tmp, &mut out.micro);
                    } else if max_zz <= 4 {
                        out.meta.push(0xFC | (p & 0x03));
                        pack_base5_triplets(&zz_tmp, &mut out.micro);
                    } else {
                        let rice_k = optimal_rice_k(&zz_tmp);
                        out.meta.push((p & 0x03) | (rice_k << 2));
                        debug_assert_eq!(zz_tmp.len(), len);
                        split_rice_band(&zz_tmp, rice_k, &mut out.quot, &mut rem_writer);
                    }
                }
                SpecPred::ScaledLag2(gq) => {
                    out.meta.push(0xF4);
                    out.meta.push(zigzag_encode(gq as i32) as u8);
                    crate::entropy::rans::emit_residual_band_subhdr(
                        &zz_tmp,
                        &mut out.meta,
                        &mut out.quot,
                        &mut out.micro,
                        &mut rem_writer,
                    );
                }
                SpecPred::ForwardAr2(a1_q7, a2_q7) => {
                    out.meta.push(0xF5);
                    write_varint(&mut out.meta, zigzag_encode(a1_q7 as i32) as u64);
                    write_varint(&mut out.meta, zigzag_encode(a2_q7 as i32) as u64);
                    crate::entropy::rans::emit_residual_band_subhdr(
                        &zz_tmp,
                        &mut out.meta,
                        &mut out.quot,
                        &mut out.micro,
                        &mut rem_writer,
                    );
                }
                SpecPred::WarpedLag2(dk, gq) => {
                    out.meta.push(0xF6);
                    out.meta.push((dk + 3) as u8);
                    out.meta.push(zigzag_encode(gq as i32) as u8);
                    crate::entropy::rans::emit_residual_band_subhdr(
                        &zz_tmp,
                        &mut out.meta,
                        &mut out.quot,
                        &mut out.micro,
                        &mut rem_writer,
                    );
                }
            }
        }

        head_idx = (head_idx + 1) & 3;
        prev_ring[head_idx].copy_from_slice(frame);
        active_run_len += 1;
    }

    out.rem = rem_writer.finish();
}

#[inline]
fn scaled_gain_q6(dot: i128, den: i128) -> i8 {
    let half = if dot >= 0 { den / 2 } else { -den / 2 };
    let num = dot * 64 + half;
    if num.unsigned_abs() <= (i64::MAX as u128) && den <= (i64::MAX as i128) {
        (((num as i64) / (den as i64)).clamp(-96, 96)) as i8
    } else {
        ((num / den).clamp(-96, 96)) as i8
    }
}

#[inline]
fn push_hist(hist: &mut [i32; 8], v: i32) {
    hist[7] = hist[6];
    hist[6] = hist[5];
    hist[5] = hist[4];
    hist[4] = hist[3];
    hist[3] = hist[2];
    hist[2] = hist[1];
    hist[1] = hist[0];
    hist[0] = v;
}

fn hann_window_512() -> &'static [f64; 512] {
    static HANN: OnceLock<[f64; 512]> = OnceLock::new();
    HANN.get_or_init(|| {
        let mut w = [0.0f64; 512];
        let denom = 511.0f64;
        for i in 0..512 {
            w[i] = 0.5 * (1.0 - (2.0 * PI * (i as f64) / denom).cos());
        }
        w
    })
}

/// Classical Levinson-Durbin autocorrelation order-8 integer LPC solver (`Q10` coefficients).
fn fit_lpc8_q10(seg: &[i32]) -> Option<[i16; 8]> {
    let n = seg.len();
    if n < 32 {
        return None;
    }
    let mut win_stack = [0.0f64; 512];
    let win = if n == 512 {
        let hw = hann_window_512();
        for i in 0..512 {
            win_stack[i] = (seg[i] as f64) * hw[i];
        }
        &win_stack[..512]
    } else {
        let denom = (n - 1) as f64;
        for i in 0..n {
            let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / denom).cos());
            win_stack[i] = (seg[i] as f64) * w;
        }
        &win_stack[..n]
    };

    solve_lpc8(autocorr_lpc8_f64(win), false)
}

// Reuse a predictor over adjacent blocks. Exclude a partial final block to
// avoid an artificial jump at the end of a truncated analysis window.
fn pooled_lpc8(samples: &[i32]) -> Option<[i16; 8]> {
    let mut sums = [0.0; 9];
    let mut win = [0.0; 512];
    let hann = hann_window_512();
    for block in samples.chunks_exact(512) {
        for i in 0..512 {
            win[i] = block[i] as f64 * hann[i];
        }
        for (sum, r) in sums.iter_mut().zip(autocorr_lpc8_f64(&win)) {
            *sum += r;
        }
    }
    solve_lpc8(sums, true)
}

fn solve_lpc8(mut r: [f64; 9], pooled: bool) -> Option<[i16; 8]> {
    if r[0] <= 1.0 {
        return None;
    }
    // Pooling provides more observations. Reduce diagonal loading and
    // allow near-periodic blocks to retain stronger correlations.
    let loading = if pooled { 1.00000001 } else { 1.0002 };
    r[0] = r[0] * loading + 1e-6;
    let limit = if pooled { 0.99999999 } else { 0.995 };
    let mut predictors = [[0.0; 9]; 9];

    let mut a = [0.0f64; 9];
    let mut e = r[0];
    for m in 1..=8 {
        let mut acc = r[m];
        for j in 1..m {
            acc -= a[j] * r[m - j];
        }
        let k = (acc / e).clamp(-limit, limit);
        let mut next = a;
        next[m] = k;
        for j in 1..m {
            next[j] = a[j] - k * a[m - j];
        }
        a = next;
        if pooled {
            predictors[m] = a;
        }
        e *= (1.0 - k * k).max(1e-6);
        if e <= 1e-9 {
            break;
        }
    }

    let mut q = [0i16; 8];
    if pooled {
        // The shorter LPC predictors also predict older lags from more
        // recent ones. Carry each rounding error into the remaining taps.
        for v in &mut a[1..] {
            *v *= 1024.0;
        }
        for m in (1..=8).rev() {
            q[m - 1] = a[m].round().clamp(-32767.0, 32767.0) as i16;
            let error = a[m] - q[m - 1] as f64;
            for j in 1..m {
                a[j] += error * predictors[m - 1][m - j];
            }
        }
        return Some(q);
    }
    for m in 0..8 {
        q[m] = (a[m + 1] * 1024.0).round().clamp(-2048.0, 2048.0) as i16;
    }
    Some(q)
}

fn encode_wave_delta_channel(samples: &[i32], out: &mut CandStreams, pooled: bool) {
    let block_len = 512usize;
    let num_blocks = (samples.len() + block_len - 1) / block_len;
    write_varint(&mut out.meta, num_blocks as u64);

    let mut rem_writer = BitWriter::with_capacity(samples.len() / 2);
    let mut hist = [0i32; 8];
    let mut zz = [0u32; 512];
    let mut lpc_zz = [0u32; 512];
    const POOL_BLOCKS: usize = 32;
    let mut shared = None;

    for b in 0..num_blocks {
        let s = b * block_len;
        let e = (s + block_len).min(samples.len());
        let seg = &samples[s..e];
        let len = seg.len();
        if pooled && b % POOL_BLOCKS == 0 {
            shared = pooled_lpc8(&samples[s..(s + POOL_BLOCKS * block_len).min(samples.len())]);
        }
        if seg.iter().all(|&x| x == 0) && hist.iter().all(|&x| x == 0) {
            out.meta.push(0xFF);
            continue;
        }

        // Compute fixed predictor L1 costs (ord 0, 1, 2) in ONE single pass without push_hist!
        let mut cost0 = 0u64;
        let mut cost1 = 0u64;
        let mut cost2 = 0u64;
        let mut h0 = hist[0];
        let mut h1 = hist[1];
        for &v in seg {
            cost0 += (v as i64).unsigned_abs();
            cost1 += ((v as i64) - (h0 as i64)).unsigned_abs();
            let p2 = h0.wrapping_mul(2).wrapping_sub(h1);
            cost2 += ((v as i64) - (p2 as i64)).unsigned_abs();
            h1 = h0;
            h0 = v;
        }
        let mut best_ord = 0u8;
        let mut best_cost = cost0;
        if cost1 < best_cost {
            best_cost = cost1;
            best_ord = 1;
        }
        if cost2 < best_cost {
            best_cost = cost2;
            best_ord = 2;
        }

        // Single-pass Adaptive Order-8 Integer Levinson-Durbin LPC (writes residuals into lpc_zz once!)
        let mut best_lpc: Option<[i16; 8]> = None;
        let predictor = if pooled { shared } else { fit_lpc8_q10(seg) };
        if let Some(q10) = predictor {
            let q_rev = [
                q10[7] as i32,
                q10[6] as i32,
                q10[5] as i32,
                q10[4] as i32,
                q10[3] as i32,
                q10[2] as i32,
                q10[1] as i32,
                q10[0] as i32,
            ];
            let lpc_cost = if s >= 8 {
                lpc8_encode_block_simd(samples, s, len, &q_rev, &mut lpc_zz)
            } else {
                let mut c = 0u64;
                let mut h = hist;
                for i in 0..len {
                    let v = seg[i];
                    let acc = if s + i >= 8 {
                        let win: &[i32; 8] = samples[s + i - 8..s + i].try_into().unwrap();
                        lpc8_dot_i32(win, &q_rev)
                    } else {
                        let mut a = 0i64;
                        for m in 0..8 {
                            a += (q10[m] as i64) * (h[m] as i64);
                        }
                        a
                    };
                    let pred = ((acc + 512) >> 10) as i32;
                    c += ((v as i64) - (pred as i64)).unsigned_abs();
                    lpc_zz[i] = zigzag_encode(v.wrapping_sub(pred));
                    push_hist(&mut h, v);
                }
                c
            };
            if lpc_cost * 100 < best_cost * 92 && lpc_cost + 64 < best_cost {
                best_lpc = Some(q10);
            }
        }

        if let Some(q10) = best_lpc {
            // Update hist from end of block in O(1)
            for m in 0..8 {
                let idx = e.wrapping_sub(1 + m);
                hist[m] = if idx < samples.len() && e >= 1 + m {
                    samples[idx]
                } else {
                    0
                };
            }
            out.meta.push(0xFE);
            for &c in &q10 {
                write_varint(&mut out.meta, zigzag_encode(c as i32) as u64);
            }
            // Keep small residuals together so repeated sequences survive LZ.
            if pooled && lpc_zz[..len].iter().all(|&v| v < 255) {
                out.meta.push(0);
                out.quot.extend(lpc_zz[..len].iter().map(|&v| v as u8));
                continue;
            }
            crate::entropy::rans::emit_residual_band_subhdr(
                &lpc_zz[..len],
                &mut out.meta,
                &mut out.quot,
                &mut out.micro,
                &mut rem_writer,
            );
        } else {
            let mut max_zz = 0u32;
            let mut h0 = hist[0];
            let mut h1 = hist[1];
            match best_ord {
                0 => {
                    for i in 0..len {
                        let res = zigzag_encode(seg[i]);
                        max_zz = max_zz.max(res);
                        zz[i] = res;
                    }
                }
                1 => {
                    for i in 0..len {
                        let v = seg[i];
                        let res = zigzag_encode(v.wrapping_sub(h0));
                        max_zz = max_zz.max(res);
                        zz[i] = res;
                        h0 = v;
                    }
                }
                _ => {
                    for i in 0..len {
                        let v = seg[i];
                        let pred = h0.wrapping_mul(2).wrapping_sub(h1);
                        let res = zigzag_encode(v.wrapping_sub(pred));
                        max_zz = max_zz.max(res);
                        zz[i] = res;
                        h1 = h0;
                        h0 = v;
                    }
                }
            }
            for m in 0..8 {
                hist[m] = if e >= 1 + m { samples[e - 1 - m] } else { 0 };
            }
            let zz_s = &zz[..len];
            if max_zz == 0 {
                out.meta.push(0xF0 | (best_ord & 0x03));
            } else if max_zz <= 2 {
                out.meta.push(0xF4 | (best_ord & 0x03));
                pack_base3_quintets(zz_s, &mut out.micro);
            } else if max_zz <= 4 {
                out.meta.push(0xF8 | (best_ord & 0x03));
                pack_base5_triplets(zz_s, &mut out.micro);
            } else {
                let rice_k = optimal_rice_k(zz_s);
                out.meta.push((best_ord & 0x03) | (rice_k << 2));
                split_rice_band(zz_s, rice_k, &mut out.quot, &mut rem_writer);
            }
        }
    }

    out.rem = rem_writer.finish();
}

pub fn decode_lossless_qaa(bytes: &[u8], header: &QaaHeader) -> Result<Vec<i32>, QuaAudioError> {
    let ch = header.channels as usize;
    let total_samples = header.total_samples as usize;
    if bytes.len() < QaaHeader::FIXED_LEN + 4 {
        return Err(QuaAudioError::InvalidFormat(
            "truncated QAA1 cluster count".into(),
        ));
    }
    let mut pos = QaaHeader::FIXED_LEN;
    let num_clusters = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;

    if pos + num_clusters * 20 > bytes.len() {
        return Err(QuaAudioError::InvalidFormat(
            "truncated QAA1 cluster table".into(),
        ));
    }
    let mut entries = Vec::with_capacity(num_clusters);
    for _ in 0..num_clusters {
        let sample_offset = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let sample_count = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap());
        let compressed_size = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap());
        pos += 20;
        entries.push(ClusterEntry {
            sample_offset,
            sample_count,
            compressed_size,
            flags,
        });
    }

    // Validate all cluster payload ranges and check disjoint output spans for parallel decoding
    let mut cluster_slices: Vec<(&[u8], usize, usize, u32)> = Vec::with_capacity(num_clusters);
    let mut all_disjoint = true;
    let mut prev_end = 0usize;
    for entry in &entries {
        let c_len = entry.compressed_size as usize;
        if pos + c_len > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated lossless cluster payload".into(),
            ));
        }
        let payload = &bytes[pos..pos + c_len];
        pos += c_len;

        let s_off = entry.sample_offset as usize;
        let s_cnt = entry.sample_count as usize;
        if s_off + s_cnt > total_samples {
            return Err(QuaAudioError::CorruptedStream(
                "cluster sample bounds exceed total_samples".into(),
            ));
        }
        if s_off < prev_end {
            all_disjoint = false;
        }
        prev_end = s_off + s_cnt;
        cluster_slices.push((payload, s_off, s_cnt, entry.flags));
    }

    let mut out_pcm = vec![0i32; total_samples * ch];
    if all_disjoint && cluster_slices.len() > 1 {
        struct SyncMutPtr(*mut i32);
        unsafe impl Sync for SyncMutPtr {}
        let base = SyncMutPtr(out_pcm.as_mut_ptr());
        let first_err: std::sync::Mutex<Option<QuaAudioError>> = std::sync::Mutex::new(None);
        par_for(cluster_slices.len(), |i| {
            let (payload, s_off, s_cnt, flags) = cluster_slices[i];
            let dst = unsafe {
                let _ = &base;
                std::slice::from_raw_parts_mut(base.0.add(s_off * ch), s_cnt * ch)
            };
            if let Err(err) = decode_lossless_cluster(payload, flags, ch, s_cnt, dst) {
                let mut g = first_err.lock().unwrap();
                if g.is_none() {
                    *g = Some(err);
                }
            }
        });
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
    } else {
        for (payload, s_off, s_cnt, flags) in cluster_slices {
            let dst = &mut out_pcm[s_off * ch..(s_off + s_cnt) * ch];
            decode_lossless_cluster(payload, flags, ch, s_cnt, dst)?;
        }
    }

    let actual_crc = crc32_i32_samples(&out_pcm);
    if actual_crc != header.audio_crc32 {
        return Err(QuaAudioError::CorruptedStream(format!(
            "lossless CRC-32 mismatch: expected {:08x}, got {:08x}",
            header.audio_crc32, actual_crc
        )));
    }
    if header.precision == SamplePrecision::Float32 && header.version < FORMAT_VERSION {
        crate::legacy_float_ints_to_bits(&mut out_pcm);
    }

    Ok(out_pcm)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_lossless_cluster_from_parts(
    flags: u32,
    meta: &[u8],
    quot: &[u8],
    micro: &[u8],
    rem_bytes: &[u8],
    ch: usize,
    sample_count: usize,
    dst_interleaved: &mut [i32],
) -> Result<(), QuaAudioError> {
    if (flags & CLUSTER_FLAG_ALL_ZERO) != 0 {
        dst_interleaved.fill(0);
        return Ok(());
    }
    if (flags & CLUSTER_FLAG_TD) != 0 {
        return lossless_td::decode_cluster(rem_bytes, ch, sample_count, dst_interleaved);
    }

    let mut mpos = 0usize;
    let mut qpos = 0usize;
    let mut upos = 0usize;
    let mut rpos = 0usize;
    let mut chans = vec![vec![0i32; sample_count]; ch];

    for chan in &mut chans {
        decode_channel_cluster(
            meta,
            &mut mpos,
            quot,
            &mut qpos,
            micro,
            &mut upos,
            rem_bytes,
            &mut rpos,
            sample_count,
            chan,
        )?;
    }

    if ch >= 2 && (flags & CLUSTER_FLAG_MS_STEREO) != 0 {
        let (left, right) = chans.split_at_mut(1);
        lossless_ms_inverse(&mut left[0], &mut right[0]);
    }

    if ch == 2 {
        interleave_stereo_i32(&chans[0], &chans[1], dst_interleaved);
    } else if ch == 1 {
        dst_interleaved.copy_from_slice(&chans[0]);
    } else {
        for i in 0..sample_count {
            let base = i * ch;
            for c in 0..ch {
                dst_interleaved[base + c] = chans[c][i];
            }
        }
    }
    Ok(())
}

pub(crate) fn decode_lossless_cluster(
    payload: &[u8],
    flags: u32,
    ch: usize,
    sample_count: usize,
    dst_interleaved: &mut [i32],
) -> Result<(), QuaAudioError> {
    if (flags & CLUSTER_FLAG_ALL_ZERO) != 0 {
        dst_interleaved.fill(0);
        return Ok(());
    }
    if (flags & CLUSTER_FLAG_TD) != 0 {
        return lossless_td::decode_cluster(payload, ch, sample_count, dst_interleaved);
    }
    let mut p = 0usize;
    let comp_len = read_varint(payload, &mut p)? as usize;
    if p + comp_len > payload.len() {
        return Err(QuaAudioError::CorruptedStream(
            "truncated lossless multistream block".into(),
        ));
    }
    let mut cpos = 0usize;
    let streams = solid_decompress_multistream(&payload[p..p + comp_len], &mut cpos, 3)?;
    p += comp_len;

    let rem_len = read_varint(payload, &mut p)? as usize;
    if p + rem_len > payload.len() {
        return Err(QuaAudioError::CorruptedStream(
            "truncated remainder block".into(),
        ));
    }
    let rem_bytes = &payload[p..p + rem_len];
    decode_lossless_cluster_from_parts(
        flags,
        &streams[0],
        &streams[1],
        &streams[2],
        rem_bytes,
        ch,
        sample_count,
        dst_interleaved,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_channel_cluster(
    meta: &[u8],
    mpos: &mut usize,
    quot: &[u8],
    qpos: &mut usize,
    micro: &[u8],
    upos: &mut usize,
    rem_bytes: &[u8],
    rpos: &mut usize,
    sample_count: usize,
    out_chan: &mut [i32],
) -> Result<(), QuaAudioError> {
    if *mpos >= meta.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading channel mode".into(),
        ));
    }
    let mode = meta[*mpos];
    *mpos += 1;

    match mode {
        CH_MODE_ZERO => {
            out_chan.fill(0);
            Ok(())
        }
        CH_MODE_CONSTANT => {
            let v = zigzag_decode(read_varint(meta, mpos)? as u32);
            out_chan.fill(v);
            Ok(())
        }
        CH_MODE_WAVE_DELTA => {
            let chan_rem_len = read_varint(meta, mpos)? as usize;
            if *rpos + chan_rem_len > rem_bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated channel remainder slice".into(),
                ));
            }
            let mut rem_reader = BitReader::new(&rem_bytes[*rpos..*rpos + chan_rem_len]);
            *rpos += chan_rem_len;

            if *mpos >= meta.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading lsb_shift".into(),
                ));
            }
            let lsb_shift = meta[*mpos];
            *mpos += 1;

            decode_wave_delta_channel(
                meta,
                mpos,
                quot,
                qpos,
                micro,
                upos,
                &mut rem_reader,
                sample_count,
                out_chan,
            )?;
            if lsb_shift > 0 {
                for v in out_chan.iter_mut() {
                    *v <<= lsb_shift;
                }
            }
            Ok(())
        }
        CH_MODE_SPECTRAL | CH_MODE_PREEMPH_SPECTRAL => {
            let chan_rem_len = read_varint(meta, mpos)? as usize;
            if *rpos + chan_rem_len > rem_bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated spectral remainder slice".into(),
                ));
            }
            let mut rem_reader = BitReader::new(&rem_bytes[*rpos..*rpos + chan_rem_len]);
            *rpos += chan_rem_len;

            let is_pre = mode == CH_MODE_PREEMPH_SPECTRAL;
            let hdr_need = if is_pre { 3 } else { 1 };
            if *mpos + hdr_need > meta.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading spectral header".into(),
                ));
            }
            let lsb_shift = meta[*mpos];
            *mpos += 1;
            let (c1_q6, c2_q6) = if is_pre {
                let c1 = zigzag_decode(meta[*mpos] as u32) as i64;
                let c2 = zigzag_decode(meta[*mpos + 1] as u32) as i64;
                *mpos += 2;
                (c1, c2)
            } else {
                (0, 0)
            };
            let num_frames = read_varint(meta, mpos)? as usize;
            let expected_frames = (sample_count + FRAME_SAMPLES - 1) / FRAME_SAMPLES;
            if num_frames != expected_frames {
                return Err(QuaAudioError::CorruptedStream(
                    "spectral frame count mismatch".into(),
                ));
            }
            let bmp_len = (num_frames + 7) / 8;
            if *mpos + bmp_len > meta.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading active frame bitmap".into(),
                ));
            }
            let mut frame_active = vec![false; num_frames];
            let mut active_count = 0usize;
            for f in 0..num_frames {
                if (meta[*mpos + (f >> 3)] & (1 << (f & 7))) != 0 {
                    frame_active[f] = true;
                    active_count += 1;
                }
            }
            *mpos += bmp_len;

            let short_bmp_len = (active_count + 7) / 8;
            if *mpos + short_bmp_len > meta.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading short-frame bitmap".into(),
                ));
            }
            let mut short_flags = vec![false; num_frames];
            let mut a_idx = 0usize;
            for f in 0..num_frames {
                if frame_active[f] {
                    if (meta[*mpos + (a_idx >> 3)] & (1 << (a_idx & 7))) != 0 {
                        short_flags[f] = true;
                    }
                    a_idx += 1;
                }
            }
            *mpos += short_bmp_len;

            let mut spec_buf = vec![0i32; num_frames * FRAME_SAMPLES];
            let mut prev_ring = [[0i32; FRAME_SAMPLES]; 4];
            let mut head_idx = 0usize;
            let mut active_run_len = 0usize;
            let mut zz_buf = [0u32; 128];

            for f in 0..num_frames {
                if !frame_active[f] {
                    if active_run_len > 0 {
                        prev_ring = [[0i32; FRAME_SAMPLES]; 4];
                        active_run_len = 0;
                    }
                    continue;
                }
                if *mpos + 4 > meta.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "EOF reading spectral band mask".into(),
                    ));
                }
                let band_mask = u32::from_le_bytes(meta[*mpos..*mpos + 4].try_into().unwrap());
                *mpos += 4;

                let prev1 = &prev_ring[head_idx];
                let prev2 = &prev_ring[(head_idx + 3) & 3];
                let prev3 = &prev_ring[(head_idx + 2) & 3];
                let prev4 = &prev_ring[(head_idx + 1) & 3];

                let frame = &mut spec_buf[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES];
                for b in 0..NUM_BANDS {
                    if (band_mask & (1u32 << b)) == 0 {
                        continue;
                    }
                    let s = LONG_BAND_EDGES[b];
                    let e = LONG_BAND_EDGES[b + 1];
                    let len = e - s;
                    if *mpos >= meta.len() {
                        return Err(QuaAudioError::CorruptedStream(
                            "EOF reading band header".into(),
                        ));
                    }
                    let hdr = meta[*mpos];
                    *mpos += 1;

                    match hdr {
                        0xF4 => {
                            if *mpos >= meta.len() {
                                return Err(QuaAudioError::CorruptedStream(
                                    "EOF reading scaled lag-2 param".into(),
                                ));
                            }
                            let gq = zigzag_decode(meta[*mpos] as u32) as i64;
                            *mpos += 1;
                            crate::entropy::rans::read_residual_band_subhdr(
                                len,
                                meta,
                                mpos,
                                quot,
                                qpos,
                                micro,
                                upos,
                                &mut rem_reader,
                                &mut zz_buf[..len],
                            )?;
                            for (i, k) in (s..e).enumerate() {
                                let res = zigzag_decode(zz_buf[i]);
                                let p = ((gq * (prev2[k] as i64) + 32) >> 6) as i32;
                                frame[k] = res.wrapping_add(p);
                            }
                        }
                        0xF5 => {
                            let a1_q7 = zigzag_decode(read_varint(meta, mpos)? as u32) as i64;
                            let a2_q7 = zigzag_decode(read_varint(meta, mpos)? as u32) as i64;
                            crate::entropy::rans::read_residual_band_subhdr(
                                len,
                                meta,
                                mpos,
                                quot,
                                qpos,
                                micro,
                                upos,
                                &mut rem_reader,
                                &mut zz_buf[..len],
                            )?;
                            for (i, k) in (s..e).enumerate() {
                                let res = zigzag_decode(zz_buf[i]);
                                let p =
                                    ((a1_q7 * (prev1[k] as i64) + a2_q7 * (prev2[k] as i64) + 64)
                                        >> 7) as i32;
                                frame[k] = res.wrapping_add(p);
                            }
                        }
                        0xF6 => {
                            if *mpos + 2 > meta.len() {
                                return Err(QuaAudioError::CorruptedStream(
                                    "EOF reading warped lag-2 params".into(),
                                ));
                            }
                            let dk_byte = meta[*mpos];
                            let gq = zigzag_decode(meta[*mpos + 1] as u32) as i64;
                            *mpos += 2;
                            if dk_byte > 6 {
                                return Err(QuaAudioError::CorruptedStream(
                                    "invalid warped lag-2 shift".into(),
                                ));
                            }
                            let dk = (dk_byte as isize) - 3;
                            crate::entropy::rans::read_residual_band_subhdr(
                                len,
                                meta,
                                mpos,
                                quot,
                                qpos,
                                micro,
                                upos,
                                &mut rem_reader,
                                &mut zz_buf[..len],
                            )?;
                            for (i, k) in (s..e).enumerate() {
                                let sk = ((k as isize) + dk).clamp(0, FRAME_SAMPLES as isize - 1)
                                    as usize;
                                let res = zigzag_decode(zz_buf[i]);
                                let p = ((gq * (prev2[sk] as i64) + 32) >> 6) as i32;
                                frame[k] = res.wrapping_add(p);
                            }
                        }
                        0xF7 => {
                            return Err(QuaAudioError::CorruptedStream(
                                "reserved spectral header 0xF7".into(),
                            ));
                        }
                        _ => {
                            let pred = hdr & 0x03;
                            if (0xF0..=0xF3).contains(&hdr) {
                                zz_buf[..len].fill(0);
                            } else if (0xF8..=0xFB).contains(&hdr) {
                                unpack_base3_quintets(len, micro, upos, &mut zz_buf[..len])?;
                            } else if hdr >= 0xFC {
                                unpack_base5_triplets(len, micro, upos, &mut zz_buf[..len])?;
                            } else {
                                let rice_k = hdr >> 2;
                                if rice_k > 24 {
                                    return Err(QuaAudioError::CorruptedStream(
                                        "invalid Rice k in spectral band".into(),
                                    ));
                                }
                                unsplit_rice_band(
                                    len,
                                    rice_k,
                                    quot,
                                    qpos,
                                    &mut rem_reader,
                                    &mut zz_buf[..len],
                                )?;
                            }
                            match pred {
                                0 => {
                                    for i in 0..len {
                                        frame[s + i] = zigzag_decode(zz_buf[i]);
                                    }
                                }
                                1 => {
                                    for i in 0..len {
                                        frame[s + i] =
                                            zigzag_decode(zz_buf[i]).wrapping_add(prev1[s + i]);
                                    }
                                }
                                2 => {
                                    for i in 0..len {
                                        frame[s + i] =
                                            zigzag_decode(zz_buf[i]).wrapping_sub(prev2[s + i]);
                                    }
                                }
                                _ => {
                                    let mut ar2_pred = [0i32; 128];
                                    predict_band_backward_ar2(
                                        s,
                                        e,
                                        active_run_len,
                                        prev1,
                                        prev2,
                                        prev3,
                                        prev4,
                                        &mut ar2_pred[..len],
                                    );
                                    for i in 0..len {
                                        frame[s + i] =
                                            zigzag_decode(zz_buf[i]).wrapping_add(ar2_pred[i]);
                                    }
                                }
                            }
                        }
                    }
                }

                head_idx = (head_idx + 1) & 3;
                prev_ring[head_idx].copy_from_slice(frame);
                active_run_len += 1;
            }

            let mut run_start = None;
            for f in 0..=num_frames {
                let active = f < num_frames && frame_active[f];
                match (run_start, active) {
                    (None, true) => run_start = Some(f),
                    (Some(s), false) => {
                        int_mdct_cluster_inverse(
                            &mut spec_buf[s * FRAME_SAMPLES..f * FRAME_SAMPLES],
                            &short_flags[s..f],
                        );
                        run_start = None;
                    }
                    _ => {}
                }
            }

            out_chan.copy_from_slice(&spec_buf[..sample_count]);
            if is_pre {
                let mut x1 = 0i64;
                let mut x2 = 0i64;
                for v in out_chan.iter_mut() {
                    let pred = (c1_q6 * x1 + c2_q6 * x2 + 32) >> 6;
                    let orig = (*v as i64) + pred;
                    *v = orig as i32;
                    x2 = x1;
                    x1 = orig;
                }
            }
            if lsb_shift > 0 {
                for v in out_chan.iter_mut() {
                    *v <<= lsb_shift;
                }
            }
            Ok(())
        }
        _ => Err(QuaAudioError::CorruptedStream(format!(
            "unknown lossless channel mode {mode}"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_wave_delta_channel(
    meta: &[u8],
    mpos: &mut usize,
    quot: &[u8],
    qpos: &mut usize,
    micro: &[u8],
    upos: &mut usize,
    rem_reader: &mut BitReader<'_>,
    sample_count: usize,
    out_chan: &mut [i32],
) -> Result<(), QuaAudioError> {
    let block_len = 512usize;
    let num_blocks = read_varint(meta, mpos)? as usize;
    let expected = (sample_count + block_len - 1) / block_len;
    if num_blocks != expected {
        return Err(QuaAudioError::CorruptedStream(
            "wave delta block count mismatch".into(),
        ));
    }
    let mut hist = [0i32; 8];
    let mut zz = vec![0u32; block_len];

    for b in 0..num_blocks {
        let s = b * block_len;
        let e = (s + block_len).min(sample_count);
        let len = e - s;
        if *mpos >= meta.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF in wave delta block".into(),
            ));
        }
        let hdr = meta[*mpos];
        *mpos += 1;
        if hdr == 0xFF {
            out_chan[s..e].fill(0);
            hist = [0i32; 8];
            continue;
        }

        if hdr == 0xFE {
            let mut q10 = [0i16; 8];
            for slot in &mut q10 {
                *slot = zigzag_decode(read_varint(meta, mpos)? as u32) as i16;
            }
            crate::entropy::rans::read_residual_band_subhdr(
                len,
                meta,
                mpos,
                quot,
                qpos,
                micro,
                upos,
                rem_reader,
                &mut zz[..len],
            )?;
            let q_rev = [
                q10[7] as i32,
                q10[6] as i32,
                q10[5] as i32,
                q10[4] as i32,
                q10[3] as i32,
                q10[2] as i32,
                q10[1] as i32,
                q10[0] as i32,
            ];
            if s >= 8 {
                lpc8_decode_block_simd(out_chan, s, &zz[..len], &q_rev);
            } else {
                for i in 0..len {
                    let acc = if s + i >= 8 {
                        let win: &[i32; 8] = out_chan[s + i - 8..s + i].try_into().unwrap();
                        lpc8_dot_i32(win, &q_rev)
                    } else {
                        let mut a = 0i64;
                        for m in 0..8 {
                            a += (q10[m] as i64) * (hist[m] as i64);
                        }
                        a
                    };
                    let pred = ((acc + 512) >> 10) as i32;
                    let val = zigzag_decode(zz[i]).wrapping_add(pred);
                    out_chan[s + i] = val;
                    push_hist(&mut hist, val);
                }
            }
            for m in 0..8 {
                hist[m] = if e >= 1 + m { out_chan[e - 1 - m] } else { 0 };
            }
            continue;
        }

        let ord = hdr & 0x03;
        if (0xF0..=0xF3).contains(&hdr) {
            zz[..len].fill(0);
        } else if (0xF4..=0xF7).contains(&hdr) {
            unpack_base3_quintets(len, micro, upos, &mut zz[..len])?;
        } else if (0xF8..=0xFB).contains(&hdr) {
            unpack_base5_triplets(len, micro, upos, &mut zz[..len])?;
        } else if hdr >= 0xFC {
            return Err(QuaAudioError::CorruptedStream(format!(
                "invalid wave delta block header {hdr:#x}"
            )));
        } else {
            let rice_k = hdr >> 2;
            if rice_k > 24 {
                return Err(QuaAudioError::CorruptedStream(
                    "invalid Rice k in wave delta block".into(),
                ));
            }
            unsplit_rice_band(len, rice_k, quot, qpos, rem_reader, &mut zz[..len])?;
        }

        let mut h0 = hist[0];
        let mut h1 = hist[1];
        match ord {
            0 => {
                for i in 0..len {
                    out_chan[s + i] = zigzag_decode(zz[i]);
                }
            }
            1 => {
                for i in 0..len {
                    let val = zigzag_decode(zz[i]).wrapping_add(h0);
                    out_chan[s + i] = val;
                    h0 = val;
                }
            }
            _ => {
                for i in 0..len {
                    let pred = h0.wrapping_mul(2).wrapping_sub(h1);
                    let val = zigzag_decode(zz[i]).wrapping_add(pred);
                    out_chan[s + i] = val;
                    h1 = h0;
                    h0 = val;
                }
            }
        }
        for m in 0..8 {
            hist[m] = if e >= 1 + m { out_chan[e - 1 - m] } else { 0 };
        }
    }
    Ok(())
}
