//! Cleanroom Perceptual & Binaural Spatial VBR Codec V2 (`CodecMode::LossyVbr`).
//!
//! Features:
//! - Full-bandwidth adaptive Princen-Bradley MDCT (2048 Long / 8x256 Short with bridge windows).
//! - Exact leading/trailing digital silence elision + mid-stream silent-frame skipping.
//! - Analytical Zwicker/Terhardt Bark simultaneous + temporal post-masking with High-Frequency
//!   Air Preservation (10-24 kHz protected from temporal masking coarsening).
//! - Binaural Spatial Stereo (`QAA-Spatial`): phase-locked M/S (<2.6 kHz ITD) + Gram-Schmidt
//!   orthogonalized panning (`alpha`) and diffuse width (`ortho_rms`) (>2.6 kHz ILD & IC) with
//!   inter-frame delta coding.
//! - Homogeneous 3-stream demux (`ctrl`, `quot`, `micro`) + packed uniform `rem` with Base-3
//!   quintets, Base-5 triplets, and Coherent High-Frequency Fine-Structure Restoration.
//! - Two-pass global VBR rate solver matching user-requested `target_ratio` accurately.

use crate::dsp::psycho::{
    dequantize_band_rms, detect_transient_in_lookahead, get_long_psycho_geom,
    get_short_psycho_geom, plan_window_shapes, quantize_band_rms, LONG_BAND_EDGES, NUM_BANDS,
    NUM_SHORT_BANDS, SHORT_BAND_EDGES,
};
use crate::dsp::spatial::{
    decode_spatial_stereo, decode_spatial_stereo_v2, encode_spatial_stereo_v2, itd_phase_lock_bin,
    itd_phase_lock_bin_v2, restore_hf_fine_structure, restore_hf_fine_structure_v2,
    BandSpatialParams,
};
use crate::dsp::transform::{float_imdct_overlap_add, float_mdct_frame, WindowShape};
use crate::entropy::lz_solid::{
    cluster_payload, cluster_payload_len, estimate_multistream_entropy_bytes,
    smaller_literal_block, solid_compress, solid_compress_multistream,
    solid_decompress_multistream,
};
use crate::entropy::rans::{emit_lossy_band_subhdr, read_residual_band_subhdr};
use crate::format::{
    crc32, read_varint, required_version, write_varint, zigzag_decode, zigzag_encode, BitReader,
    BitWriter, ClusterEntry, CodecMode, QaaHeader, QuaAudioError, SamplePrecision,
    DEFAULT_CLUSTER_FRAMES, FRAME_SAMPLES, SHORT_BLOCKS_PER_FRAME, SHORT_SAMPLES,
};
use crate::parallel::par_collect;
use crate::simd::{
    dequantize_band_utq_zigzag, dequantize_band_zigzag, interleave_stereo_clamp_f32, l1_dist_u8_32,
    quantize_band_utq_zigzag, scale_f32, sum_sq_f32, ScopedFlushDenormals,
};
use crate::CompressionLevel;

/// `log2(10) / 20` so `10^(db * 0.05) == exp2(db * LOG2_10_DIV20)`.
const LOG2_10_DIV20: f32 = 0.166_096_4;

pub(crate) const LOSSY_CLUSTER_ZERO: u32 = 0x01;
pub(crate) const LOSSY_CLUSTER_V2: u32 = 0x02;
const LEGACY_V1_DEAD_ZONE: f32 = 0.42;
const V2_UTQ_THRESHOLD: f32 = 0.58;

/// Map perceptual VBR quality `quality in [0.0, 1.0]` to `global_q_db` (Noise-to-Mask offset in dB):
/// - `0.00` -> `+12.0 dB` (~55–65 kbps compact VBR)
/// - `0.35` -> `+4.4 dB`  (~80–95 kbps, sparse stems 20x–45x)
/// - `0.55` -> `0.0 dB`   (~110–130 kbps, reference perceptual masking threshold)
/// - `0.75` -> `-6.9 dB`  (~150–170 kbps, high fidelity)
/// - `0.90` -> `-12.0 dB` (~180–200 kbps, transparent)
/// - `1.00` -> `-20.0 dB` (~235–260 kbps, studio archival)
#[inline]
pub fn quality_to_global_q_db(quality: f32) -> f32 {
    let q = quality.clamp(0.0, 1.0);
    if q <= 0.55 {
        12.0 - (q / 0.55) * 12.0
    } else if q <= 0.90 {
        -((q - 0.55) / 0.35) * 12.0
    } else {
        -12.0 - ((q - 0.90) / 0.10) * 8.0
    }
}

#[derive(Clone, Default)]
pub(crate) struct LossyClusterParts {
    pub flags: u32,
    pub ctrl: Vec<u8>,
    pub quot: Vec<u8>,
    pub micro: Vec<u8>,
    pub rem: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct AnalyzedLossyTrack {
    pub channels: usize,
    pub sample_rate: u32,
    pub precision: SamplePrecision,
    pub total_samples: u64,
    pub lead_silent: usize,
    pub trail_silent: usize,
    pub num_frames: usize,
    pub shapes: Vec<WindowShape>,
    pub frame_silent: Vec<bool>,
    /// `spectra[frame][ch]` of length 1024 (already converted to Spatial M/S on ch 0, 1)
    pub spectra: Vec<Vec<[f32; FRAME_SAMPLES]>>,
    /// Per-frame, per-channel band RMS (`u8` in 0.5 dB steps):
    /// Long/Bridge frames have 32 bands; ShortEight frames have `8 * 16 = 128` sub-bands.
    pub band_rms_q: Vec<Vec<Vec<u8>>>,
    /// Stereo spatial params for ch pair `(0, 1)` (`32` for Long, `128` for ShortEight)
    pub spatial_params: Vec<Vec<BandSpatialParams>>,
}

pub(crate) fn analyze_lossy_track(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
) -> Result<AnalyzedLossyTrack, QuaAudioError> {
    let ch = channels as usize;
    if ch == 0 || ch > 8 {
        return Err(QuaAudioError::Unsupported(format!(
            "unsupported channel count {ch}"
        )));
    }
    if interleaved_f32.len() % ch != 0 {
        return Err(QuaAudioError::InvalidFormat(
            "interleaved_f32 length not divisible by channels".into(),
        ));
    }
    let total = interleaved_f32.len() / ch;
    let silence_thresh = 1.5e-5f32; // ~ -96.5 dBFS

    let mut lead = 0usize;
    while lead < total {
        let base = lead * ch;
        if interleaved_f32[base..base + ch]
            .iter()
            .any(|&v| v.abs() > silence_thresh)
        {
            break;
        }
        lead += 1;
    }

    let mut trail = 0usize;
    if lead < total {
        while trail < total - lead {
            let idx = total - 1 - trail;
            let base = idx * ch;
            if interleaved_f32[base..base + ch]
                .iter()
                .any(|&v| v.abs() > silence_thresh)
            {
                break;
            }
            trail += 1;
        }
    }

    let active_samples = total - lead - trail;
    if active_samples == 0 {
        return Ok(AnalyzedLossyTrack {
            channels: ch,
            sample_rate,
            precision,
            total_samples: total as u64,
            lead_silent: lead,
            trail_silent: trail,
            num_frames: 0,
            shapes: Vec::new(),
            frame_silent: Vec::new(),
            spectra: Vec::new(),
            band_rms_q: Vec::new(),
            spatial_params: Vec::new(),
        });
    }

    let num_blocks = (active_samples + FRAME_SAMPLES - 1) / FRAME_SAMPLES;
    let num_frames = num_blocks + 1;
    let padded_len = (num_frames + 1) * FRAME_SAMPLES;

    let mut chan_pcm = vec![vec![0.0f32; padded_len]; ch];
    for i in 0..active_samples {
        let src_base = (lead + i) * ch;
        for c in 0..ch {
            chan_pcm[c][FRAME_SAMPLES + i] = interleaved_f32[src_base + c].clamp(-1.5, 1.5);
        }
    }

    let frame_flags: Vec<(bool, bool)> = par_collect(num_frames, |f| {
        let start = f * FRAME_SAMPLES;
        let end = start + 2 * FRAME_SAMPLES;
        let mut peak = 0.0f32;
        let mut transient = false;
        for c in 0..ch {
            let win = &chan_pcm[c][start..end];
            for &v in win {
                if v.abs() > peak {
                    peak = v.abs();
                }
            }
            if detect_transient_in_lookahead(win) {
                transient = true;
            }
        }
        if peak <= silence_thresh {
            (true, false)
        } else {
            (false, transient)
        }
    });
    let frame_silent: Vec<bool> = frame_flags.iter().map(|x| x.0).collect();
    let wants_short: Vec<bool> = frame_flags.iter().map(|x| x.1).collect();

    let shapes = plan_window_shapes(num_frames, &wants_short);

    struct AnalyzedFrame {
        specs: Vec<[f32; FRAME_SAMPLES]>,
        rms: Vec<Vec<u8>>,
        spatial: Vec<BandSpatialParams>,
    }

    let analyzed_frames: Vec<AnalyzedFrame> = par_collect(num_frames, |f| {
        let _ftz = ScopedFlushDenormals::enter();
        if frame_silent[f] {
            return AnalyzedFrame {
                specs: vec![[0.0f32; FRAME_SAMPLES]; ch],
                rms: vec![Vec::new(); ch],
                spatial: Vec::new(),
            };
        }
        let shape = shapes[f];
        let start = f * FRAME_SAMPLES;
        let end = start + 2 * FRAME_SAMPLES;
        let mut specs = vec![[0.0f32; FRAME_SAMPLES]; ch];
        for c in 0..ch {
            float_mdct_frame(&chan_pcm[c][start..end], shape, &mut specs[c]);
        }

        let geom_l = get_long_psycho_geom(sample_rate);
        let geom_s = get_short_psycho_geom(sample_rate);
        let mut spatial = if ch >= 2 {
            let (left_slice, right_slice) = specs.split_at_mut(1);
            let left = &mut left_slice[0];
            let right = &mut right_slice[0];
            if shape == WindowShape::ShortEight {
                let mut sp = Vec::with_capacity(SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS);
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let lo = sb * SHORT_SAMPLES;
                    let hi = lo + SHORT_SAMPLES;
                    sp.extend(encode_spatial_stereo_v2(
                        &mut left[lo..hi],
                        &mut right[lo..hi],
                        &SHORT_BAND_EDGES,
                        sample_rate,
                    ));
                }
                sp
            } else {
                encode_spatial_stereo_v2(left, right, &LONG_BAND_EDGES, sample_rate)
            }
        } else {
            Vec::new()
        };

        let mut rms = vec![Vec::new(); ch];
        for c in 0..ch {
            let spec = &specs[c];
            if shape == WindowShape::ShortEight {
                let mut rms_vec = Vec::with_capacity(SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS);
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let sub = &spec[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES];
                    let mut sub_rms = [0u8; NUM_SHORT_BANDS];
                    for b in 0..NUM_SHORT_BANDS {
                        let bs = SHORT_BAND_EDGES[b];
                        let be = SHORT_BAND_EDGES[b + 1];
                        let bins = &sub[bs..be];
                        let r = (sum_sq_f32(bins) / (bins.len().max(1) as f32)).sqrt();
                        let e_dbfs = 20.0 * r.max(1e-8).log10() + geom_s.width_norm_db[b];
                        if e_dbfs < -96.0 {
                            sub_rms[b] = 0;
                        } else {
                            let q = quantize_band_rms(r);
                            sub_rms[b] = if q == 0 { 0 } else { ((q + 1) & !1).max(2) };
                        }
                    }
                    rms_vec.extend_from_slice(&sub_rms);
                }
                rms[c] = rms_vec;
            } else {
                let mut rms_vec = vec![0u8; NUM_BANDS];
                for b in 0..NUM_BANDS {
                    let bs = LONG_BAND_EDGES[b];
                    let be = LONG_BAND_EDGES[b + 1];
                    let bins = &spec[bs..be];
                    let r = (sum_sq_f32(bins) / (bins.len().max(1) as f32)).sqrt();
                    let e_dbfs = 20.0 * r.max(1e-8).log10() + geom_l.width_norm_db[b];
                    if e_dbfs < -96.0 {
                        rms_vec[b] = 0;
                    } else {
                        let q = quantize_band_rms(r);
                        rms_vec[b] = if q == 0 { 0 } else { ((q + 1) & !1).max(2) };
                    }
                }
                rms[c] = rms_vec;
            }
        }
        if ch >= 2 {
            for idx in 0..spatial.len() {
                spatial[idx].ortho_rms_q = rms[1][idx];
                if rms[0][idx] == 0 {
                    spatial[idx].alpha_q = 0;
                }
            }
        }
        AnalyzedFrame {
            specs,
            rms,
            spatial,
        }
    });

    let mut spectra = Vec::with_capacity(num_frames);
    let mut band_rms_q = Vec::with_capacity(num_frames);
    let mut spatial_params = Vec::with_capacity(num_frames);
    for af in analyzed_frames {
        spectra.push(af.specs);
        band_rms_q.push(af.rms);
        spatial_params.push(af.spatial);
    }

    Ok(AnalyzedLossyTrack {
        channels: ch,
        sample_rate,
        precision,
        total_samples: total as u64,
        lead_silent: lead,
        trail_silent: trail,
        num_frames,
        shapes,
        frame_silent,
        spectra,
        band_rms_q,
        spatial_params,
    })
}

