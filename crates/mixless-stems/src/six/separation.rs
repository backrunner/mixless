//! Six dry mixer sources from one joint DeFormer pass per overlapping window.
//! Uses a 25% base overlap (3 s hop, raised-cosine Tukey taper) and dynamically
//! inserts a centered bridge window whenever two adjacent predictions disagree
//! inside their 1 s overlap zone.
use super::{
    spectral::{self, Framer, FRAMES},
    Inference, Stems,
};
use crate::{check, Error, Progress, Result};
use std::{
    collections::VecDeque,
    f32::consts::{PI, TAU},
};

const COARSE_HOP: usize = FRAMES * 3 / 4; // 3.0 s hop -> 25% overlap (1.0 s)
const COARSE_OVERLAP: usize = FRAMES - COARSE_HOP; // 1.0 s = 44100 frames
const BRIDGE_REL_THRESHOLD: f64 = 0.06;
const BRIDGE_ABS_THRESHOLD: f64 = 0.008;

fn windows(total: usize) -> Vec<usize> {
    let last = total.saturating_sub(FRAMES);
    let mut starts: Vec<_> = (0..=last).step_by(COARSE_HOP).collect();
    if starts.last() != Some(&last) {
        starts.push(last);
    }
    starts
}

/// Raised-cosine Tukey taper matched to `COARSE_OVERLAP`: flat 1.0 over the
/// interior 2 s and exact COLA crossfade across the 1 s overlap region.
fn tukey_window() -> Vec<f32> {
    let mut w = vec![1.0f32; FRAMES];
    for i in 0..COARSE_OVERLAP {
        let ramp = (0.5 - 0.5 * (PI * i as f32 / COARSE_OVERLAP as f32).cos()).max(1e-4);
        w[i] = ramp;
        w[FRAMES - 1 - i] = ramp;
    }
    w
}

/// Center-peaked Hann-squared weight for dynamically inserted bridge windows so
/// their center cleanly dominates noisy seam edges while tapering smoothly to 0.
fn bridge_window() -> Vec<f32> {
    (0..FRAMES)
        .map(|i| {
            let h = 0.5 - 0.5 * (i as f32 * TAU / FRAMES as f32).cos();
            (3.0 * h * h).max(1e-4)
        })
        .collect()
}

/// Extract the 5 independent mixer lanes (vocals, drums, bass, piano+keys, sfx)
/// for frame range `from..to` within a synthesized 6-head DeFormer window.
fn pack_five_slice(waves: &[Vec<f32>], from: usize, to: usize) -> Vec<f32> {
    let len = (to - from) * 2;
    let mut out = Vec::with_capacity(5 * len);
    out.extend_from_slice(&waves[2][2 * from..2 * to]); // vocals
    out.extend_from_slice(&waves[0][2 * from..2 * to]); // drums
    out.extend_from_slice(&waves[1][2 * from..2 * to]); // bass
    for i in (2 * from)..(2 * to) {
        out.push(waves[3][i] + waves[4][i]); // piano + keys
    }
    out.extend_from_slice(&waves[5][2 * from..2 * to]); // sfx
    out
}

