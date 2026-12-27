//! Integrate source clocks and tempo curves before shaping audible envelopes.
use super::*;

/// Lazy representation of the uniform 1/64-bar source clock built by `prepare`.
/// Avoids allocating and filling thousands of `(u, sec)` knots for candidates
/// that fail early gates before `MixPlan` construction.
#[derive(Clone)]
pub(crate) enum SourceGrid {
    Empty,
    Uniform {
        beat: f32,
        n: usize,
        meter: f32,
        scale: f32,
    },
    Explicit(Vec<(f32, f32)>),
}

impl SourceGrid {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Uniform { n, .. } => n * 64 + 1,
            Self::Explicit(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn node_sec(&self, t: &TrackAnalysis, j: usize) -> f32 {
        match self {
            Self::Empty => 0.,
            &Self::Uniform {
                beat, meter, scale, ..
            } => {
                let u = j as f32 * (1. / 64.);
                let beats = &t.tempo.beats;
                if beats.len() >= 2 {
                    let b = beat + u * meter * scale;
                    let i = (b.max(0.0) as usize).min(beats.len() - 2);
                    beats[i] + (b - i as f32) * (beats[i + 1] - beats[i])
                } else {
                    Grid(t).sec(beat + u * meter * scale)
                }
            }
            Self::Explicit(v) => v[j].1,
        }
    }

    #[inline(always)]
    pub(crate) fn sample(&self, t: &TrackAnalysis, bar: f32) -> f32 {
        match self {
            Self::Empty => 0.0,
            Self::Explicit(v) => sample_nodes(v, bar),
            &Self::Uniform {
                beat,
                n,
                meter,
                scale,
            } => {
                if n == 0 || bar <= 0.0 {
                    return self.node_sec(t, 0);
                }
                let last_u = n as f32;
                let last_idx = n * 64;
                if bar >= last_u || !bar.is_finite() {
                    return self.node_sec(t, last_idx);
                }
                let i = (bar * 64.0) as usize;
                if i >= last_idx {
                    return self.node_sec(t, last_idx);
                }
                let a = i as f32 * (1. / 64.);
                let beats = &t.tempo.beats;
                if beats.len() >= 2 {
                    let max_i = beats.len() - 2;
                    let ba = beat + a * meter * scale;
                    let ia = (ba.max(0.0) as usize).min(max_i);
                    let x = beats[ia] + (ba - ia as f32) * (beats[ia + 1] - beats[ia]);
                    if bar == a {
                        return x + 0.0;
                    }
                    let b = (i + 1) as f32 * (1. / 64.);
                    let bb = beat + b * meter * scale;
                    let ib = (bb.max(0.0) as usize).min(max_i);
                    let y = beats[ib] + (bb - ib as f32) * (beats[ib + 1] - beats[ib]);
                    let frac = ((bar - a) / (b - a)).clamp(0.0, 1.0);
                    x + frac * (y - x)
                } else {
                    let x = self.node_sec(t, i);
                    if bar == a {
                        return x + 0.0;
                    }
                    let b = (i + 1) as f32 * (1. / 64.);
                    let y = self.node_sec(t, i + 1);
                    let frac = ((bar - a) / (b - a)).clamp(0.0, 1.0);
                    x + frac * (y - x)
                }
            }
        }
    }

    pub(crate) fn to_vec(&self, t: &TrackAnalysis) -> Vec<(f32, f32)> {
        match self {
            Self::Empty => Vec::new(),
            Self::Explicit(v) => v.clone(),
            &Self::Uniform {
                beat,
                n,
                meter,
                scale,
            } => {
                let count = n * 64 + 1;
                let beats = &t.tempo.beats;
                let mut nodes = Vec::with_capacity(count);
                if beats.len() >= 2 {
                    let max_i = beats.len() - 2;
                    for j in 0..count {
                        let u = j as f32 * (1. / 64.);
                        let b = beat + u * meter * scale;
                        let i = (b.max(0.0) as usize).min(max_i);
                        nodes.push((u, beats[i] + (b - i as f32) * (beats[i + 1] - beats[i])));
                    }
                } else {
                    let grid = Grid(t);
                    for j in 0..count {
                        let u = j as f32 * (1. / 64.);
                        nodes.push((u, grid.sec(beat + u * meter * scale)));
                    }
                }
                nodes
            }
        }
    }
}

pub(super) struct Timing {
    pub lanes: AutomationLanes,
    pub clock: Polyline,
    pub source_a: SourceGrid,
    pub source_b: SourceGrid,
    pub master: Polyline,
    pub b_end: f32,
    pub start_b: f32,
    pub pending: Option<Playback>,
}

/// Bit-exact equivalent of `Polyline::sample` on a `&[(f32, f32)]` slice with
/// an O(1) bracket fast path for uniform 1/64-bar source grids.
#[inline]
pub(crate) fn sample_nodes(nodes: &[(f32, f32)], bar: f32) -> f32 {
    let Some(&(first, value)) = nodes.first() else {
        return 0.0;
    };
    let len = nodes.len();
    if len == 1 || bar <= first {
        return value;
    }
    let last = nodes[len - 1];
    if bar >= last.0 {
        return last.1;
    }
    let i = (bar * 64.0) as usize;
    let next = if i + 1 < len && nodes[i].0 <= bar && bar < nodes[i + 1].0 {
        i + 1
    } else {
        nodes.partition_point(|(u, _)| *u <= bar)
    };
    if next > 0 && next < len {
        let (a, x) = nodes[next - 1];
        let (b, y) = nodes[next];
        let t = ((bar - a) / (b - a)).clamp(0.0, 1.0);
        return x + t * (y - x);
    }
    last.1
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
    let n_usize = n as usize;
    let source_a = SourceGrid::Uniform {
        beat: start_beat,
        n: n_usize,
        meter,
        scale: 1.,
    };
    let mut source_b = if blend {
        SourceGrid::Uniform {
            beat: input,
            n: n_usize,
            meter,
            scale: factor,
        }
    } else {
        SourceGrid::Empty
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
        source_b = SourceGrid::Empty;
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
        let mut lr_source_b = Vec::with_capacity(n as usize * 64 + 1);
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
            lr_source_b.push((u, repeated * loop_length + gb.sec(beat)));
        }
        source_b = SourceGrid::Explicit(lr_source_b);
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

pub(super) enum DeferredRates {
    Const {
        total_j: usize,
        bpm: f32,
        ra: f32,
        rb: Option<f32>,
    },
    VarispeedConstTracks {
        total_j: usize,
        n: f32,
        bpm_start_log: f32,
        log_change: f32,
        bpm_a0: f32,
        bpm_b0: f32,
        factor: f32,
        rb_end: f32,
        masked_glide: Option<crate::tempo_masking::OverlapCurve>,
    },
}

impl DeferredRates {
    #[inline]
    pub(super) fn rb_end(&self) -> Option<f32> {
        match *self {
            Self::Const { rb, .. } => rb,
            Self::VarispeedConstTracks { rb_end, .. } => Some(rb_end),
        }
    }

    pub(super) fn materialize(self, master: &mut Polyline, lanes: &mut AutomationLanes) {
        match self {
            Self::Const {
                total_j,
                bpm,
                ra,
                rb,
            } => {
                let ra = ra.clamp(0.5, 2.);
                let count = total_j + 1;
                master.nodes.reserve(count);
                lanes.rate_a.nodes.reserve(count);
                master
                    .nodes
                    .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), bpm)));
                lanes
                    .rate_a
                    .nodes
                    .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), ra)));
                if let Some(rb) = rb {
                    let rb = rb.clamp(0.5, 2.);
                    lanes.rate_b.nodes.reserve(count);
                    lanes
                        .rate_b
                        .nodes
                        .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), rb)));
                }
            }
            Self::VarispeedConstTracks {
                total_j,
                n,
                bpm_start_log,
                log_change,
                bpm_a0,
                bpm_b0,
                factor,
                masked_glide,
                ..
            } => {
                let count = total_j + 1;
                master.nodes.reserve(count);
                lanes.rate_a.nodes.reserve(count);
                lanes.rate_b.nodes.reserve(count);
                let mut prev_p_bits = u32::MAX;
                let mut prev_bpm = 0f32;
                let mut prev_ra = 0f32;
                let mut prev_rb = 0f32;
                for j in 0..=total_j {
                    let u = j as f32 * (1. / 64.);
                    let p = masked_glide
                        .as_ref()
                        .map_or_else(|| ease(u / n), |curve| curve.progress_at(j));
                    let pb = p.to_bits();
                    if pb != prev_p_bits {
                        let bpm = (bpm_start_log + log_change * p).exp();
                        prev_p_bits = pb;
                        prev_bpm = bpm;
                        prev_ra = (bpm / bpm_a0).clamp(0.5, 2.);
                        prev_rb = (bpm * factor / bpm_b0).clamp(0.5, 2.);
                    }
                    master.nodes.push((u, prev_bpm));
                    lanes.rate_a.nodes.push((u, prev_ra));
                    lanes.rate_b.nodes.push((u, prev_rb));
                }
            }
        }
    }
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
        source_a: &SourceGrid,
        source_b: &SourceGrid,
    ) -> Option<(Polyline, Polyline, f64)> {
        let (clock, master, wall, _, _) =
            self.integrate_inner(ctx, lanes, source_a, source_b, false)?;
        Some((clock, master, wall))
    }

    /// Integrate the playback clock while deferring `master_bpm` / `rate_a` /
    /// `rate_b` node materialization until a blend survives fitting, and
    /// capturing the `outgoing_source` nodes in the same pass.
    pub(super) fn integrate_deferred(
        self,
        ctx: &PlanContext<'_>,
        lanes: &mut AutomationLanes,
        source_a: &SourceGrid,
        source_b: &SourceGrid,
    ) -> Option<(
        Polyline,
        Polyline,
        f64,
        Option<DeferredRates>,
        Option<Vec<(f32, f32)>>,
    )> {
        self.integrate_inner(ctx, lanes, source_a, source_b, true)
    }

    fn integrate_inner(
        self,
        ctx: &PlanContext<'_>,
        lanes: &mut AutomationLanes,
        source_a: &SourceGrid,
        source_b: &SourceGrid,
        defer_rates: bool,
    ) -> Option<(
        Polyline,
        Polyline,
        f64,
        Option<DeferredRates>,
        Option<Vec<(f32, f32)>>,
    )> {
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
        let start = source_a.node_sec(a, 0);
        let incoming_bpm = gb.bpm(input) * ctx.offset_b.rate;
        let bpm_start = ga.bpm(start_beat) * ctx.offset_a.rate;
        let mut clock = Polyline::default();
        let mut master = Polyline::default();
        let total_j = n as usize * 64;
        let nodes = source_a.len() + 1;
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
        // Constant-rate fast path when neither deck drifts and both windows lie
        // inside a single tempo segment with zero tempo ramp.
        let bpm_a0 = bpm_a.at(start_beat);
        let const_a = !bpm_a.drift
            && start_beat >= bpm_a.seg_start
            && start_beat + n * meter_a < bpm_a.seg_end;
        let mut bpm_b0 = 120.0f32;
        let const_b = !blend || {
            bpm_b0 = bpm_b.at(input);
            !bpm_b.drift && input >= bpm_b.seg_start && input + n * meter_a * factor < bpm_b.seg_end
        };
        if const_a && const_b && (!blend || const_bpm.is_some()) {
            let bpm = if let Some((cb, _)) = const_bpm {
                if blend {
                    cb
                } else {
                    bpm_a0 * ctx.offset_a.rate
                }
            } else {
                bpm_a0 * ctx.offset_a.rate
            };
            let ra = if blend {
                bpm / bpm_a0
            } else {
                ctx.offset_a.rate
            };
            if !(0.88..=1.12).contains(&(ra / ctx.offset_a.rate)) {
                return miss!();
            }
            let rb = if blend {
                let rb = bpm * factor / bpm_b0;
                if !(0.5..=2.).contains(&ra)
                    || !(0.5..=2.).contains(&rb)
                    || !(0.88..=1.12).contains(&(rb / ctx.offset_b.rate))
                {
                    return miss!();
                }
                Some(rb)
            } else {
                None
            };
            let rate_sum = ra as f64 + ra as f64;
            let beats = &a.tempo.beats;
            clock.nodes.reserve(nodes);
            let mut out_nodes = if defer_rates && matches!(source_a, SourceGrid::Uniform { .. }) {
                Some(Vec::with_capacity(total_j + 1))
            } else {
                None
            };
            if let SourceGrid::Uniform {
                beat: sa_beat,
                meter: sa_meter,
                scale: sa_scale,
                ..
            } = *source_a
            {
                if beats.len() >= 2 {
                    let max_i = beats.len() - 2;
                    for j in 0..=total_j {
                        let u = j as f32 * (1. / 64.);
                        let ba = sa_beat + u * sa_meter * sa_scale;
                        let bi = (ba.max(0.0) as usize).min(max_i);
                        let ta = beats[bi] + (ba - bi as f32) * (beats[bi + 1] - beats[bi]);
                        if j > 0 {
                            let dt = 2. * (ta as f64 - prev_a) / rate_sum;
                            if dt <= 0. {
                                return miss!();
                            }
                            wall += dt;
                        }
                        clock.nodes.push((u, wall as f32));
                        if let Some(out) = &mut out_nodes {
                            out.push((u, ta));
                        }
                        prev_a = ta as f64;
                    }
                } else {
                    for j in 0..=total_j {
                        let u = j as f32 * (1. / 64.);
                        let ta = source_a.node_sec(a, j);
                        if j > 0 {
                            let dt = 2. * (ta as f64 - prev_a) / rate_sum;
                            if dt <= 0. {
                                return miss!();
                            }
                            wall += dt;
                        }
                        clock.nodes.push((u, wall as f32));
                        if let Some(out) = &mut out_nodes {
                            out.push((u, ta));
                        }
                        prev_a = ta as f64;
                    }
                }
            } else {
                for j in 0..=total_j {
                    let u = j as f32 * (1. / 64.);
                    let ta = source_a.node_sec(a, j);
                    if j > 0 {
                        let dt = 2. * (ta as f64 - prev_a) / rate_sum;
                        if dt <= 0. {
                            return miss!();
                        }
                        wall += dt;
                    }
                    clock.nodes.push((u, wall as f32));
                    prev_a = ta as f64;
                }
            }
            if defer_rates {
                return Some((
                    clock,
                    master,
                    wall,
                    Some(DeferredRates::Const {
                        total_j,
                        bpm,
                        ra,
                        rb,
                    }),
                    out_nodes,
                ));
            }
            master.nodes.reserve(nodes);
            lanes.rate_a.nodes.reserve(nodes);
            master
                .nodes
                .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), bpm)));
            lanes
                .rate_a
                .nodes
                .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), ra)));
            if let Some(rb) = rb {
                lanes.rate_b.nodes.reserve(nodes);
                lanes
                    .rate_b
                    .nodes
                    .extend((0..=total_j).map(|j| (j as f32 * (1. / 64.), rb)));
            }
            return Some((clock, master, wall, None, None));
        }
        clock.nodes.reserve(nodes);
        let mut out_nodes = if defer_rates && matches!(source_a, SourceGrid::Uniform { .. }) {
            Some(Vec::with_capacity(total_j + 1))
        } else {
            None
        };
        let defer_varispeed = defer_rates && blend && const_a && const_b && const_bpm.is_none();
        if !defer_varispeed {
            master.nodes.reserve(nodes);
            lanes.rate_a.nodes.reserve(nodes);
            if blend {
                lanes.rate_b.nodes.reserve(nodes);
            }
        }
        let beats_a = &a.tempo.beats;
        let sa_uniform = match *source_a {
            SourceGrid::Uniform {
                beat, meter, scale, ..
            } if beats_a.len() >= 2 => Some((beat, meter, scale, beats_a.len() - 2)),
            _ => None,
        };
        let mut prev_p_bits = u32::MAX;
        let mut prev_bpm_val = 0f32;
        let mut prev_bpm_log_val = 0f32;
        let mut prev_ra = 0f32;
        let mut prev_rb = 0f32;
        for j in 0..=total_j {
            let u = j as f32 * (1. / 64.);
            let ta = if let Some((sa_beat, sa_meter, sa_scale, max_i)) = sa_uniform {
                let ba = sa_beat + u * sa_meter * sa_scale;
                let bi = (ba.max(0.0) as usize).min(max_i);
                beats_a[bi] + (ba - bi as f32) * (beats_a[bi + 1] - beats_a[bi])
            } else {
                source_a.node_sec(a, j)
            };
            let mut p_unchanged = false;
            let (bpm, bpm_log) = if blend {
                if let Some((cb, cbl)) = const_bpm {
                    (cb, cbl)
                } else {
                    let p = masked_glide
                        .as_ref()
                        .map_or_else(|| ease(u / n), |curve| curve.progress_at(j));
                    let pb = p.to_bits();
                    if pb == prev_p_bits {
                        p_unchanged = true;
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
                let bpm_a_nat = if const_a {
                    bpm_a0
                } else {
                    bpm_a.at(start_beat + u * meter_a)
                };
                (bpm_a_nat * ctx.offset_a.rate, 0.)
            };
            // On flat cells of a masked tempo glide with constant natural BPMs,
            // `ra`, `rb`, and `bpm_log` are unchanged from the prior validated step.
            if blend && p_unchanged && const_a && const_b {
                let dt = 2. * (ta as f64 - prev_a) / (prev_ra as f64 + prev_rate);
                if dt <= 0. {
                    return miss!();
                }
                wall += dt;
                clock.nodes.push((u, wall as f32));
                if let Some(out) = &mut out_nodes {
                    out.push((u, ta));
                }
                if !defer_varispeed {
                    master.nodes.push((u, bpm));
                    lanes.rate_a.nodes.push((u, prev_ra));
                    lanes.rate_b.nodes.push((u, prev_rb));
                }
                prev_a = ta as f64;
                prev_rate = prev_ra as f64;
                continue;
            }
            let ra = if blend {
                let bpm_a_nat = if const_a {
                    bpm_a0
                } else {
                    bpm_a.at(start_beat + u * meter_a)
                };
                bpm / bpm_a_nat
            } else {
                ctx.offset_a.rate
            };
            if !(0.88..=1.12).contains(&(ra / ctx.offset_a.rate)) {
                return miss!();
            }
            if j > 0 {
                let dt = 2. * (ta as f64 - prev_a) / (ra as f64 + prev_rate);
                if dt <= 0. {
                    return miss!();
                }
                if let Some(curve) = &masked_glide {
                    if bpm_log != prev_log {
                        let tb = source_b.node_sec(b, j);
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
            if let Some(out) = &mut out_nodes {
                out.push((u, ta));
            }
            if !defer_varispeed {
                master.nodes.push((u, bpm));
                lanes.rate_a.nodes.push((u, ra));
            }
            if blend {
                let bpm_b_nat = if const_b {
                    bpm_b0
                } else {
                    bpm_b.at(input + u * meter_a * factor)
                };
                let rb = bpm * factor / bpm_b_nat;
                if !(0.5..=2.).contains(&ra)
                    || !(0.5..=2.).contains(&rb)
                    || !(0.88..=1.12).contains(&(rb / ctx.offset_b.rate))
                {
                    return miss!();
                }
                if !defer_varispeed {
                    lanes.rate_b.nodes.push((u, rb));
                }
                prev_ra = ra;
                prev_rb = rb;
            }
            prev_a = ta as f64;
            prev_rate = ra as f64;
            prev_log = bpm_log;
        }
        let deferred = defer_varispeed.then_some(DeferredRates::VarispeedConstTracks {
            total_j,
            n,
            bpm_start_log,
            log_change,
            bpm_a0,
            bpm_b0,
            factor,
            rb_end: prev_rb,
            masked_glide,
        });
        Some((clock, master, wall, deferred, out_nodes))
    }
}

/// Scan the uniform source grid from prepare(). The same subdivision is
/// sampled on both decks. Use the exact interpolant even when multiplication
/// by the window length rounds u to either side of a knot.
pub(super) struct VoiceCursor<'a> {
    track: &'a TrackAnalysis,
    bars: &'a [mixless_protocol::BarFeature],
    grid: &'a SourceGrid,
    next: usize,
}

impl<'a> VoiceCursor<'a> {
    pub(super) fn new(t: &'a TrackAnalysis, source: &'a SourceGrid) -> Self {
        Self {
            track: t,
            bars: &t.bars,
            grid: source,
            next: usize::MAX,
        }
    }
    #[inline]
    pub(super) fn source(&self, u: f32) -> f32 {
        self.grid.sample(self.track, u)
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