struct PrepChanBlock {
    f: usize,
    c: usize,
    is_short: bool,
    prefix_start: usize,
    prefix_end: usize,
    /// `rms * exp2(msk[b] * LOG2_10_DIV20)` (`0.0` if band is silent); len 32 (Long) or 128 (ShortEight)
    base_steps: Vec<f32>,
}

/// Precomputed `global_q_db`-invariant cluster state (control stream prefixes + Zwicker/temporal
/// perceptual base quantization steps) so the VBR solver NEVER recomputes psychoacoustics, VQ
/// searches, spatial/RMS/tonality deltas, or per-band `exp2` across rate-control iterations!
pub(crate) struct PreparedLossyCluster {
    all_zero: bool,
    count: usize,
    ch: usize,
    ctrl_static: Vec<u8>,
    blocks: Vec<PrepChanBlock>,
    tail_start: usize,
    tail_end: usize,
}

pub(crate) fn prepare_lossy_cluster(
    track: &AnalyzedLossyTrack,
    f_start: usize,
    f_end: usize,
    codebook: Option<&[[u8; NUM_BANDS]]>,
) -> PreparedLossyCluster {
    let count = f_end - f_start;
    let ch = track.channels;
    if (f_start..f_end).all(|f| track.frame_silent[f]) {
        return PreparedLossyCluster {
            all_zero: true,
            count,
            ch,
            ctrl_static: Vec::new(),
            blocks: Vec::new(),
            tail_start: 0,
            tail_end: 0,
        };
    }

    let mut ctrl_static = Vec::with_capacity(count * ch * 64);
    let mut blocks = Vec::with_capacity(count * ch);
    write_varint(&mut ctrl_static, count as u64);

    let itd_long_bin = itd_phase_lock_bin_v2(FRAME_SAMPLES, track.sample_rate);
    let itd_short_bin = itd_phase_lock_bin_v2(SHORT_SAMPLES, track.sample_rate);
    let geom_long = get_long_psycho_geom(track.sample_rate);
    let geom_short = get_short_psycho_geom(track.sample_rate);

    let mut prev_rms = vec![[0u8; NUM_BANDS]; ch];
    let mut prev_alpha = [0i8; NUM_BANDS];
    let mut prev_ortho = [0u8; NUM_BANDS];
    let mut post_mask_long = vec![[-120.0f32; NUM_BANDS]; ch];
    let mut post_mask_short = vec![[-120.0f32; NUM_SHORT_BANDS]; ch];
    let mut msk_long = [0.0f32; NUM_BANDS];
    let mut msk_short = [0.0f32; NUM_SHORT_BANDS];
    let mut pending_start = 0usize;

    for f in f_start..f_end {
        if track.frame_silent[f] {
            ctrl_static.push(1);
            for c in 0..ch {
                prev_rms[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];
                post_mask_short[c] = [-120.0f32; NUM_SHORT_BANDS];
            }
            prev_alpha = [0i8; NUM_BANDS];
            prev_ortho = [0u8; NUM_BANDS];
            continue;
        }
        let shape = track.shapes[f];
        let hdr = (shape as u8) << 1;
        ctrl_static.push(hdr);

        if ch >= 2 {
            let sp = &track.spatial_params[f];
            if shape == WindowShape::ShortEight {
                prev_alpha = [0i8; NUM_BANDS];
                prev_ortho = [0u8; NUM_BANDS];
                let mut last_a = 0i32;
                let mut last_o = 0i32;
                for p in sp.iter().take(SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS) {
                    write_varint(
                        &mut ctrl_static,
                        zigzag_encode((p.alpha_q as i32) - last_a) as u64,
                    );
                    write_varint(
                        &mut ctrl_static,
                        zigzag_encode(((p.ortho_rms_q as i32) - last_o) >> 1) as u64,
                    );
                    last_a = p.alpha_q as i32;
                    last_o = p.ortho_rms_q as i32;
                }
            } else {
                for b in 0..NUM_BANDS {
                    let p = sp[b];
                    let da = (p.alpha_q as i32) - (prev_alpha[b] as i32);
                    let do_q = ((p.ortho_rms_q as i32) - (prev_ortho[b] as i32)) >> 1;
                    write_varint(&mut ctrl_static, zigzag_encode(da) as u64);
                    write_varint(&mut ctrl_static, zigzag_encode(do_q) as u64);
                    prev_alpha[b] = p.alpha_q;
                    prev_ortho[b] = p.ortho_rms_q;
                }
            }
        }

        let mut saved_mid_rms_long = [0u8; NUM_BANDS];
        let mut saved_mid_rms_short = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];

        for c in 0..ch {
            let rms_q = &track.band_rms_q[f][c];
            let is_side = ch >= 2 && c == 1;

            if shape == WindowShape::ShortEight {
                if !is_side {
                    let mut last_r = 0i32;
                    for &r in rms_q.iter().take(SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS) {
                        write_varint(
                            &mut ctrl_static,
                            zigzag_encode(((r as i32) - last_r) >> 1) as u64,
                        );
                        last_r = r as i32;
                    }
                    saved_mid_rms_short.copy_from_slice(rms_q);
                }
                prev_rms[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];

                let mut sp_ortho_short = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
                if ch >= 2 && !is_side {
                    let sp = &track.spatial_params[f];
                    for i in 0..sp_ortho_short.len() {
                        sp_ortho_short[i] = sp[i].ortho_rms_q;
                    }
                }

                let mut base_steps = vec![0.0f32; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let lo = sb * NUM_SHORT_BANDS;
                    let hi = lo + NUM_SHORT_BANDS;
                    let sub_rms = &rms_q[lo..hi];
                    if !is_side {
                        let side_hint = if ch >= 2 {
                            Some(&sp_ortho_short[lo..hi])
                        } else {
                            None
                        };
                        geom_short.compute_joint_step_db_into(
                            sub_rms,
                            side_hint,
                            &mut post_mask_short[c],
                            1.5,
                            &mut msk_short,
                        );
                    } else {
                        geom_short.compute_joint_step_db_into(
                            &saved_mid_rms_short[lo..hi],
                            Some(sub_rms),
                            &mut post_mask_short[c],
                            1.5,
                            &mut msk_short,
                        );
                        for b in 0..NUM_SHORT_BANDS {
                            msk_short[b] += if SHORT_BAND_EDGES[b] >= itd_short_bin {
                                3.5
                            } else {
                                1.5
                            };
                        }
                    }
                    for b in 0..NUM_SHORT_BANDS {
                        if sub_rms[b] != 0 {
                            base_steps[lo + b] = (msk_short[b] * LOG2_10_DIV20).exp2();
                        }
                    }
                }
                let prefix_end = ctrl_static.len();
                blocks.push(PrepChanBlock {
                    f,
                    c,
                    is_short: true,
                    prefix_start: pending_start,
                    prefix_end,
                    base_steps,
                });
                pending_start = prefix_end;
            } else {
                if !is_side {
                    let mut use_vq = None;
                    let rms_arr: &[u8; NUM_BANDS] = rms_q.as_slice().try_into().unwrap();
                    let temporal_cost = l1_dist_u8_32(rms_arr, &prev_rms[c]) >> 1;
                    if let Some(cb) = codebook {
                        let mut best_id = 0usize;
                        let mut best_dist = u32::MAX;
                        for (id, cent) in cb.iter().enumerate() {
                            let dist = l1_dist_u8_32(rms_arr, cent);
                            if dist < best_dist {
                                best_dist = dist;
                                best_id = id;
                            }
                        }
                        if best_dist + 4 < temporal_cost {
                            use_vq = Some(best_id as u8);
                        }
                    }

                    if let Some(vq_idx) = use_vq {
                        ctrl_static.push(1);
                        ctrl_static.push(vq_idx);
                        let cent = &codebook.unwrap()[vq_idx as usize];
                        for b in 0..NUM_BANDS {
                            let d = (rms_q[b] as i32) - (cent[b] as i32);
                            write_varint(&mut ctrl_static, zigzag_encode(d) as u64);
                        }
                    } else {
                        ctrl_static.push(0);
                        for b in 0..NUM_BANDS {
                            let pred = if prev_rms[c][b] != 0 {
                                prev_rms[c][b] as i32
                            } else if b > 0 {
                                rms_q[b - 1] as i32
                            } else {
                                0
                            };
                            let d = ((rms_q[b] as i32) - pred) >> 1;
                            write_varint(&mut ctrl_static, zigzag_encode(d) as u64);
                        }
                    }
                }
                prev_rms[c].copy_from_slice(rms_q);
                if !is_side {
                    saved_mid_rms_long.copy_from_slice(rms_q);
                }

                if !is_side {
                    let mut sp_ortho_long = [0u8; NUM_BANDS];
                    let side_hint = if ch >= 2 {
                        let sp = &track.spatial_params[f];
                        for b in 0..NUM_BANDS {
                            sp_ortho_long[b] = sp[b].ortho_rms_q;
                        }
                        Some(&sp_ortho_long[..])
                    } else {
                        None
                    };
                    geom_long.compute_joint_step_db_into(
                        rms_q,
                        side_hint,
                        &mut post_mask_long[c],
                        7.5,
                        &mut msk_long,
                    );
                } else {
                    geom_long.compute_joint_step_db_into(
                        &saved_mid_rms_long,
                        Some(rms_q),
                        &mut post_mask_long[c],
                        7.5,
                        &mut msk_long,
                    );
                    for b in 0..NUM_BANDS {
                        msk_long[b] += if LONG_BAND_EDGES[b] >= itd_long_bin {
                            3.5
                        } else {
                            1.5
                        };
                    }
                }

                let mut base_steps = vec![0.0f32; NUM_BANDS];
                for b in 0..NUM_BANDS {
                    if rms_q[b] != 0 {
                        base_steps[b] = (msk_long[b] * LOG2_10_DIV20).exp2();
                    }
                }

                let prefix_end = ctrl_static.len();
                blocks.push(PrepChanBlock {
                    f,
                    c,
                    is_short: false,
                    prefix_start: pending_start,
                    prefix_end,
                    base_steps,
                });
                pending_start = prefix_end;
            }
        }
    }

    let tail_end = ctrl_static.len();
    PreparedLossyCluster {
        all_zero: false,
        count,
        ch,
        ctrl_static,
        blocks,
        tail_start: pending_start,
        tail_end,
    }
}

