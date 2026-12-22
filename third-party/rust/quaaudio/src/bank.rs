//! Multi-Track Solid Audio Bank V2 (`.qaab`, Magic `QAAB`):
//! - Acoustic Fingerprint TSP Track Ordering: extracts a normalized 32-band Bark spectral
//!   fingerprint from each track (both Lossless and LossyVbr) and runs deterministic Greedy
//!   Nearest-Neighbor Traveling Salesperson (TSP) ordering within each `(mode, ch, sr)` group so
//!   tracks sharing timbre/speaker/acoustic signature sit adjacent inside the 1 MiB LZ77 window.
//! - Trains a shared 256-entry LBG Spectral Envelope Dictionary across lossy tracks in the bank.
//! - Separates 3 homogeneous syntax streams (`s0 = meta/ctrl`, `s1 = quot`, `s2 = micro`) across
//!   tracks inside Cross-Track Solid Chunks with a 1 MiB LZ77+rANS dictionary window, while
//!   keeping fine uniform Rice remainder bits unpolluted.
//! - Supports direct track decode (`decode_bank_track`) and `QAAR` QPK stub pointers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::dsp::psycho::{quantize_band_rms, LONG_BAND_EDGES, NUM_BANDS, NUM_SHORT_BANDS};
use crate::dsp::transform::{float_mdct_frame, WindowShape};
use crate::entropy::lz_solid::{smaller_literal_block, solid_compress, solid_decompress};
use crate::format::{
    crc32, crc32_i32_samples, is_supported_version, read_varint, required_version, write_varint,
    CodecMode, QaarPointer, QuaAudioError, SamplePrecision, DEFAULT_CLUSTER_FRAMES, FORMAT_VERSION,
    FRAME_SAMPLES, LEGACY_FORMAT_VERSION, QAAB_MAGIC, SHORT_BLOCKS_PER_FRAME,
};
use crate::lossless::{
    decode_lossless_cluster_from_parts, encode_td_cluster_parts, pooled_cluster,
};
use crate::lossy::{
    analyze_lossy_track, decode_lossy_cluster_from_parts, pack_prepared_lossy_cluster,
    prepare_lossy_cluster, solve_vbr_global_q_db_prepared, AnalyzedLossyTrack,
};
use crate::parallel::{par_collect, par_for, par_join3};
use crate::CompressionLevel;

/// Default uncompressed structured-byte threshold per solid chunk (512 KiB structured streams
/// ≈ 6-10 MiB raw PCM: fast cold-chunk decompression while capturing cross-track dictionary sharing).
pub const DEFAULT_SOLID_CHUNK_BUDGET: usize = 512 * 1024;

#[derive(Clone, Debug)]
pub struct BankTrackInput {
    pub key: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub precision: SamplePrecision,
    pub mode: CodecMode,
    /// Interleaved i32 PCM (used for `CodecMode::Lossless`; scaled to precision)
    pub pcm_i32: Vec<i32>,
    /// Interleaved f32 PCM in `[-1.0, 1.0]` (used for `CodecMode::LossyVbr`)
    pub pcm_f32: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BankTrackMeta {
    pub key: String,
    pub mode: CodecMode,
    pub precision: SamplePrecision,
    pub channels: u8,
    pub sample_rate: u32,
    pub total_samples: u64,
    pub leading_silent_samples: u64,
    pub trailing_silent_samples: u64,
    pub solid_chunk_id: u32,
    pub audio_crc32: u32,
}

#[derive(Clone, Debug)]
pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: u8,
    pub precision: SamplePrecision,
    pub mode: CodecMode,
    pub total_samples: u64,
    /// Exact integer samples (`Some` when decoded from `Lossless`, `None` for `LossyVbr`)
    pub pcm_i32: Option<Vec<i32>>,
    /// Normalized floating-point samples in `[-1.0, 1.0]` (always populated)
    pub pcm_f32: Vec<f32>,
}

#[derive(Clone)]
struct PreparedTrack {
    meta: BankTrackMeta,
    clusters_flags: Vec<u32>,
    clusters_sample_counts: Vec<u32>,
    clusters_s0: Vec<Vec<u8>>, // lossless meta or lossy ctrl
    clusters_s1: Vec<Vec<u8>>, // quot
    clusters_s2: Vec<Vec<u8>>, // micro
    clusters_rem: Vec<Vec<u8>>,
}

#[inline]
fn mean_center_fingerprint(sums: &[f64; NUM_BANDS], cnt: usize) -> ([u8; NUM_BANDS], u64) {
    if cnt == 0 {
        return ([128u8; NUM_BANDS], 0);
    }
    let mut vals = [0.0f64; NUM_BANDS];
    let mut total = 0.0f64;
    for b in 0..NUM_BANDS {
        vals[b] = sums[b] / (cnt as f64);
        total += vals[b];
    }
    let mean = total / (NUM_BANDS as f64);
    let mut fp = [128u8; NUM_BANDS];
    for b in 0..NUM_BANDS {
        fp[b] = (vals[b] - mean + 128.0).round().clamp(0.0, 255.0) as u8;
    }
    (fp, total.round().max(0.0) as u64)
}

fn compute_track_fingerprint(
    track: &BankTrackInput,
    analyzed_lossy: Option<&AnalyzedLossyTrack>,
) -> ([u8; NUM_BANDS], u64) {
    if let Some(an) = analyzed_lossy {
        let mut sums = [0.0f64; NUM_BANDS];
        let mut cnt = 0usize;
        for f in 0..an.num_frames {
            if an.frame_silent[f] || an.band_rms_q[f].is_empty() {
                continue;
            }
            let r = &an.band_rms_q[f][0];
            if an.shapes[f] != WindowShape::ShortEight && r.len() == NUM_BANDS {
                for b in 0..NUM_BANDS {
                    sums[b] += r[b] as f64;
                }
                cnt += 1;
            } else if r.len() == SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS {
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    for b in 0..NUM_BANDS {
                        sums[b] += r[sb * NUM_SHORT_BANDS + (b >> 1)] as f64;
                    }
                    cnt += 1;
                }
            }
        }
        return mean_center_fingerprint(&sums, cnt);
    }

    let ch = (track.channels as usize).max(1);
    let total_samples = track.pcm_i32.len() / ch;
    if total_samples == 0 {
        return ([128u8; NUM_BANDS], 0);
    }

    let mut lead = 0usize;
    while lead < total_samples {
        if track.pcm_i32[lead * ch..(lead + 1) * ch]
            .iter()
            .any(|&x| x != 0)
        {
            break;
        }
        lead += 1;
    }
    if lead >= total_samples {
        return ([128u8; NUM_BANDS], 0);
    }
    let mut trail = 0usize;
    while trail < total_samples - lead {
        let p = total_samples - 1 - trail;
        if track.pcm_i32[p * ch..(p + 1) * ch].iter().any(|&x| x != 0) {
            break;
        }
        trail += 1;
    }
    let active = total_samples - lead - trail;
    let precision = track.precision;
    let inv_scale = crate::int_pcm_scale(precision);
    let sample_f32 = |v: i32| -> f32 {
        if precision == SamplePrecision::Float32 {
            let f = f32::from_bits(v as u32);
            if f.is_finite() {
                f
            } else {
                0.0
            }
        } else {
            v as f32 * inv_scale
        }
    };

    let win_len = 2 * FRAME_SAMPLES;
    let max_windows = 8usize;
    let num_windows = if active <= win_len {
        1
    } else {
        (active / FRAME_SAMPLES).clamp(1, max_windows)
    };
    let mut win = vec![0.0f32; win_len];
    let mut spec = [0.0f32; FRAME_SAMPLES];
    let mut sums = [0.0f64; NUM_BANDS];

    for w_idx in 0..num_windows {
        let off = if num_windows <= 1 || active <= win_len {
            lead
        } else {
            lead + (w_idx * (active - win_len)) / (num_windows - 1)
        };
        let take = (total_samples - off).min(win_len);
        win.fill(0.0);
        for i in 0..take {
            win[i] = sample_f32(track.pcm_i32[(off + i) * ch]);
        }
        float_mdct_frame(&win, WindowShape::Long, &mut spec);
        for b in 0..NUM_BANDS {
            let bs = LONG_BAND_EDGES[b];
            let be = LONG_BAND_EDGES[b + 1];
            let bins = &spec[bs..be];
            let rms =
                (bins.iter().map(|&x| x * x).sum::<f32>() / (bins.len().max(1) as f32)).sqrt();
            sums[b] += quantize_band_rms(rms) as f64;
        }
    }

    mean_center_fingerprint(&sums, num_windows)
}

#[inline]
fn fp_l1_dist(a: &[u8; NUM_BANDS], b: &[u8; NUM_BANDS]) -> u32 {
    crate::simd::l1_dist_u8_32(a, b)
}

