//! Host-rendered beat repeat. Keep both decks running through the drop.
//! The callback sees only an immutable, device-rate slice on the drum channel.
use super::*;
use mixless_protocol::DrumBuild;

#[derive(Clone)]
pub(super) struct Build {
    start: usize,
    pcm: Arc<[[f32; 2]]>,
    source: std::sync::Weak<crate::StemBuffer>,
}

impl Build {
    pub(super) fn prepare(
        plan: &MixPlan,
        b: &DeckSlot,
        sr: u32,
    ) -> Result<Option<Self>, EngineError> {
        let Some(spec) = plan.drum_build else {
            return Ok(None);
        };
        let invalid = EngineError::Protocol("invalid drum build");
        let n = plan.overlap_end_bar();
        let begin = n - spec.lead_bars();
        if !plan.requires_stems
            || plan.stem_lines(false).is_none()
            || begin < plan.incoming_start_bar
            || !spec.hit_sec.is_finite()
            || spec.hit_sec < plan.t_in_b
            || spec.hit_sec + DrumBuild::CAPTURE_SEC > plan.source_seconds_at(true, begin)
            || plan.insert_a.is_some()
            || plan.lanes.loop_b.is_some()
            || plan.lanes.loop_a.is_some()
            || plan.send_fx.is_some()
            || plan.lanes.scratch_a.is_some()
            || plan.lanes.scratch_b.is_some()
            || plan.bar_map != mixless_protocol::BarMap::OneToOne
            || plan.transition_mode != Some(mixless_protocol::TransitionMode::BeatBlend)
            || !(1.0..=3.0).contains(&(plan.clock.sample(n) - plan.clock.sample(n - 1.)))
            || plan.clock.sample(n) - plan.clock.sample(begin) > 3. * spec.lead_bars()
        {
            return Err(invalid);
        }
        let source = b
            .stems
            .lock()
            .ok()
            .and_then(|v| v.as_ref().map(|s| s.audio.clone()))
            .ok_or(EngineError::Protocol("missing drum stem"))?;
        let hit = attack(&source, spec.hit_sec, sr).ok_or(invalid)?;
        let frame =
            |i: usize| (plan.clock.sample(begin + i as f32 / 16.) * sr as f32).round() as usize;
        // Include one control quantum of silence so even a callback that
        // straddles the first attack receives every sample.
        let start = frame(0).saturating_sub(STEP);
        let pcm = repeat(&hit, sr, spec.pickup, |i| frame(i) - start);
        Ok(Some(Self {
            start,
            pcm: pcm.into(),
            source: Arc::downgrade(&source),
        }))
    }

    pub(super) fn matches(&self, slot: &DeckSlot) -> bool {
        slot.stems.lock().ok().is_some_and(|v| {
            v.as_ref()
                .is_some_and(|s| Arc::as_ptr(&s.audio) == self.source.as_ptr())
        })
    }
}

// Find the attack inside the detector's 50 ms frame. Remove sub energy so a
// repeated kick doesn't turn into a sustained bass note at sixteenth speed.
fn attack(source: &crate::StemBuffer, sec: f32, sr: u32) -> Option<Vec<[f32; 2]>> {
    let src = source.sample_rate as f64;
    let first = (sec as f64 * src).round() as usize;
    let end = first.checked_add((DrumBuild::CAPTURE_SEC as f64 * src).ceil() as usize)?;
    if end > source.frames as usize || sr == 0 {
        return None;
    }
    let mut hp =
        [crate::dsp::Biquad::highpass(sr as f32, 120., std::f32::consts::FRAC_1_SQRT_2); 2];
    let len = (DrumBuild::CAPTURE_SEC * sr as f32) as usize;
    let mut hit = Vec::with_capacity(len);
    let mut peak = 0f32;
    for i in 0..len {
        let pos = i as f64 * src / sr as f64;
        let k = (first + pos as usize).min(end - 1);
        let w = pos.fract() as f32;
        let frame = std::array::from_fn(|d| {
            let a = source.drums[2 * k + d];
            let b = source.drums[2 * (k + 1).min(end - 1) + d];
            let v = hp[d].process(a + (b - a) * w);
            peak = peak.max(v.abs());
            v
        });
        hit.push(frame);
    }
    // Never normalize separator residue upwards. Cap isolated transients.
    let scale = 0.8 / peak.max(0.8);
    let onset = hit
        .iter()
        .take((sr as usize * 6 / 100).min(len))
        .position(|x| x[0].abs().max(x[1].abs()) >= 0.1 * peak)
        .unwrap_or(0);
    hit.drain(..onset.saturating_sub(sr as usize / 1000));
    for frame in &mut hit {
        *frame = frame.map(|x| x * scale);
    }
    Some(hit)
}

fn repeat(
    hit: &[[f32; 2]],
    sr: u32,
    pickup: bool,
    frame: impl Fn(usize) -> usize,
) -> Vec<[f32; 2]> {
    // Eighth notes into sixteenths with one subdivision of space before
    // the landing. Sample the integrated clock at every retrigger.
    let lead = if pickup { 12 } else { 0 };
    let mut pcm = vec![[0.; 2]; frame(lead + 16)];
    let mut play = |i, length, gain| {
        let start = frame(i);
        let end = frame(i + length).min(start + hit.len());
        let edge = (sr as f32 * 0.002).max(1.);
        for (j, sample) in pcm[start..end].iter_mut().enumerate() {
            let env =
                (j as f32 / edge).min(1.) * ((end - start - j - 1) as f32 / (4. * edge)).min(1.);
            *sample = hit[j].map(|x| x * env * gain);
        }
    };
    if pickup {
        play(0, 4, 0.36);
        play(4, 4, 0.43);
    }
    for i in [0, 2, 4, 6, 8, 9, 10, 11, 12, 13, 14] {
        play(
            lead + i,
            if i < 8 { 2 } else { 1 },
            0.52 + 0.43 * i as f32 / 14.,
        );
    }
    pcm
}

