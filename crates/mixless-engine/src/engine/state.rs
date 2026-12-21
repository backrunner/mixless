//! Deck control defaults, playhead access and UI snapshot construction.

use super::*;

impl DeckSlot {
    pub(super) fn tone_offset(&self, index: usize, active: bool) -> f32 {
        if active {
            self.automix_tone_centi[index].load(Ordering::Relaxed) as f32 / 100.
        } else {
            0.
        }
    }

    // Only the loudness overlay is shared. The planner and the rack
    // retain independent faders for Other, Keys and SFX.
    fn stem_trim(&self, index: usize, active: bool) -> f32 {
        db_to_lin(self.tone_offset(if index < 4 { index + 3 } else { 5 }, active))
    }

    pub(super) fn effective_stem(&self, index: usize, active: bool) -> f32 {
        (self.stem_gain[index].load(Ordering::Relaxed) as f32 / 1000.
            * self.stem_trim(index, active))
        .min(1.)
    }

    pub(super) fn effective_stem_stretched(&self, index: usize, active: bool) -> f32 {
        if self.stem_stretch_active.load(Ordering::Acquire) {
            (self.stem_stretch_gain[index].load(Ordering::Relaxed) as f32 / 1000.
                * self.stem_trim(index, active))
            .min(1.)
        } else {
            self.effective_stem(index, active)
        }
    }

    pub(super) fn new() -> Self {
        Self {
            stems: Mutex::new(None),
            stem_status: Default::default(),
            stem_gain: std::array::from_fn(|_| AtomicU32::new(1000)),
            stem_muted: std::array::from_fn(|_| AtomicBool::new(false)),
            stem_eq_centi: std::array::from_fn(|_| std::array::from_fn(|_| AtomicI32::new(0))),
            stem_stretch_gain: std::array::from_fn(|_| AtomicU32::new(1000)),
            stem_stretch_active: AtomicBool::new(false),
            beat_grid: Mutex::new(None),
            buffer: Mutex::new(None),
            title: Mutex::new(None),
            artist: Mutex::new(None),
            track_id: AtomicU64::new(0),
            load_revision: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            playhead: AtomicU64::new(0),
            rate_micro: AtomicU32::new(1_000_000),
            automix_display_rate_micro: AtomicU32::new(0),
            automix_display_bpm_milli: AtomicU32::new(0),
            pitch_centi: AtomicU32::new(2400),
            keylock: AtomicBool::new(true),
            fader: AtomicU32::new(1000),
            automix_post_milli: AtomicU32::new(1000),
            gain_milli: AtomicU32::new(9600),
            limiter_gain_centi: AtomicU32::new(1200),
            automix_gain_centi: AtomicI32::new(0),
            automix_tone_centi: std::array::from_fn(|_| AtomicI32::new(0)),
            balance_milli: AtomicU32::new(500),
            eq_db: [
                AtomicU32::new(9600),
                AtomicU32::new(9600),
                AtomicU32::new(9600),
            ],
            eq_kill: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
            filter_milli: AtomicU32::new(500),
            resonance_milli: AtomicU32::new(350),
            resonance_enabled: AtomicBool::new(true),
            jog_touch: AtomicBool::new(false),
            jog_absolute: AtomicBool::new(false),
            jog_target: AtomicU64::new(0),
            inserts: mixless_protocol::default_fx().map(|state| {
                let fx = AtomicFx::new();
                fx.set(&state.params(), state.kind);
                fx
            }),
            send_milli: AtomicU32::new(0),
            pfl: AtomicBool::new(false),
            vinyl: AtomicBool::new(false),
            slip: AtomicBool::new(false),
            reverse: AtomicBool::new(false),
            roll: AtomicBool::new(false),
            roll_division: AtomicU32::new(4),
            roll_start: AtomicU64::new(0),
            brake: AtomicBool::new(false),
            automix_cue: AtomicU64::new(0),
            loop_on: AtomicBool::new(false),
            loop_sixteenths: AtomicU32::new(64),
            frames: AtomicU64::new(0),
            src_sr: AtomicU32::new(44_100),
            bpm_milli: AtomicU32::new(0),
            loop_length_frames: AtomicU64::new(0),
            loop_start: AtomicU64::new(0),
            seek_pending: AtomicBool::new(false),
            seek_from: AtomicU64::new(0),
            seek_to: AtomicU64::new(0),
            cues: std::array::from_fn(|_| AtomicU64::new(0)),
            cue_kinds: std::array::from_fn(|_| AtomicU32::new(0)),
            temporary_cue: AtomicU64::new(0),
            preview_cue: AtomicU64::new(0),
            level: [AtomicU32::new(0), AtomicU32::new(0)],
            waveform: Mutex::new(None),
        }
    }