/// Reorder tracks within each `(is_lossy, channels, sample_rate)` group via Greedy Nearest-Neighbor TSP
/// in 32-band normalized spectral fingerprint space.
fn order_tracks_by_acoustic_tsp(
    tracks: &[BankTrackInput],
    analyzed_lossy: &[Option<AnalyzedLossyTrack>],
) -> Vec<usize> {
    let n = tracks.len();
    if n <= 2 {
        return (0..n).collect();
    }

    let mut base_order: Vec<usize> = (0..n).collect();
    base_order.sort_by(|&a, &b| {
        let ta = &tracks[a];
        let tb = &tracks[b];
        let ma = ta.mode.is_lossy();
        let mb = tb.mode.is_lossy();
        ma.cmp(&mb)
            .then_with(|| ta.channels.cmp(&tb.channels))
            .then_with(|| ta.sample_rate.cmp(&tb.sample_rate))
            .then_with(|| ta.key.cmp(&tb.key))
    });

    let fps: Vec<([u8; NUM_BANDS], u64)> = par_collect(n, |idx| {
        compute_track_fingerprint(&tracks[idx], analyzed_lossy[idx].as_ref())
    });

    let mut result = Vec::with_capacity(n);
    let mut start = 0usize;
    while start < n {
        let t0 = &tracks[base_order[start]];
        let m0 = t0.mode.is_lossy();
        let mut end = start + 1;
        while end < n {
            let te = &tracks[base_order[end]];
            let me = te.mode.is_lossy();
            if me != m0 || te.channels != t0.channels || te.sample_rate != t0.sample_rate {
                break;
            }
            end += 1;
        }

        let group = &base_order[start..end];
        if group.len() <= 2 {
            result.extend_from_slice(group);
        } else {
            let mut visited = vec![false; group.len()];
            let mut cur_local = 0usize;
            for pos in 1..group.len() {
                let ia = group[pos];
                let ib = group[cur_local];
                if (fps[ia].1, &tracks[ia].key) < (fps[ib].1, &tracks[ib].key) {
                    cur_local = pos;
                }
            }
            visited[cur_local] = true;
            result.push(group[cur_local]);

            for _ in 1..group.len() {
                let cur_fp = &fps[group[cur_local]].0;
                let mut best_local = None;
                let mut best_key: Option<(u32, &str)> = None;
                for pos in 0..group.len() {
                    if visited[pos] {
                        continue;
                    }
                    let cand_idx = group[pos];
                    let cand_key = (
                        fp_l1_dist(cur_fp, &fps[cand_idx].0),
                        tracks[cand_idx].key.as_str(),
                    );
                    if best_key.is_none() || cand_key < best_key.unwrap() {
                        best_key = Some(cand_key);
                        best_local = Some(pos);
                    }
                }
                let next_local = best_local.unwrap();
                visited[next_local] = true;
                result.push(group[next_local]);
                cur_local = next_local;
            }
        }
        start = end;
    }

    result
}

/// Train a 256-entry Linde-Buzo-Gray (LBG) spectral envelope codebook across all lossy long frames.
fn train_lbg_envelope_codebook(vectors: &[[u8; NUM_BANDS]]) -> Option<[[u8; NUM_BANDS]; 256]> {
    if vectors.len() < 64 {
        return None;
    }
    let mut cb = [[0u8; NUM_BANDS]; 256];
    let step = vectors.len() / 256;
    for i in 0..256 {
        cb[i] = vectors[(i * step).min(vectors.len() - 1)];
    }

    let stride = (vectors.len() / 4096).max(1);
    for _iter in 0..4 {
        let mut sums = [[0u32; NUM_BANDS]; 256];
        let mut counts = [0u32; 256];
        for v in vectors.iter().step_by(stride) {
            let mut best = 0usize;
            let mut best_d = u32::MAX;
            for (c_id, cent) in cb.iter().enumerate() {
                let d = crate::simd::l1_dist_u8_32(v, cent);
                if d < best_d {
                    best_d = d;
                    best = c_id;
                }
            }
            counts[best] += 1;
            for b in 0..NUM_BANDS {
                sums[best][b] += v[b] as u32;
            }
        }
        for c_id in 0..256 {
            if counts[c_id] > 0 {
                let cnt = counts[c_id];
                for b in 0..NUM_BANDS {
                    cb[c_id][b] = ((sums[c_id][b] + cnt / 2) / cnt) as u8;
                }
            }
        }
    }
    Some(cb)
}

/// Build a Multi-Track Solid Audio Bank (`.qaab`) from `tracks`.
pub fn build_solid_bank(
    tracks: &[BankTrackInput],
    solid_chunk_budget: usize,
) -> Result<(Vec<u8>, Vec<BankTrackMeta>), QuaAudioError> {
    build_solid_bank_with_level(tracks, solid_chunk_budget, CompressionLevel::Standard)
}

