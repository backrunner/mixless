//! Integrate source clocks and tempo curves before shaping audible envelopes.
use super::*;

pub(super) struct Timing {
    pub lanes: AutomationLanes,
    pub clock: Polyline,
    pub source_a: Polyline,
    pub source_b: Polyline,
    pub master: Polyline,
    pub b_end: f32,
    pub start_b: f32,
    pub pending: Option<Playback>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    ctx: &PlanContext<'_>,
    mode: TransitionMode,
    n: f32,
    start_beat: f32,
    input: f32,
    bin: f32,
    factor: f32,
    hold: bool,
    key_shift: f32,
    harmonic: bool,
    explicit_in: bool,
    defer_blend: bool,
    precomputed_overlap: Option<crate::tempo_masking::OverlapCurve>,
) -> Option<Timing> {
    let (a, b) = (ctx.outgoing, ctx.incoming);
    let (ga, gb) = (Grid(a), Grid(b));
    let start = ga.sec(start_beat);
    let end = ga.sec(start_beat + n * ga.meter());
    let incoming_bpm = gb.bpm(input) * ctx.offset_b.rate;
    let blend = mode == TransitionMode::BeatBlend;
    let loop_roll = mode == TransitionMode::LoopRoll;
    // Reject impossible incoming windows before integrating thousands of clock
    // nodes. These bounds depend only on the source grid, not the tempo curve.
    let blend_end = gb.sec(input + n * ga.meter() * factor);
    if blend {
        if blend_end > b.duration_sec + 0.001
            || !covers_user_range(bin, blend_end, ctx.cues_in, b.sample_rate)
        {
            return miss!();
        }
        if !explicit_in {
            let reserve = (8. * gb.meter() * 60. / incoming_bpm).min(b.duration_sec * 0.25);
            if blend_end > b.duration_sec - reserve + 0.01 {
                return miss!();
            }
        }
    }
    if loop_roll && n < 8. {
        return miss!();
    }
    // Check loop_roll structural eligibility before allocating and integrating
    // `n * 64` clock nodes (pure source-grid checks, identical to below).
    let loop_roll_plan = if loop_roll {
        let incoming = feature(b, bin + 0.01);
        let outgoing = feature(a, end - 0.01);
        if !grid_reliable(a, start, end)
            || !grid_reliable(b, bin, (bin + 8. * 60. / incoming_bpm).min(b.duration_sec))
            || !incoming.is_some_and(|f| {
                f.rms > 0.001
                    && f.kick_salience >= 0.45
                    && f.vocal_presence < 0.35
                    && f.vocal_confidence.is_none_or(|v| v < 0.35)
            })
            || !outgoing.is_some_and(|f| f.vocal_presence < 0.5)
        {
            return miss!();
        }
        let bars = [4u16, 2, 1].into_iter().find(|bars| {
            let end = gb.sec(input + *bars as f32 * gb.meter());
            end <= b.duration_sec
                && b.bars
                    .iter()
                    .filter(|bar| bar.start_sec < end && bar.end_sec > bin)
                    .all(|bar| {
                        bar.rms > 0.001
                            && bar.kick_salience >= 0.45
                            && bar.vocal_presence < 0.35
                            && bar.vocal_confidence.is_none_or(|v| v < 0.35)
                    })
                && (harmonic || percussion_only(b, bin, end))
        })?;
        let loop_length = gb.sec(input + bars as f32 * gb.meter()) - bin;
        // Release only after a whole number of source loops and on an outgoing
        // four-bar boundary. Fractional releases reorder the incoming phrase.
        let off_bar = (1..n as usize)
            .map(|i| i as f32)
            .filter(|u| {
                *u >= n * 0.25
                    && *u <= n * 0.75
                    && *u % 4. == 0.
                    && (*u * ga.meter() * factor / (bars as f32 * gb.meter()))
                        .fract()
                        .abs()
                        < 0.001
            })
            .min_by(|a, b| (a - n * 0.5).abs().total_cmp(&(b - n * 0.5).abs()))?;
        let exit_beat = input + bars as f32 * gb.meter();
        let lr_b_end = gb.sec(exit_beat + (n - off_bar) * ga.meter() * factor);
        if lr_b_end > b.duration_sec + 0.001
            || !covers_user_range(bin, lr_b_end, ctx.cues_in, b.sample_rate)
        {
            return miss!();
        }
        if !harmonic && !percussion_only(a, start, end) && !percussion_only(b, bin, lr_b_end) {
            return miss!();
        }
        Some((bars, loop_length, off_bar, lr_b_end))
    } else {
        None
    };
    let mut lanes = neutral();
    lanes.rate_a.nodes.clear();
    lanes.rate_b.nodes.clear();
    lanes.pitch_a = Polyline::constant(ctx.offset_a.pitch_semitones);
    lanes.pitch_b = Polyline::constant(ctx.offset_b.pitch_semitones + key_shift);
    let meter = ga.meter();
    let source = |grid: &Grid<'_>, beat: f32, scale: f32| {
        let count = n as usize * 64 + 1;
        let mut nodes = Vec::with_capacity(count);
        let beats = &grid.0.tempo.beats;
        if beats.len() >= 2 {
            let max_i = beats.len() - 2;
            for j in 0..count {
                let u = j as f32 * (1. / 64.);
                let b = beat + u * meter * scale;
                let i = (b.max(0.0) as usize).min(max_i);
                nodes.push((u, beats[i] + (b - i as f32) * (beats[i + 1] - beats[i])));
            }
        } else {
            for j in 0..count {
                let u = j as f32 * (1. / 64.);
                nodes.push((u, grid.sec(beat + u * meter * scale)));
            }
        }
        Polyline { nodes }
    };
    let source_a = source(&ga, start_beat, 1.);
    let mut source_b = if blend {
        source(&gb, input, factor)
    } else {
        Polyline::default()
    };
    let start_b = if blend || loop_roll { 0. } else { n };
    let playback = Playback {
        n,
        start_beat,
        input,
        factor,
        hold,
        blend,
        precomputed_overlap,
    };
    // Plain blends rank source windows before they consume playback seconds.
    // A varispeed proposal checks the real clock up front. Bridge and loop
    // candidates need it here for their tail and release calculations too.
    if blend && defer_blend {
        return Some(Timing {
            lanes,
            clock: Polyline::default(),
            master: Polyline::default(),
            source_a,
            source_b,
            b_end: blend_end,
            start_b,
            pending: Some(playback),
        });
    }
    let (mut clock, master, wall) = playback.integrate(ctx, &mut lanes, &source_a, &source_b)?;
    // Keep the plan alive for one incoming beat after the cut. This lets the
    // engine launch B exactly at n even when A finishes at the file boundary.
    let correction =
        ga.bpm(start_beat + n * ga.meter()) * ctx.offset_a.rate * factor / incoming_bpm;
    let bridge_rate = if !blend
        && (correction - 1.).abs() <= 0.08
        && grid_reliable(a, start, end)
        && grid_reliable(b, bin, (bin + 4. * 60. / incoming_bpm).min(b.duration_sec))
    {
        ctx.offset_b.rate * correction
    } else {
        ctx.offset_b.rate
    };
    let bridge_tail = 60. / incoming_bpm * ctx.offset_b.rate / bridge_rate;
    let mut b_end = if blend {
        blend_end
    } else {
        bin + bridge_tail * bridge_rate
    };
    if b_end > b.duration_sec + 0.001 || !covers_user_range(bin, b_end, ctx.cues_in, b.sample_rate)
    {
        return miss!();
    }
    if !blend {
        lanes.rate_b = Polyline::constant(bridge_rate);
        source_b = Polyline::default();
        clock.nodes.push((n + 0.25, wall as f32 + bridge_tail));
    }
    if let Some((bars, loop_length, off_bar, lr_b_end)) = loop_roll_plan {
        lanes.loop_b = Some(mixless_protocol::LoopOp {
            start_src_frame: (bin * b.sample_rate as f32).round() as u64,
            length_bars: bars,
            on_bar: 0.0,
            off_bar,
            length_src_frames: (loop_length * b.sample_rate as f32).round() as u64,
        });
        // Exit continues beyond the end of the final complete loop. It must
        // not restart the first loop bar once more at the release boundary.
        b_end = lr_b_end;
        lanes.rate_b.nodes.clear();
        clock.nodes.retain(|(u, _)| *u <= n);
        for j in 0..=n as usize * 64 {
            let u = j as f32 / 64.;
            // Unwrapped source seconds stay monotonic for the engine clock,
            // while rates follow the bars actually heard inside/after the loop.
            let elapsed_beats = u * ga.meter() * factor;
            let loop_beats = bars as f32 * gb.meter();
            let repeated = if u < off_bar {
                (elapsed_beats / loop_beats).floor()
            } else {
                (off_bar * ga.meter() * factor / loop_beats).round() - 1.
            };
            let beat = input + elapsed_beats - repeated * loop_beats;
            let rate =
                ga.bpm(start_beat + u * ga.meter()) * ctx.offset_a.rate * factor / gb.bpm(beat);
            if !(0.88..=1.12).contains(&(rate / ctx.offset_b.rate)) {
                return miss!();
            }
            lanes.rate_b.nodes.push((u, rate));
            source_b
                .nodes
                .push((u, repeated * loop_length + gb.sec(beat)));
        }
    }
    Some(Timing {
        lanes,
        clock,
        source_a,
        source_b,
        master,
        b_end,
        start_b,
        pending: None,
    })
}

