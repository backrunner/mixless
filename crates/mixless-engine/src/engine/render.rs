//! Callback channel conversion, block preparation, sends and master mixing.

use super::*;

impl Shared {
    pub(crate) fn render_interleaved(
        shared: &Shared,
        rt: &mut AudioRt,
        data: &mut [f32],
        channels: usize,
        playback: std::time::Instant,
        master_pair: [u16; 2],
        mut cue: Option<([u16; 2], &mut rtrb::Consumer<[f32; 2]>)>,
    ) {
        const MAX: usize = 1024;
        let ch = channels.max(1);
        let frames = data.len() / ch;
        {
            let mut tmp = [0.0f32; MAX * 2];
            let mut done = 0;
            while done < frames {
                let n = (frames - done).min(MAX);
                shared.process_block(rt, &mut tmp[..n * 2], 2);
                for i in 0..n {
                    let frame = &mut data[(done + i) * ch..(done + i + 1) * ch];
                    device::route_pair(frame, [tmp[i * 2], tmp[i * 2 + 1]], master_pair);
                    if let Some((pair, consumer)) = cue.as_mut() {
                        let sample = consumer.pop().unwrap_or([0.0; 2]);
                        for (channel, value) in pair.iter().zip(sample) {
                            if let Some(out) = frame.get_mut(*channel as usize) {
                                *out = value;
                            }
                        }
                    }
                }
                done += n;
            }
        }
        let period = std::time::Duration::from_secs_f64(
            frames as f64 / shared.sample_rate.load(Ordering::Relaxed).max(1) as f64,
        );
        shared.publish_presentation(rt, playback + period, period);
    }