/// Select the encoder's compression policy without changing the decoder contract.
pub fn build_solid_bank_with_level(
    tracks: &[BankTrackInput],
    solid_chunk_budget: usize,
    level: CompressionLevel,
) -> Result<(Vec<u8>, Vec<BankTrackMeta>), QuaAudioError> {
    let budget = solid_chunk_budget.max(64 * 1024);

    // Pass 1: Analyze any lossy tracks in parallel & collect spectral envelopes for shared LBG codebook
    let analyzed_res: Vec<Result<Option<AnalyzedLossyTrack>, QuaAudioError>> =
        par_collect(tracks.len(), |idx| {
            let t = &tracks[idx];
            if t.mode.is_lossy() {
                Ok(Some(analyze_lossy_track(
                    &t.pcm_f32,
                    t.channels,
                    t.sample_rate,
                    t.precision,
                )?))
            } else {
                Ok(None)
            }
        });
    let mut analyzed_lossy = Vec::with_capacity(tracks.len());
    let mut env_samples: Vec<[u8; NUM_BANDS]> = Vec::new();
    for item in analyzed_res {
        let opt = item?;
        if let Some(an) = &opt {
            for f in 0..an.num_frames {
                if !an.frame_silent[f] && an.shapes[f] != WindowShape::ShortEight {
                    for c in 0..an.channels {
                        if an.band_rms_q[f][c].len() == NUM_BANDS {
                            let mut arr = [0u8; NUM_BANDS];
                            arr.copy_from_slice(&an.band_rms_q[f][c]);
                            env_samples.push(arr);
                        }
                    }
                }
            }
        }
        analyzed_lossy.push(opt);
    }

    // Order tracks by acoustic spectral TSP within each `(mode, channels, sample_rate)` group
    let order = order_tracks_by_acoustic_tsp(tracks, &analyzed_lossy);

    let codebook = train_lbg_envelope_codebook(&env_samples);
    let cb_slice = codebook.as_ref().map(|c| &c[..]);

    // Exact equality, including all PCM values, is required. Lossy tracks
    // have independent analysis and are never aliased by their integer PCM.
    let mut unique = Vec::with_capacity(order.len());
    let mut slots = Vec::with_capacity(order.len());
    let mut seen = HashMap::new();
    for &idx in &order {
        let t = &tracks[idx];
        let slot = if t.mode == CodecMode::Lossless {
            let key = (
                t.channels,
                t.sample_rate,
                t.precision as u8,
                t.pcm_i32.as_slice(),
            );
            *seen.entry(key).or_insert(unique.len())
        } else {
            unique.len()
        };
        if slot == unique.len() {
            unique.push(idx);
        }
        slots.push(slot);
    }

    // Prepare lossless tracks via flat cluster-level parallelism across all tracks so every core
    // stays busy even when a bank has only 4-5 long tracks (e.g. stems). Lossy tracks keep their
    // track-level preparation path.
    let prepare_lossless_batch =
        |slots_to_encode: &[usize], pooled: bool| -> Result<Vec<PreparedTrack>, QuaAudioError> {
            struct MetaInit {
                meta: BankTrackMeta,
                lead: usize,
                active_len: usize,
                num_clusters: usize,
                ch: usize,
                legacy: bool,
                track_idx: usize,
            }
            let inits: Vec<MetaInit> = par_collect(slots_to_encode.len(), |pos| {
                let idx = unique[slots_to_encode[pos]];
                let t = &tracks[idx];
                let ch = t.channels as usize;
                if ch == 0 || t.pcm_i32.len() % ch != 0 {
                    return Err(QuaAudioError::InvalidFormat(format!(
                        "invalid lossless PCM buffer for track {}",
                        t.key
                    )));
                }
                let total_samples = t.pcm_i32.len() / ch;
                let audio_crc32 = crc32_i32_samples(&t.pcm_i32);

                let mut lead = 0usize;
                while lead < total_samples {
                    if t.pcm_i32[lead * ch..(lead + 1) * ch]
                        .iter()
                        .any(|&x| x != 0)
                    {
                        break;
                    }
                    lead += 1;
                }
                let mut trail = 0usize;
                if lead < total_samples {
                    while trail < total_samples - lead {
                        let p = total_samples - 1 - trail;
                        if t.pcm_i32[p * ch..(p + 1) * ch].iter().any(|&x| x != 0) {
                            break;
                        }
                        trail += 1;
                    }
                }
                let active_len = total_samples - lead - trail;
                let cluster_samples = DEFAULT_CLUSTER_FRAMES * FRAME_SAMPLES;
                let num_clusters = if active_len == 0 {
                    0
                } else {
                    (active_len + cluster_samples - 1) / cluster_samples
                };
                let legacy = pooled
                    && matches!(
                        t.precision,
                        SamplePrecision::Int8 | SamplePrecision::Int16 | SamplePrecision::Int24
                    );
                Ok(MetaInit {
                    meta: BankTrackMeta {
                        key: t.key.clone(),
                        mode: CodecMode::Lossless,
                        precision: t.precision,
                        channels: t.channels,
                        sample_rate: t.sample_rate,
                        total_samples: total_samples as u64,
                        leading_silent_samples: lead as u64,
                        trailing_silent_samples: trail as u64,
                        solid_chunk_id: 0,
                        audio_crc32,
                    },
                    lead,
                    active_len,
                    num_clusters,
                    ch,
                    legacy,
                    track_idx: idx,
                })
            })
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;

            let cluster_samples = DEFAULT_CLUSTER_FRAMES * FRAME_SAMPLES;
            let total_jobs: usize = inits.iter().map(|m| m.num_clusters).sum();
            let mut jobs: Vec<(usize, usize, usize)> = Vec::with_capacity(total_jobs);
            for (pos, m) in inits.iter().enumerate() {
                for c_idx in 0..m.num_clusters {
                    let s_off = c_idx * cluster_samples;
                    let s_cnt = (m.active_len - s_off).min(cluster_samples);
                    jobs.push((pos, s_off, s_cnt));
                }
            }
            let encoded_parts = par_collect(jobs.len(), |job_idx| {
                let (pos, s_off, s_cnt) = jobs[job_idx];
                let m = &inits[pos];
                let t = &tracks[m.track_idx];
                let ch = m.ch;
                let start = (m.lead + s_off) * ch;
                let pcm = &t.pcm_i32[start..start + s_cnt * ch];
                if m.legacy {
                    pooled_cluster(pcm, ch, s_cnt)
                } else {
                    encode_td_cluster_parts(pcm, ch, s_cnt, t.precision, t.sample_rate, level)
                }
            });

            let mut out: Vec<PreparedTrack> = inits
                .into_iter()
                .map(|m| PreparedTrack {
                    meta: m.meta,
                    clusters_flags: Vec::with_capacity(m.num_clusters),
                    clusters_sample_counts: Vec::with_capacity(m.num_clusters),
                    clusters_s0: Vec::with_capacity(m.num_clusters),
                    clusters_s1: Vec::with_capacity(m.num_clusters),
                    clusters_s2: Vec::with_capacity(m.num_clusters),
                    clusters_rem: Vec::with_capacity(m.num_clusters),
                })
                .collect();
            for ((pos, _, s_cnt), parts) in jobs.into_iter().zip(encoded_parts) {
                let pt = &mut out[pos];
                pt.clusters_flags.push(parts.flags);
                pt.clusters_sample_counts.push(s_cnt as u32);
                pt.clusters_s0.push(parts.meta);
                pt.clusters_s1.push(parts.quot);
                pt.clusters_s2.push(parts.micro);
                pt.clusters_rem.push(parts.rem);
            }
            Ok(out)
        };

    let prepare_lossy = |idx: usize| -> Result<PreparedTrack, QuaAudioError> {
        let t = &tracks[idx];
        let an = analyzed_lossy[idx].as_ref().unwrap();
        let num_clusters = if an.num_frames == 0 {
            0
        } else {
            (an.num_frames + DEFAULT_CLUSTER_FRAMES - 1) / DEFAULT_CLUSTER_FRAMES
        };
        let preps: Vec<_> = (0..num_clusters)
            .map(|c_idx| {
                let fs = c_idx * DEFAULT_CLUSTER_FRAMES;
                let fe = (fs + DEFAULT_CLUSTER_FRAMES).min(an.num_frames);
                prepare_lossy_cluster(an, fs, fe, cb_slice)
            })
            .collect();
        let q_db = match t.mode {
            CodecMode::LossyVbr { target_ratio_x100 } => {
                let ratio = (target_ratio_x100.max(120) as f32) / 100.0;
                solve_vbr_global_q_db_prepared(an, &preps, ratio, true)
            }
            CodecMode::LossyQuality { quality_x1000 } => {
                crate::lossy::quality_to_global_q_db((quality_x1000.min(1000) as f32) * 0.001)
            }
            CodecMode::Lossless => unreachable!(),
        };

        let mut c_flags = Vec::with_capacity(num_clusters);
        let mut c_counts = Vec::with_capacity(num_clusters);
        let mut c_s0 = Vec::with_capacity(num_clusters);
        let mut c_s1 = Vec::with_capacity(num_clusters);
        let mut c_s2 = Vec::with_capacity(num_clusters);
        let mut c_rem = Vec::with_capacity(num_clusters);

        for c_idx in 0..num_clusters {
            let fs = c_idx * DEFAULT_CLUSTER_FRAMES;
            let fe = (fs + DEFAULT_CLUSTER_FRAMES).min(an.num_frames);
            let parts = pack_prepared_lossy_cluster(an, &preps[c_idx], q_db);
            c_flags.push(parts.flags);
            c_counts.push(((fe - fs) * FRAME_SAMPLES) as u32);
            c_s0.push(parts.ctrl);
            c_s1.push(parts.quot);
            c_s2.push(parts.micro);
            c_rem.push(parts.rem);
        }

        Ok(PreparedTrack {
            meta: BankTrackMeta {
                key: t.key.clone(),
                mode: t.mode,
                precision: t.precision,
                channels: t.channels,
                sample_rate: t.sample_rate,
                total_samples: an.total_samples,
                leading_silent_samples: an.lead_silent as u64,
                trailing_silent_samples: an.trail_silent as u64,
                solid_chunk_id: 0,
                audio_crc32: 0,
            },
            clusters_flags: c_flags,
            clusters_sample_counts: c_counts,
            clusters_s0: c_s0,
            clusters_s1: c_s1,
            clusters_s2: c_s2,
            clusters_rem: c_rem,
        })
    };

    let lossless_slots: Vec<usize> = (0..unique.len())
        .filter(|&slot| tracks[unique[slot]].mode == CodecMode::Lossless)
        .collect();
    let lossy_slots: Vec<usize> = (0..unique.len())
        .filter(|&slot| tracks[unique[slot]].mode != CodecMode::Lossless)
        .collect();

    let mut prepared_opt: Vec<Option<PreparedTrack>> = vec![None; unique.len()];
    if !lossless_slots.is_empty() {
        let ll = prepare_lossless_batch(&lossless_slots, false)?;
        for (slot, pt) in lossless_slots.iter().copied().zip(ll) {
            prepared_opt[slot] = Some(pt);
        }
    }
    if !lossy_slots.is_empty() {
        let ly = par_collect(lossy_slots.len(), |i| prepare_lossy(unique[lossy_slots[i]]))
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        for (slot, pt) in lossy_slots.into_iter().zip(ly) {
            prepared_opt[slot] = Some(pt);
        }
    }
    let mut prepared: Vec<PreparedTrack> = prepared_opt.into_iter().map(Option::unwrap).collect();
    let layout = BankLayout {
        tracks,
        order: &order,
        slots: &slots,
        budget,
        codebook: codebook.as_ref(),
    };
    // Directory offsets affect compression. Compare complete banks and
    // return the metadata belonging to the winning layout.
    let mut best = pack_bank(&layout, &prepared, Packing::Separate);
    if unique.len() < tracks.len() {
        let shared = pack_bank(&layout, &prepared, Packing::Shared);
        if shared.0.len() < best.0.len() {
            best = shared;
        }
    }
    if level == CompressionLevel::High {
        // Only 8..24-bit lossless tracks change in the pooled trial; the rest keep their
        // time-domain clusters from the first pass.
        let pooled_slots: Vec<_> = lossless_slots
            .iter()
            .copied()
            .filter(|&slot| {
                matches!(
                    tracks[unique[slot]].precision,
                    SamplePrecision::Int8 | SamplePrecision::Int16 | SamplePrecision::Int24
                )
            })
            .collect();
        if !pooled_slots.is_empty() {
            let trials = prepare_lossless_batch(&pooled_slots, true)?;
            for (slot, trial) in pooled_slots.into_iter().zip(trials) {
                prepared[slot] = trial;
            }
        }
        let high = pack_bank(&layout, &prepared, Packing::High);
        if high.0.len() < best.0.len() {
            best = high;
        }
    }
    Ok(best)
}