    pub(super) fn seek_cue(&self, frame: u64) {
        let frame = frame.min(self.frames.load(Ordering::Relaxed).saturating_sub(1));
        let start = self.loop_start.load(Ordering::Relaxed) / 65536;
        let end = start + self.loop_length_frames.load(Ordering::Relaxed);
        if frame < start || frame >= end {
            self.loop_on.store(false, Ordering::Relaxed);
        }
        self.roll.store(false, Ordering::Relaxed);
        self.brake.store(false, Ordering::Relaxed);
        self.seek_from
            .store(self.playhead.load(Ordering::Relaxed), Ordering::Relaxed);
        self.seek_to.store(frame * 65536, Ordering::Relaxed);
        self.seek_pending.store(true, Ordering::Release);
    }

    pub(super) fn playhead_frames(&self) -> f64 {
        self.playhead.load(Ordering::Relaxed) as f64 / 65536.0
    }

    pub(super) fn set_playhead(&self, frames: f64) {
        let v = (frames.max(0.0) * 65536.0) as u64;
        self.playhead.store(v, Ordering::Relaxed);
    }
}

impl Shared {
    pub(super) fn compensation_active(&self) -> bool {
        self.automation.enabled.load(Ordering::Acquire)
            && !self.automation.paused.load(Ordering::Relaxed)
            && !self.automation.gain_cancelled.load(Ordering::Acquire)
    }