pub(super) struct Playback {
    n: f32,
    start_beat: f32,
    input: f32,
    factor: f32,
    hold: bool,
    blend: bool,
    precomputed_overlap: Option<crate::tempo_masking::OverlapCurve>,
}

impl Playback {
    pub(super) fn integrate(
        self,
        ctx: &PlanContext<'_>,
        lanes: &mut AutomationLanes,
        source_a: &Polyline,
        source_b: &Polyline,
    ) -> Option<(Polyline, Polyline, f64)> {
        let Self {
            n,
            start_beat,
            input,
            factor,
            hold,
            blend,
            precomputed_overlap,
        } = self;
        let (a, b) = (ctx.outgoing, ctx.incoming);
        let (ga, gb) = (Grid(a), Grid(b));
        let start = source_a.nodes[0].1;
        let incoming_bpm = gb.bpm(input) * ctx.offset_b.rate;
        let bpm_start = ga.bpm(start_beat) * ctx.offset_a.rate;
        let mut clock = Polyline::default();
        let mut master = Polyline::default();
        let nodes = source_a.nodes.len() + 1;
        for line in [&mut clock, &mut master, &mut lanes.rate_a] {
            line.nodes.reserve(nodes);
        }
        if blend {
            lanes.rate_b.nodes.reserve(nodes);
        }
        let mut wall = 0f64;
        let mut prev_a = start as f64;
        let mut prev_rate = ctx.offset_a.rate as f64;
        let mut prev_log = bpm_start.ln();
        let target = if hold {
            bpm_start
        } else {
            incoming_bpm / factor
        };
        let bpm_start_log = bpm_start.ln();
        let log_change = (target / bpm_start).ln();
        let masked_glide = if blend && log_change != 0. {
            if let Some(curve) = precomputed_overlap {
                Some(curve)
            } else {
                let Some(curve) = crate::tempo_masking::overlap_curve(
                    a,
                    b,
                    start_beat,
                    input,
                    n,
                    factor,
                    ctx.offset_a.rate,
                    log_change,
                ) else {
                    return miss!();
                };
                Some(curve)
            }
        } else {
            None
        };
        struct BpmCursor<'a> {
            t: &'a TrackAnalysis,
            drift: bool,
            seg: usize,
            seg_start: f32,
            seg_end: f32,
            seg_bpm: f32,
            drift_idx: usize,
            drift_bpm: f32,
        }
        impl<'a> BpmCursor<'a> {
            fn new(t: &'a TrackAnalysis) -> Self {
                let mut lo = f32::INFINITY;
                let mut hi = 0f32;
                for s in &t.tempo.segments {
                    if s.bpm.is_finite() && s.bpm > 0. {
                        lo = lo.min(s.bpm);
                        hi = hi.max(s.bpm);
                    }
                }
                let drift = lo.is_finite() && lo > 0. && (hi / lo - 1.) > 0.002;
                let (seg_start, seg_end, seg_bpm) = if !drift && t.tempo.segments.is_empty() {
                    let raw = t.tempo.global_bpm;
                    let clamped = if raw.is_finite() && raw > 0.0 {
                        raw.clamp(20.0, 400.0)
                    } else {
                        120.0
                    };
                    (f32::NEG_INFINITY, f32::INFINITY, clamped)
                } else {
                    (f32::INFINITY, f32::NEG_INFINITY, 120.0)
                };
                Self {
                    t,
                    drift,
                    seg: 0,
                    seg_start,
                    seg_end,
                    seg_bpm,
                    drift_idx: usize::MAX,
                    drift_bpm: 120.0,
                }
            }
            #[inline(always)]
            fn at(&mut self, beat: f32) -> f32 {
                if !self.drift {
                    if beat >= self.seg_start && beat < self.seg_end {
                        return self.seg_bpm;
                    }
                } else if self.t.tempo.beats.len() >= 4 {
                    let i = (beat.max(0.).floor() as usize).min(self.t.tempo.beats.len() - 2);
                    if i == self.drift_idx {
                        return self.drift_bpm;
                    }
                }
                self.at_slow(beat)
            }
            #[cold]
            #[inline(never)]
            fn at_slow(&mut self, beat: f32) -> f32 {
                let t = self.t;
                if self.drift && t.tempo.beats.len() >= 4 {
                    let i = (beat.max(0.).floor() as usize).min(t.tempo.beats.len() - 2);
                    let lo = i.saturating_sub(1);
                    let hi = (i + 2).min(t.tempo.beats.len() - 1);
                    let span = t.tempo.beats[hi] - t.tempo.beats[lo];
                    if hi > lo && span > 0.05 {
                        let local = 60. * (hi - lo) as f32 / span;
                        if local.is_finite() && (20.0..=400.0).contains(&local) {
                            self.drift_idx = i;
                            self.drift_bpm = local;
                            return local;
                        }
                    }
                }
                let segs = &t.tempo.segments;
                let mut raw = t.tempo.global_bpm;
                if !segs.is_empty() {
                    let mut idx = self.seg.min(segs.len() - 1);
                    if beat < segs[idx].start_beat {
                        idx = 0;
                    }
                    while idx < segs.len() && beat >= segs[idx].end_beat {
                        idx += 1;
                    }
                    if idx < segs.len() {
                        self.seg = idx;
                        if beat >= segs[idx].start_beat
                            && beat < segs[idx].end_beat
                            && segs[idx].bpm > 0.0
                        {
                            raw = segs[idx].bpm;
                            let clamped = if raw.is_finite() && raw > 0.0 {
                                raw.clamp(20.0, 400.0)
                            } else {
                                120.0
                            };
                            if !self.drift {
                                self.seg_start = segs[idx].start_beat;
                                self.seg_end = segs[idx].end_beat;
                                self.seg_bpm = clamped;
                            }
                            return clamped;
                        }
                    }
                }
                if raw.is_finite() && raw > 0.0 {
                    raw.clamp(20.0, 400.0)
                } else {
                    120.0
                }
            }
        }
        let mut bpm_a = BpmCursor::new(a);
        let mut bpm_b = BpmCursor::new(b);
        let (mut lim_a, mut lim_b) = (0usize, 0usize);
        let meter_a = ga.meter();
        let const_bpm = (log_change == 0.).then(|| {
            let bpm = bpm_start_log.exp();
            (bpm, bpm.ln())
        });
        let mut prev_p_bits = u32::MAX;
        let mut prev_bpm_val = 0f32;
        let mut prev_bpm_log_val = 0f32;
        for j in 0..=n as usize * 64 {
            let u = j as f32 * (1. / 64.);
            let ba = start_beat + u * meter_a;
            let ta = source_a.nodes[j].1;
            let bpm_a_nat = bpm_a.at(ba);
            let (bpm, bpm_log) = if blend {
                if let Some((cb, cbl)) = const_bpm {
                    (cb, cbl)
                } else {
                    let p = masked_glide
                        .as_ref()
                        .map_or_else(|| ease(u / n), |curve| curve.progress_at(j));
                    let pb = p.to_bits();
                    if pb == prev_p_bits {
                        (prev_bpm_val, prev_bpm_log_val)
                    } else {
                        let b = (bpm_start_log + log_change * p).exp();
                        let bl = b.ln();
                        prev_p_bits = pb;
                        prev_bpm_val = b;
                        prev_bpm_log_val = bl;
                        (b, bl)
                    }
                }
            } else {
                (bpm_a_nat * ctx.offset_a.rate, 0.)
            };
            let ra = if blend {
                bpm / bpm_a_nat
            } else {
                ctx.offset_a.rate
            };
            if !(0.88..=1.12).contains(&(ra / ctx.offset_a.rate)) {
                return miss!();
            }
            let blend_b = if blend {
                let bb = input + u * meter_a * factor;
                Some((bb, source_b.nodes[j].1))
            } else {
                None
            };
            if j > 0 {
                let dt = 2. * (ta as f64 - prev_a) / (ra as f64 + prev_rate);
                if dt <= 0. {
                    return miss!();
                }
                if let Some(curve) = &masked_glide {
                    if bpm_log != prev_log {
                        let tb = blend_b.expect("masked_glide implies blend").1;
                        let limit = curve.limit_at(&mut lim_a, &mut lim_b, ta, tb);
                        let step_slope = (bpm_log - prev_log).abs() / dt as f32;
                        if step_slope > limit * 1.05 {
                            return miss!();
                        }
                    }
                }
                wall += dt;
            }
            clock.nodes.push((u, wall as f32));
            master.nodes.push((u, bpm));
            lanes.rate_a.nodes.push((u, ra));
            if let Some((bb, _)) = blend_b {
                let rb = bpm * factor / bpm_b.at(bb);
                if !(0.5..=2.).contains(&ra)
                    || !(0.5..=2.).contains(&rb)
                    || !(0.88..=1.12).contains(&(rb / ctx.offset_b.rate))
                {
                    return miss!();
                }
                lanes.rate_b.nodes.push((u, rb));
            }
            prev_a = ta as f64;
            prev_rate = ra as f64;
            prev_log = bpm_log;
        }
        Some((clock, master, wall))
    }
}

