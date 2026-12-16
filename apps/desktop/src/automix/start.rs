//! Start a playlist, resume a paused deck, or recover from EOF with a
//! waveform-aware, beat-scaled level ride. Progress follows rendered source
//! frames, so a delayed callback cannot skip the entrance. Engine smoothing
//! handles the 100 Hz host control updates.
use super::*;
use std::sync::atomic::AtomicU32;

/// The opening LPF runs on the host before the engine has a plan. The UI
/// holds only a weak reference so every exit from fade_in retires the label.
pub(crate) struct OpeningFilter {
    deck: DeckId,
    track: TrackId,
    amount: AtomicU32,
}

impl OpeningFilter {
    pub(crate) fn annotate(&self, snapshot: &mut mixless_protocol::EngineSnapshot) {
        let d = snapshot.deck(self.deck);
        let amount = f32::from_bits(self.amount.load(Ordering::Acquire));
        if d.playing
            && d.track_id == Some(self.track)
            && d.filter_amount < -0.001
            && (d.filter_amount - amount).abs() <= 0.0021
        {
            snapshot.automix_fx[self.deck.index()].filter = true;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FadeInPlan {
    pub start_fader: f32,
    pub duration_sec: f32,
    pub curve_power: f32,
    pub filter_amount: f32,
}

fn local_bpm(tempo: &mixless_protocol::TempoMap, seconds: f32) -> f32 {
    let beat = if tempo.beats.len() >= 2 {
        let i = tempo
            .beats
            .partition_point(|&t| t <= seconds)
            .saturating_sub(1)
            .min(tempo.beats.len() - 2);
        let period = (tempo.beats[i + 1] - tempo.beats[i]).max(1e-4);
        i as f32 + ((seconds - tempo.beats[i]) / period).clamp(0., 1.)
    } else {
        0.
    };
    let seg = tempo.bpm_at_beat(beat);
    if seg.is_finite() && seg > 0. {
        seg.clamp(30., 400.)
    } else if tempo.global_bpm.is_finite() && tempo.global_bpm > 0. {
        tempo.global_bpm.clamp(30., 400.)
    } else {
        120.
    }
}

fn slice_for_window(len: usize, duration_sec: f32, start: f32, end: f32) -> Option<(usize, usize)> {
    if len == 0 || !duration_sec.is_finite() || duration_sec <= 0. || end <= start {
        return None;
    }
    let scale = len as f32 / duration_sec;
    let lo = ((start.max(0.) * scale).floor() as usize).min(len.saturating_sub(1));
    let hi = ((end.min(duration_sec) * scale).ceil() as usize).clamp(lo + 1, len);
    Some((lo, hi))
}

fn percentile_nonzero(values: &[u8], q: f32) -> f32 {
    let mut nonzero: Vec<u8> = values.iter().copied().filter(|&v| v > 0).collect();
    if nonzero.is_empty() {
        return 0.;
    }
    nonzero.sort_unstable();
    let idx = ((nonzero.len() - 1) as f32 * q.clamp(0., 1.)).round() as usize;
    nonzero[idx] as f32 / 255.
}

fn window_mean(values: &[u8], duration_sec: f32, start: f32, end: f32) -> f32 {
    let Some((lo, hi)) = slice_for_window(values.len(), duration_sec, start, end) else {
        return 0.;
    };
    let slice = &values[lo..hi];
    let sum: u64 = slice.iter().map(|&v| v as u64).sum();
    sum as f32 / (slice.len().max(1) as f32 * 255.)
}

fn window_percentile(values: &[u8], duration_sec: f32, start: f32, end: f32, q: f32) -> f32 {
    let Some((lo, hi)) = slice_for_window(values.len(), duration_sec, start, end) else {
        return 0.;
    };
    let mut slice = values[lo..hi].to_vec();
    slice.sort_unstable();
    let idx = ((slice.len() - 1) as f32 * q.clamp(0., 1.)).round() as usize;
    slice[idx] as f32 / 255.
}

/// Measure opening energy directly from the track waveform so hot/mid-track
/// starts receive a smooth DJ fade-in while natural quiet intros are left intact.
pub(super) fn fade_in_plan(track: &crate::analysis::PreparedTrack, start_sec: f32) -> FadeInPlan {
    let duration_total = track.analysis.duration_sec.max(track.wave.duration_sec);
    let remaining = (duration_total - start_sec).max(0.01);
    let bpm = local_bpm(&track.analysis.tempo, start_sec);
    let beat_sec = 60. / bpm;
    let early_win = beat_sec.clamp(0.35, 0.75);
    let follow_win = (beat_sec * 4.).clamp(1.2, 3.0);

    let wave = &track.wave;
    let env = if !wave.rms.is_empty() {
        &wave.rms
    } else {
        &wave.peak
    };
    let (rms_ratio, peak_ratio, follow_ratio, early_peak) = if !env.is_empty()
        && wave.duration_sec > 0.
    {
        let body_level = percentile_nonzero(env, 0.85).max(0.05);
        let peak_src = if !wave.peak.is_empty() {
            &wave.peak
        } else {
            env
        };
        let body_peak = percentile_nonzero(peak_src, 0.85).max(0.05);
        let early_rms = window_mean(env, wave.duration_sec, start_sec, start_sec + early_win);
        let early_pk = window_percentile(
            peak_src,
            wave.duration_sec,
            start_sec,
            start_sec + early_win,
            0.90,
        );
        let follow_rms = window_mean(
            env,
            wave.duration_sec,
            start_sec + early_win,
            start_sec + follow_win,
        );
        (
            (early_rms / body_level).clamp(0., 1.5),
            (early_pk / body_peak).clamp(0., 1.5),
            (follow_rms / body_level).clamp(0., 1.5),
            early_pk,
        )
    } else {
        // Fallback when waveform columns are unavailable: use bar RMS.
        let mut rms_vals: Vec<f32> = track
            .analysis
            .bars
            .iter()
            .map(|b| b.rms)
            .filter(|r| r.is_finite() && *r > 0.)
            .collect();
        if rms_vals.is_empty() {
            (1., 1., 1., 1.)
        } else {
            rms_vals.sort_by(f32::total_cmp);
            let body = rms_vals[((rms_vals.len() - 1) as f32 * 0.85).round() as usize].max(1e-4);
            let cur = track
                .analysis
                .bars
                .iter()
                .find(|b| start_sec >= b.start_sec && start_sec < b.end_sec)
                .map_or(body, |b| b.rms);
            let ratio = (cur / body).clamp(0., 1.5);
            (ratio, ratio, ratio, ratio)
        }
    };

    let hotness = rms_ratio.max(peak_ratio * 0.75);
    let natural_ramp = rms_ratio < 0.25 && peak_ratio < 0.40 && follow_ratio > rms_ratio * 1.4;

    let bar = track
        .analysis
        .bars
        .iter()
        .find(|b| start_sec >= b.start_sec && start_sec < b.end_sec);

    let mut plan = if hotness < 0.16 || (natural_ramp && hotness < 0.25) {
        if early_peak < 0.04 {
            FadeInPlan {
                start_fader: 1.,
                duration_sec: 0.,
                curve_power: 1.,
                filter_amount: 0.,
            }
        } else {
            FadeInPlan {
                start_fader: 0.35,
                duration_sec: (beat_sec * 0.6).clamp(0.20, 0.50),
                curve_power: 1.2,
                filter_amount: 0.,
            }
        }
    } else if hotness < 0.55 {
        let alpha = ((hotness - 0.16) / (0.55 - 0.16)).clamp(0., 1.);
        let beats = 2.0 + 2.5 * alpha;
        FadeInPlan {
            start_fader: 0.,
            duration_sec: (beat_sec * beats).clamp(0.65, 2.6),
            curve_power: 1.35 + 0.35 * alpha,
            filter_amount: 0.,
        }
    } else {
        let alpha = ((hotness - 0.55) / 0.45).clamp(0., 1.);
        let beats = 4.5 + 3.5 * alpha;
        // Leave an exposed voice clear; a percussive entrance can open a gentle LPF.
        let filter = if bar.is_some_and(|b| b.vocal_presence < 0.3 && b.kick_salience > 0.4) {
            -0.28
        } else {
            0.
        };
        FadeInPlan {
            start_fader: 0.,
            duration_sec: (beat_sec * beats).clamp(1.6, 4.0),
            curve_power: 1.75,
            filter_amount: filter,
        }
    };

    plan.duration_sec = plan.duration_sec.min(remaining * 0.25);
    if plan.duration_sec < 0.05 {
        plan.duration_sec = 0.;
        plan.start_fader = 1.;
        plan.filter_amount = 0.;
    }
    plan
}

pub(super) fn fade_in(
    core: &AppCore,
    deck: DeckId,
    track: &crate::analysis::PreparedTrack,
    resume_frame: Option<u64>,
    active: impl Fn() -> bool,
    tx: &Sender<AutomixMsg>,
) -> Result<f32, String> {
    let id = track.track.id;
    let sr = track.analysis.sample_rate.max(1) as f32;
    let max_frame = ((track.analysis.duration_sec * sr) as u64).saturating_sub(1);
    let (frame, should_seek) = match resume_frame {
        Some(pos) => (pos.min(max_frame), false),
        None => (cue_frame(core, track)?.min(max_frame), true),
    };
    let seconds = frame as f32 / sr;
    let plan = fade_in_plan(track, seconds);
    let mut before_frame = 0u64;
    guarded(core, &active, || {
        before_frame = core.engine.snapshot().deck(deck).frame;
        command(
            core,
            Command::SetCrossfader {
                value: if deck == DeckId::A { -1. } else { 1. },
            },
        )?;
        command(core, Command::SetXfReverse { on: false })?;
        command(
            core,
            Command::SetChannelFader {
                deck,
                value: plan.start_fader,
            },
        )?;
        command(
            core,
            Command::SetChannelFilter {
                deck,
                amount: plan.filter_amount,
            },
        )?;
        if should_seek {
            core.engine
                .cue_loaded_track(deck, id, frame)
                .map_err(|e| e.to_string())?;
        }
        command(core, Command::PlayPause { deck })
    })?;
    let _ = tx.send(AutomixMsg::Status(format!(
        "Starting {}",
        track.track.title
    )));
    if plan.duration_sec <= 0. || plan.start_fader >= 0.999 {
        return Ok(seconds);
    }
    let opening_filter = (plan.filter_amount != 0.).then(|| {
        let filter = Arc::new(OpeningFilter {
            deck,
            track: id,
            amount: AtomicU32::new(plan.filter_amount.to_bits()),
        });
        let _ = tx.send(AutomixMsg::OpeningFilter(Arc::downgrade(&filter)));
        filter
    });
    // A pending backward seek is consumed by the next callback; wait until the
    // playhead has actually moved to `frame` so a stale pre-seek position cannot
    // jump the fade straight to full volume.
    let stale_guard = (sr * 0.1) as u64;
    let mut arrived = !should_seek || before_frame <= frame + stale_guard;
    let mut last = -1.;
    while active() {
        let d = core.engine.snapshot().deck(deck).clone();
        if d.track_id != Some(id) || !d.playing {
            return Ok(seconds);
        }
        if !arrived {
            if d.frame >= frame && d.frame < before_frame {
                arrived = true;
            } else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        }
        let t = (d.frame.saturating_sub(frame) as f32 / sr / plan.duration_sec).clamp(0., 1.);
        if t > last {
            let s = t * t * t * (10. + t * (-15. + 6. * t));
            let ease = s.powf(plan.curve_power);
            let fader = plan.start_fader + (1. - plan.start_fader) * ease;
            guarded(core, &active, || {
                command(core, Command::SetChannelFader { deck, value: fader })?;
                let amount = plan.filter_amount * (1. - ease);
                command(core, Command::SetChannelFilter { deck, amount })?;
                if let Some(filter) = &opening_filter {
                    filter.amount.store(amount.to_bits(), Ordering::Release);
                }
                Ok(())
            })?;
            last = t;
        }
        if t >= 1. {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_filter_only_matches_the_playing_source_and_its_own_control() {
        let mut snapshot = mixless_protocol::EngineSnapshot::default();
        let filter = OpeningFilter {
            deck: DeckId::B,
            track: TrackId(7),
            amount: AtomicU32::new((-0.277f32).to_bits()),
        };
        for (id, playing, amount, expected) in [
            (7, true, -0.278, true),
            (7, false, -0.278, false),
            (8, true, -0.278, false),
            (7, true, -0.41, false),
            (7, true, 0., false),
        ] {
            snapshot.automix_fx = Default::default();
            let b = &mut snapshot.decks[1];
            b.track_id = Some(TrackId(id));
            b.playing = playing;
            b.filter_amount = amount;
            filter.annotate(&mut snapshot);
            assert_eq!(snapshot.automix_fx[1].filter, expected);
            assert!(!snapshot.automix_fx[0].filter);
        }
    }
}