/// Fast quantization + packing of a precomputed `PreparedLossyCluster` at any `global_q_db`
/// (zero Zwicker spreading, zero VQ search, zero per-band `exp2`!).
pub(crate) fn pack_prepared_lossy_cluster(
    track: &AnalyzedLossyTrack,
    prep: &PreparedLossyCluster,
    global_q_db: f32,
) -> LossyClusterParts {
    if prep.all_zero {
        return LossyClusterParts {
            flags: LOSSY_CLUSTER_ZERO,
            ..Default::default()
        };
    }

    let mut parts = LossyClusterParts {
        flags: LOSSY_CLUSTER_V2,
        ctrl: Vec::with_capacity(prep.ctrl_static.len() + prep.blocks.len() * 40 + 4),
        quot: Vec::with_capacity(prep.count * prep.ch * 128),
        micro: Vec::with_capacity(prep.count * prep.ch * 64),
        rem: Vec::new(),
    };
    let mut rem_writer = BitWriter::with_capacity(prep.count * prep.ch * 32);

    let q_code = (global_q_db * 4.0).round().clamp(-400.0, 400.0) as i16;
    parts.ctrl.extend_from_slice(&q_code.to_le_bytes());
    let actual_global_db = (q_code as f32) * 0.25;
    let global_scale = (actual_global_db * LOG2_10_DIV20).exp2();
    let mut q_flat = [0u32; FRAME_SAMPLES];

    for blk in &prep.blocks {
        parts
            .ctrl
            .extend_from_slice(&prep.ctrl_static[blk.prefix_start..blk.prefix_end]);
        let spec = &track.spectra[blk.f][blk.c];
        if blk.is_short {
            for sb in 0..SHORT_BLOCKS_PER_FRAME {
                let sub_spec = &spec[sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES];
                let base_sb = &blk.base_steps[sb * NUM_SHORT_BANDS..(sb + 1) * NUM_SHORT_BANDS];
                let mut band_nz_mask = 0u16;
                for b in 0..NUM_SHORT_BANDS {
                    let bs_val = base_sb[b];
                    if bs_val == 0.0 {
                        continue;
                    }
                    let step = (bs_val * global_scale).max(1e-6);
                    let bs = SHORT_BAND_EDGES[b];
                    let be = SHORT_BAND_EDGES[b + 1];
                    if quantize_band_utq_zigzag(
                        &sub_spec[bs..be],
                        1.0 / step,
                        V2_UTQ_THRESHOLD,
                        &mut q_flat[bs..be],
                    ) {
                        band_nz_mask |= 1u16 << b;
                    }
                }
                parts.ctrl.extend_from_slice(&band_nz_mask.to_le_bytes());
                for b in 0..NUM_SHORT_BANDS {
                    if (band_nz_mask & (1u16 << b)) == 0 {
                        continue;
                    }
                    let bs = SHORT_BAND_EDGES[b];
                    let be = SHORT_BAND_EDGES[b + 1];
                    emit_lossy_band_subhdr(
                        &q_flat[bs..be],
                        &mut parts.ctrl,
                        &mut parts.quot,
                        &mut parts.micro,
                        &mut rem_writer,
                    );
                }
            }
        } else {
            let mut band_nz_mask = 0u32;
            for b in 0..NUM_BANDS {
                let bs_val = blk.base_steps[b];
                if bs_val == 0.0 {
                    continue;
                }
                let step = (bs_val * global_scale).max(1e-6);
                let bs = LONG_BAND_EDGES[b];
                let be = LONG_BAND_EDGES[b + 1];
                if quantize_band_utq_zigzag(
                    &spec[bs..be],
                    1.0 / step,
                    V2_UTQ_THRESHOLD,
                    &mut q_flat[bs..be],
                ) {
                    band_nz_mask |= 1u32 << b;
                }
            }
            parts.ctrl.extend_from_slice(&band_nz_mask.to_le_bytes());
            for b in 0..NUM_BANDS {
                if (band_nz_mask & (1u32 << b)) == 0 {
                    continue;
                }
                let bs = LONG_BAND_EDGES[b];
                let be = LONG_BAND_EDGES[b + 1];
                emit_lossy_band_subhdr(
                    &q_flat[bs..be],
                    &mut parts.ctrl,
                    &mut parts.quot,
                    &mut parts.micro,
                    &mut rem_writer,
                );
            }
        }
    }

    if prep.tail_start < prep.tail_end {
        parts
            .ctrl
            .extend_from_slice(&prep.ctrl_static[prep.tail_start..prep.tail_end]);
    }
    parts.rem = rem_writer.finish();
    parts
}

/// Encode analyzed lossy cluster `[f_start .. f_end)` at a given global VBR step `global_q_db`
/// into homogeneous `(ctrl, quot, micro, rem)` sub-streams.
#[allow(dead_code)]
pub(crate) fn pack_lossy_cluster_parts(
    track: &AnalyzedLossyTrack,
    f_start: usize,
    f_end: usize,
    global_q_db: f32,
    codebook: Option<&[[u8; NUM_BANDS]]>,
) -> LossyClusterParts {
    let prep = prepare_lossy_cluster(track, f_start, f_end, codebook);
    pack_prepared_lossy_cluster(track, &prep, global_q_db)
}