struct BankLayout<'a> {
    tracks: &'a [BankTrackInput],
    order: &'a [usize],
    slots: &'a [usize],
    budget: usize,
    codebook: Option<&'a [[u8; NUM_BANDS]; 256]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Packing {
    Separate,
    Shared,
    High,
}

fn pack_bank(
    layout: &BankLayout<'_>,
    prepared: &[PreparedTrack],
    packing: Packing,
) -> (Vec<u8>, Vec<BankTrackMeta>) {
    let budget = layout.budget;
    let codebook = layout.codebook;
    // Pass 3: Partition tracks into Homogeneous 3-Stream Cross-Track Solid Chunks and compress ALL
    // `(chunk, stream)` buffers in parallel with 1 MiB LZ77+rANS dictionary windows!
    struct RawChunk {
        s0: Vec<u8>,
        s1: Vec<u8>,
        s2: Vec<u8>,
        raw_remainders: Vec<u8>,
    }
    struct PackedChunk {
        comp_s0: Vec<u8>,
        comp_s1: Vec<u8>,
        comp_s2: Vec<u8>,
        raw_remainders: Vec<u8>,
    }
    struct TrackRecord {
        meta: BankTrackMeta,
        cluster_records: Vec<ClusterSpan>,
    }

    let mut raw_chunks: Vec<RawChunk> = Vec::new();
    let mut track_records: Vec<TrackRecord> = Vec::with_capacity(layout.order.len());
    let mut first_record = vec![None::<usize>; prepared.len()];

    let mut cur_s0 = Vec::new();
    let mut cur_s1 = Vec::new();
    let mut cur_s2 = Vec::new();
    let mut cur_rem = Vec::new();

    for (&idx, &slot) in layout.order.iter().zip(layout.slots) {
        let pt = &prepared[slot];
        let mut meta = pt.meta.clone();
        meta.key.clone_from(&layout.tracks[idx].key);
        if packing != Packing::Separate {
            if let Some(first) = first_record[slot] {
                let prior = &track_records[first];
                meta.solid_chunk_id = prior.meta.solid_chunk_id;
                track_records.push(TrackRecord {
                    meta,
                    cluster_records: prior.cluster_records.clone(),
                });
                continue;
            }
            first_record[slot] = Some(track_records.len());
        }
        let track_struct_bytes: usize = pt
            .clusters_s0
            .iter()
            .chain(pt.clusters_s1.iter())
            .chain(pt.clusters_s2.iter())
            .map(|s| s.len())
            .sum();
        let cur_struct_bytes = cur_s0.len() + cur_s1.len() + cur_s2.len();
        if cur_struct_bytes > 0 && cur_struct_bytes + track_struct_bytes > budget {
            raw_chunks.push(RawChunk {
                s0: std::mem::take(&mut cur_s0),
                s1: std::mem::take(&mut cur_s1),
                s2: std::mem::take(&mut cur_s2),
                raw_remainders: std::mem::take(&mut cur_rem),
            });
        }
        let chunk_id = raw_chunks.len() as u32;
        meta.solid_chunk_id = chunk_id;

        let mut c_recs = Vec::with_capacity(pt.clusters_flags.len());
        for i in 0..pt.clusters_flags.len() {
            let s0_off = cur_s0.len() as u32;
            let s0_len = pt.clusters_s0[i].len() as u32;
            cur_s0.extend_from_slice(&pt.clusters_s0[i]);

            let s1_off = cur_s1.len() as u32;
            let s1_len = pt.clusters_s1[i].len() as u32;
            cur_s1.extend_from_slice(&pt.clusters_s1[i]);

            let s2_off = cur_s2.len() as u32;
            let s2_len = pt.clusters_s2[i].len() as u32;
            cur_s2.extend_from_slice(&pt.clusters_s2[i]);

            let r_off = cur_rem.len() as u32;
            let r_len = pt.clusters_rem[i].len() as u32;
            cur_rem.extend_from_slice(&pt.clusters_rem[i]);

            c_recs.push((
                pt.clusters_flags[i],
                pt.clusters_sample_counts[i],
                s0_off,
                s0_len,
                s1_off,
                s1_len,
                s2_off,
                s2_len,
                r_off,
                r_len,
            ));
        }

        track_records.push(TrackRecord {
            meta,
            cluster_records: c_recs,
        });
    }

    if !cur_s0.is_empty()
        || !cur_s1.is_empty()
        || !cur_s2.is_empty()
        || !cur_rem.is_empty()
        || (raw_chunks.is_empty() && !track_records.is_empty())
    {
        raw_chunks.push(RawChunk {
            s0: cur_s0,
            s1: cur_s1,
            s2: cur_s2,
            raw_remainders: cur_rem,
        });
    }

    // Compress all `raw_chunks.len() * 3` streams in parallel across cores!
    let total_stream_jobs = raw_chunks.len() * 3;
    let comp_streams: Vec<Vec<u8>> = par_collect(total_stream_jobs, |job| {
        let cid = job / 3;
        let sid = job % 3;
        let src = match sid {
            0 => &raw_chunks[cid].s0,
            1 => &raw_chunks[cid].s1,
            _ => &raw_chunks[cid].s2,
        };
        let bytes = solid_compress(src, 1 << 20);
        if packing == Packing::High && sid == 2 {
            smaller_literal_block(src, bytes.len()).unwrap_or(bytes)
        } else {
            bytes
        }
    });
    let mut comp_iter = comp_streams.into_iter();
    let chunks: Vec<PackedChunk> = raw_chunks
        .into_iter()
        .map(|rc| PackedChunk {
            comp_s0: comp_iter.next().unwrap(),
            comp_s1: comp_iter.next().unwrap(),
            comp_s2: comp_iter.next().unwrap(),
            raw_remainders: rc.raw_remainders,
        })
        .collect();

    let mut out = Vec::new();
    out.extend_from_slice(&QAAB_MAGIC);
    // Banks holding lossless tracks (time-domain clusters) or 32-bit integer tracks need
    // version 2; lossy-only banks stay readable by version-1 decoders.
    let version = prepared
        .iter()
        .map(|p| required_version(p.meta.mode == CodecMode::Lossless, p.meta.precision))
        .max()
        .unwrap_or(LEGACY_FORMAT_VERSION);
    out.push(version);
    let has_cb = codebook.is_some();
    out.push(if has_cb { 1 } else { 0 });
    out.extend_from_slice(&0u16.to_le_bytes());

    if let Some(cb) = codebook {
        let mut flat = Vec::with_capacity(256 * NUM_BANDS);
        for row in cb {
            flat.extend_from_slice(row);
        }
        let cb_comp = solid_compress(&flat, 32_768);
        write_varint(&mut out, cb_comp.len() as u64);
        out.extend_from_slice(&cb_comp);
    }

    let mut dir = Vec::new();
    write_varint(&mut dir, chunks.len() as u64);
    for ch_blk in &chunks {
        write_varint(&mut dir, ch_blk.comp_s0.len() as u64);
        write_varint(&mut dir, ch_blk.comp_s1.len() as u64);
        write_varint(&mut dir, ch_blk.comp_s2.len() as u64);
        write_varint(&mut dir, ch_blk.raw_remainders.len() as u64);
    }
    write_varint(&mut dir, track_records.len() as u64);
    for tr in &track_records {
        let kb = tr.meta.key.as_bytes();
        write_varint(&mut dir, kb.len() as u64);
        dir.extend_from_slice(kb);
        let (mode_flag, ratio_param) = match tr.meta.mode {
            CodecMode::Lossless => (0u8, 0u32),
            CodecMode::LossyVbr { target_ratio_x100 } => (1u8, target_ratio_x100),
            CodecMode::LossyQuality { quality_x1000 } => (1u8, (quality_x1000 as u32).max(100)),
        };
        dir.push(mode_flag | ((tr.meta.precision as u8 & 0x07) << 2));
        dir.push(tr.meta.channels);
        write_varint(&mut dir, tr.meta.sample_rate as u64);
        write_varint(&mut dir, tr.meta.total_samples);
        write_varint(&mut dir, tr.meta.leading_silent_samples);
        write_varint(&mut dir, tr.meta.trailing_silent_samples);
        write_varint(&mut dir, ratio_param as u64);
        write_varint(&mut dir, tr.meta.solid_chunk_id as u64);
        dir.extend_from_slice(&tr.meta.audio_crc32.to_le_bytes());

        write_varint(&mut dir, tr.cluster_records.len() as u64);
        for &(fl, sc, s0o, s0l, s1o, s1l, s2o, s2l, ro, rl) in &tr.cluster_records {
            write_varint(&mut dir, fl as u64);
            write_varint(&mut dir, sc as u64);
            write_varint(&mut dir, s0o as u64);
            write_varint(&mut dir, s0l as u64);
            write_varint(&mut dir, s1o as u64);
            write_varint(&mut dir, s1l as u64);
            write_varint(&mut dir, s2o as u64);
            write_varint(&mut dir, s2l as u64);
            write_varint(&mut dir, ro as u64);
            write_varint(&mut dir, rl as u64);
        }
    }

    let dir_comp = solid_compress(&dir, 262_144);
    write_varint(&mut out, dir_comp.len() as u64);
    out.extend_from_slice(&dir_comp);

    for ch_blk in &chunks {
        out.extend_from_slice(&ch_blk.comp_s0);
        out.extend_from_slice(&ch_blk.comp_s1);
        out.extend_from_slice(&ch_blk.comp_s2);
        out.extend_from_slice(&ch_blk.raw_remainders);
    }

    let bank_crc = crc32(&out);
    out.extend_from_slice(&bank_crc.to_le_bytes());

    let metas = track_records.into_iter().map(|r| r.meta).collect();
    (out, metas)
}