impl AutomationRt {
    pub(in crate::engine) fn drum_block(&self, auto: &AutomationShared) -> [&[[f32; 2]]; 2] {
        let mut out: [&[[f32; 2]]; 2] = [&[], &[]];
        let Some(plan) = self.plan.as_ref() else {
            return out;
        };
        let Some(build) = &plan.drum_build else {
            return out;
        };
        let deck = 1 - plan.outgoing;
        if self.started
            && self.incoming_started
            && !self.paused
            && auto.enabled.load(Ordering::Acquire)
            && auto.plan_id.load(Ordering::Acquire) == plan.id
            && auto.cancelled.load(Ordering::Acquire) & bit(deck, 8) == 0
        {
            if let Some(offset) = self.elapsed.checked_sub(build.start) {
                out[deck] = build.pcm.get(offset..).unwrap_or_default();
            }
        }
        auto.drum_decks.store(
            if out[deck].is_empty() { 0 } else { 1 << deck },
            Ordering::Release,
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_follow_the_bent_clock_and_stop_before_the_drop() {
        let at = |i: usize| 27 + i * 80 + i * i;
        for pickup in [false, true] {
            let pcm = repeat(&[[1., -1.]; 35], 1000, pickup, at);
            let lead = if pickup { 12 } else { 0 };
            let mut expected = vec![0, 2, 4, 6, 8, 9, 10, 11, 12, 13, 14];
            for i in &mut expected {
                *i += lead;
            }
            if pickup {
                expected.splice(..0, [0, 4]);
            }
            let attacks: Vec<_> = pcm
                .windows(2)
                .enumerate()
                .filter_map(|(i, w)| (w[0][0] == 0. && w[1][0] > 0.).then_some(i))
                .collect();
            assert_eq!(
                attacks,
                expected.iter().copied().map(at).collect::<Vec<_>>()
            );
            assert!(attacks
                .windows(2)
                .all(|w| pcm[w[0] + 4][0] < pcm[w[1] + 4][0]));
            assert_eq!(pcm.len(), at(lead + 16));
            assert!(pcm[at(lead + 15)..].iter().all(|x| *x == [0.; 2]));
        }
    }

    #[test]
    fn captures_only_drums_at_device_rate_and_rejects_past_eof() {
        let vocal = vec![0.5; 88200];
        let mut drum = vec![0.; 88200];
        drum[44100] = 1.;
        let src = crate::StemBuffer::new(44100, vocal, drum).unwrap();
        let hit = attack(&src, 0.49, 48000).unwrap();
        assert!(hit.len() <= 8641 && hit.len() > 8000);
        assert!(hit.iter().any(|x| x[0].abs() > 0.1));
        assert!(hit.iter().all(|x| x[1] == 0. && x[0].abs() <= 0.801));
        assert!(attack(&src, 0.95, 48000).is_none());
    }

    #[test]
    fn repeat_keeps_the_hit_but_can_release_its_source() {
        use mixless_protocol::SixStemMix;
        let (engine, mut plan) = super::super::tests::setup(DeckId::A);
        let id = TrackId(2);
        let src = engine.stem_source(DeckId::B, id).unwrap();
        let blank = || vec![0.; src.samples.len()];
        let stems = Arc::new(
            crate::StemBuffer::six(
                48000,
                blank(),
                src.samples.clone(),
                blank(),
                blank(),
                blank(),
            )
            .unwrap(),
        );
        let weak = Arc::downgrade(&stems);
        assert!(engine.attach_stems(DeckId::B, id, &src, stems).unwrap());
        plan.summary.as_mut().unwrap().length_bars = 2;
        plan.clock = Polyline {
            nodes: vec![(0., 0.), (2., 4.)],
        };
        plan.incoming_source = plan.clock.clone();
        plan.t_in_b = 0.;
        plan.transition_mode = Some(mixless_protocol::TransitionMode::BeatBlend);
        plan.incoming_start_bar = 0.;
        plan.lanes = Default::default();
        plan.bar_map = mixless_protocol::BarMap::OneToOne;
        plan.insert_a = None;
        plan.send_fx = None;
        plan.requires_stems = true;
        plan.stem_mix = None;
        plan.six_stem_mix = Some(Box::new(SixStemMix {
            outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
            incoming: std::array::from_fn(|_| Polyline::constant(1.)),
        }));
        plan.drum_build = Some(DrumBuild {
            hit_sec: 0.2,
            pickup: false,
        });
        let b = &engine.shared.decks[1];
        let build = Build::prepare(&plan, b, 48000).unwrap().unwrap();
        assert!(build.matches(b));
        engine.clear_stems(DeckId::B);
        engine.reclaim_retired_stems();
        assert!(!build.matches(b));
        assert!(build.pcm.iter().any(|x| x[0].abs() > 0.05));
        assert_eq!(weak.strong_count(), 0);
    }
}