/// Measure 5-lane RMS disagreement between the previous coarse window's tail
/// and the current coarse window's head over their shared `ov_frames` overlap.
/// Weights each frame by `sin^2(pi * (f + 0.5) / ov_frames)` (`4 * w * (1 - w)`
/// of the raised-cosine Tukey crossfade) without allocating a temporary copy,
/// focusing on the audible crossfade interior rather than faded-out STFT edges.
fn seam_disagreement(prev_tail: &[f32], curr_waves: &[Vec<f32>], mix_ov: &[f32]) -> (f64, f64) {
    let ov_samples = mix_ov.len();
    if ov_samples == 0 || prev_tail.len() != 5 * ov_samples || curr_waves.len() < 6 {
        return (0.0, 0.0);
    }
    let ov_frames = ov_samples / 2;
    let inv_ov = std::f64::consts::PI / ov_frames as f64;
    let mut diff_sq = 0.0f64;
    let mut mix_sq = 0.0f64;
    let mut weight_sum = 0.0f64;

    let p_voc = &prev_tail[0..ov_samples];
    let p_drm = &prev_tail[ov_samples..2 * ov_samples];
    let p_bas = &prev_tail[2 * ov_samples..3 * ov_samples];
    let p_key = &prev_tail[3 * ov_samples..4 * ov_samples];
    let p_sfx = &prev_tail[4 * ov_samples..5 * ov_samples];

    let c_drm = &curr_waves[0][..ov_samples];
    let c_bas = &curr_waves[1][..ov_samples];
    let c_voc = &curr_waves[2][..ov_samples];
    let c_pno = &curr_waves[3][..ov_samples];
    let c_key = &curr_waves[4][..ov_samples];
    let c_sfx = &curr_waves[5][..ov_samples];

    for f in 0..ov_frames {
        let s = ((f as f64 + 0.5) * inv_ov).sin();
        let w = s * s;
        weight_sum += w;
        let i0 = 2 * f;
        let i1 = i0 + 1;
        let mut frame_diff = 0.0f64;
        for ch in [i0, i1] {
            let dv = f64::from(p_voc[ch]) - f64::from(c_voc[ch]);
            let dd = f64::from(p_drm[ch]) - f64::from(c_drm[ch]);
            let db = f64::from(p_bas[ch]) - f64::from(c_bas[ch]);
            let dk = f64::from(p_key[ch]) - f64::from(c_pno[ch] + c_key[ch]);
            let ds = f64::from(p_sfx[ch]) - f64::from(c_sfx[ch]);
            frame_diff += dv * dv + dd * dd + db * db + dk * dk + ds * ds;
            let mx = f64::from(mix_ov[ch]);
            mix_sq += w * mx * mx;
        }
        diff_sq += w * frame_diff;
    }
    if weight_sum <= 0.0 {
        return (0.0, 0.0);
    }
    let dis_rms = (diff_sq / (10.0 * weight_sum)).sqrt();
    let mix_rms = (mix_sq / (2.0 * weight_sum)).sqrt();
    (dis_rms, dis_rms / (mix_rms + 1e-6))
}

fn needs_bridge(dis_rms: f64, dis_rel: f64) -> bool {
    dis_rel > BRIDGE_REL_THRESHOLD || dis_rms > BRIDGE_ABS_THRESHOLD
}

struct WindowJob {
    start: usize,
    bridge: bool,
}