/// Solve optimal global VBR `global_q_db` using precomputed cluster control/mask states and
/// Safeguarded Log-Secant interpolation (typically 3-4 exact evaluations total).
pub(crate) fn solve_vbr_global_q_db_prepared(
    track: &AnalyzedLossyTrack,
    preps: &[PreparedLossyCluster],
    target_ratio: f32,
    solid_clusters: bool,
) -> f32 {
    if track.num_frames == 0 || preps.is_empty() {
        return 0.0;
    }
    let bytes_per_sample = track.precision.bytes_per_sample().max(2);
    let raw_bytes = (track.total_samples as usize)
        .saturating_mul(track.channels)
        .saturating_mul(bytes_per_sample)
        .max(256);
    let header_overhead = QaaHeader::FIXED_LEN + 24;
    let target_bytes = ((raw_bytes as f64) / (target_ratio.max(1.05) as f64)).round() as usize;
    let payload_budget = target_bytes.saturating_sub(header_overhead).max(64);

    let num_clusters = preps.len();
    let step_c = (num_clusters / 4).max(1);
    let sample_indices: Vec<usize> = (0..num_clusters).step_by(step_c).collect();
    let sampled_frames: usize = sample_indices.iter().map(|&i| preps[i].count).sum();
    if sampled_frames == 0 {
        return 0.0;
    }

    let lz_win = if solid_clusters { 65_536 } else { 4096 };

    // Fast entropy-only size estimate over precomputed clusters (zero psycho/VQ/exp2/LZ77/rANS encode!)
    let eval_entropy = |q_db: f32| -> usize {
        let sizes: Vec<usize> = par_collect(sample_indices.len(), |idx| {
            let c_idx = sample_indices[idx];
            let parts = pack_prepared_lossy_cluster(track, &preps[c_idx], q_db);
            if (parts.flags & LOSSY_CLUSTER_ZERO) != 0 {
                20
            } else {
                let ent =
                    estimate_multistream_entropy_bytes(&[&parts.ctrl, &parts.quot, &parts.micro]);
                24 + ent + parts.rem.len()
            }
        });
        let sampled_bytes: usize = sizes.into_iter().sum();
        (sampled_bytes * track.num_frames) / sampled_frames
    };

    // Exact solid-compressed size in parallel over sampled clusters & sub-streams
    let eval_exact = |q_db: f32| -> (usize, usize) {
        let per_c: Vec<(usize, usize)> = par_collect(sample_indices.len(), |idx| {
            let c_idx = sample_indices[idx];
            let parts = pack_prepared_lossy_cluster(track, &preps[c_idx], q_db);
            if (parts.flags & LOSSY_CLUSTER_ZERO) != 0 {
                (20, 20)
            } else {
                let ent =
                    estimate_multistream_entropy_bytes(&[&parts.ctrl, &parts.quot, &parts.micro]);
                let comp =
                    solid_compress_multistream(&[&parts.ctrl, &parts.quot, &parts.micro], lz_win);
                (
                    24 + comp.len() + parts.rem.len(),
                    24 + ent + parts.rem.len(),
                )
            }
        });
        let mut sampled_exact = 0usize;
        let mut sampled_ent = 0usize;
        for (ex, en) in per_c {
            sampled_exact += ex;
            sampled_ent += en;
        }
        (
            (sampled_exact * track.num_frames) / sampled_frames,
            (sampled_ent * track.num_frames) / sampled_frames,
        )
    };

    // Stage 1: Single calibration probe + 7 ultra-fast entropy bisection steps
    let q_init = if target_ratio <= 6.0 {
        -12.0f32
    } else if target_ratio <= 10.0 {
        -2.0f32
    } else if target_ratio <= 16.0 {
        5.0f32
    } else {
        11.0f32
    };
    let (exact_init, ent_init) = eval_exact(q_init);
    let lz_ratio = if ent_init > 0 {
        (exact_init as f64 / ent_init as f64).clamp(0.35, 1.05)
    } else {
        0.85
    };
    let ent_budget = ((payload_budget as f64) / lz_ratio).round() as usize;

    let mut lo = -76.0f32;
    let mut hi = 52.0f32;
    let mut sz_lo: Option<usize> = None;
    let mut sz_hi: Option<usize> = None;
    if exact_init > payload_budget {
        lo = q_init;
        sz_lo = Some(exact_init);
    } else {
        hi = q_init;
        sz_hi = Some(exact_init);
    }
    let mut elo = lo;
    let mut ehi = hi;
    for _ in 0..7 {
        let mid = 0.5 * (elo + ehi);
        let est = eval_entropy(mid);
        if est > ent_budget {
            elo = mid;
        } else {
            ehi = mid;
        }
    }
    let q_est = (0.5 * (elo + ehi)).clamp(lo, hi);

    // Stage 2: Exact probe at q_est + Safeguarded Log-Secant refinement (~2-3 exact evals total!)
    let tol = (payload_budget / 100).max(64);
    let (exact_est, _) = eval_exact(q_est);
    if exact_est.abs_diff(payload_budget) <= tol {
        return q_est;
    }

    let mut step = 4.0f32;
    if exact_est > payload_budget {
        lo = q_est;
        sz_lo = Some(exact_est);
        if sz_hi.is_none() || hi - lo > 8.0 {
            let mut probe = (q_est + step).min(hi);
            while probe < hi {
                let (sz, _) = eval_exact(probe);
                if sz.abs_diff(payload_budget) <= tol {
                    return probe;
                }
                if sz <= payload_budget {
                    hi = probe;
                    sz_hi = Some(sz);
                    break;
                }
                lo = probe;
                sz_lo = Some(sz);
                step *= 2.0;
                probe = (probe + step).min(hi);
            }
        }
    } else {
        hi = q_est;
        sz_hi = Some(exact_est);
        if sz_lo.is_none() || hi - lo > 8.0 {
            let mut probe = (q_est - step).max(lo);
            while probe > lo {
                let (sz, _) = eval_exact(probe);
                if sz.abs_diff(payload_budget) <= tol {
                    return probe;
                }
                if sz > payload_budget {
                    lo = probe;
                    sz_lo = Some(sz);
                    break;
                }
                hi = probe;
                sz_hi = Some(sz);
                step *= 2.0;
                probe = (probe - step).max(lo);
            }
        }
    }

    for _ in 0..5 {
        if hi - lo <= 0.35 {
            break;
        }
        let mid = match (sz_lo, sz_hi) {
            (Some(sl), Some(sh)) if sl > sh && sh > 0 => {
                let l_sl = (sl as f64).ln();
                let l_sh = (sh as f64).ln();
                let l_tgt = (payload_budget as f64).ln();
                let t = ((l_sl - l_tgt) / (l_sl - l_sh).max(1e-6)).clamp(0.2, 0.8);
                lo + (hi - lo) * (t as f32)
            }
            _ => 0.5 * (lo + hi),
        };
        let (sz, _) = eval_exact(mid);
        if sz.abs_diff(payload_budget) <= tol {
            return mid;
        }
        if sz > payload_budget {
            lo = mid;
            sz_lo = Some(sz);
        } else {
            hi = mid;
            sz_hi = Some(sz);
        }
    }
    0.5 * (lo + hi)
}

#[allow(dead_code)]
pub(crate) fn solve_vbr_global_q_db(
    track: &AnalyzedLossyTrack,
    target_ratio: f32,
    solid_clusters: bool,
    codebook: Option<&[[u8; NUM_BANDS]]>,
) -> f32 {
    let cluster_frames = DEFAULT_CLUSTER_FRAMES;
    let num_clusters = if track.num_frames == 0 {
        0
    } else {
        (track.num_frames + cluster_frames - 1) / cluster_frames
    };
    let preps: Vec<PreparedLossyCluster> = par_collect(num_clusters, |c_idx| {
        let fs = c_idx * cluster_frames;
        let fe = (fs + cluster_frames).min(track.num_frames);
        prepare_lossy_cluster(track, fs, fe, codebook)
    });
    solve_vbr_global_q_db_prepared(track, &preps, target_ratio, solid_clusters)
}

// A smaller file can move *away* from the requested ratio. The default
// policy protects both ratio error and byte-budget error for the whole track.
fn accept_vbr_size(raw: f64, ratio: f64, original: usize, trial: usize) -> bool {
    let old = original as f64;
    let new = trial as f64;
    let budget = raw / ratio;
    trial < original
        && (new - budget).abs() <= (old - budget).abs()
        && (raw / new - ratio).abs() <= (raw / old - ratio).abs()
}

/// Encode float32 PCM using Constant-Perceptual-Quality VBR (`quality` in `0.0..=1.0`).
/// Single-pass (no rate-solver iteration): sparse stems naturally compress to 20x–50x while
/// dense musical mixes allocate full perceptual fidelity.
pub fn encode_lossy_quality_qaa(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    quality: f32,
    solid_clusters: bool,
) -> Result<Vec<u8>, QuaAudioError> {
    encode_lossy_quality_qaa_with_level(
        interleaved_f32,
        channels,
        sample_rate,
        precision,
        quality,
        solid_clusters,
        CompressionLevel::Standard,
    )
}

/// Constant-Perceptual-Quality VBR encoder with explicit compression level.
pub fn encode_lossy_quality_qaa_with_level(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    quality: f32,
    solid_clusters: bool,
    level: CompressionLevel,
) -> Result<Vec<u8>, QuaAudioError> {
    let q_db = quality_to_global_q_db(quality);
    encode_lossy_qaa_internal(
        interleaved_f32,
        channels,
        sample_rate,
        precision,
        LossyRateTarget::FixedQDb(q_db),
        solid_clusters,
        level,
    )
}

enum LossyRateTarget {
    Ratio(f32),
    FixedQDb(f32),
}

pub fn encode_lossy_vbr_qaa(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    target_ratio: f32,
    solid_clusters: bool,
) -> Result<Vec<u8>, QuaAudioError> {
    encode_lossy_vbr_qaa_with_level(
        interleaved_f32,
        channels,
        sample_rate,
        precision,
        target_ratio,
        solid_clusters,
        CompressionLevel::Standard,
    )
}

/// Select the encoder's compression policy without changing the decoder contract.
pub fn encode_lossy_vbr_qaa_with_level(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    target_ratio: f32,
    solid_clusters: bool,
    level: CompressionLevel,
) -> Result<Vec<u8>, QuaAudioError> {
    encode_lossy_qaa_internal(
        interleaved_f32,
        channels,
        sample_rate,
        precision,
        LossyRateTarget::Ratio(target_ratio.clamp(1.2, 64.0)),
        solid_clusters,
        level,
    )
}