    // The host preview captures the routed decks and pre-master sum. The
    // ordinary callback specialization eliminates all observation writes.
    pub(super) fn process_audio_block_observed<const OBSERVE: bool>(
        &self,
        rt: &mut AudioRt,
        out: &mut [f32],
        channels: usize,
        observed: &mut [[f32; 8]],
    ) {
        let sr = self.sample_rate.load(Ordering::Relaxed) as f32;
        let xf_pos = self.xfader.load(Ordering::Relaxed) as f32 / 500.0 - 1.0;
        let curve = match self.xf_curve.load(Ordering::Relaxed) {
            0 => XfCurve::Linear,
            2 => XfCurve::Cut,
            3 => XfCurve::Scratch,
            _ => XfCurve::EqualPower,
        };
        let (ga, gb) = xfader_gains(xf_pos, curve, self.xf_reverse.load(Ordering::Relaxed));
        let master = self.master.load(Ordering::Relaxed) as f32 / 1000.0;
        let frames = out.len() / channels.max(1);
        let xf_len = ((sr * 0.006).round() as usize).max(2);
        rt.cross[0].set(ga);
        rt.cross[1].set(gb);
        rt.master.set(master);
        rt.master_gain.set(db_to_lin(
            self.master_gain_centi.load(Ordering::Relaxed) as f32 / 100.0 - 12.0,
        ));

        if let Ok(settings) = self.master_chain.settings.try_lock() {
            rt.master_chain.configure(*settings);
        }
        rt.master_chain.begin_block();

        let bufs: [Option<Arc<AudioBuffer>>; 2] =
            std::array::from_fn(|index| match self.decks[index].buffer.try_lock() {
                Ok(buffer) => buffer.clone(),
                Err(_) => rt.decks[index].source.clone(),
            });

        let sync_bend = self.sync_rates();
        for index in 0..2 {
            let slot = &self.decks[index];
            let deck = &mut rt.decks[index];
            let buffer_id = bufs[index]
                .as_ref()
                .map_or(0, |buffer| Arc::as_ptr(buffer) as usize);
            let source_revision = slot.load_revision.load(Ordering::Acquire);
            if buffer_id != deck.buffer_id || source_revision != deck.source_revision {
                // PCM can be released immediately on the host. Carry only the
                // last routed samples through a 3 ms de-click tail, separately
                // for master and monitor so a cue preview never leaks to master.
                deck.eject_tail = if buffer_id == 0 {
                    let length = (sr * 0.003).round().max(1.) as u32;
                    EjectTail {
                        output: deck.last_output,
                        monitor: deck.last_monitor,
                        remaining: length,
                        length,
                    }
                } else {
                    EjectTail::default()
                };
                deck.buffer_id = buffer_id;
                deck.source_revision = source_revision;
                deck.fx_clock = None;
                deck.source = bufs[index].clone();
                deck.stems = None;
                deck.stem_gain = std::array::from_fn(|_| SmoothValue::new(1., sr, 0.025));
                deck.stem_values = [1.; 6];
                deck.stem_eq.reset(sr);
                deck.stem_stretch_gain = std::array::from_fn(|_| SmoothValue::new(1., sr, 0.020));
                deck.stem_stretch_values = [1.; 6];
                deck.position = if buffer_id == 0 {
                    0.
                } else {
                    slot.playhead_frames()
                };
                deck.old_ph = deck.position;
                deck.seek = SeekXf::new();
                deck.brake_elapsed = None;
                deck.paused_seek = false;
                deck.touching = false;
                deck.monitor_scrub = false;
                deck.isolator_l = Isolator::new(sr);
                deck.isolator_r = Isolator::new(sr);
                deck.filter_l = ChannelFilter::new(sr);
                deck.filter_r = ChannelFilter::new(sr);
                deck.amplitude = SmoothValue::new(0.0, sr, 0.001);
                let trim = db_to_lin(slot.gain_milli.load(Ordering::Relaxed) as f32 / 100. - 96.);
                deck.trim = SmoothValue::new(trim, sr, 0.003);
                deck.limiter_gain = SmoothValue::new(
                    db_to_lin(slot.limiter_gain_centi.load(Ordering::Relaxed) as f32 / 100. - 12.),
                    sr,
                    0.003,
                );
                deck.limiter = MasterLimiter::new(sr);
                deck.automix_gain = SmoothValue::new(1.0, sr, 0.15);
                deck.automix_eq = std::array::from_fn(|_| SmoothValue::new(1., sr, 0.15));
                deck.fader =
                    SmoothValue::new(slot.fader.load(Ordering::Relaxed) as f32 / 1000., sr, 0.003);
                deck.post_gain = SmoothValue::new(
                    slot.automix_post_milli.load(Ordering::Relaxed) as f32 / 1000.,
                    sr,
                    0.003,
                );
                let balance = slot.balance_milli.load(Ordering::Relaxed) as f32 / 500. - 1.;
                deck.balance_l = SmoothValue::new(1. - balance.max(0.), sr, 0.003);
                deck.balance_r = SmoothValue::new(1. + balance.min(0.), sr, 0.003);
                deck.music.invalidate();
                deck.music_mode = false;
                deck.music_blend = SmoothValue::new(0.0, sr, 0.006);
                deck.last_music_blend = 0.0;
                deck.tail_index = deck.transition_tail.len();
                for effect in &mut deck.inserts {
                    effect.reset();
                }
            }
            let was_playing = deck.playing;
            if let Ok(stems) = slot.stems.try_lock() {
                let next = stems
                    .as_ref()
                    .filter(|s| {
                        bufs[index]
                            .as_ref()
                            .is_some_and(|b| Arc::ptr_eq(b, &s.source))
                    })
                    .cloned();
                if deck.stems.as_ref().is_some_and(|s| s.audio.has_six())
                    != next.as_ref().is_some_and(|s| s.audio.has_six())
                {
                    deck.stem_eq.reset(sr);
                    deck.stem_gain = std::array::from_fn(|_| SmoothValue::new(1., sr, 0.025));
                    deck.stem_stretch_gain =
                        std::array::from_fn(|_| SmoothValue::new(1., sr, 0.020));
                    deck.stem_values = [1.; 6];
                    deck.stem_stretch_values = [1.; 6];
                }
                if let Some(attached) = &next {
                    if !deck
                        .stems
                        .as_ref()
                        .is_some_and(|old| Arc::ptr_eq(old, attached))
                    {
                        deck.stem_eq.invalidate(attached.audio.sample_rate);
                    }
                }
                deck.stems = next;
            }
            let auto_active = self.automation.enabled.load(Ordering::Acquire);
            let stem_smooth = if auto_active { 0.020 } else { 0.025 };
            let six = deck.stems.as_ref().is_some_and(|s| s.audio.has_six());
            for i in 0..if six { 6 } else { 4 } {
                let muted = six && slot.stem_muted[i].load(Ordering::Relaxed);
                if six {
                    deck.stem_eq.set(
                        i,
                        std::array::from_fn(|band| {
                            let db = slot.stem_eq_centi[i][band].load(Ordering::Relaxed);
                            if db == 0 {
                                1.
                            } else {
                                db_to_lin(db as f32 / 100.)
                            }
                        }),
                    );
                }
                deck.stem_gain[i].set_duration(sr, stem_smooth);
                deck.stem_stretch_gain[i].set_duration(sr, stem_smooth);
                deck.stem_gain[i].set(if muted && deck.stems.is_some() {
                    0.
                } else if deck.stems.is_some() {
                    slot.effective_stem(i, self.compensation_active())
                } else {
                    1.
                });
                deck.stem_stretch_gain[i].set(if muted && deck.stems.is_some() {
                    0.
                } else if deck.stems.is_some() {
                    slot.effective_stem_stretched(i, self.compensation_active())
                } else {
                    1.
                });
            }
            deck.playing = slot.playing.load(Ordering::Relaxed);
            if deck.playing {
                deck.paused_seek = false;
            }
            if deck.playing && !was_playing {
                deck.music.invalidate();
            }
            let source_rate = bufs[index]
                .as_ref()
                .map_or(sr, |buffer| buffer.sample_rate as f32);
            let rate =
                slot.rate_micro.load(Ordering::Relaxed) as f32 / 1_000_000.0 * sync_bend[index];
            let pitch = slot.pitch_centi.load(Ordering::Relaxed) as f32 / 100.0 - 24.0;
            let direction = if slot.reverse.load(Ordering::Relaxed) {
                -1.0
            } else {
                1.0
            };
            deck.step_target = source_rate / sr * rate * direction;
            let braking = slot.brake.load(Ordering::Relaxed) && deck.playing;
            deck.brake_elapsed = if braking {
                Some(deck.brake_elapsed.unwrap_or(0))
            } else if !deck.playing {
                // Freeze the last slowed speed through the de-click tail.
                // Returning to native speed here would chirp on release.
                deck.brake_elapsed
            } else {
                None
            };
            deck.step.set(deck.step_target);
            let touching = slot.jog_touch.load(Ordering::Acquire);
            deck.update_scrub(slot, touching, sr, xf_len);
            let bpm_raw = slot.bpm_milli.load(Ordering::Relaxed) as f32 / 100.0;
            let fallback_bpm = if bpm_raw > 0.0 { bpm_raw } else { 120.0 };
            // A loaded analysis grid is authoritative for tempo-synced loops
            // and inserts. Read the period at the current source position so
            // a section change updates BPM without a host/UI round trip.
            let bpm = slot
                .beat_grid
                .try_lock()
                .ok()
                .and_then(|grid| {
                    grid.as_ref()
                        .map(|g| g.bpm_at_seconds(deck.position / source_rate as f64))
                })
                .filter(|bpm| bpm.is_finite() && *bpm > 0.0)
                .unwrap_or(fallback_bpm);
            let previous_loop = deck.loop_range;
            deck.loop_range = if slot.loop_on.load(Ordering::Relaxed) {
                let start = slot.loop_start.load(Ordering::Relaxed) as f64 / 65536.0;
                let length = slot.loop_length_frames.load(Ordering::Relaxed) as f64;
                let end = (start + length).min(slot.frames.load(Ordering::Relaxed) as f64);
                (end - start > 1.0).then_some((start, end))
            } else {
                None
            };
            let keylock = slot.keylock.load(Ordering::Relaxed);
            let music_mode = deck.playing
                && !braking
                && !touching
                && (pitch.abs() > 0.0001 || (keylock && (rate - 1.0).abs() > 0.0001));
            let source_step = (source_rate / sr * direction) as f64;
            let source_changed = source_step != deck.music_params.source_step;
            let loop_changed = previous_loop != deck.loop_range;
            if deck.playing && (source_changed || (loop_changed && deck.last_music_blend > 0.0)) {
                if let Some(buffer) = bufs[index].as_deref() {
                    deck.capture_music_tail(buffer);
                }
                deck.old_ph = deck.position;
                deck.seek.start(xf_len);
            }
            if (music_mode && !deck.music_mode) || source_changed || loop_changed {
                deck.music.invalidate();
            }
            deck.music_mode = music_mode;
            deck.music_blend.set(if music_mode { 1.0 } else { 0.0 });
            deck.music_params = StretchParams {
                rate: rate as f64,
                semitones: pitch + if keylock { 0.0 } else { 12.0 * rate.log2() },
                source_step,
                loop_range: deck.loop_range,
            };
            for band in 0..3 {
                deck.eq[band].set_duration(sr, 0.005);
                if !self.compensation_active()
                    && self.automation.eq_taken_over(index)
                    && deck.automix_eq[band].current() != 1.
                {
                    // Transfer the audible value to the base smoother before
                    // dropping the overlay. A manual gesture starts at the
                    // effective knob value and must not apply AUTO twice.
                    deck.eq[band] = SmoothValue::new(
                        (deck.eq[band].current() * deck.automix_eq[band].current())
                            .min(3.981_071_7),
                        sr,
                        if slot.eq_kill[band].load(Ordering::Relaxed) {
                            0.005
                        } else {
                            0.15
                        },
                    );
                    deck.automix_eq[band] = SmoothValue::new(1., sr, 0.15);
                }
                let value = if slot.eq_kill[band].load(Ordering::Relaxed) {
                    0.0
                } else {
                    db_to_lin(slot.eq_db[band].load(Ordering::Relaxed) as f32 / 100.0 - 96.0)
                };
                deck.eq[band].set(value);
                deck.automix_eq[band].set(db_to_lin(
                    slot.tone_offset(band, self.compensation_active()),
                ));
            }
            let trim = db_to_lin(slot.gain_milli.load(Ordering::Relaxed) as f32 / 100.0 - 96.0);
            deck.trim.set(trim);
            let manual_db = slot.limiter_gain_centi.load(Ordering::Relaxed) as f32 / 100.0 - 12.0;
            let manual_gain = db_to_lin(manual_db);
            deck.limiter_gain.set_duration(sr, 0.003);
            if !self.compensation_active()
                && manual_gain != deck.limiter_gain.target()
                && deck.automix_gain.current() != 1.
            {
                // The knob starts at effective GAIN. Transfer the audible
                // product before moving to the manual target; otherwise the
                // fast manual ramp briefly doubles the slow AUTO correction.
                let audible = (deck.limiter_gain.current() * deck.automix_gain.current())
                    .clamp(0.251_188_64, 3.981_071_7);
                deck.limiter_gain = SmoothValue::new(audible, sr, 0.15);
                deck.automix_gain = SmoothValue::new(1., sr, 0.15);
            }
            deck.limiter_gain.set(manual_gain);
            let auto_db = if self.automation.enabled.load(Ordering::Acquire)
                && !self.automation.paused.load(Ordering::Relaxed)
                && !self.automation.gain_cancelled.load(Ordering::Acquire)
            {
                (slot.automix_gain_centi.load(Ordering::Relaxed) as f32 / 100.0)
                    .clamp(-12.0 - manual_db, 12.0 - manual_db)
            } else {
                slot.automix_gain_centi.store(0, Ordering::Relaxed);
                0.0
            };
            deck.automix_gain.set(db_to_lin(auto_db));
            deck.fader
                .set(slot.fader.load(Ordering::Relaxed) as f32 / 1000.0);
            deck.post_gain
                .set(slot.automix_post_milli.load(Ordering::Relaxed) as f32 / 1000.0);
            // Linear balance: center passes both channels at unity, each
            // extreme silences the opposite side.
            let balance = slot.balance_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0;
            deck.balance_l.set(1.0 - balance.max(0.0));
            deck.balance_r.set(1.0 + balance.min(0.0));
            let amount = slot.filter_milli.load(Ordering::Relaxed) as f32 / 500.0 - 1.0;
            let resonance = if slot.resonance_enabled.load(Ordering::Relaxed) {
                slot.resonance_milli.load(Ordering::Relaxed) as f32 / 1000.0
            } else {
                0.
            };
            deck.isolator_l.set_resonance(resonance);
            deck.isolator_r.set_resonance(resonance);
            deck.filter_l.set_amount(sr, amount);
            deck.filter_r.set_amount(sr, amount);
            deck.filter_l.set_resonance(resonance);
            deck.filter_r.set_resonance(resonance);
            for (effect, params) in deck.inserts.iter_mut().zip(&slot.inserts) {
                let mut p = params.read(bpm * rate);
                p.auto_fade = self.fx_auto_fade.load(Ordering::Relaxed);
                effect.configure(p);
            }
            rt.send_levels[index].set(slot.send_milli.load(Ordering::Relaxed) as f32 / 1000.0);
            if slot.seek_pending.swap(false, Ordering::AcqRel) {
                if let Some(buffer) = bufs[index].as_deref() {
                    deck.capture_music_tail(buffer);
                }
                deck.music.invalidate();
                deck.old_ph = deck.position;
                deck.position = (slot.seek_to.load(Ordering::Relaxed) as f64 / 65536.0)
                    .min(slot.frames.load(Ordering::Relaxed).saturating_sub(1) as f64);
                if !touching {
                    slot.jog_target
                        .store((deck.position * 65536.0) as u64, Ordering::Relaxed);
                }
                deck.paused_seek = !deck.playing;
                deck.seek.start(xf_len);
            }
            deck.follow_scrub_target(slot, bufs[index].as_deref(), source_rate, xf_len);
            if let Ok(grid) = slot.beat_grid.try_lock() {
                deck.fx_clock = grid.as_ref().map(|grid| {
                    let (beat, period) = grid.fx_clock_at(deck.position / source_rate as f64);
                    (deck.position, beat, 1.0 / (period * source_rate as f64))
                });
            }
        }
        let clock = if let Some(index) = rt
            .automation
            .clock_deck
            .filter(|_| self.automation.enabled.load(Ordering::Acquire))
        {
            &self.decks[index]
        } else if rt.decks[0].playing {
            &self.decks[0]
        } else {
            &self.decks[1]
        };
        let fallback_tempo = clock.bpm_milli.load(Ordering::Relaxed) as f32 / 100.0;
        let source_rate = clock.src_sr.load(Ordering::Relaxed).max(1) as f64;
        let tempo = clock
            .beat_grid
            .try_lock()
            .ok()
            .and_then(|grid| {
                grid.as_ref()
                    .map(|g| g.bpm_at_seconds(clock.playhead_frames() / source_rate))
            })
            .filter(|bpm| bpm.is_finite() && *bpm > 0.0)
            .unwrap_or(if fallback_tempo > 0.0 {
                fallback_tempo
            } else {
                120.0
            })
            * clock.rate_micro.load(Ordering::Relaxed) as f32
            / 1_000_000.0;
        let tempo = rt
            .automation
            .tempo
            .filter(|_| self.automation.enabled.load(Ordering::Acquire))
            .unwrap_or(tempo);
        for index in 0..2 {
            let mut p = self.sends[index].read(tempo);
            p.auto_fade = self.fx_auto_fade.load(Ordering::Relaxed);
            rt.sends[index].configure(p);
        }

        let mut last_ok = true;
        let mut peak = [[0f32; 2]; 2];
        let mut master_peak = [0f32; 2];
        let mut recording = self.recorder.sink.try_lock().ok();
        let pfl = std::array::from_fn::<_, 2, _>(|i| self.decks[i].pfl.load(Ordering::Relaxed));
        let preview = std::array::from_fn::<_, 2, _>(|i| {
            self.decks[i].preview_cue.load(Ordering::Acquire) > 0 || rt.decks[i].monitor_scrub
        });
        let cue_mix = self.cue_mix.load(Ordering::Relaxed) as f32 / 1000.0;
        let cue_gain = self.cue_gain.load(Ordering::Relaxed) as f32 / 1000.0;
        let builds = rt.automation.drum_block(&self.automation);
        for i in 0..frames {
            let (mut al, mut ar) = self.render_deck(
                0,
                &mut rt.decks[0],
                sr,
                bufs[0].as_deref(),
                builds[0].get(i),
            );
            let (mut bl, mut br) = self.render_deck(
                1,
                &mut rt.decks[1],
                sr,
                bufs[1].as_deref(),
                builds[1].get(i),
            );
            if preview[0] {
                (al, ar) = (0., 0.);
            }
            if preview[1] {
                (bl, br) = (0., 0.);
            }
            for (index, output) in [[al, ar], [bl, br]].into_iter().enumerate() {
                rt.decks[index].last_output = output;
                rt.decks[index].last_monitor =
                    if pfl[index] || preview[index] || bufs[index].is_none() {
                        rt.decks[index].cue_sample
                    } else {
                        [0.; 2]
                    };
            }
            peak[0][0] = peak[0][0].max(al.abs());
            peak[0][1] = peak[0][1].max(ar.abs());
            peak[1][0] = peak[1][0].max(bl.abs());
            peak[1][1] = peak[1][1].max(br.abs());
            let cross_a = (rt.cross[0].next() * rt.decks[0].post_gain.next()).min(1.0);
            let cross_b = (rt.cross[1].next() * rt.decks[1].post_gain.next()).min(1.0);
            let mut l = al * cross_a + bl * cross_b;
            let mut r = ar * cross_a + br * cross_b;
            let send_a = rt.send_levels[0].next() * cross_a;
            let send_b = rt.send_levels[1].next() * cross_b;
            let send = [al * send_a + bl * send_b, ar * send_a + br * send_b];
            for effect in &mut rt.sends {
                let wet = effect.process(send, true);
                l += wet[0];
                r += wet[1];
            }
            let master_gain = rt.master_gain.next();
            if OBSERVE {
                observed[i] = [
                    al * cross_a,
                    ar * cross_a,
                    bl * cross_b,
                    br * cross_b,
                    l,
                    r,
                    rt.decks[0].limiter.gain(),
                    rt.decks[1].limiter.gain(),
                ];
            }
            if !l.is_finite() || !r.is_finite() {
                last_ok = false;
            }
            [l, r] = rt.master_chain.process([l * master_gain, r * master_gain]);
            let master = rt.master.next();
            l *= master;
            r *= master;
            if !l.is_finite() || !r.is_finite() {
                last_ok = false;
                l = 0.0;
                r = 0.0;
            }
            if let Some(cue) = &mut rt.cue_output {
                let mut sample = [0.0; 2];
                for (index, enabled) in pfl.iter().enumerate() {
                    if *enabled || preview[index] || bufs[index].is_none() {
                        sample[0] += rt.decks[index].cue_sample[0];
                        sample[1] += rt.decks[index].cue_sample[1];
                    }
                }
                let (left, right) = rt.cue_limiter.process(
                    (sample[0] * (1. - cue_mix) + l * cue_mix) * cue_gain,
                    (sample[1] * (1. - cue_mix) + r * cue_mix) * cue_gain,
                );
                cue.push([left, right]);
            }
            if channels == 1 {
                out[i] = (l + r) * 0.5;
            } else {
                out[i * channels] = l;
                out[i * channels + 1] = r;
            }
            master_peak[0] = master_peak[0].max(l.abs());
            master_peak[1] = master_peak[1].max(r.abs());
            if let Some(sink) = recording.as_mut().and_then(|slot| slot.as_mut()) {
                sink.push([l, r], sr as u32);
            }
        }
        if !last_ok {
            self.xrun.fetch_add(1, Ordering::Relaxed);
        }
        // Peak-hold with per-block decay so the UI meters fall smoothly.
        let decay = (-(frames as f32) / (sr * 0.18)).exp();
        rt.master_chain.finish_block();
        self.master_chain.publish(rt.master_chain.meters, decay);
        for ch in 0..2 {
            let previous = f32::from_bits(self.master_level[ch].load(Ordering::Relaxed));
            self.master_level[ch].store(
                master_peak[ch].max(previous * decay).to_bits(),
                Ordering::Relaxed,
            );
        }
        for d in 0..2 {
            if bufs[d].is_some() {
                self.decks[d].set_playhead(rt.decks[d].position);
            }
            for ch in 0..2 {
                let cur = f32::from_bits(self.decks[d].level[ch].load(Ordering::Relaxed));
                let next = peak[d][ch].max(cur * decay);
                self.decks[d].level[ch].store(next.to_bits(), Ordering::Relaxed);
            }
        }
        if let Ok(mut lb) = self.last_block.try_lock() {
            if frames > 0 {
                *lb = [out[0], out.get(1).copied().unwrap_or(0.0)];
            }
        }
    }
}