    pub(super) fn snapshot(&self) -> EngineSnapshot {
        let plan_id = self.automation.plan_id.load(Ordering::Acquire);
        let [master_output, cue_output] =
            self.output_formats.lock().expect("output formats").clone();
        let cue_device = self.cue_device.lock().expect("cue device").clone();
        let pfl_available = cue_device.is_some()
            && !self.audio_failed.load(Ordering::Relaxed)
            && !self.cue_failed.load(Ordering::Relaxed);
        let mut snap = EngineSnapshot {
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
            block_frames: self.block_frames.load(Ordering::Relaxed),
            master_output,
            cue_output,
            xfader: self.xfader.load(Ordering::Relaxed) as f32 / 500.0 - 1.0,
            xf_curve: match self.xf_curve.load(Ordering::Relaxed) {
                0 => XfCurve::Linear,
                2 => XfCurve::Cut,
                3 => XfCurve::Scratch,
                _ => XfCurve::EqualPower,
            },
            xf_reverse: self.xf_reverse.load(Ordering::Relaxed),
            master: self.master.load(Ordering::Relaxed) as f32 / 1000.0,
            master_gain_db: self.master_gain_centi.load(Ordering::Relaxed) as f32 / 100.0 - 12.0,
            master_chain: *self.master_chain.settings.lock().expect("master settings"),
            master_meters: self.master_chain.read(),
            master_level: std::array::from_fn(|i| {
                f32::from_bits(self.master_level[i].load(Ordering::Relaxed))
            }),
            cue_mix: self.cue_mix.load(Ordering::Relaxed) as f32 / 1000.0,
            cue_gain: self.cue_gain.load(Ordering::Relaxed) as f32 / 1000.0,
            cue_device,
            pfl_available,
            quantize: self.quantize.load(Ordering::Relaxed),
            automix_on: self.automation.enabled.load(Ordering::Acquire),
            automix_paused: self.automation.paused.load(Ordering::Acquire),
            automix_progress: f32::from_bits(self.automation.progress.load(Ordering::Relaxed)),
            automix_plan_id: plan_id,
            automix_modified: self.automation.cancelled.load(Ordering::Acquire) != 0,
            xrun_count: self.xrun.load(Ordering::Relaxed),
            device_name: self
                .device_name
                .lock()
                .map(|s| s.clone())
                .unwrap_or_else(|_| "System Default".into()),
            ..EngineSnapshot::default()
        };
        for i in 0..2 {
            let s = &self.decks[i];
            let id = s.track_id.load(Ordering::Relaxed);
            let frames = s.frames.load(Ordering::Relaxed);
            let mut cues = [None; 8];
            for (j, c) in s.cues.iter().enumerate() {
                let v = c.load(Ordering::Relaxed);
                if v > 0 {
                    cues[j] = Some(v - 1);
                }
            }
            let (beat, bar, bpm, grid_ready) = self.grid_snapshot(i);
            let follower = self.sync_follower.load(Ordering::Acquire);
            let rate_auto = self.automation.rate_automated(i);
            let disp_rate = if rate_auto {
                s.automix_display_rate_micro.load(Ordering::Relaxed)
            } else {
                0
            };
            let rate = if disp_rate > 0 {
                disp_rate
            } else {
                s.rate_micro.load(Ordering::Relaxed)
            } as f32
                / 1_000_000.0;
            let disp_bpm = if rate_auto {
                s.automix_display_bpm_milli.load(Ordering::Relaxed)
            } else {
                0
            };
            let (lanes, six_stem_model) = s.stem_origin();
            snap.decks[i] = DeckSnapshot {
                stems_ready: lanes >= 3,
                bass_ready: lanes >= 4,
                six_stems_ready: lanes == 6,
                six_stem_model,
                stem_muted: std::array::from_fn(|j| s.stem_muted[j].load(Ordering::Relaxed)),
                stem_eq_db: std::array::from_fn(|j| {
                    std::array::from_fn(|band| {
                        s.stem_eq_centi[j][band].load(Ordering::Relaxed) as f32 / 100.
                    })
                }),
                stem_gain: std::array::from_fn(|j| s.effective_stem(j, self.compensation_active())),
                // Read the controls even before PCM arrives. Availability
                // gates gestures and processing, never the retained values.
                extra_stem_gain: std::array::from_fn(|j| {
                    s.effective_stem(j + 4, self.compensation_active())
                }),
                track_id: if id == 0 {
                    None
                } else {
                    Some(TrackId(id as i64))
                },
                title: s.title.lock().ok().and_then(|t| t.clone()),
                artist: s.artist.lock().ok().and_then(|t| t.clone()),
                playing: frames > 0 && s.playing.load(Ordering::Relaxed),
                frame: if frames == 0 {
                    0
                } else {
                    s.playhead_frames() as u64
                },
                frames,
                src_sample_rate: s.src_sr.load(Ordering::Relaxed),
                beat,
                bar,
                rate,
                pitch_semitones: s.pitch_centi.load(Ordering::Relaxed) as f32 / 100.0 - 24.0,
                keylock: s.keylock.load(Ordering::Relaxed),
                sounding_bpm: if disp_bpm > 0 {
                    disp_bpm as f32 / 1000.0
                } else {
                    let bpm = bpm.unwrap_or(s.bpm_milli.load(Ordering::Relaxed) as f32 / 100.0);
                    if bpm <= 0.0 {
                        0.0
                    } else {
                        bpm * rate
                    }
                },
                eq_db: std::array::from_fn(|j| {
                    (s.eq_db[j].load(Ordering::Relaxed) as f32 / 100. - 96.
                        + s.tone_offset(j, self.compensation_active()))
                    .clamp(-96., 12.)
                }),
                eq_kill: [
                    s.eq_kill[0].load(Ordering::Relaxed),
                    s.eq_kill[1].load(Ordering::Relaxed),
                    s.eq_kill[2].load(Ordering::Relaxed),
                ],
                filter_amount: s.filter_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0,
                filter_resonance: s.resonance_milli.load(Ordering::Relaxed) as f32 / 1000.0,
                filter_resonance_enabled: s.resonance_enabled.load(Ordering::Relaxed),
                lp_hz: ChannelFilter::cutoff(
                    snap.sample_rate as f32,
                    (s.filter_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0).min(0.0),
                ),
                hp_hz: ChannelFilter::cutoff(
                    snap.sample_rate as f32,
                    (s.filter_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0)
                        .max(0.0)
                        .max(f32::EPSILON),
                ),
                fader: s.fader.load(Ordering::Relaxed) as f32 / 1000.0,
                gain_db: s.gain_milli.load(Ordering::Relaxed) as f32 / 100.0 - 96.0,
                limiter_gain_db: s.limiter_gain_centi.load(Ordering::Relaxed) as f32 / 100.0 - 12.0,
                automix_gain_db: s.automix_gain_centi.load(Ordering::Relaxed) as f32 / 100.0,
                automix_eq_db: std::array::from_fn(|j| {
                    s.tone_offset(j, self.compensation_active())
                }),
                automix_stem_db: std::array::from_fn(|j| {
                    s.tone_offset(j + 3, self.compensation_active())
                }),
                balance: s.balance_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0,
                send: s.send_milli.load(Ordering::Relaxed) as f32 / 1000.0,
                pfl: s.pfl.load(Ordering::Relaxed),
                automix_cue_frame: s.automix_cue.load(Ordering::Relaxed).checked_sub(1),
                loop_on: s.loop_on.load(Ordering::Relaxed),
                loop_bars: (s.loop_sixteenths.load(Ordering::Relaxed) / 64) as u16,
                loop_beats: s.loop_sixteenths.load(Ordering::Relaxed) as f32 / 16.,
                loop_start_frame: s.loop_start.load(Ordering::Relaxed) / 65536,
                loop_end_frame: s.loop_start.load(Ordering::Relaxed) / 65536
                    + s.loop_length_frames.load(Ordering::Relaxed),
                vinyl: s.vinyl.load(Ordering::Relaxed),
                slip: s.slip.load(Ordering::Relaxed),
                synced: follower == i as u32 + 1,
                sync_master: follower != 0 && follower != i as u32 + 1,
                sync_locked: follower == i as u32 + 1 && self.sync_locked.load(Ordering::Relaxed),
                grid_ready,
                reverse: s.reverse.load(Ordering::Relaxed),
                roll: s.roll.load(Ordering::Relaxed),
                roll_division: s.roll_division.load(Ordering::Relaxed) as u16,
                brake: s.brake.load(Ordering::Relaxed),
                insert: std::array::from_fn(|index| {
                    (!s.inserts[index].bypass.load(Ordering::Relaxed))
                        .then_some(FxSlot::INSERTS[index])
                }),
                fx: std::array::from_fn(|index| s.inserts[index].snapshot()),
                cues,
                cue_kinds: std::array::from_fn(|j| match s.cue_kinds[j].load(Ordering::Relaxed) {
                    1 => CueKind::In,
                    2 => CueKind::Out,
                    _ => CueKind::Hot,
                }),
                temporary_cue_frame: s.temporary_cue.load(Ordering::Relaxed).checked_sub(1),
                cue_previewing: s.preview_cue.load(Ordering::Relaxed) > 0
                    && s.playing.load(Ordering::Relaxed),
                level: [
                    f32::from_bits(s.level[0].load(Ordering::Relaxed)),
                    f32::from_bits(s.level[1].load(Ordering::Relaxed)),
                ],
            };
        }
        let follower = self.sync_follower.load(Ordering::Acquire);
        if follower == 1 || follower == 2 {
            let fi = (follower - 1) as usize;
            let mi = 1 - fi;
            let factor = f32::from_bits(self.sync_factor.load(Ordering::Relaxed));
            if snap.decks[mi].sounding_bpm > 0.0
                && snap.decks[fi].sounding_bpm > 0.0
                && factor.is_finite()
                && factor > 0.0
            {
                snap.decks[fi].sounding_bpm = snap.decks[mi].sounding_bpm * factor;
            }
        }
        self.snapshot_automix_fx(&mut snap);
        if self.automation.plan_id.load(Ordering::Acquire) != plan_id {
            snap.automix_fx = Default::default();
            snap.automix_fx_tail = None;
            // Publication crossed this read. Keep transport telemetry, but
            // do not let a UI bind its progress to either plan this frame.
            snap.automix_plan_id = 0;
        }
        snap
    }
}