type ClusterSpan = (u32, u32, u32, u32, u32, u32, u32, u32, u32, u32);

type ChunkSpanRanges = ([usize; 2], [usize; 2], [usize; 2], [usize; 2]);
type DecompressedChunk = (Vec<u8>, Vec<u8>, Vec<u8>);

type ParsedBank = (
    Option<[[u8; NUM_BANDS]; 256]>,
    Vec<ChunkSpanRanges>,
    Vec<(BankTrackMeta, Vec<ClusterSpan>)>,
    u8,
);

fn parse_solid_bank_ranges(bytes: &[u8]) -> Result<ParsedBank, QuaAudioError> {
    if bytes.len() < 12 || bytes[0..4] != QAAB_MAGIC {
        return Err(QuaAudioError::InvalidFormat("bad QAAB magic".into()));
    }
    if !is_supported_version(bytes[4]) {
        return Err(QuaAudioError::Unsupported(format!(
            "unsupported QAAB version {}",
            bytes[4]
        )));
    }
    let expected_crc = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
    if crc32(&bytes[..bytes.len() - 4]) != expected_crc {
        return Err(QuaAudioError::CorruptedStream(
            "QAAB bank CRC32 mismatch".into(),
        ));
    }

    let flags = bytes[5];
    let mut pos = 8usize;

    let codebook = if (flags & 1) != 0 {
        let cb_len = read_varint(bytes, &mut pos)? as usize;
        if pos + cb_len > bytes.len() - 4 {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB codebook".into(),
            ));
        }
        let mut cpos = 0usize;
        let flat = solid_decompress(&bytes[pos..pos + cb_len], &mut cpos)?;
        pos += cb_len;
        if flat.len() != 256 * NUM_BANDS {
            return Err(QuaAudioError::CorruptedStream(
                "invalid QAAB codebook length".into(),
            ));
        }
        let mut cb = [[0u8; NUM_BANDS]; 256];
        for i in 0..256 {
            cb[i].copy_from_slice(&flat[i * NUM_BANDS..(i + 1) * NUM_BANDS]);
        }
        Some(cb)
    } else {
        None
    };

    let dir_comp_len = read_varint(bytes, &mut pos)? as usize;
    if pos + dir_comp_len > bytes.len() - 4 {
        return Err(QuaAudioError::CorruptedStream(
            "truncated QAAB directory".into(),
        ));
    }
    let mut dpos = 0usize;
    let dir = solid_decompress(&bytes[pos..pos + dir_comp_len], &mut dpos)?;
    pos += dir_comp_len;

    let mut dp = 0usize;
    let num_chunks = read_varint(&dir, &mut dp)? as usize;
    let mut chunk_sizes = Vec::with_capacity(num_chunks);
    for _ in 0..num_chunks {
        let s0 = read_varint(&dir, &mut dp)? as usize;
        let s1 = read_varint(&dir, &mut dp)? as usize;
        let s2 = read_varint(&dir, &mut dp)? as usize;
        let rr = read_varint(&dir, &mut dp)? as usize;
        chunk_sizes.push((s0, s1, s2, rr));
    }

    let num_tracks = read_varint(&dir, &mut dp)? as usize;
    let mut tracks = Vec::with_capacity(num_tracks);
    for _ in 0..num_tracks {
        let klen = read_varint(&dir, &mut dp)? as usize;
        if dp + klen + 2 > dir.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB track key".into(),
            ));
        }
        let key = std::str::from_utf8(&dir[dp..dp + klen])
            .map_err(|_| QuaAudioError::InvalidFormat("QAAB key not UTF-8".into()))?
            .to_string();
        dp += klen;
        let mf = dir[dp];
        let channels = dir[dp + 1];
        dp += 2;
        let precision = SamplePrecision::from_u8((mf >> 2) & 0x07)?;
        let sample_rate = read_varint(&dir, &mut dp)? as u32;
        let total_samples = read_varint(&dir, &mut dp)?;
        let leading_silent_samples = read_varint(&dir, &mut dp)?;
        let trailing_silent_samples = read_varint(&dir, &mut dp)?;
        let ratio_param = read_varint(&dir, &mut dp)? as u32;
        let solid_chunk_id = read_varint(&dir, &mut dp)? as u32;
        if dp + 4 > dir.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB track crc".into(),
            ));
        }
        let audio_crc32 = u32::from_le_bytes(dir[dp..dp + 4].try_into().unwrap());
        dp += 4;

        let mode = if (mf & 1) == 0 {
            CodecMode::Lossless
        } else {
            CodecMode::LossyVbr {
                target_ratio_x100: ratio_param.max(100),
            }
        };

        let c_cnt = read_varint(&dir, &mut dp)? as usize;
        let mut c_recs = Vec::with_capacity(c_cnt);
        for _ in 0..c_cnt {
            c_recs.push((
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
                read_varint(&dir, &mut dp)? as u32,
            ));
        }

        tracks.push((
            BankTrackMeta {
                key,
                mode,
                precision,
                channels,
                sample_rate,
                total_samples,
                leading_silent_samples,
                trailing_silent_samples,
                solid_chunk_id,
                audio_crc32,
            },
            c_recs,
        ));
    }

    let mut chunk_ranges = Vec::with_capacity(num_chunks);
    for (s0, s1, s2, rr) in chunk_sizes {
        if pos + s0 + s1 + s2 + rr > bytes.len() - 4 {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB solid chunk".into(),
            ));
        }
        let r0 = [pos, pos + s0];
        pos += s0;
        let r1 = [pos, pos + s1];
        pos += s1;
        let r2 = [pos, pos + s2];
        pos += s2;
        let r3 = [pos, pos + rr];
        pos += rr;
        chunk_ranges.push((r0, r1, r2, r3));
    }

    Ok((codebook, chunk_ranges, tracks, bytes[4]))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BankFloatLayout {
    InterleavedWithExactI32,
    InterleavedF32Only,
    PlanarF32Only,
}

/// Whether a track's clusters live entirely in the raw remainder stream, so decoding it never
/// needs the chunk's solid streams.
fn track_is_raw_only(c_recs: &[ClusterSpan]) -> bool {
    c_recs
        .iter()
        .all(|&(_, _, _, s0l, _, s1l, _, s2l, _, _)| s0l == 0 && s1l == 0 && s2l == 0)
}