/// Scan the uniform source grid from prepare(). The same subdivision is
/// sampled on both decks. Use the exact interpolant even when multiplication
/// by the window length rounds u to either side of a knot.
pub(super) struct VoiceCursor<'a> {
    bars: &'a [mixless_protocol::BarFeature],
    grid: &'a [(f32, f32)],
    next: usize,
}

impl<'a> VoiceCursor<'a> {
    pub(super) fn new(t: &'a TrackAnalysis, source: &'a Polyline) -> Self {
        Self {
            bars: &t.bars,
            grid: &source.nodes,
            next: usize::MAX,
        }
    }
    #[inline]
    pub(super) fn source(&self, u: f32) -> f32 {
        let i = (u * 64.) as usize;
        let (a, x) = self.grid[i];
        let Some(&(b, y)) = self.grid.get(i + 1) else {
            return x;
        };
        let t = ((u - a) / (b - a)).clamp(0., 1.);
        x + t * (y - x)
    }
    #[inline]
    pub(super) fn level(&mut self, sec: f32, confidence: bool) -> f32 {
        // Seek on the first query and after every source-loop wrap.
        if self.next == usize::MAX || self.next > 0 && self.bars[self.next - 1].end_sec > sec {
            self.next = self.bars.partition_point(|b| b.end_sec <= sec);
        } else {
            while self.next < self.bars.len() && self.bars[self.next].end_sec <= sec {
                self.next += 1;
            }
        }
        self.bars
            .get(self.next)
            .filter(|b| b.start_sec <= sec)
            .map_or(1., |bar| {
                if confidence {
                    crate::vocals::risk(bar)
                } else {
                    bar.vocal_presence
                }
            })
    }
}

#[cfg(test)]
mod tests;