fn encode_lossy_qaa_internal(
    interleaved_f32: &[f32],
    channels: u8,
    sample_rate: u32,
    precision: SamplePrecision,
    rate_target: LossyRateTarget,
    solid_clusters: bool,
    level: CompressionLevel,
) -> Result<Vec<u8>, QuaAudioError> {
    let track = analyze_lossy_track(interleaved_f32, channels, sample_rate, precision)?;

    let cluster_frames = DEFAULT_CLUSTER_FRAMES;
    let num_clusters = if track.num_frames == 0 {
        0
    } else {
        (track.num_frames + cluster_frames - 1) / cluster_frames
    };

    let preps: Vec<PreparedLossyCluster> = par_collect(num_clusters, |c_idx| {
        let fs = c_idx * cluster_frames;
        let fe = (fs + cluster_frames).min(track.num_frames);
        prepare_lossy_cluster(&track, fs, fe, None)
    });
    let q_db = match rate_target {
        LossyRateTarget::Ratio(ratio) => {
            solve_vbr_global_q_db_prepared(&track, &preps, ratio, solid_clusters)
        }
        LossyRateTarget::FixedQDb(fixed_q) => fixed_q,
    };

    let window = if solid_clusters { 262_144 } else { 4096 };
    let parts_vec: Vec<LossyClusterParts> = par_collect(num_clusters, |c_idx| {
        pack_prepared_lossy_cluster(&track, &preps[c_idx], q_db)
    });

    let mut comp_jobs: Vec<(usize, u8)> = Vec::with_capacity(num_clusters * 3);
    for (c_idx, parts) in parts_vec.iter().enumerate() {
        if (parts.flags & LOSSY_CLUSTER_ZERO) == 0 {
            comp_jobs.push((c_idx, 0));
            comp_jobs.push((c_idx, 1));
            comp_jobs.push((c_idx, 2));
        }
    }
    let comp_results = par_collect(comp_jobs.len(), |j| {
        let (c_idx, sid) = comp_jobs[j];
        let parts = &parts_vec[c_idx];
        let src: &[u8] = match sid {
            0 => &parts.ctrl,
            1 => &parts.quot,
            _ => &parts.micro,
        };
        let compressed = solid_compress(src, window);
        let alternative = if sid == 2 {
            smaller_literal_block(src, compressed.len())
        } else {
            None
        };
        (compressed, alternative)
    });
    let mut comp_per_cluster = vec![[Vec::new(), Vec::new(), Vec::new()]; num_clusters];
    let mut micro_alts = vec![None; num_clusters];
    for ((i, sid), (bytes, alt)) in comp_jobs.into_iter().zip(comp_results) {
        comp_per_cluster[i][sid as usize] = bytes;
        if sid == 2 {
            micro_alts[i] = alt;
        }
    }

    let use_alts = match rate_target {
        LossyRateTarget::FixedQDb(_) => true,
        LossyRateTarget::Ratio(ratio) => {
            level == CompressionLevel::High || {
                let mut original = QaaHeader::FIXED_LEN + 4 + num_clusters * 20;
                let mut trial = original;
                for (i, [ctrl, quot, micro]) in comp_per_cluster.iter().enumerate() {
                    let parts = &parts_vec[i];
                    if parts.flags & LOSSY_CLUSTER_ZERO == 0 {
                        let size = |m: &[u8]| cluster_payload_len([ctrl, quot, m], &parts.rem);
                        let bytes = size(micro);
                        original += bytes;
                        trial += micro_alts[i].as_deref().map_or(bytes, size);
                    }
                }
                let raw = interleaved_f32.len() as f64 * precision.bytes_per_sample().max(2) as f64;
                accept_vbr_size(raw, ratio as f64, original, trial)
            }
        }
    };

    let mut entries = Vec::with_capacity(num_clusters);
    let mut payloads = Vec::with_capacity(num_clusters);
    for c_idx in 0..num_clusters {
        let fs = c_idx * cluster_frames;
        let fe = (fs + cluster_frames).min(track.num_frames);
        let parts = &parts_vec[c_idx];
        let payload = if (parts.flags & LOSSY_CLUSTER_ZERO) != 0 {
            Vec::new()
        } else {
            let [ctrl, quot, micro] = &comp_per_cluster[c_idx];
            let packed = if use_alts {
                micro_alts[c_idx].as_ref().unwrap_or(micro)
            } else {
                micro
            };
            cluster_payload([ctrl, quot, packed], &parts.rem)
        };
        entries.push(ClusterEntry {
            sample_offset: (fs * FRAME_SAMPLES) as u64,
            sample_count: ((fe - fs) * FRAME_SAMPLES) as u32,
            compressed_size: payload.len() as u32,
            flags: parts.flags,
        });
        payloads.push(payload);
    }

    let mut payload_concat = Vec::new();
    payload_concat.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries {
        payload_concat.extend_from_slice(&e.sample_offset.to_le_bytes());
        payload_concat.extend_from_slice(&e.sample_count.to_le_bytes());
        payload_concat.extend_from_slice(&e.compressed_size.to_le_bytes());
        payload_concat.extend_from_slice(&e.flags.to_le_bytes());
    }
    for p in &payloads {
        payload_concat.extend_from_slice(p);
    }

    let total_file_bytes = QaaHeader::FIXED_LEN + payload_concat.len();
    let header_ratio_x100 = match rate_target {
        LossyRateTarget::Ratio(ratio) => (ratio * 100.0).round() as u32,
        LossyRateTarget::FixedQDb(_) => {
            let raw = (track.total_samples as usize)
                .saturating_mul(track.channels)
                .saturating_mul(precision.bytes_per_sample().max(2))
                .max(1);
            (((raw as f64 / total_file_bytes.max(1) as f64) * 100.0).round() as u32)
                .clamp(100, 1_000_000)
        }
    };

    let payload_crc = crc32(&payload_concat);
    let header = QaaHeader {
        version: required_version(false, precision),
        mode: CodecMode::LossyVbr {
            target_ratio_x100: header_ratio_x100,
        },
        solid_clusters,
        precision,
        channels,
        sample_rate,
        total_samples: track.total_samples,
        leading_silent_samples: track.lead_silent as u64,
        trailing_silent_samples: track.trail_silent as u64,
        cluster_frames: cluster_frames as u16,
        audio_crc32: payload_crc,
    };

    let mut out = Vec::with_capacity(total_file_bytes);
    header.encode(&mut out);
    out.extend_from_slice(&payload_concat);
    Ok(out)
}

