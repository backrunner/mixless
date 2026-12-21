use crate::Analyzer;
use mixless_protocol::{estimate_key, StemAnalysis, StemKind, TrackAnalysis};

// Notes are ordered by onset, but a sustained note can outlive many later
// notes. Only discard a prefix when *all* of its notes have ended.
fn note_end_prefix(stems: &StemAnalysis) -> Vec<f32> {
    let mut latest = 0f32;
    stems
        .notes
        .iter()
        .map(|note| {
            latest = latest.max(note.end_sec);
            latest
        })
        .collect()
}

#[cfg(test)]
fn stem_pitch_chroma(
    stems: &StemAnalysis,
    note_ends: &[f32],
    start: f32,
    end: f32,
) -> Option<([f32; 12], f32, f32)> {
    let (mut f_hint, mut n_hint) = (0usize, 0usize);
    stem_pitch_chroma_hint(stems, note_ends, start, end, &mut f_hint, &mut n_hint)
}

fn stem_pitch_chroma_hint(
    stems: &StemAnalysis,
    note_ends: &[f32],
    start: f32,
    end: f32,
    frame_hint: &mut usize,
    note_hint: &mut usize,
) -> Option<([f32; 12], f32, f32)> {
    let mut first = (*frame_hint).min(stems.frames.len());
    if first > 0 && !(stems.frames[first - 1].end_sec <= start) {
        first = stems.frames.partition_point(|f| f.end_sec <= start);
    } else {
        while first < stems.frames.len() && stems.frames[first].end_sec <= start {
            first += 1;
        }
    }
    *frame_hint = first;
    let mut chroma = [0f32; 12];
    let mut pitched_energy = 0f32;
    let mut drum_energy = 0f32;
    let mut dur_sum = 0f32;
    for f in stems.frames[first..]
        .iter()
        .take_while(|f| f.start_sec < end)
    {
        let w = (f.end_sec.min(end) - f.start_sec.max(start)).max(0.);
        if w <= 0. {
            continue;
        }
        let bass = f.bass_rms.unwrap_or(0.);
        let pitched = f.power.as_ref().map_or(f.rms[0] + f.rms[2] + bass, |p| {
            p.rms[0] + p.rms[2] + p.rms[3] + p.rms[4]
        });
        pitched_energy += pitched * w;
        drum_energy += f.rms[1] * w;
        dur_sum += w;
        for (dst, &src) in chroma.iter_mut().zip(&f.note_chroma) {
            *dst += src * pitched.max(0.002) * w;
        }
    }
    let mut n_first = (*note_hint).min(note_ends.len());
    if n_first > 0 && !(note_ends[n_first - 1] <= start) {
        n_first = note_ends.partition_point(|&t| t <= start);
    } else {
        while n_first < note_ends.len() && note_ends[n_first] <= start {
            n_first += 1;
        }
    }
    *note_hint = n_first;
    for note in &stems.notes[n_first..] {
        if note.start_sec >= end {
            break;
        }
        if note.stem == StemKind::Drums {
            continue;
        }
        let ovl = (note.end_sec.min(end) - note.start_sec.max(start)).max(0.);
        if ovl <= 0. {
            continue;
        }
        let role_weight = match note.stem {
            StemKind::Bass => 1.35,
            StemKind::Instruments | StemKind::Keys => 1.0,
            StemKind::Vocals => 0.75,
            StemKind::Drums | StemKind::Sfx => 0.0,
        };
        chroma[note.midi as usize % 12] += note.confidence * ovl * role_weight * 0.25;
    }
    if dur_sum <= 0. {
        return None;
    }
    let sum: f32 = chroma.iter().sum();
    if sum > 1e-6 {
        for v in &mut chroma {
            *v /= sum;
        }
    }
    Some((chroma, pitched_energy / dur_sum, drum_energy / dur_sum))
}

/// Refine a single stem frame's vocal activity by rejecting instrumental bleed
/// (e.g. screaming rock guitar or bright synth lead leaking into the vocal stem)
/// when the instruments stem dominates and neither vocal transcription nor native
/// human-voice classification supports an articulated voice.
fn refined_frame_voice(
    stems: &StemAnalysis,
    idx: usize,
    native_voice: Option<f32>,
    has_vocal_note: bool,
) -> f32 {
    let f = &stems.frames[idx];
    let raw = f.vocal_activity.clamp(0., 1.);
    if raw <= 0.02 {
        return raw;
    }
    let v_rms = f.rms[0];
    let inst_rms = f.rms[2];
    if !has_vocal_note
        && inst_rms > v_rms * 3.6
        && native_voice.is_some_and(|nv| nv < 0.15)
        && f.band_db[0][2] > f.band_db[0][1] + 2.5
    {
        return (raw * 0.35).clamp(0., 1.);
    }
    if has_vocal_note && v_rms > 0.003 {
        return raw.max((raw * 0.75 + 0.22).min(1.));
    }
    raw
}