#[allow(clippy::too_many_arguments)]
fn decode_track_from_parts<'a>(
    meta: &BankTrackMeta,
    c_recs: &[ClusterSpan],
    codebook: Option<&[[u8; NUM_BANDS]; 256]>,
    chunk_s0: &'a [u8],
    chunk_s1: &'a [u8],
    chunk_s2: &'a [u8],
    raw_r: &[u8],
    version: u8,
) -> Result<DecodedAudio, QuaAudioError> {
    decode_track_from_parts_with_layout(
        meta,
        c_recs,
        codebook,
        chunk_s0,
        chunk_s1,
        chunk_s2,
        raw_r,
        version,
        BankFloatLayout::InterleavedWithExactI32,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_track_from_parts_with_layout<'a>(
    meta: &BankTrackMeta,
    c_recs: &[ClusterSpan],
    codebook: Option<&[[u8; NUM_BANDS]; 256]>,
    chunk_s0: &'a [u8],
    chunk_s1: &'a [u8],
    chunk_s2: &'a [u8],
    raw_r: &[u8],
    version: u8,
    layout: BankFloatLayout,
) -> Result<DecodedAudio, QuaAudioError> {
    let ch = meta.channels as usize;
    let total_samples = meta.total_samples as usize;
    let active_samples = meta
        .total_samples
        .saturating_sub(meta.leading_silent_samples)
        .saturating_sub(meta.trailing_silent_samples) as usize;

    if active_samples == 0 || c_recs.is_empty() {
        return Ok(DecodedAudio {
            sample_rate: meta.sample_rate,
            channels: meta.channels,
            precision: meta.precision,
            mode: meta.mode,
            total_samples: meta.total_samples,
            pcm_i32: if meta.mode == CodecMode::Lossless
                && layout == BankFloatLayout::InterleavedWithExactI32
            {
                Some(vec![0i32; total_samples * ch])
            } else {
                None
            },
            pcm_f32: vec![0.0f32; total_samples * ch],
        });
    }

    match meta.mode {
        CodecMode::Lossless => {
            let mut out_i32 = vec![0i32; total_samples * ch];
            let mut spans: Vec<(u32, usize, usize, &'a [u8], &'a [u8], &'a [u8], &[u8])> =
                Vec::with_capacity(c_recs.len());
            let mut cursor = meta.leading_silent_samples as usize;
            let span = |chunk: &'a [u8], off: u32, len: u32, what: &str| {
                if len == 0 {
                    Ok(&[][..])
                } else {
                    chunk
                        .get(off as usize..(off as usize + len as usize))
                        .ok_or_else(|| {
                            QuaAudioError::CorruptedStream(format!("QAAB lossless {what} span OOB"))
                        })
                }
            };
            for &(fl, sc, s0o, s0l, s1o, s1l, s2o, s2l, ro, rl) in c_recs {
                let s_cnt = sc as usize;
                let end = cursor.checked_add(s_cnt).ok_or_else(|| {
                    QuaAudioError::CorruptedStream("QAAB lossless sample cursor overflow".into())
                })?;
                if end > total_samples {
                    return Err(QuaAudioError::CorruptedStream(
                        "QAAB lossless cluster exceeds total_samples".into(),
                    ));
                }
                let s0_slice = span(chunk_s0, s0o, s0l, "s0")?;
                let s1_slice = span(chunk_s1, s1o, s1l, "s1")?;
                let s2_slice = span(chunk_s2, s2o, s2l, "s2")?;
                let rm_slice = raw_r.get(ro as usize..(ro + rl) as usize).ok_or_else(|| {
                    QuaAudioError::CorruptedStream("QAAB lossless rem span OOB".into())
                })?;
                spans.push((fl, cursor, s_cnt, s0_slice, s1_slice, s2_slice, rm_slice));
                cursor = end;
            }

            struct SyncPtr(*mut i32);
            unsafe impl Send for SyncPtr {}
            unsafe impl Sync for SyncPtr {}
            let base = SyncPtr(out_i32.as_mut_ptr());
            let first_err: Mutex<Option<QuaAudioError>> = Mutex::new(None);
            par_for(spans.len(), |idx| {
                let (fl, start, s_cnt, s0_slice, s1_slice, s2_slice, rm_slice) = spans[idx];
                // SAFETY: `spans` covers strictly increasing non-overlapping `[start, start+s_cnt)`
                // ranges within `0..total_samples`, validated above.
                let dst = unsafe {
                    let _ = &base;
                    std::slice::from_raw_parts_mut(base.0.add(start * ch), s_cnt * ch)
                };
                if let Err(err) = decode_lossless_cluster_from_parts(
                    fl, s0_slice, s1_slice, s2_slice, rm_slice, ch, s_cnt, dst,
                ) {
                    let mut guard = first_err.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(err);
                    }
                }
            });
            if let Some(err) = first_err.into_inner().unwrap() {
                return Err(err);
            }
            if crc32_i32_samples(&out_i32) != meta.audio_crc32 {
                return Err(QuaAudioError::CorruptedStream(
                    "QAAB lossless track CRC32 mismatch".into(),
                ));
            }
            if meta.precision == SamplePrecision::Float32 && version < FORMAT_VERSION {
                crate::legacy_float_ints_to_bits(&mut out_i32);
            }
            let (pcm_i32, pcm_f32) = match layout {
                BankFloatLayout::InterleavedWithExactI32 => {
                    let floats = crate::pcm_i32_to_f32(&out_i32, meta.precision);
                    (Some(out_i32), floats)
                }
                BankFloatLayout::InterleavedF32Only => {
                    let floats = crate::pcm_i32_to_f32(&out_i32, meta.precision);
                    drop(out_i32);
                    (None, floats)
                }
                BankFloatLayout::PlanarF32Only => {
                    let floats = crate::pcm_i32_to_planar_f32(&out_i32, ch, meta.precision);
                    drop(out_i32);
                    (None, floats)
                }
            };
            Ok(DecodedAudio {
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                precision: meta.precision,
                mode: meta.mode,
                total_samples: meta.total_samples,
                pcm_i32,
                pcm_f32,
            })
        }
        CodecMode::LossyVbr { .. } | CodecMode::LossyQuality { .. } => {
            let num_blocks = (active_samples + FRAME_SAMPLES - 1) / FRAME_SAMPLES;
            let total_frames = num_blocks + 1;
            let ola_len = (total_frames + 1) * FRAME_SAMPLES;
            let mut ola = vec![vec![0.0f32; ola_len]; ch];
            let mut frame_cursor = 0usize;
            let cb_ref = codebook.map(|c| &c[..]);

            for &(fl, sc, s0o, s0l, s1o, s1l, s2o, s2l, ro, rl) in c_recs {
                let frames_in_c = (sc as usize) / FRAME_SAMPLES;
                if (fl & 0x01) != 0 {
                    frame_cursor += frames_in_c;
                    continue;
                }
                let s0_slice = chunk_s0
                    .get(s0o as usize..(s0o + s0l) as usize)
                    .ok_or_else(|| {
                        QuaAudioError::CorruptedStream("QAAB lossy s0 span OOB".into())
                    })?;
                let s1_slice = chunk_s1
                    .get(s1o as usize..(s1o + s1l) as usize)
                    .ok_or_else(|| {
                        QuaAudioError::CorruptedStream("QAAB lossy s1 span OOB".into())
                    })?;
                let s2_slice = chunk_s2
                    .get(s2o as usize..(s2o + s2l) as usize)
                    .ok_or_else(|| {
                        QuaAudioError::CorruptedStream("QAAB lossy s2 span OOB".into())
                    })?;
                let rm_slice = raw_r.get(ro as usize..(ro + rl) as usize).ok_or_else(|| {
                    QuaAudioError::CorruptedStream("QAAB lossy rem span OOB".into())
                })?;
                decode_lossy_cluster_from_parts(
                    fl,
                    s0_slice,
                    s1_slice,
                    s2_slice,
                    rm_slice,
                    ch,
                    meta.sample_rate,
                    frame_cursor,
                    cb_ref,
                    &mut ola,
                )?;
                frame_cursor += frames_in_c;
            }

            let lead = meta.leading_silent_samples as usize;
            let mut out_f32 = vec![0.0f32; total_samples * ch];
            if layout == BankFloatLayout::PlanarF32Only && ch > 1 {
                for c in 0..ch {
                    let dst_ch = &mut out_f32[c * total_samples..(c + 1) * total_samples];
                    let src_ch = &ola[c];
                    for i in 0..active_samples {
                        dst_ch[lead + i] = src_ch[FRAME_SAMPLES + i].clamp(-1.0, 1.0);
                    }
                }
            } else if ch == 2 {
                crate::simd::interleave_stereo_clamp_f32(
                    &ola[0][FRAME_SAMPLES..FRAME_SAMPLES + active_samples],
                    &ola[1][FRAME_SAMPLES..FRAME_SAMPLES + active_samples],
                    &mut out_f32[lead * 2..(lead + active_samples) * 2],
                );
            } else {
                for i in 0..active_samples {
                    let dst_base = (lead + i) * ch;
                    for c in 0..ch {
                        out_f32[dst_base + c] = ola[c][FRAME_SAMPLES + i].clamp(-1.0, 1.0);
                    }
                }
            }
            Ok(DecodedAudio {
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                precision: meta.precision,
                mode: meta.mode,
                total_samples: meta.total_samples,
                pcm_i32: None,
                pcm_f32: out_f32,
            })
        }
    }
}

/// Stateful `.qaab` solid bank reader that validates CRC-32 and parses the directory once,
/// maintains O(1) track key lookup, and caches up to 2 decompressed solid chunks in LRU order.
pub struct SolidBankArchive {
    bytes: Arc<[u8]>,
    codebook: Option<[[u8; NUM_BANDS]; 256]>,
    chunk_ranges: Vec<ChunkSpanRanges>,
    tracks: Vec<(BankTrackMeta, Vec<ClusterSpan>)>,
    key_index: HashMap<String, usize>,
    chunk_cache: Mutex<Vec<(usize, Arc<DecompressedChunk>)>>,
    version: u8,
}

impl SolidBankArchive {
    pub fn open(bytes: Arc<[u8]>) -> Result<Self, QuaAudioError> {
        let (codebook, chunk_ranges, tracks, version) = parse_solid_bank_ranges(&bytes)?;
        let mut key_index = HashMap::with_capacity(tracks.len());
        for (idx, (meta, _)) in tracks.iter().enumerate() {
            key_index.insert(meta.key.clone(), idx);
        }
        Ok(Self {
            bytes,
            codebook,
            chunk_ranges,
            tracks,
            key_index,
            chunk_cache: Mutex::new(Vec::with_capacity(2)),
            version,
        })
    }