pub fn decode_lossy_vbr_qaa(bytes: &[u8], header: &QaaHeader) -> Result<Vec<f32>, QuaAudioError> {
    let ch = header.channels as usize;
    let total_samples = header.total_samples as usize;
    if bytes.len() < QaaHeader::FIXED_LEN + 4 {
        return Err(QuaAudioError::InvalidFormat(
            "truncated lossy QAA1 stream".into(),
        ));
    }

    let payload_slice = &bytes[QaaHeader::FIXED_LEN..];
    if crc32(payload_slice) != header.audio_crc32 {
        return Err(QuaAudioError::CorruptedStream(
            "lossy payload CRC-32 mismatch".into(),
        ));
    }

    let active_samples = header.active_samples() as usize;
    if active_samples == 0 {
        return Ok(vec![0.0f32; total_samples * ch]);
    }

    let mut pos = QaaHeader::FIXED_LEN;
    let num_clusters = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    if pos + num_clusters * 20 > bytes.len() {
        return Err(QuaAudioError::InvalidFormat(
            "truncated lossy cluster directory".into(),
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

    let num_blocks = (active_samples + FRAME_SAMPLES - 1) / FRAME_SAMPLES;
    let total_frames = num_blocks + 1;
    let ola_len = (total_frames + 1) * FRAME_SAMPLES;

    // Pre-slice cluster payloads and frame cursors so all clusters decode in parallel!
    let mut cluster_jobs: Vec<(&[u8], u32, usize, usize)> = Vec::with_capacity(num_clusters);
    let mut frame_cursor = 0usize;
    for entry in &entries {
        let c_len = entry.compressed_size as usize;
        if pos + c_len > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated lossy cluster payload".into(),
            ));
        }
        let payload = &bytes[pos..pos + c_len];
        pos += c_len;
        let frames_in_cluster = (entry.sample_count as usize) / FRAME_SAMPLES;
        cluster_jobs.push((payload, entry.flags, frame_cursor, frames_in_cluster));
        frame_cursor += frames_in_cluster;
    }

    let mut ola = vec![vec![0.0f32; ola_len]; ch];
    if cluster_jobs.len() > 1 {
        let decoded: Vec<Result<Option<(usize, Vec<Vec<f32>>)>, QuaAudioError>> =
            par_collect(cluster_jobs.len(), |idx| {
                let (payload, flags, base_frame, frames_in_cluster) = cluster_jobs[idx];
                if (flags & LOSSY_CLUSTER_ZERO) != 0 || frames_in_cluster == 0 {
                    return Ok(None);
                }
                let mut p = 0usize;
                let comp_len = read_varint(payload, &mut p)? as usize;
                if p + comp_len > payload.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "truncated lossy multistream block".into(),
                    ));
                }
                let mut cpos = 0usize;
                let streams =
                    solid_decompress_multistream(&payload[p..p + comp_len], &mut cpos, 3)?;
                p += comp_len;
                let rem_len = read_varint(payload, &mut p)? as usize;
                if p + rem_len > payload.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "truncated lossy remainder stream".into(),
                    ));
                }
                let rem_bytes = &payload[p..p + rem_len];
                let local_len = (frames_in_cluster + 1) * FRAME_SAMPLES;
                let mut local_ola = vec![vec![0.0f32; local_len]; ch];
                decode_lossy_cluster_with_offset(
                    flags,
                    &streams[0],
                    &streams[1],
                    &streams[2],
                    rem_bytes,
                    ch,
                    header.sample_rate,
                    base_frame,
                    base_frame,
                    None,
                    &mut local_ola,
                )?;
                Ok(Some((base_frame, local_ola)))
            });

        // Assemble cluster OLA buffers (only 1024-sample boundary overlaps need addition!)
        for item in decoded {
            if let Some((base_frame, local_ola)) = item? {
                let start = base_frame * FRAME_SAMPLES;
                for c in 0..ch {
                    let src = &local_ola[c];
                    let max_copy = src.len().min(ola_len.saturating_sub(start));
                    let dst = &mut ola[c][start..start + max_copy];
                    // First 1024 samples overlap previous cluster's tail; remainder is fresh
                    let ov = max_copy.min(FRAME_SAMPLES);
                    for i in 0..ov {
                        dst[i] += src[i];
                    }
                    if max_copy > ov {
                        dst[ov..max_copy].copy_from_slice(&src[ov..max_copy]);
                    }
                }
            }
        }
    } else {
        for (payload, flags, base_frame, _) in cluster_jobs {
            if (flags & LOSSY_CLUSTER_ZERO) != 0 {
                continue;
            }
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
            decode_lossy_cluster_from_parts(
                flags,
                &streams[0],
                &streams[1],
                &streams[2],
                rem_bytes,
                ch,
                header.sample_rate,
                base_frame,
                None,
                &mut ola,
            )?;
        }
    }

    let lead = header.leading_silent_samples as usize;
    let mut out = vec![0.0f32; total_samples * ch];
    if ch == 2 {
        interleave_stereo_clamp_f32(
            &ola[0][FRAME_SAMPLES..FRAME_SAMPLES + active_samples],
            &ola[1][FRAME_SAMPLES..FRAME_SAMPLES + active_samples],
            &mut out[lead * 2..(lead + active_samples) * 2],
        );
    } else if ch == 1 {
        for i in 0..active_samples {
            out[lead + i] = ola[0][FRAME_SAMPLES + i].clamp(-1.0, 1.0);
        }
    } else {
        for i in 0..active_samples {
            let dst_base = (lead + i) * ch;
            for c in 0..ch {
                out[dst_base + c] = ola[c][FRAME_SAMPLES + i].clamp(-1.0, 1.0);
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_lossy_cluster_from_parts(
    flags: u32,
    ctrl: &[u8],
    quot: &[u8],
    micro: &[u8],
    rem_bytes: &[u8],
    ch: usize,
    sample_rate: u32,
    base_frame_idx: usize,
    codebook: Option<&[[u8; NUM_BANDS]]>,
    ola: &mut [Vec<f32>],
) -> Result<usize, QuaAudioError> {
    decode_lossy_cluster_with_offset(
        flags,
        ctrl,
        quot,
        micro,
        rem_bytes,
        ch,
        sample_rate,
        base_frame_idx,
        0,
        codebook,
        ola,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_lossy_cluster_with_offset(
    flags: u32,
    ctrl: &[u8],
    quot: &[u8],
    micro: &[u8],
    rem_bytes: &[u8],
    ch: usize,
    sample_rate: u32,
    base_frame_idx: usize,
    ola_window_start_frame: usize,
    codebook: Option<&[[u8; NUM_BANDS]]>,
    ola: &mut [Vec<f32>],
) -> Result<usize, QuaAudioError> {
    let _ftz = ScopedFlushDenormals::enter();
    if (flags & LOSSY_CLUSTER_V2) != 0 {
        decode_lossy_cluster_v2_with_offset(
            ctrl,
            quot,
            micro,
            rem_bytes,
            ch,
            sample_rate,
            base_frame_idx,
            ola_window_start_frame,
            codebook,
            ola,
        )
    } else {
        decode_lossy_cluster_v1_with_offset(
            ctrl,
            quot,
            micro,
            rem_bytes,
            ch,
            sample_rate,
            base_frame_idx,
            ola_window_start_frame,
            codebook,
            ola,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_lossy_cluster_v2_with_offset(
    ctrl: &[u8],
    quot: &[u8],
    micro: &[u8],
    rem_bytes: &[u8],
    ch: usize,
    sample_rate: u32,
    base_frame_idx: usize,
    ola_window_start_frame: usize,
    codebook: Option<&[[u8; NUM_BANDS]]>,
    ola: &mut [Vec<f32>],
) -> Result<usize, QuaAudioError> {
    if ctrl.len() < 3 {
        return Err(QuaAudioError::CorruptedStream(
            "lossy cluster header too short".into(),
        ));
    }
    let q_code = i16::from_le_bytes([ctrl[0], ctrl[1]]);
    let global_q_db = (q_code as f32) * 0.25;
    let mut cpos = 2usize;
    let mut qpos = 0usize;
    let mut upos = 0usize;
    let count = read_varint(ctrl, &mut cpos)? as usize;
    let mut rem_reader = BitReader::new(rem_bytes);

    let itd_long_bin = itd_phase_lock_bin_v2(FRAME_SAMPLES, sample_rate);
    let itd_short_bin = itd_phase_lock_bin_v2(SHORT_SAMPLES, sample_rate);
    let geom_long = get_long_psycho_geom(sample_rate);
    let geom_short = get_short_psycho_geom(sample_rate);

    let mut prev_rms = vec![[0u8; NUM_BANDS]; ch];
    let mut prev_alpha = [0i8; NUM_BANDS];
    let mut prev_ortho = [0u8; NUM_BANDS];
    let mut post_mask_long = vec![[-120.0f32; NUM_BANDS]; ch];
    let mut post_mask_short = vec![[-120.0f32; NUM_SHORT_BANDS]; ch];
    let mut zz_buf = [0u32; 128];
    let mut msk_long = [0.0f32; NUM_BANDS];
    let mut msk_short = [0.0f32; NUM_SHORT_BANDS];
    let mut sp_stack = [BandSpatialParams::default(); SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
    let mut rms_short_stack = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
    let mut frame_specs = vec![[0.0f32; FRAME_SAMPLES]; ch];

    for rel_f in 0..count {
        let f_idx = base_frame_idx + rel_f;
        if cpos >= ctrl.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF reading lossy frame header".into(),
            ));
        }
        let hdr = ctrl[cpos];
        cpos += 1;
        if (hdr & 1) != 0 {
            for c in 0..ch {
                prev_rms[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];
                post_mask_short[c] = [-120.0f32; NUM_SHORT_BANDS];
            }
            prev_alpha = [0i8; NUM_BANDS];
            prev_ortho = [0u8; NUM_BANDS];
            continue;
        }
        let shape = WindowShape::from_u8(hdr >> 1);

        if ch >= 2 {
            if shape == WindowShape::ShortEight {
                prev_alpha = [0i8; NUM_BANDS];
                prev_ortho = [0u8; NUM_BANDS];
                let mut last_a = 0i32;
                let mut last_o = 0i32;
                for slot in sp_stack
                    .iter_mut()
                    .take(SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS)
                {
                    let da = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                    let do_q = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32) << 1;
                    last_a = (last_a + da).clamp(-64, 64);
                    last_o = (last_o + do_q).clamp(0, 255);
                    *slot = BandSpatialParams {
                        alpha_q: last_a as i8,
                        ortho_rms_q: last_o as u8,
                    };
                }
            } else {
                for b in 0..NUM_BANDS {
                    let da = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                    let do_q = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32) << 1;
                    let alpha_q = ((prev_alpha[b] as i32) + da).clamp(-64, 64) as i8;
                    let ortho_rms_q = ((prev_ortho[b] as i32) + do_q).clamp(0, 255) as u8;
                    prev_alpha[b] = alpha_q;
                    prev_ortho[b] = ortho_rms_q;
                    sp_stack[b] = BandSpatialParams {
                        alpha_q,
                        ortho_rms_q,
                    };
                }
            }
        }

        for fs in &mut frame_specs {
            fs.fill(0.0);
        }
        let mut rng_state = 0xA53C_9E17u32 ^ ((f_idx as u32).wrapping_mul(0x9E37_79B9));
        let mut saved_mid_rms_long = [0u8; NUM_BANDS];
        let mut saved_mid_rms_short = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];

        for c in 0..ch {
            let is_side = ch >= 2 && c == 1;

            if shape == WindowShape::ShortEight {
                let total_b = SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS;
                if is_side {
                    for idx in 0..total_b {
                        rms_short_stack[idx] = sp_stack[idx].ortho_rms_q;
                    }
                } else {
                    let mut last_r = 0i32;
                    for slot in rms_short_stack.iter_mut().take(total_b) {
                        let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32) << 1;
                        last_r = (last_r + d).clamp(0, 255);
                        *slot = last_r as u8;
                    }
                    saved_mid_rms_short = rms_short_stack;
                }
                prev_rms[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];

                let mut sp_ortho_short = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
                if ch >= 2 && !is_side {
                    for i in 0..total_b {
                        sp_ortho_short[i] = sp_stack[i].ortho_rms_q;
                    }
                }

                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let lo = sb * NUM_SHORT_BANDS;
                    let hi = lo + NUM_SHORT_BANDS;
                    let sub_rms = &rms_short_stack[lo..hi];
                    if !is_side {
                        let side_hint = if ch >= 2 {
                            Some(&sp_ortho_short[lo..hi])
                        } else {
                            None
                        };
                        geom_short.compute_joint_step_db_into(
                            sub_rms,
                            side_hint,
                            &mut post_mask_short[c],
                            1.5,
                            &mut msk_short,
                        );
                    } else {
                        geom_short.compute_joint_step_db_into(
                            &saved_mid_rms_short[lo..hi],
                            Some(sub_rms),
                            &mut post_mask_short[c],
                            1.5,
                            &mut msk_short,
                        );
                        for b in 0..NUM_SHORT_BANDS {
                            msk_short[b] += if SHORT_BAND_EDGES[b] >= itd_short_bin {
                                3.5
                            } else {
                                1.5
                            };
                        }
                    }
                    if cpos + 2 > ctrl.len() {
                        return Err(QuaAudioError::CorruptedStream(
                            "EOF reading short nz mask".into(),
                        ));
                    }
                    let nz_mask = u16::from_le_bytes([ctrl[cpos], ctrl[cpos + 1]]);
                    cpos += 2;

                    let sub_spec =
                        &mut frame_specs[c][sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES];
                    for b in 0..NUM_SHORT_BANDS {
                        if (nz_mask & (1u16 << b)) == 0 || sub_rms[b] == 0 {
                            continue;
                        }
                        let bs = SHORT_BAND_EDGES[b];
                        let be = SHORT_BAND_EDGES[b + 1];
                        let len = be - bs;
                        read_residual_band_subhdr(
                            len,
                            ctrl,
                            &mut cpos,
                            quot,
                            &mut qpos,
                            micro,
                            &mut upos,
                            &mut rem_reader,
                            &mut zz_buf[..len],
                        )?;
                        let step = ((global_q_db + msk_short[b]) * LOG2_10_DIV20)
                            .exp2()
                            .max(1e-6);
                        dequantize_band_utq_zigzag(
                            &zz_buf[..len],
                            step,
                            V2_UTQ_THRESHOLD,
                            &mut sub_spec[bs..be],
                        );
                    }

                    if !is_side {
                        restore_hf_fine_structure_v2(
                            sub_spec,
                            &SHORT_BAND_EDGES,
                            sub_rms,
                            true,
                            sample_rate,
                            &mut rng_state,
                        );
                    }
                }
            } else {
                let mut rms_q = [0u8; NUM_BANDS];
                if !is_side {
                    if cpos >= ctrl.len() {
                        return Err(QuaAudioError::CorruptedStream(
                            "EOF reading envelope mode".into(),
                        ));
                    }
                    let env_mode = ctrl[cpos];
                    cpos += 1;
                    if env_mode == 1 {
                        let cb = codebook.ok_or_else(|| {
                            QuaAudioError::CorruptedStream(
                                "VQ envelope referenced without bank codebook".into(),
                            )
                        })?;
                        if cpos >= ctrl.len() {
                            return Err(QuaAudioError::CorruptedStream(
                                "EOF reading VQ idx".into(),
                            ));
                        }
                        let vq_idx = ctrl[cpos] as usize;
                        cpos += 1;
                        for b in 0..NUM_BANDS {
                            let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                            rms_q[b] = (cb[vq_idx][b] as i32 + d).clamp(0, 255) as u8;
                        }
                    } else {
                        for b in 0..NUM_BANDS {
                            let pred = if prev_rms[c][b] != 0 {
                                prev_rms[c][b] as i32
                            } else if b > 0 {
                                rms_q[b - 1] as i32
                            } else {
                                0
                            };
                            let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32) << 1;
                            rms_q[b] = (pred + d).clamp(0, 255) as u8;
                        }
                    }
                } else {
                    for b in 0..NUM_BANDS {
                        rms_q[b] = sp_stack[b].ortho_rms_q;
                    }
                }
                prev_rms[c] = rms_q;
                if !is_side {
                    saved_mid_rms_long = rms_q;
                }

                if !is_side {
                    let mut sp_ortho_long = [0u8; NUM_BANDS];
                    let side_hint = if ch >= 2 {
                        for b in 0..NUM_BANDS {
                            sp_ortho_long[b] = sp_stack[b].ortho_rms_q;
                        }
                        Some(&sp_ortho_long[..])
                    } else {
                        None
                    };
                    geom_long.compute_joint_step_db_into(
                        &rms_q,
                        side_hint,
                        &mut post_mask_long[c],
                        7.5,
                        &mut msk_long,
                    );
                } else {
                    geom_long.compute_joint_step_db_into(
                        &saved_mid_rms_long,
                        Some(&rms_q),
                        &mut post_mask_long[c],
                        7.5,
                        &mut msk_long,
                    );
                    for b in 0..NUM_BANDS {
                        msk_long[b] += if LONG_BAND_EDGES[b] >= itd_long_bin {
                            3.5
                        } else {
                            1.5
                        };
                    }
                }

                if cpos + 4 > ctrl.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "EOF reading long nz mask".into(),
                    ));
                }
                let nz_mask = u32::from_le_bytes(ctrl[cpos..cpos + 4].try_into().unwrap());
                cpos += 4;

                let spec = &mut frame_specs[c];
                for b in 0..NUM_BANDS {
                    if (nz_mask & (1u32 << b)) == 0 || rms_q[b] == 0 {
                        continue;
                    }
                    let bs = LONG_BAND_EDGES[b];
                    let be = LONG_BAND_EDGES[b + 1];
                    let len = be - bs;
                    read_residual_band_subhdr(
                        len,
                        ctrl,
                        &mut cpos,
                        quot,
                        &mut qpos,
                        micro,
                        &mut upos,
                        &mut rem_reader,
                        &mut zz_buf[..len],
                    )?;
                    let step = ((global_q_db + msk_long[b]) * LOG2_10_DIV20)
                        .exp2()
                        .max(1e-6);
                    dequantize_band_utq_zigzag(
                        &zz_buf[..len],
                        step,
                        V2_UTQ_THRESHOLD,
                        &mut spec[bs..be],
                    );
                }

                if !is_side {
                    restore_hf_fine_structure_v2(
                        spec,
                        &LONG_BAND_EDGES,
                        &rms_q,
                        false,
                        sample_rate,
                        &mut rng_state,
                    );
                }
            }
        }

        if ch >= 2 {
            let (left_s, right_s) = frame_specs.split_at_mut(1);
            let mid = &mut left_s[0];
            let side = &mut right_s[0];
            if shape == WindowShape::ShortEight {
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let lo = sb * SHORT_SAMPLES;
                    let hi = lo + SHORT_SAMPLES;
                    let sp = &sp_stack[sb * NUM_SHORT_BANDS..(sb + 1) * NUM_SHORT_BANDS];
                    decode_spatial_stereo_v2(
                        &mut mid[lo..hi],
                        &mut side[lo..hi],
                        &SHORT_BAND_EDGES,
                        sp,
                        sample_rate,
                        (f_idx * 8 + sb) as u32,
                    );
                }
            } else {
                decode_spatial_stereo_v2(
                    mid,
                    side,
                    &LONG_BAND_EDGES,
                    &sp_stack[..NUM_BANDS],
                    sample_rate,
                    f_idx as u32,
                );
            }
        }

        let start = f_idx.saturating_sub(ola_window_start_frame) * FRAME_SAMPLES;
        if start + 2 * FRAME_SAMPLES <= ola[0].len() {
            for c in 0..ch {
                float_imdct_overlap_add(
                    &frame_specs[c],
                    shape,
                    &mut ola[c][start..start + 2 * FRAME_SAMPLES],
                );
            }
        }
    }

    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn decode_lossy_cluster_v1_with_offset(
    ctrl: &[u8],
    quot: &[u8],
    micro: &[u8],
    rem_bytes: &[u8],
    ch: usize,
    sample_rate: u32,
    base_frame_idx: usize,
    ola_window_start_frame: usize,
    codebook: Option<&[[u8; NUM_BANDS]]>,
    ola: &mut [Vec<f32>],
) -> Result<usize, QuaAudioError> {
    if ctrl.len() < 3 {
        return Err(QuaAudioError::CorruptedStream(
            "lossy cluster header too short".into(),
        ));
    }
    let q_code = i16::from_le_bytes([ctrl[0], ctrl[1]]);
    let global_q_db = (q_code as f32) * 0.25;
    let mut cpos = 2usize;
    let mut qpos = 0usize;
    let mut upos = 0usize;
    let count = read_varint(ctrl, &mut cpos)? as usize;
    let mut rem_reader = BitReader::new(rem_bytes);

    let itd_long_bin = itd_phase_lock_bin(FRAME_SAMPLES, sample_rate);
    let itd_short_bin = itd_phase_lock_bin(SHORT_SAMPLES, sample_rate);
    let geom_long = get_long_psycho_geom(sample_rate);
    let geom_short = get_short_psycho_geom(sample_rate);

    let mut prev_rms = vec![[0u8; NUM_BANDS]; ch];
    let mut prev_ton = vec![[0u8; NUM_BANDS]; ch];
    let mut prev_alpha = [0i8; NUM_BANDS];
    let mut prev_ortho = [0u8; NUM_BANDS];
    let mut post_mask_long = vec![[-120.0f32; NUM_BANDS]; ch];
    let mut post_mask_short = vec![[-120.0f32; NUM_SHORT_BANDS]; ch];
    let mut zz_buf = [0u32; 128];
    let mut msk_long = [0.0f32; NUM_BANDS];
    let mut msk_short = [0.0f32; NUM_SHORT_BANDS];
    let mut sp_stack = [BandSpatialParams::default(); SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
    let mut rms_short_stack = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
    let mut ton_short_stack = [0u8; SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS];
    let mut frame_specs = vec![[0.0f32; FRAME_SAMPLES]; ch];

    for rel_f in 0..count {
        let f_idx = base_frame_idx + rel_f;
        if cpos >= ctrl.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF reading lossy frame header".into(),
            ));
        }
        let hdr = ctrl[cpos];
        cpos += 1;
        if (hdr & 1) != 0 {
            for c in 0..ch {
                prev_rms[c] = [0u8; NUM_BANDS];
                prev_ton[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];
                post_mask_short[c] = [-120.0f32; NUM_SHORT_BANDS];
            }
            prev_alpha = [0i8; NUM_BANDS];
            prev_ortho = [0u8; NUM_BANDS];
            continue;
        }
        let shape = WindowShape::from_u8(hdr >> 1);

        if ch >= 2 {
            if shape == WindowShape::ShortEight {
                prev_alpha = [0i8; NUM_BANDS];
                prev_ortho = [0u8; NUM_BANDS];
                sp_stack.fill(BandSpatialParams::default());
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    for b in 0..NUM_SHORT_BANDS {
                        if SHORT_BAND_EDGES[b] < itd_short_bin {
                            continue;
                        }
                        if cpos + 2 > ctrl.len() {
                            return Err(QuaAudioError::CorruptedStream(
                                "EOF reading short spatial params".into(),
                            ));
                        }
                        let alpha_q = zigzag_decode(ctrl[cpos] as u32).clamp(-64, 64) as i8;
                        let ortho_rms_q = ctrl[cpos + 1];
                        cpos += 2;
                        sp_stack[sb * NUM_SHORT_BANDS + b] = BandSpatialParams {
                            alpha_q,
                            ortho_rms_q,
                        };
                    }
                }
            } else {
                sp_stack[..NUM_BANDS].fill(BandSpatialParams::default());
                for b in 0..NUM_BANDS {
                    if LONG_BAND_EDGES[b] < itd_long_bin {
                        continue;
                    }
                    let da = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                    let do_q = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                    let alpha_q = ((prev_alpha[b] as i32) + da).clamp(-64, 64) as i8;
                    let ortho_rms_q = ((prev_ortho[b] as i32) + do_q).clamp(0, 255) as u8;
                    prev_alpha[b] = alpha_q;
                    prev_ortho[b] = ortho_rms_q;
                    sp_stack[b] = BandSpatialParams {
                        alpha_q,
                        ortho_rms_q,
                    };
                }
            }
        }

        for fs in &mut frame_specs {
            fs.fill(0.0);
        }
        let mut rng_state = 0xA53C_9E17u32 ^ ((f_idx as u32).wrapping_mul(0x9E37_79B9));

        for c in 0..ch {
            let is_side = ch >= 2 && c == 1;
            let side_penalty = if is_side { 2.0f32 } else { 0.0f32 };

            if shape == WindowShape::ShortEight {
                let total_b = SHORT_BLOCKS_PER_FRAME * NUM_SHORT_BANDS;
                let mut last_r = 0i32;
                for slot in &mut rms_short_stack[..total_b] {
                    let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                    last_r = (last_r + d).clamp(0, 255);
                    *slot = last_r as u8;
                }
                if cpos + total_b / 2 > ctrl.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "EOF reading short tonality".into(),
                    ));
                }
                for i in 0..(total_b / 2) {
                    let packed = ctrl[cpos + i];
                    ton_short_stack[2 * i] = packed & 0x07;
                    ton_short_stack[2 * i + 1] = (packed >> 4) & 0x07;
                }
                cpos += total_b / 2;
                prev_rms[c] = [0u8; NUM_BANDS];
                prev_ton[c] = [0u8; NUM_BANDS];
                post_mask_long[c] = [-120.0f32; NUM_BANDS];

                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let sub_rms =
                        &rms_short_stack[sb * NUM_SHORT_BANDS..(sb + 1) * NUM_SHORT_BANDS];
                    let sub_ton =
                        &ton_short_stack[sb * NUM_SHORT_BANDS..(sb + 1) * NUM_SHORT_BANDS];
                    geom_short.compute_offsets_into(
                        sub_rms,
                        sub_ton,
                        &mut post_mask_short[c],
                        1.5,
                        &mut msk_short,
                    );
                    if side_penalty != 0.0 {
                        for m in &mut msk_short {
                            *m += side_penalty;
                        }
                    }
                    if cpos + 2 > ctrl.len() {
                        return Err(QuaAudioError::CorruptedStream(
                            "EOF reading short nz mask".into(),
                        ));
                    }
                    let nz_mask = u16::from_le_bytes([ctrl[cpos], ctrl[cpos + 1]]);
                    cpos += 2;

                    let sub_spec =
                        &mut frame_specs[c][sb * SHORT_SAMPLES..(sb + 1) * SHORT_SAMPLES];
                    for b in 0..NUM_SHORT_BANDS {
                        if (nz_mask & (1u16 << b)) == 0 || sub_rms[b] == 0 {
                            continue;
                        }
                        let bs = SHORT_BAND_EDGES[b];
                        let be = SHORT_BAND_EDGES[b + 1];
                        let len = be - bs;
                        read_residual_band_subhdr(
                            len,
                            ctrl,
                            &mut cpos,
                            quot,
                            &mut qpos,
                            micro,
                            &mut upos,
                            &mut rem_reader,
                            &mut zz_buf[..len],
                        )?;
                        let rms = dequantize_band_rms(sub_rms[b]);
                        let step =
                            (rms * ((global_q_db + msk_short[b]) * LOG2_10_DIV20).exp2()).max(1e-6);
                        dequantize_band_zigzag(
                            &zz_buf[..len],
                            step,
                            LEGACY_V1_DEAD_ZONE,
                            &mut sub_spec[bs..be],
                        );
                    }

                    if !is_side {
                        restore_hf_fine_structure(
                            sub_spec,
                            &SHORT_BAND_EDGES,
                            sub_rms,
                            sub_ton,
                            true,
                            sample_rate,
                            &mut rng_state,
                        );
                    } else {
                        for b in 0..NUM_SHORT_BANDS {
                            let bs = SHORT_BAND_EDGES[b];
                            let be = SHORT_BAND_EDGES[b + 1];
                            if bs >= itd_short_bin || sub_rms[b] == 0 {
                                continue;
                            }
                            let cur_sq = sum_sq_f32(&sub_spec[bs..be]);
                            if cur_sq > 1e-12 {
                                let tgt = dequantize_band_rms(sub_rms[b]);
                                let tgt_sq = tgt * tgt * ((be - bs) as f32);
                                let g = (tgt_sq / cur_sq).sqrt().clamp(0.5, 2.0);
                                scale_f32(&mut sub_spec[bs..be], g);
                            }
                        }
                    }
                }
            } else {
                if cpos >= ctrl.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "EOF reading envelope mode".into(),
                    ));
                }
                let env_mode = ctrl[cpos];
                cpos += 1;
                let mut rms_q = [0u8; NUM_BANDS];
                if env_mode == 1 {
                    let cb = codebook.ok_or_else(|| {
                        QuaAudioError::CorruptedStream(
                            "VQ envelope referenced without bank codebook".into(),
                        )
                    })?;
                    if cpos >= ctrl.len() {
                        return Err(QuaAudioError::CorruptedStream("EOF reading VQ idx".into()));
                    }
                    let vq_idx = ctrl[cpos] as usize;
                    cpos += 1;
                    for b in 0..NUM_BANDS {
                        let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                        rms_q[b] = (cb[vq_idx][b] as i32 + d).clamp(0, 255) as u8;
                    }
                } else {
                    for b in 0..NUM_BANDS {
                        let pred = if prev_rms[c][b] != 0 {
                            prev_rms[c][b] as i32
                        } else if b > 0 {
                            rms_q[b - 1] as i32
                        } else {
                            0
                        };
                        let d = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                        rms_q[b] = (pred + d).clamp(0, 255) as u8;
                    }
                }
                prev_rms[c] = rms_q;

                let mut eff_ton = [0u8; NUM_BANDS];
                for b in 0..NUM_BANDS {
                    if is_side && LONG_BAND_EDGES[b] >= itd_long_bin {
                        prev_ton[c][b] = 0;
                        eff_ton[b] = 0;
                    } else {
                        let dt = zigzag_decode(read_varint(ctrl, &mut cpos)? as u32);
                        let t = ((prev_ton[c][b] as i32) + dt).clamp(0, 7) as u8;
                        prev_ton[c][b] = t;
                        eff_ton[b] = t;
                    }
                }

                geom_long.compute_offsets_into(
                    &rms_q,
                    &eff_ton,
                    &mut post_mask_long[c],
                    7.5,
                    &mut msk_long,
                );
                if is_side {
                    let add = side_penalty + 2.5;
                    for b in 0..NUM_BANDS {
                        if LONG_BAND_EDGES[b] >= itd_long_bin {
                            msk_long[b] += add;
                        }
                    }
                }

                if cpos + 4 > ctrl.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "EOF reading long nz mask".into(),
                    ));
                }
                let nz_mask = u32::from_le_bytes(ctrl[cpos..cpos + 4].try_into().unwrap());
                cpos += 4;

                let spec = &mut frame_specs[c];
                for b in 0..NUM_BANDS {
                    if (nz_mask & (1u32 << b)) == 0 || rms_q[b] == 0 {
                        continue;
                    }
                    let bs = LONG_BAND_EDGES[b];
                    let be = LONG_BAND_EDGES[b + 1];
                    let len = be - bs;
                    read_residual_band_subhdr(
                        len,
                        ctrl,
                        &mut cpos,
                        quot,
                        &mut qpos,
                        micro,
                        &mut upos,
                        &mut rem_reader,
                        &mut zz_buf[..len],
                    )?;
                    let rms = dequantize_band_rms(rms_q[b]);
                    let step =
                        (rms * ((global_q_db + msk_long[b]) * LOG2_10_DIV20).exp2()).max(1e-6);
                    dequantize_band_zigzag(
                        &zz_buf[..len],
                        step,
                        LEGACY_V1_DEAD_ZONE,
                        &mut spec[bs..be],
                    );
                }

                if !is_side {
                    restore_hf_fine_structure(
                        spec,
                        &LONG_BAND_EDGES,
                        &rms_q,
                        &eff_ton,
                        false,
                        sample_rate,
                        &mut rng_state,
                    );
                } else {
                    for b in 0..NUM_BANDS {
                        let bs = LONG_BAND_EDGES[b];
                        let be = LONG_BAND_EDGES[b + 1];
                        if bs >= itd_long_bin || rms_q[b] == 0 {
                            continue;
                        }
                        let cur_sq = sum_sq_f32(&spec[bs..be]);
                        if cur_sq > 1e-12 {
                            let tgt = dequantize_band_rms(rms_q[b]);
                            let tgt_sq = tgt * tgt * ((be - bs) as f32);
                            let g = (tgt_sq / cur_sq).sqrt().clamp(0.5, 2.0);
                            scale_f32(&mut spec[bs..be], g);
                        }
                    }
                }
            }
        }

        if ch >= 2 {
            let (left_s, right_s) = frame_specs.split_at_mut(1);
            let mid = &mut left_s[0];
            let side = &mut right_s[0];
            if shape == WindowShape::ShortEight {
                for sb in 0..SHORT_BLOCKS_PER_FRAME {
                    let lo = sb * SHORT_SAMPLES;
                    let hi = lo + SHORT_SAMPLES;
                    let sp = &sp_stack[sb * NUM_SHORT_BANDS..(sb + 1) * NUM_SHORT_BANDS];
                    decode_spatial_stereo(
                        &mut mid[lo..hi],
                        &mut side[lo..hi],
                        &SHORT_BAND_EDGES,
                        sp,
                        sample_rate,
                        (f_idx * 8 + sb) as u32,
                    );
                }
            } else {
                decode_spatial_stereo(
                    mid,
                    side,
                    &LONG_BAND_EDGES,
                    &sp_stack[..NUM_BANDS],
                    sample_rate,
                    f_idx as u32,
                );
            }
        }

        let start = f_idx.saturating_sub(ola_window_start_frame) * FRAME_SAMPLES;
        if start + 2 * FRAME_SAMPLES <= ola[0].len() {
            for c in 0..ch {
                float_imdct_overlap_add(
                    &frame_specs[c],
                    shape,
                    &mut ola[c][start..start + 2 * FRAME_SAMPLES],
                );
            }
        }
    }

    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_guards_both_byte_and_ratio_error() {
        // 100 bytes is exact. 90 is closer than 111 by bytes, but worse by ratio.
        assert!(accept_vbr_size(1000.0, 10.0, 111, 99));
        assert!(!accept_vbr_size(1000.0, 10.0, 111, 90));
        assert!(!accept_vbr_size(1000.0, 10.0, 99, 98));
        assert!(!accept_vbr_size(1000.0, 10.0, 100, 100));
    }
}