impl Analyzer {
    /// Publish complete, source-aligned model evidence. The original mixture
    /// spectrum and grid remain available; notes are not a replacement beat grid.
    pub fn apply_stems(analysis: &mut TrackAnalysis, stems: StemAnalysis) -> bool {
        if !stems.valid(analysis.duration_sec) {
            return false;
        }
        let note_ends = note_end_prefix(&stems);
        // Precompute which stem frames carry a transcribed vocal note in the
        // human singing pitch range (C2..=E6) to distinguish singing from bleed.
        let mut frame_has_vnote = vec![false; stems.frames.len()];
        for note in &stems.notes {
            if note.stem == StemKind::Vocals
                && (36..=88).contains(&note.midi)
                && note.confidence >= 0.35
            {
                let lo = stems
                    .frames
                    .partition_point(|f| f.end_sec <= note.start_sec);
                for (flag, f) in frame_has_vnote[lo..].iter_mut().zip(&stems.frames[lo..]) {
                    if f.start_sec >= note.end_sec {
                        break;
                    }
                    *flag = true;
                }
            }
        }

        // The separated drum level per bar. A mixture bass line can read as a
        // kick; when the drum stem itself has nearly left, the bar has no beat.
        let mut drum_cursor = 0usize;
        let drums: Vec<f32> = analysis
            .bars
            .iter()
            .map(|bar| {
                if drum_cursor > 0 && !(stems.frames[drum_cursor - 1].end_sec <= bar.start_sec) {
                    drum_cursor = stems.frames.partition_point(|f| f.end_sec <= bar.start_sec);
                } else {
                    while drum_cursor < stems.frames.len()
                        && stems.frames[drum_cursor].end_sec <= bar.start_sec
                    {
                        drum_cursor += 1;
                    }
                }
                let mut sum = 0f32;
                let mut count = 0usize;
                for f in stems.frames[drum_cursor..]
                    .iter()
                    .take_while(|f| f.start_sec < bar.end_sec)
                {
                    sum += f.rms[1];
                    count += 1;
                }
                sum / count.max(1) as f32
            })
            .collect();
        let mut sorted: Vec<f32> = drums.iter().copied().filter(|d| d.is_finite()).collect();
        let reference = if sorted.is_empty() {
            0.
        } else {
            let idx = (sorted.len() - 1) * 4 / 5;
            *sorted.select_nth_unstable_by(idx, f32::total_cmp).1
        };
        for (bar, drum) in analysis.bars.iter_mut().zip(&drums) {
            // Below a third of the track's usual kit the beat fades out with it.
            let presence = if reference > 0.001 {
                (drum / (reference * 0.33)).clamp(0., 1.)
            } else {
                1.
            };
            bar.kick_salience *= presence;
        }

        // Refine frame-level vocal scores with bleed rejection while preserving
        // native SoundAnalysis human-voice priors.
        let mut m_cursor = 0usize;
        let refined_voices: Vec<f32> = (0..stems.frames.len())
            .map(|idx| {
                let mid = 0.5 * (stems.frames[idx].start_sec + stems.frames[idx].end_sec);
                if m_cursor > 0 && !(analysis.moments[m_cursor - 1].end_sec <= mid) {
                    m_cursor = analysis.moments.partition_point(|m| m.end_sec <= mid);
                } else {
                    while m_cursor < analysis.moments.len()
                        && analysis.moments[m_cursor].end_sec <= mid
                    {
                        m_cursor += 1;
                    }
                }
                let native = analysis
                    .moments
                    .get(m_cursor)
                    .filter(|m| m.start_sec <= mid)
                    .and_then(|m| m.vocal_confidence);
                refined_frame_voice(&stems, idx, native, frame_has_vnote[idx])
            })
            .collect();

        let (mut bar_f_hint, mut bar_n_hint) = (0usize, 0usize);
        let mut bar_voices = Vec::new();
        for bar in &mut analysis.bars {
            let first =
                if bar_f_hint > 0 && !(stems.frames[bar_f_hint - 1].end_sec <= bar.start_sec) {
                    stems.frames.partition_point(|f| f.end_sec <= bar.start_sec)
                } else {
                    let mut i = bar_f_hint;
                    while i < stems.frames.len() && stems.frames[i].end_sec <= bar.start_sec {
                        i += 1;
                    }
                    i
                };
            bar_f_hint = first;
            let mut voice = 0.;
            let mut weight = 0.;
            let mut kick = 0.;
            let mut onset = 0.;
            let mut inst_sum = 0.;
            let mut drum_sum = 0.;
            bar_voices.clear();
            for (offset, frame) in stems.frames[first..]
                .iter()
                .take_while(|f| f.start_sec < bar.end_sec)
                .enumerate()
            {
                let w =
                    (frame.end_sec.min(bar.end_sec) - frame.start_sec.max(bar.start_sec)).max(0.);
                let rv = refined_voices[first + offset];
                voice += rv * w;
                bar_voices.push(rv);
                kick += frame.drum_low_onset * w;
                onset += f32::from(frame.onset[1] > 0.4);
                inst_sum += frame.rms[2] * w;
                drum_sum += frame.rms[1] * w;
                weight += w;
            }
            if weight >= (bar.end_sec - bar.start_sec) * 0.95 {
                let mean_voice = (voice / weight).clamp(0., 1.);
                // Preserve 250ms (5-frame) sustained vocal pickups and staccato
                // phrases so bar-level structure & anchor scoring never miss them.
                let win = 5.min(bar_voices.len());
                let sustained_peak = if win >= 3 {
                    bar_voices
                        .windows(win)
                        .map(|s| s.iter().sum::<f32>() / win as f32)
                        .fold(mean_voice, f32::max)
                } else {
                    mean_voice
                };
                let preserved_voice = if mean_voice < 0.34 && sustained_peak >= 0.55 {
                    // Keep sub-bar vocal pickups visible (~0.22..0.34) without
                    // promoting a mostly instrumental bar or brief chop above
                    // the 0.40 sung-section or 0.45 bar-phrase thresholds.
                    mean_voice.max((0.55 * mean_voice + 0.28 * sustained_peak).min(0.34))
                } else {
                    mean_voice
                };
                bar.vocal_confidence = Some(preserved_voice);
                bar.vocal_presence = preserved_voice;
                bar.kick_salience = (0.7 * bar.kick_salience
                    + 0.3 * (kick / weight * 5.).clamp(0., 1.))
                .clamp(0., 1.);
                bar.onset_density = 0.7 * bar.onset_density + 0.3 * onset / weight;
                if drum_sum < 0.002 * weight
                    && inst_sum > 0.004 * weight
                    && bar.kick_salience < 0.15
                {
                    bar.ambient_sustained = bar.ambient_sustained.max(0.45);
                }
            }
            // Fuse drum-free stem pitch chroma into bar chroma and recompute chord.
            if let Some((s_chroma, pitched_rms, drum_rms)) = stem_pitch_chroma_hint(
                &stems,
                &note_ends,
                bar.start_sec,
                bar.end_sec,
                &mut bar_f_hint,
                &mut bar_n_hint,
            ) {
                let s_sum: f32 = s_chroma.iter().sum();
                if pitched_rms < 0.10 * drum_rms && pitched_rms < 0.003 {
                    // Pure drum bar: suppress tuned-kick pitch illusions.
                    for c in &mut bar.chroma {
                        *c *= 0.15;
                    }
                    bar.chord = None;
                } else if s_sum > 0.5 {
                    let drum_ratio = (drum_rms / (pitched_rms + drum_rms + 1e-6)).clamp(0., 1.);
                    let w_stem = 0.38 + 0.37 * drum_ratio;
                    let orig_sum: f32 = bar.chroma.iter().sum::<f32>().max(1e-6);
                    let mut fused = [0f32; 12];
                    for i in 0..12 {
                        fused[i] =
                            (1. - w_stem) * (bar.chroma[i] / orig_sum) + w_stem * s_chroma[i];
                    }
                    bar.chroma = fused;
                    bar.chord = crate::features::bar_chord(&bar.chroma);
                }
            }
        }

        // Fuse drum-free stem note chroma into `tonal_frames` so local overlap
        // key matching and whole-track key confidence are no longer degraded by
        // loud kicks/snares during drops and rock choruses.
        let mut global_chroma = [0f32; 12];
        let mut global_weight = 0f32;
        let (mut tf_f_hint, mut tf_n_hint) = (0usize, 0usize);
        for tf in &mut analysis.tonal_frames {
            if let Some((s_chroma, pitched_rms, drum_rms)) = stem_pitch_chroma_hint(
                &stems,
                &note_ends,
                tf.start_sec,
                tf.end_sec,
                &mut tf_f_hint,
                &mut tf_n_hint,
            ) {
                let s_sum: f32 = s_chroma.iter().sum();
                if pitched_rms < 0.08 * drum_rms && pitched_rms < 0.0025 {
                    tf.chroma = [0.; 12];
                    continue;
                }
                if s_sum > 0.5 {
                    let drum_ratio = (drum_rms / (pitched_rms + drum_rms + 1e-6)).clamp(0., 1.);
                    let w_stem = 0.35 + 0.40 * drum_ratio;
                    let orig_sum: f32 = tf.chroma.iter().sum::<f32>().max(1e-6);
                    for i in 0..12 {
                        tf.chroma[i] =
                            (1. - w_stem) * (tf.chroma[i] / orig_sum) + w_stem * s_chroma[i];
                    }
                }
                let sum: f32 = tf.chroma.iter().sum();
                if sum > 1e-6 {
                    let w = pitched_rms.sqrt().clamp(0.1, 1.0);
                    for i in 0..12 {
                        tf.chroma[i] /= sum;
                        global_chroma[i] += tf.chroma[i] * w;
                    }
                    global_weight += w;
                }
            }
        }

        let mut sf_cursor = 0usize;
        for moment in &mut analysis.moments {
            let mid = (moment.start_sec + moment.end_sec) * 0.5;
            if sf_cursor > 0 && !(stems.frames[sf_cursor - 1].end_sec <= mid) {
                sf_cursor = stems.frames.partition_point(|f| f.end_sec <= mid);
            } else {
                while sf_cursor < stems.frames.len() && stems.frames[sf_cursor].end_sec <= mid {
                    sf_cursor += 1;
                }
            }
            if sf_cursor < stems.frames.len() && stems.frames[sf_cursor].start_sec <= mid {
                moment.vocal_confidence = Some(refined_voices[sf_cursor]);
            }
        }

        analysis.stems = Some(stems);
        (analysis.sections, analysis.phrase_boundaries) =
            crate::structure::detect(&mut analysis.bars, &analysis.tempo.downbeats);

        // Update section-level `bar.local_key` and refresh global key confidence
        // from the drum-free tonal frames when they improve harmonic certainty.
        let sections_copy = analysis.sections.clone();
        for sec in &sections_copy {
            if sec.label == mixless_protocol::SectionLabel::Silence {
                continue;
            }
            let (_, cam, conf) =
                mixless_protocol::local_tonality(analysis, sec.start_sec, sec.end_sec);
            if conf >= 0.30 {
                for bar in &mut analysis.bars {
                    if bar.start_sec >= sec.start_sec - 0.02 && bar.end_sec <= sec.end_sec + 0.02 {
                        bar.local_key = cam.clone();
                    }
                }
            }
        }
        if global_weight > 1.0 {
            let (new_key, new_cam, raw_conf) = estimate_key(&global_chroma);
            let windows = mixless_protocol::tonal_windows(analysis, 0., analysis.duration_sec);
            if !windows.is_empty() {
                let agree = windows
                    .iter()
                    .filter(|w| w.profile.coverage > 0.25)
                    .map(|w| {
                        let top = w.profile.candidates.first().map(|c| c.camelot.as_str());
                        match (top, new_cam.as_deref()) {
                            (Some(a), Some(b)) if a == b => 1.0,
                            (Some(a), Some(b))
                                if a.len() >= 2
                                    && b.len() >= 2
                                    && a[..a.len() - 1] == b[..b.len() - 1] =>
                            {
                                0.85
                            }
                            _ => 0.0,
                        }
                    })
                    .sum::<f32>()
                    / windows
                        .iter()
                        .filter(|w| w.profile.coverage > 0.25)
                        .count()
                        .max(1) as f32;
                let stem_conf = (raw_conf * (0.45 + 0.55 * agree)).clamp(0., 1.);
                if stem_conf >= analysis.key_confidence * 0.95 {
                    analysis.key = new_key;
                    analysis.camelot = new_cam;
                    analysis.key_confidence = stem_conf.max(analysis.key_confidence);
                }
            }
        }
        analysis.mix_regions = crate::regions::detect(analysis);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{StemFrame, StemNote};

    #[test]
    fn sustained_pitch_survives_nested_notes_and_stops_at_its_end() {
        let note = |start_sec, end_sec, midi| StemNote {
            stem: StemKind::Instruments,
            start_sec,
            end_sec,
            midi,
            confidence: 1.,
        };
        let stems = StemAnalysis {
            version: 2,
            separator_sha256: String::new(),
            notes_sha256: String::new(),
            duration_sec: 5.,
            residual_rms: 0.,
            frames: vec![StemFrame {
                end_sec: 5.,
                rms: [0., 0., 0.1],
                ..Default::default()
            }],
            notes: vec![note(0., 4., 60), note(1., 2., 62), note(3., 3.5, 64)],
        };
        assert!(stems.valid(5.));
        let note_ends = note_end_prefix(&stems);
        let at = |start, end| stem_pitch_chroma(&stems, &note_ends, start, end).unwrap().0;
        assert_eq!(at(2.5, 3.)[0], 1.);
        assert_eq!(at(3., 3.5)[4], 0.5);
        assert_eq!(at(4., 5.), [0.; 12]);
    }
}