    pub fn tracks(&self) -> impl Iterator<Item = &BankTrackMeta> {
        self.tracks.iter().map(|(meta, _)| meta)
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn decode_track(&self, track_key: &str) -> Result<DecodedAudio, QuaAudioError> {
        self.decode_track_with_layout(track_key, BankFloatLayout::InterleavedWithExactI32)
    }

    /// Decode interleaved `f32` PCM for playback while immediately dropping intermediate lossless `i32` buffers.
    pub fn decode_track_f32_only(&self, track_key: &str) -> Result<DecodedAudio, QuaAudioError> {
        self.decode_track_with_layout(track_key, BankFloatLayout::InterleavedF32Only)
    }

    /// Decode planar channel-contiguous `f32` PCM (`[ch0..., ch1...]`) directly for WebAudio `AudioBuffer`.
    pub fn decode_track_planar_f32(&self, track_key: &str) -> Result<DecodedAudio, QuaAudioError> {
        self.decode_track_with_layout(track_key, BankFloatLayout::PlanarF32Only)
    }

    /// Decode multiple tracks in a single flat cluster-parallel pass, avoiding nested thread-pool
    /// contention when loading multi-stem tracks from one `.qaab` bank.
    pub fn decode_tracks_f32_only(
        &self,
        track_keys: &[&str],
    ) -> Result<Vec<DecodedAudio>, QuaAudioError> {
        if track_keys.is_empty() {
            return Ok(Vec::new());
        }
        if track_keys.len() == 1 {
            return Ok(vec![self.decode_track_f32_only(track_keys[0])?]);
        }

        let mut indices = Vec::with_capacity(track_keys.len());
        let mut all_lossless_raw = true;
        for &key in track_keys {
            let &idx = self.key_index.get(key).ok_or_else(|| {
                QuaAudioError::InvalidFormat(format!("track \"{key}\" not found in QAAB bank"))
            })?;
            let (meta, c_recs) = &self.tracks[idx];
            if meta.mode != CodecMode::Lossless || !track_is_raw_only(c_recs) {
                all_lossless_raw = false;
            }
            indices.push(idx);
        }

        if !all_lossless_raw {
            let mut results = Vec::with_capacity(track_keys.len());
            for &key in track_keys {
                results.push(self.decode_track_f32_only(key)?);
            }
            return Ok(results);
        }

        struct TrackOut {
            idx: usize,
            pcm_i32: Vec<i32>,
        }
        let mut outs: Vec<TrackOut> = Vec::with_capacity(indices.len());
        let mut jobs: Vec<(usize, u32, usize, usize, usize, &[u8])> = Vec::new();

        for (pos, &idx) in indices.iter().enumerate() {
            let (meta, c_recs) = &self.tracks[idx];
            let ch = meta.channels as usize;
            let total_samples = meta.total_samples as usize;
            let active_samples =
                meta.total_samples
                    .saturating_sub(meta.leading_silent_samples)
                    .saturating_sub(meta.trailing_silent_samples) as usize;
            let pcm_i32 = vec![0i32; total_samples * ch];
            if active_samples > 0 && !c_recs.is_empty() {
                let chunk_id = meta.solid_chunk_id as usize;
                if chunk_id >= self.chunk_ranges.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "QAAB solid_chunk_id out of bounds".into(),
                    ));
                }
                let (_, _, _, r3) = self.chunk_ranges[chunk_id];
                let raw_r = &self.bytes[r3[0]..r3[1]];
                let mut cursor = meta.leading_silent_samples as usize;
                for &(fl, sc, _, _, _, _, _, _, ro, rl) in c_recs {
                    let s_cnt = sc as usize;
                    let end = cursor.checked_add(s_cnt).ok_or_else(|| {
                        QuaAudioError::CorruptedStream(
                            "QAAB lossless sample cursor overflow".into(),
                        )
                    })?;
                    if end > total_samples {
                        return Err(QuaAudioError::CorruptedStream(
                            "QAAB lossless cluster exceeds total_samples".into(),
                        ));
                    }
                    let rm_slice = raw_r.get(ro as usize..(ro + rl) as usize).ok_or_else(|| {
                        QuaAudioError::CorruptedStream("QAAB lossless rem span OOB".into())
                    })?;
                    jobs.push((pos, fl, cursor, s_cnt, ch, rm_slice));
                    cursor = end;
                }
            }
            outs.push(TrackOut { idx, pcm_i32 });
        }

        struct SyncPtr(*mut i32);
        unsafe impl Send for SyncPtr {}
        unsafe impl Sync for SyncPtr {}
        let ptrs: Vec<SyncPtr> = outs
            .iter_mut()
            .map(|o| SyncPtr(o.pcm_i32.as_mut_ptr()))
            .collect();
        let first_err: Mutex<Option<QuaAudioError>> = Mutex::new(None);
        par_for(jobs.len(), |job_idx| {
            let (pos, fl, start, s_cnt, ch, rm_slice) = jobs[job_idx];
            // SAFETY: Every `(pos, start..start+s_cnt)` is disjoint and within `outs[pos].pcm_i32`.
            let dst = unsafe {
                let p = &ptrs[pos];
                std::slice::from_raw_parts_mut(p.0.add(start * ch), s_cnt * ch)
            };
            if let Err(err) =
                decode_lossless_cluster_from_parts(fl, &[], &[], &[], rm_slice, ch, s_cnt, dst)
            {
                let mut guard = first_err.lock().unwrap();
                if guard.is_none() {
                    *guard = Some(err);
                }
            }
        });
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }

        // Verify per-track CRC32 and convert to f32 in parallel across tracks.
        let version = self.version;
        let tracks_ref = &self.tracks;
        let decoded: Vec<Result<DecodedAudio, QuaAudioError>> = par_collect(outs.len(), |pos| {
            let meta = &tracks_ref[outs[pos].idx].0;
            let pcm = &outs[pos].pcm_i32;
            if crc32_i32_samples(pcm) != meta.audio_crc32 {
                return Err(QuaAudioError::CorruptedStream(
                    "QAAB lossless track CRC32 mismatch".into(),
                ));
            }
            let pcm_f32 = if meta.precision == SamplePrecision::Float32 && version < FORMAT_VERSION
            {
                let mut tmp = pcm.clone();
                crate::legacy_float_ints_to_bits(&mut tmp);
                crate::pcm_i32_to_f32(&tmp, meta.precision)
            } else {
                crate::pcm_i32_to_f32(pcm, meta.precision)
            };
            Ok(DecodedAudio {
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                precision: meta.precision,
                mode: meta.mode,
                total_samples: meta.total_samples,
                pcm_i32: None,
                pcm_f32,
            })
        });
        decoded.into_iter().collect()
    }

    fn decode_track_with_layout(
        &self,
        track_key: &str,
        layout: BankFloatLayout,
    ) -> Result<DecodedAudio, QuaAudioError> {
        let &idx = self.key_index.get(track_key).ok_or_else(|| {
            QuaAudioError::InvalidFormat(format!("track \"{track_key}\" not found in QAAB bank"))
        })?;
        let (meta, c_recs) = &self.tracks[idx];
        let active_samples = meta
            .total_samples
            .saturating_sub(meta.leading_silent_samples)
            .saturating_sub(meta.trailing_silent_samples) as usize;
        if active_samples == 0 || c_recs.is_empty() {
            return decode_track_from_parts_with_layout(
                meta,
                c_recs,
                self.codebook.as_ref(),
                &[],
                &[],
                &[],
                &[],
                self.version,
                layout,
            );
        }

        let chunk_id = meta.solid_chunk_id as usize;
        if chunk_id >= self.chunk_ranges.len() {
            return Err(QuaAudioError::CorruptedStream(
                "QAAB solid_chunk_id out of bounds".into(),
            ));
        }
        let (r0, r1, r2, r3) = self.chunk_ranges[chunk_id];
        let raw_r = &self.bytes[r3[0]..r3[1]];
        if meta.mode == CodecMode::Lossless && track_is_raw_only(c_recs) {
            return decode_track_from_parts_with_layout(
                meta,
                c_recs,
                self.codebook.as_ref(),
                &[],
                &[],
                &[],
                raw_r,
                self.version,
                layout,
            );
        }

        let cached_chunk = {
            let mut cache = self.chunk_cache.lock().unwrap();
            if let Some(pos) = cache.iter().position(|(id, _)| *id == chunk_id) {
                let entry = cache.remove(pos);
                let arc = Arc::clone(&entry.1);
                cache.push(entry);
                Some(arc)
            } else {
                None
            }
        };

        let chunk = match cached_chunk {
            Some(c) => c,
            None => {
                let (r_s0, r_s1, r_s2) = par_join3(
                    || {
                        let mut sp = 0usize;
                        solid_decompress(&self.bytes[r0[0]..r0[1]], &mut sp)
                    },
                    || {
                        let mut sp = 0usize;
                        solid_decompress(&self.bytes[r1[0]..r1[1]], &mut sp)
                    },
                    || {
                        let mut sp = 0usize;
                        solid_decompress(&self.bytes[r2[0]..r2[1]], &mut sp)
                    },
                );
                let arc = Arc::new((r_s0?, r_s1?, r_s2?));
                let mut cache = self.chunk_cache.lock().unwrap();
                if cache.iter().all(|(id, _)| *id != chunk_id) {
                    if cache.len() >= 2 {
                        cache.remove(0);
                    }
                    cache.push((chunk_id, Arc::clone(&arc)));
                }
                arc
            }
        };

        decode_track_from_parts_with_layout(
            meta,
            c_recs,
            self.codebook.as_ref(),
            &chunk.0,
            &chunk.1,
            &chunk.2,
            raw_r,
            self.version,
            layout,
        )
    }
}