impl Inference {
    pub fn separate(
        &mut self,
        input: &[f32],
        sr: u32,
        progress: &mut impl FnMut(Progress),
        active: &impl Fn() -> bool,
    ) -> Result<Stems> {
        if sr == 0
            || input.is_empty()
            || !input.len().is_multiple_of(2)
            || !spectral::all_finite(input)
            || input.len() as u64 > crate::storage::MAX_FRAMES * 2 * sr as u64 / 44100
        {
            return Err(Error::Model("Invalid stereo audio for separation".into()));
        }
        check(active)?;
        let mix = crate::resample::convert(input, 2, sr, 44100);
        let total = mix.len() / 2;
        if total == 0 {
            return Err(Error::Model("Empty stereo audio".into()));
        }
        let last = total.saturating_sub(FRAMES);
        let coarse = windows(total);
        let base_weights = tukey_window();
        let bridge_weights = bridge_window();
        let mut norm = vec![0.; total];
        let mut audio: [Vec<f32>; 6] = std::array::from_fn(|i| {
            if i == 2 {
                Vec::new()
            } else {
                vec![0.; mix.len()]
            }
        });
        let mut framer = Framer::new();

        let mut scheduled: Vec<usize> = coarse.clone();
        let mut queue: VecDeque<WindowJob> = coarse
            .iter()
            .map(|&start| WindowJob {
                start,
                bridge: false,
            })
            .collect();

        // Pipeline CPU STFT/ISTFT with GPU inference: keep at most one next
        // window queued so the GPU never stalls waiting for spectral framing.
        let mut next_pending = {
            let first = queue.pop_front().expect("at least one window");
            let count = (total - first.start).min(FRAMES);
            let x = framer.analyze(&mix[2 * first.start..2 * (first.start + count)], active)?;
            Some((first, self.separator.submit(x, active)?))
        };

        let mut done = 0usize;
        let mut last_pct = 0u8;
        let mut prev_coarse: Option<(usize, Vec<f32>)> = None;

        while let Some((job, pending)) = next_pending.take() {
            check(active)?;
            let total_known = done + 1 + queue.len();
            let pct = ((done * 100) / total_known).min(99) as u8;
            if pct > last_pct || done == 0 {
                last_pct = pct;
                progress(Progress::Separating(last_pct));
            }

            // Pre-analyze and queue the next window while the GPU runs this one.
            if let Some(next_job) = queue.pop_front() {
                let next_count = (total - next_job.start).min(FRAMES);
                let next_x = framer.analyze(
                    &mix[2 * next_job.start..2 * (next_job.start + next_count)],
                    active,
                )?;
                next_pending = Some((next_job, self.separator.submit(next_x, active)?));
            }

            let y = self.separator.finish(pending, active)?;
            if y.len() != 6 * spectral::SPECTRUM {
                return Err(Error::Model("Incomplete DeFormer prediction".into()));
            }
            // Synthesize all six stems in parallel while the GPU starts the next window.
            // The decoder returns drums, bass, vocals, piano, keys and SFX.
            // Sum both keyboard sources before any control or analysis.
            let count = (total - job.start).min(FRAMES);
            check(active)?;
            let waves = framer.synthesize_six(y.as_chunks::<{ spectral::SPECTRUM }>().0)?;
            check(active)?;

            if !job.bridge {
                // Check live disagreement against the previous coarse window's overlap tail.
                if let Some((prev_start, prev_tail)) = prev_coarse.take() {
                    let ov_frames = (prev_start + FRAMES).saturating_sub(job.start).min(count);
                    if ov_frames > 0 && ov_frames < FRAMES / 2 {
                        let mix_ov = &mix[2 * job.start..2 * (job.start + ov_frames)];
                        let (dis_rms, dis_rel) = seam_disagreement(&prev_tail, &waves, mix_ov);
                        if needs_bridge(dis_rms, dis_rel) {
                            let mid = job.start + ov_frames / 2;
                            let br_start = mid.saturating_sub(FRAMES / 2).min(last);
                            if !scheduled.contains(&br_start) {
                                scheduled.push(br_start);
                                queue.push_back(WindowJob {
                                    start: br_start,
                                    bridge: true,
                                });
                            }
                        }
                    }
                }
                // Retain only the overlap slice needed by the next coarse window (if any).
                let next_coarse_start = next_pending
                    .as_ref()
                    .filter(|(j, _)| !j.bridge)
                    .map(|(j, _)| j.start)
                    .or_else(|| queue.iter().find(|j| !j.bridge).map(|j| j.start));
                if let Some(next_start) = next_coarse_start {
                    let ov_frames = (job.start + FRAMES).saturating_sub(next_start).min(count);
                    if ov_frames > 0 && ov_frames < FRAMES / 2 {
                        let from = next_start - job.start;
                        prev_coarse =
                            Some((job.start, pack_five_slice(&waves, from, from + ov_frames)));
                    }
                }
                // If this was the last coarse window and a bridge was just queued, submit it now.
                if next_pending.is_none() {
                    if let Some(next_job) = queue.pop_front() {
                        let next_count = (total - next_job.start).min(FRAMES);
                        let next_x = framer.analyze(
                            &mix[2 * next_job.start..2 * (next_job.start + next_count)],
                            active,
                        )?;
                        next_pending = Some((next_job, self.separator.submit(next_x, active)?));
                    }
                }
            }

            let weights = if job.bridge {
                &bridge_weights
            } else {
                &base_weights
            };
            for (wave, lane) in waves.iter().zip([1, 3, 0, 4, 4, 5]) {
                let dst = &mut audio[lane][2 * job.start..2 * (job.start + count)];
                for ((frame, pcm), w) in dst
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(wave.as_chunks::<2>().0)
                    .zip(weights)
                {
                    frame[0] += pcm[0] * w;
                    frame[1] += pcm[1] * w;
                }
            }
            for (n, w) in norm[job.start..job.start + count].iter_mut().zip(weights) {
                *n += w
            }
            done += 1;
        }
        check(active)?;
        let stems = finish(mix, audio, &norm)?;
        progress(Progress::Separating(100));
        Ok(stems)
    }
}