/// Read only the `.qaab` header and compressed directory from `reader` without
/// scanning the bulk audio payload. Validates magic, version, directory integrity
/// and chunk-length bounds against `total_file_len`.
pub fn probe_solid_bank<R: std::io::Read>(
    reader: &mut R,
    total_file_len: u64,
) -> Result<Vec<BankTrackMeta>, QuaAudioError> {
    if total_file_len < 12 {
        return Err(QuaAudioError::InvalidFormat("truncated QAAB file".into()));
    }
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr)?;
    if hdr[0..4] != QAAB_MAGIC {
        return Err(QuaAudioError::InvalidFormat("bad QAAB magic".into()));
    }
    if !is_supported_version(hdr[4]) {
        return Err(QuaAudioError::Unsupported(format!(
            "unsupported QAAB version {}",
            hdr[4]
        )));
    }
    let flags = hdr[5];
    let mut pos: u64 = 8;

    fn read_varint_stream<R: std::io::Read>(
        r: &mut R,
        pos: &mut u64,
    ) -> Result<u64, QuaAudioError> {
        let mut val = 0u64;
        let mut shift = 0u32;
        let mut byte = [0u8; 1];
        loop {
            r.read_exact(&mut byte)?;
            *pos += 1;
            let b = byte[0];
            val |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
            if shift >= 64 {
                return Err(QuaAudioError::CorruptedStream("varint overflow".into()));
            }
        }
    }

    if (flags & 1) != 0 {
        let cb_len = read_varint_stream(reader, &mut pos)?;
        if pos.saturating_add(cb_len) > total_file_len - 4 || cb_len > 2 * 1024 * 1024 {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB codebook".into(),
            ));
        }
        let mut skip = vec![0u8; cb_len as usize];
        reader.read_exact(&mut skip)?;
        pos += cb_len;
    }

    let dir_comp_len = read_varint_stream(reader, &mut pos)?;
    if pos.saturating_add(dir_comp_len) > total_file_len - 4 || dir_comp_len > 16 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "truncated QAAB directory".into(),
        ));
    }
    let mut dir_comp = vec![0u8; dir_comp_len as usize];
    reader.read_exact(&mut dir_comp)?;
    pos += dir_comp_len;

    let mut dpos = 0usize;
    let dir = solid_decompress(&dir_comp, &mut dpos)?;
    let mut dp = 0usize;
    let num_chunks = read_varint(&dir, &mut dp)? as usize;
    let mut payload_bytes: u64 = 0;
    for _ in 0..num_chunks {
        let s0 = read_varint(&dir, &mut dp)?;
        let s1 = read_varint(&dir, &mut dp)?;
        let s2 = read_varint(&dir, &mut dp)?;
        let rr = read_varint(&dir, &mut dp)?;
        payload_bytes = payload_bytes
            .saturating_add(s0)
            .saturating_add(s1)
            .saturating_add(s2)
            .saturating_add(rr);
    }
    if pos.saturating_add(payload_bytes).saturating_add(4) > total_file_len {
        return Err(QuaAudioError::CorruptedStream(
            "truncated QAAB solid chunk".into(),
        ));
    }

    let num_tracks = read_varint(&dir, &mut dp)? as usize;
    let mut metas = Vec::with_capacity(num_tracks);
    for _ in 0..num_tracks {
        let klen = read_varint(&dir, &mut dp)? as usize;
        if dp + klen + 2 > dir.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB track key".into(),
            ));
        }
        let key = std::str::from_utf8(&dir[dp..dp + klen])
            .map_err(|_| QuaAudioError::InvalidFormat("QAAB key not UTF-8".into()))?
            .to_string();
        dp += klen;
        let mf = dir[dp];
        let channels = dir[dp + 1];
        dp += 2;
        let precision = SamplePrecision::from_u8((mf >> 2) & 0x07)?;
        let sample_rate = read_varint(&dir, &mut dp)? as u32;
        let total_samples = read_varint(&dir, &mut dp)?;
        let leading_silent_samples = read_varint(&dir, &mut dp)?;
        let trailing_silent_samples = read_varint(&dir, &mut dp)?;
        let ratio_param = read_varint(&dir, &mut dp)? as u32;
        let solid_chunk_id = read_varint(&dir, &mut dp)? as u32;
        if dp + 4 > dir.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated QAAB track crc".into(),
            ));
        }
        let audio_crc32 = u32::from_le_bytes(dir[dp..dp + 4].try_into().unwrap());
        dp += 4;
        let mode = if (mf & 1) == 0 {
            CodecMode::Lossless
        } else {
            CodecMode::LossyVbr {
                target_ratio_x100: ratio_param.max(100),
            }
        };
        let c_cnt = read_varint(&dir, &mut dp)? as usize;
        for _ in 0..c_cnt {
            for _ in 0..10 {
                let _ = read_varint(&dir, &mut dp)?;
            }
        }
        metas.push(BankTrackMeta {
            key,
            mode,
            precision,
            channels,
            sample_rate,
            total_samples,
            leading_silent_samples,
            trailing_silent_samples,
            solid_chunk_id,
            audio_crc32,
        });
    }
    Ok(metas)
}

pub fn list_solid_bank(bytes: &[u8]) -> Result<Vec<BankTrackMeta>, QuaAudioError> {
    let (_, _, tracks, _) = parse_solid_bank_ranges(bytes)?;
    Ok(tracks.into_iter().map(|(m, _)| m).collect())
}

pub fn decode_bank_track(bytes: &[u8], track_key: &str) -> Result<DecodedAudio, QuaAudioError> {
    let (codebook, chunk_ranges, tracks, version) = parse_solid_bank_ranges(bytes)?;
    let (meta, c_recs) = tracks
        .into_iter()
        .find(|(m, _)| m.key == track_key)
        .ok_or_else(|| {
            QuaAudioError::InvalidFormat(format!("track \"{track_key}\" not found in QAAB bank"))
        })?;

    let active_samples = meta
        .total_samples
        .saturating_sub(meta.leading_silent_samples)
        .saturating_sub(meta.trailing_silent_samples) as usize;
    if active_samples == 0 || c_recs.is_empty() {
        return decode_track_from_parts(
            &meta,
            &c_recs,
            codebook.as_ref(),
            &[],
            &[],
            &[],
            &[],
            version,
        );
    }

    let chunk_id = meta.solid_chunk_id as usize;
    if chunk_id >= chunk_ranges.len() {
        return Err(QuaAudioError::CorruptedStream(
            "QAAB solid_chunk_id out of bounds".into(),
        ));
    }
    let (r0, r1, r2, r3) = chunk_ranges[chunk_id];
    if meta.mode == CodecMode::Lossless && track_is_raw_only(&c_recs) {
        return decode_track_from_parts(
            &meta,
            &c_recs,
            codebook.as_ref(),
            &[],
            &[],
            &[],
            &bytes[r3[0]..r3[1]],
            version,
        );
    }
    let (r_s0, r_s1, r_s2) = par_join3(
        || {
            let mut sp = 0usize;
            solid_decompress(&bytes[r0[0]..r0[1]], &mut sp)
        },
        || {
            let mut sp = 0usize;
            solid_decompress(&bytes[r1[0]..r1[1]], &mut sp)
        },
        || {
            let mut sp = 0usize;
            solid_decompress(&bytes[r2[0]..r2[1]], &mut sp)
        },
    );
    let (chunk_s0, chunk_s1, chunk_s2) = (r_s0?, r_s1?, r_s2?);

    decode_track_from_parts(
        &meta,
        &c_recs,
        codebook.as_ref(),
        &chunk_s0,
        &chunk_s1,
        &chunk_s2,
        &bytes[r3[0]..r3[1]],
        version,
    )
}

/// Helper to create deterministic `QAAR` stub bytes for a track in a QPK solid bank.
pub fn create_qaar_stub(bank_path: &str, meta: &BankTrackMeta) -> Vec<u8> {
    QaarPointer {
        bank_path: bank_path.to_string(),
        track_key: meta.key.clone(),
        sample_rate: meta.sample_rate,
        channels: meta.channels,
        precision: meta.precision,
        total_samples: meta.total_samples,
    }
    .encode()
}