fn finish(mut mix: Vec<f32>, mut audio: [Vec<f32>; 6], norm: &[f32]) -> Result<Stems> {
    // Other is a residual, including guitars and any cancellation terms.
    // Measure reconstruction roundoff here, not separation quality (cSDR).
    let mut error = 0.;
    for (i, dry) in mix.iter_mut().enumerate() {
        let mut sum = 0.;
        let scale = norm[i / 2].recip();
        for lane in [0, 1, 3, 4, 5] {
            let sample = &mut audio[lane][i];
            *sample *= scale;
            sum += *sample;
        }
        let other = *dry - sum;
        if !other.is_finite() {
            return Err(Error::Model("Non-finite DeFormer prediction".into()));
        }
        error += f64::from(*dry - (sum + other)).powi(2);
        *dry = other;
    }
    let residual_rms = (error / mix.len() as f64).sqrt() as f32;
    audio[2] = mix;
    Ok(Stems {
        audio,
        residual_rms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn padded_short_and_flush_final_windows_are_covered() {
        for n in [
            1,
            FRAMES - 1,
            FRAMES,
            FRAMES + 1,
            44100 * 5,
            44100 * 6,
            44100 * 301,
        ] {
            let starts = windows(n);
            assert_eq!(starts[0], 0);
            assert_eq!(*starts.last().unwrap() + FRAMES, n.max(FRAMES));
            assert!(starts
                .windows(2)
                .all(|p| (1..=COARSE_HOP).contains(&(p[1] - p[0]))));
        }
        assert_eq!(windows(300 * 44100).len(), 100);
        let w = tukey_window();
        assert!(w.iter().all(|v| *v >= 1e-4));
        // Exact COLA across the 25% overlap region.
        for i in 1..(COARSE_OVERLAP - 1) {
            assert!(((w[i] + w[COARSE_HOP + i]) - 1.0).abs() < 1e-3);
        }
        assert!(bridge_window().iter().all(|v| *v >= 1e-4));
    }
    #[test]
    fn seam_disagreement_triggers_bridge_only_on_divergent_overlap() {
        let ov_frames = 128;
        let mix = vec![0.2f32; ov_frames * 2];
        let a: [Vec<f32>; 6] = std::array::from_fn(|k| vec![0.05 * (k + 1) as f32; ov_frames * 2]);
        let tail = pack_five_slice(&a, 0, ov_frames);
        let (rms0, rel0) = seam_disagreement(&tail, &a, &mix);
        assert_eq!(rms0, 0.0);
        assert!(!needs_bridge(rms0, rel0));

        let mut b = a.clone();
        b[0].fill(-0.15);
        let (rms1, rel1) = seam_disagreement(&tail, &b, &mix);
        assert!(rms1 > BRIDGE_ABS_THRESHOLD);
        assert!(needs_bridge(rms1, rel1));

        // Counterexample: boundary-only reflect-padding spike at outer Tukey
        // taper edges (faded to ~0 in output) must not trigger a false bridge,
        // whereas the same spike energy in the audible crossfade center must.
        let mut edge_only = a.clone();
        for f in 0..4 {
            edge_only[0][2 * f] = 0.25;
            edge_only[0][2 * (ov_frames - 1 - f)] = 0.25;
        }
        let (edge_rms, edge_rel) = seam_disagreement(&tail, &edge_only, &mix);
        assert!(
            !needs_bridge(edge_rms, edge_rel),
            "edge_rms={edge_rms}, edge_rel={edge_rel}"
        );

        let mut center_spike = a.clone();
        let mid = ov_frames / 2;
        for f in (mid - 4)..(mid + 4) {
            center_spike[0][2 * f] = 0.25;
        }
        let (ctr_rms, ctr_rel) = seam_disagreement(&tail, &center_spike, &mix);
        assert!(
            needs_bridge(ctr_rms, ctr_rel),
            "ctr_rms={ctr_rms}, ctr_rel={ctr_rel}"
        );
    }
    #[test]
    fn both_mixer_groupings_reconstruct_the_same_signal() {
        let mix = vec![0.14, 0.78, -0.2, 0.4];
        let audio = std::array::from_fn(|i| vec![0.012 * (i + 1) as f32; 4]);
        let s = finish(mix.clone(), audio, &[0.5, 1.]).unwrap();
        for (i, dry) in mix.into_iter().enumerate() {
            let instruments = s.audio[2][i] + s.audio[4][i] + s.audio[5][i];
            assert!(
                (dry - s.audio[0][i] - s.audio[1][i] - s.audio[3][i] - instruments).abs() < 1e-6
            );
        }
        assert!(s.residual_rms < 1e-6);
    }
}
