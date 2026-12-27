//! Pure next-pair planning. No decoding, devices or I/O; optional bounded one-track lookahead.
pub mod cue_policy;
mod handoff;
#[macro_use]
pub mod trace;
mod instant;
mod progression;
#[cfg(test)]
mod stem_regressions;
pub use handoff::{quick_mix_out, short_handoff};
pub use performance::{performance_moves, LiveMoves, PerformanceLane, PerformanceMove};
mod arrangement;
mod bridge;
mod candidates;
mod choreography;
mod compile;
mod composition;
pub mod constraints;
mod continuity;
mod cursor;
mod drops;
mod drum_build;
mod duration;
mod energy;
mod experience;
pub use experience::established_entry;
mod eq;
mod filtered;
mod foreground;
mod grid;
mod level;
mod lookahead;
mod melody;
mod melody_release;
mod memo;
pub use memo::{plan_buffer_bytes, PlanSession, PlanSessionScope};
mod musical;
mod naturalness;
pub mod order;
mod part_routing;
pub mod performance;
mod phrasing;
mod pitch_recovery;
mod policy;
mod recovery;
mod regime;
mod rhythm;
mod ride;
mod scheduling;
pub use order::parallel::with_playback_workers;
pub mod score;
mod send_fx;
pub mod six;
mod smooth;
mod spectrum;
mod stem_mix;
mod tempo_masking;
mod tempo_recovery;
mod varispeed;
mod vocals;

use constraints::{covers_user_range, user_range};
use grid::Grid;
use mixless_protocol::{
    BarMap, Cue, MixPlan, PerformanceOffset, StrategyId, TrackAnalysis, WhoStretches,
};

pub const SCORE_THRESHOLD: f32 = 0.35;
// Bass swap wins ties for stable kicks, as in the documented 128/126 fixture.
pub const STRATEGIES: [StrategyId; 9] = [
    StrategyId::BassSwap,
    StrategyId::PhraseBlend,
    StrategyId::DropCut,
    StrategyId::EchoOut,
    StrategyId::FilterSweep,
    StrategyId::LoopConstruct,
    StrategyId::ScratchCut,
    StrategyId::BreakToIntro,
    StrategyId::EnergyHold,
];

#[derive(Debug, Clone)]
pub struct PlannerOptions {
    /// Match the inaudible incoming deck to the sounding outgoing key, then
    /// hold it. Prefer the same key, then a compatible key within `score::MAX_KEY_SHIFT`.
    pub harmonic_key_shift: bool,
    /// Audition-oriented policy. False preserves the original catalog golden tables.
    pub smooth: bool,
    pub who_stretches: WhoStretches,
    pub literal_half_double: bool,
    /// Optional catalog selection; hard constraints still apply.
    pub strategy: Option<StrategyId>,
    /// Do not schedule a transition behind the audible outgoing playhead.
    pub earliest_outgoing_sec: f32,
    /// Source position where this pass became established in the foreground.
    /// Use `established_entry` when carrying a preceding transition forward.
    pub outgoing_entry_sec: f32,
    /// Both decks will play aligned stem buffers, enabling drum-layered blends
    /// where tonal material would otherwise clash.
    pub stem_playback: bool,
    /// Own arrangement, scoring and automation for DeFormer evidence.
    /// Kept distinct from PCM availability, including during preparation.
    pub six_stems: bool,
    /// Automatic headline accents require Active; explicit strategies remain available.
    pub live_moves: LiveMoves,
    /// Recently chosen strategies in the current set (most recent last), used to
    /// vary transitions musically without repeating headline accents back-to-back.
    pub recent_strategies: Vec<StrategyId>,
    /// Directional set energy progression for Best playlist ordering.
    pub set_arc: order::SetArc,
}
impl Default for PlannerOptions {
    fn default() -> Self {
        Self {
            harmonic_key_shift: false,
            smooth: true,
            who_stretches: WhoStretches::B,
            literal_half_double: false,
            strategy: None,
            earliest_outgoing_sec: 0.0,
            outgoing_entry_sec: 0.0,
            stem_playback: false,
            six_stems: false,
            live_moves: LiveMoves::Subtle,
            recent_strategies: Vec::new(),
            set_arc: order::SetArc::Flow,
        }
    }
}
impl PlannerOptions {
    // Smooth candidate scoring and finalization must use the same mixer.
    fn arrange_stems(&self, ctx: &PlanContext<'_>, plan: &mut MixPlan) {
        if self.six_stems {
            six::arrange(ctx, plan, self.stem_playback);
        } else {
            stem_mix::arrange(ctx, plan, self.stem_playback);
        }
    }

    // Dry tracks are universal. A mode change can supersede a whole set
    // while another task is preparing its pairs.
    fn accepts(&self, track: &TrackAnalysis) -> bool {
        track
            .stems
            .as_ref()
            .is_none_or(|s| s.six_lanes() == self.six_stems)
    }
}

#[derive(Default)]
pub struct Planner {
    pub options: PlannerOptions,
}

pub struct PlanContext<'a> {
    pub outgoing: &'a TrackAnalysis,
    pub incoming: &'a TrackAnalysis,
    pub cues_out: &'a [Cue],
    pub cues_in: &'a [Cue],
    pub offset_a: PerformanceOffset,
    pub offset_b: PerformanceOffset,
}

#[derive(Clone)]
pub(crate) struct Candidate {
    strategy: StrategyId,
    n: u16,
    start_sec: f32,
    out_sec: f32,
    in_sec: f32,
    end_sec: f32,
    out_beat: f32,
    in_beat: f32,
    start_beat: f32,
    beat_factor: f32,
    bar_map: BarMap,
    ratio: f32,
    rate_a: f32,
    rate_b: f32,
    key_score: f32,
    shift_b: f32,
    offset_a: PerformanceOffset,
    offset_b: PerformanceOffset,
    literal: bool,
}

mod evidence;

/// Every worker owns evidence scopes tied to these immutable input borrows.
/// Rayon jobs may execute on a different thread or nest on the current one.
pub(crate) fn with_evidence<T>(ctx: &PlanContext<'_>, stems: bool, f: impl FnOnce() -> T) -> T {
    evidence::Prepared::new(ctx, stems).run(f)
}

impl Planner {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_options(options: PlannerOptions) -> Self {
        Self { options }
    }

    pub fn plan_pair(
        &self,
        a: &TrackAnalysis,
        b: &TrackAnalysis,
        cues_a: &[Cue],
        cues_b: &[Cue],
        offset_a: PerformanceOffset,
        offset_b: PerformanceOffset,
    ) -> MixPlan {
        self.plan_next(&PlanContext {
            outgoing: a,
            incoming: b,
            cues_out: cues_a,
            cues_in: cues_b,
            offset_a,
            offset_b,
        })
    }

    pub fn plan_next(&self, ctx: &PlanContext<'_>) -> MixPlan {
        Self::for_playback(self.standalone(ctx))
    }

    // Preparation can deduct a tempo cost from a zero-score blend. Keep
    // signed margins throughout search, lookahead and Best ordering. Only
    // the exported summary must fit the engine's unit interval.
    fn for_playback(mut plan: MixPlan) -> MixPlan {
        if let Some(summary) = &mut plan.summary {
            if summary.score.is_finite() {
                summary.score = summary.score.clamp(0., 1.);
            }
        }
        plan
    }

    // At the end of a set there is no departure forecast, but the same
    // entrance shortlist can still offer a better sounding key. Keep the
    // original winner on ties, including missing pitch evidence.
    fn standalone(&self, ctx: &PlanContext<'_>) -> MixPlan {
        if !self.options.harmonic_key_shift
            || !self.options.smooth
            || self.options.strategy.is_some()
            || ctx.outgoing.tonal_frames.is_empty()
            || ctx.incoming.tonal_frames.is_empty()
        {
            return self.ranked_next(ctx);
        }
        let session = memo::Session::new(&[ctx.outgoing, ctx.incoming]);
        let _scope = session.enter();
        let candidates = self.plan_choices(ctx, true);
        let _ev = level::evidence::Evidence::new(ctx.outgoing, ctx.incoming).enter();
        let priority = score::entrance_priority(ctx, &candidates);
        candidates
            .into_iter()
            .rev()
            .max_by_key(|p| {
                experience::with_plan_eval(p, ctx.outgoing, ctx.incoming, || priority(p))
            })
            .expect("planner always returns a plan or a failure")
    }

    fn ranked_next(&self, ctx: &PlanContext<'_>) -> MixPlan {
        let session = memo::Session::new(&[ctx.outgoing, ctx.incoming]);
        let _scope = session.enter();
        self.plan_choices(ctx, false).remove(0)
    }

    fn plan_choices(&self, ctx: &PlanContext<'_>, collect: bool) -> Vec<MixPlan> {
        memo::plans(ctx, &self.options, collect, || {
            self.compute_choices(ctx, collect)
        })
    }

    // The cold cost matrix already visits every directed pair at most once.
    // Its caller holds the playlist session for shared source measurements.
    // Keep the numeric cost there and avoid cloning the full automation into
    // the memo reserved for the later lookahead and repair searches.
    fn compute_choices(&self, ctx: &PlanContext<'_>, collect: bool) -> Vec<MixPlan> {
        with_evidence(ctx, self.options.stem_playback, || {
            let mut choices = Vec::new();
            let plan = self.plan_next_base(ctx, collect.then_some(&mut choices), false);
            choices.retain(|p| {
                p.t_in_b != plan.t_in_b || p.t_out_a != plan.t_out_a || p.t_end_b != plan.t_end_b
            });
            choices.insert(0, plan);
            let mut results = Vec::with_capacity(choices.len());
            for p in choices {
                self.finish_choices(ctx, p, collect, &mut results);
            }
            results
        })
    }

    /// Called only after the complete bounded policy failed. Keep its cache
    /// separate by not writing supplemental results into bounded plan memo.
    fn expanded_plan(&self, ctx: &PlanContext<'_>) -> MixPlan {
        let session = memo::Session::new(&[ctx.outgoing, ctx.incoming]);
        let _scope = session.enter();
        with_evidence(ctx, self.options.stem_playback, || {
            self.finish_plan(ctx, self.plan_next_base(ctx, None, true))
        })
    }

    fn finish_plan(&self, ctx: &PlanContext<'_>, plan: MixPlan) -> MixPlan {
        let mut results = Vec::with_capacity(1);
        self.finish_choices(ctx, plan, false, &mut results);
        results.pop().unwrap()
    }

    fn finish_choices(
        &self,
        ctx: &PlanContext<'_>,
        mut plan: MixPlan,
        collect: bool,
        results: &mut Vec<MixPlan>,
    ) {
        self.options.arrange_stems(ctx, &mut plan);
        eq::arrange(ctx, &mut plan);
        send_fx::arrange(ctx, &mut plan);
        let tuning = score::tuning(&plan, ctx);
        // Prefer the original tuning on ties. Only lookahead needs the
        // second route, and only when no tonal parts meet in this exchange.
        let alternative = (collect && tuning == score::Tuning::Either).then(|| plan.clone());
        let restore = |plan: &mut MixPlan| {
            plan.lanes.pitch_b = mixless_protocol::Polyline::constant(ctx.offset_b.pitch_semitones);
            plan.incoming_offset_end.pitch_semitones = ctx.offset_b.pitch_semitones;
        };
        if tuning != score::Tuning::Planned {
            restore(&mut plan);
        }
        for mut plan in std::iter::once(plan).chain(alternative) {
            // A competing lead can be attenuated only after its sounding
            // pitch is known. Retain that checked envelope and reassess the
            // remaining overlap without applying the attenuation twice.
            if melody_release::arrange(&mut plan, ctx)
                && score::tuning(&plan, ctx) == score::Tuning::Original
            {
                restore(&mut plan);
            }
            // Every path ends here, so every lane is clamped to the range the
            // engine accepts before the plan is handed out.
            level::sanitize(&mut plan);
            plan.source_sample_rates = [ctx.outgoing.sample_rate, ctx.incoming.sample_rate];
            if self.options.six_stems {
                six::finish(ctx, &mut plan, self.options.stem_playback);
            }
            results.push(plan);
        }
    }

    fn plan_next_base(
        &self,
        ctx: &PlanContext<'_>,
        choices: Option<&mut Vec<MixPlan>>,
        expand: bool,
    ) -> MixPlan {
        let fail = |message: &str| MixPlan {
            failure_reason: Some(message.into()),
            ..MixPlan::default()
        };
        let (a, b) = (ctx.outgoing, ctx.incoming);
        for track in [a, b] {
            if !self.options.accepts(track) {
                return fail("Stem analysis belongs to another mixer");
            }
            if let Err(message) = memo::validate_track(track, validate_track_analysis) {
                return fail(message);
            }
        }
        for offset in [ctx.offset_a, ctx.offset_b] {
            if !offset.rate.is_finite()
                || !(0.5..=2.0).contains(&offset.rate)
                || !offset.pitch_semitones.is_finite()
                || offset.pitch_semitones.abs() > 24.0
            {
                return fail("Invalid performance offset");
            }
        }
        if !self.options.earliest_outgoing_sec.is_finite() {
            return fail("Invalid outgoing playhead");
        }
        if self.options.smooth {
            if expand {
                return smooth::expanded(ctx, &self.options)
                    .unwrap_or_else(|| fail("No additional safe whole-bar transition"));
            }
            return smooth::plan(ctx, &self.options, choices);
        }
        let outs = candidates::candidates(a, ctx.cues_out, true);
        let ins = candidates::candidates(b, ctx.cues_in, false);
        let mut best: Option<(f32, Candidate)> = None;
        for &o in &outs {
            for &i in &ins {
                for strategy in STRATEGIES {
                    if self.options.strategy.is_some_and(|s| s != strategy) {
                        continue;
                    }
                    if let Some(c) = self.candidate(ctx, o, i, strategy, false) {
                        if let Some(sc) = score::score(&c, a, b, ctx.cues_out, ctx.cues_in) {
                            if best
                                .as_ref()
                                .is_none_or(|(previous, _)| sc > *previous + 0.00001)
                            {
                                best = Some((sc, c));
                            }
                        }
                    }
                }
            }
        }
        if let Some((sc, c)) = best {
            if sc >= SCORE_THRESHOLD {
                return compile::compile(&c, a, b, sc, false);
            }
        }
        // Fallback is constrained too. Prefer the first incoming downbeat and
        // the final outgoing high-energy section; shorten only when necessary.
        let mut fallback_ins = ins;
        fallback_ins.sort_by(f32::total_cmp);
        for &o in &outs {
            for &i in &fallback_ins {
                if let Some(c) = self.candidate(ctx, o, i, StrategyId::FallbackSwapFilter, true) {
                    return compile::compile(&c, a, b, 0.0, true);
                }
            }
        }
        fail(
            "No safe remaining window satisfies track bounds, user mix-in/out cues and vocal exclusions",
        )
    }

    fn candidate(
        &self,
        ctx: &PlanContext<'_>,
        out_beat: f32,
        in_beat: f32,
        strategy: StrategyId,
        fallback: bool,
    ) -> Option<Candidate> {
        let (a, b) = (ctx.outgoing, ctx.incoming);
        let ga = Grid(a);
        let gb = Grid(b);
        let bpm_a = ga.bpm((out_beat - 0.01).max(0.0)) * ctx.offset_a.rate;
        let bpm_b = gb.bpm(in_beat) * ctx.offset_b.rate;
        let ratio = bpm_a / bpm_b;
        let double = (ratio / 2.0 - 1.0).abs() < 0.08;
        let half = (ratio / 0.5 - 1.0).abs() < 0.08;
        let literal = self.options.literal_half_double && (double || half);
        let (bar_map, beat_factor) = if !literal && (double || half) {
            (
                BarMap::TwoToOne {
                    outgoing_is_double: double,
                },
                if double { 0.5 } else { 2.0 },
            )
        } else {
            (BarMap::OneToOne, 1.0)
        };
        let correction = ratio * beat_factor;
        let who = if strategy == StrategyId::EnergyHold {
            WhoStretches::B
        } else {
            self.options.who_stretches
        };
        let (rate_a, rate_b) = match who {
            WhoStretches::A => (ctx.offset_a.rate / correction, ctx.offset_b.rate),
            WhoStretches::B => (ctx.offset_a.rate, ctx.offset_b.rate * correction),
            WhoStretches::Both => (
                ctx.offset_a.rate / correction.sqrt(),
                ctx.offset_b.rate * correction.sqrt(),
            ),
        };
        // Stretching a deck past 1.5x (or under 0.67x) no longer sounds like
        // the same record, so such a pair is not blended and no tempo ramp is
        // attempted: a jump near 2x is mixed in half/double time through
        // `BarMap::TwoToOne`, and the smooth planner bridges the remaining
        // gaps at native rate. A literal half/double pairing plays one deck
        // at 2x by design.
        let rates = if literal { 0.5..=2.0 } else { 0.67..=1.5 };
        if !rates.contains(&rate_a) || !rates.contains(&rate_b) {
            return None;
        }
        let out_sec = ga.sec(out_beat);
        let in_sec = gb.sec(in_beat);
        // Require phrase boundary for exits WITHOUT user cues, but relax when tempo is close:
        // compatible BPM (ratio ~1.0) should blend even without measured phrase evidence.
        let tempo_allows = correction >= 0.85 && correction <= 1.18;
        if user_range(ctx.cues_out, a.sample_rate).is_none()
            && !phrasing::exit_boundary(a, out_sec)
            && !tempo_allows
        {
            return None;
        }
        let mut n = strategy.default_bars();
        let mut required = 1;
        if let Some((min, _)) = user_range(ctx.cues_out, a.sample_rate) {
            required = required.max(
                ((out_beat - ga.floor_bar(min)) / ga.meter())
                    .ceil()
                    .max(1.0) as u16,
            );
        }
        if let Some((_, max)) = user_range(ctx.cues_in, b.sample_rate) {
            required = required.max(
                ((gb.ceil_bar(max) - in_beat) / (ga.meter() * beat_factor))
                    .ceil()
                    .max(1.0) as u16,
            );
        }
        n = n.max(required);
        let earliest = ga.ceil_bar(self.options.earliest_outgoing_sec.max(0.0));
        let available_a = ((out_beat - earliest) / ga.meter() + 0.00001)
            .floor()
            .max(0.0) as u16;
        let available_b = ((gb.beat(b.duration_sec) - in_beat) / (ga.meter() * beat_factor)
            + 0.00001)
            .floor()
            .max(0.0) as u16;
        if fallback {
            n = n.min(available_a).min(available_b);
        }
        if n == 0 || n < required || n > available_a || n > available_b {
            return None;
        }
        let start_beat = out_beat - n as f32 * ga.meter();
        let start_sec = ga.sec(start_beat);
        let end_sec = gb.sec(in_beat + n as f32 * ga.meter() * beat_factor);
        if start_sec < 0.0
            || out_sec > a.duration_sec + 0.001
            || end_sec > b.duration_sec + 0.001
            || !covers_user_range(start_sec, out_sec, ctx.cues_out, a.sample_rate)
            || !covers_user_range(in_sec, end_sec, ctx.cues_in, b.sample_rate)
        {
            return None;
        }
        // Loop content is not a continuous source range; don't claim to cover
        // explicit incoming cues beyond its actual exit playhead.
        if strategy == StrategyId::LoopConstruct && user_range(ctx.cues_in, b.sample_rate).is_some()
        {
            return None;
        }
        let (key_score, proposed_shift, reliable) = score::overlap_key_match(
            a,
            b,
            (start_sec, out_sec),
            (in_sec, end_sec),
            ctx.offset_a.pitch_semitones,
            ctx.offset_b.pitch_semitones,
        )
        .unwrap_or_else(|| {
            score::window_key_match(
                a,
                b,
                out_sec,
                in_sec,
                ctx.offset_a.pitch_semitones,
                ctx.offset_b.pitch_semitones,
            )
        });
        let shift_b = if self.options.harmonic_key_shift && reliable {
            proposed_shift
        } else {
            0.
        };
        let candidate = Candidate {
            strategy,
            n,
            start_sec,
            out_sec,
            in_sec,
            end_sec,
            out_beat,
            in_beat,
            start_beat,
            beat_factor,
            bar_map,
            ratio,
            rate_a,
            rate_b,
            key_score: score::applied_key_score(key_score, proposed_shift, shift_b),
            shift_b,
            offset_a: ctx.offset_a,
            offset_b: ctx.offset_b,
            literal,
        };
        // Musical hard exclusions apply to the fallback as well.
        (!score::vocal_forbidden(&candidate, a, b)).then_some(candidate)
    }
}

fn validate_track_analysis(track: &TrackAnalysis) -> Result<(), &'static str> {
    if !memo::stems_valid(track) {
        return Err("Invalid or incomplete stem evidence");
    }
    if track.moments.iter().any(|m| {
        ![
            m.start_sec,
            m.end_sec,
            m.rms,
            m.onset,
            m.sustain,
            m.attack_sec,
            m.low_onset,
        ]
        .iter()
        .all(|v| v.is_finite())
            || m.start_sec < 0.
            || m.end_sec <= m.start_sec
            || m.end_sec > track.duration_sec + 0.1
            || m.rms < 0.
            || ![m.onset, m.sustain, m.low_onset]
                .iter()
                .all(|v| (0. ..=1.).contains(v))
            || m.band_db
                .iter()
                .chain(m.chroma.iter())
                .any(|v| !v.is_finite())
            || m.chroma.iter().any(|v| *v < 0.)
            || m.pitch_midi.is_some_and(|v| !v.is_finite())
            || m.vocal_confidence
                .is_some_and(|v| !v.is_finite() || !(0. ..=1.).contains(&v))
    }) || track
        .moments
        .windows(2)
        .any(|p| p[0].end_sec > p[1].start_sec + 0.001)
    {
        return Err("Invalid spectral observations");
    }
    if track.bars.iter().any(|b| {
        !b.start_sec.is_finite()
            || !b.end_sec.is_finite()
            || b.start_sec < 0.
            || b.end_sec <= b.start_sec
            || b.end_sec > track.duration_sec + 0.1
            || !b.rms.is_finite()
            || b.rms < 0.
            || !b.crest.is_finite()
            || b.crest < 0.
            || !b.onset_density.is_finite()
            || b.onset_density < 0.
            || [b.low_db, b.mid_db, b.high_db, b.energy_slope]
                .iter()
                .any(|v| !v.is_finite())
            || [b.vocal_presence, b.kick_salience, b.hat_salience]
                .iter()
                .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            || b.vocal_confidence
                .is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
            || b.chroma.iter().any(|v| !v.is_finite() || *v < 0.)
    }) || track
        .bars
        .windows(2)
        .any(|p| p[1].start_sec < p[0].end_sec - 0.001)
    {
        return Err("Invalid or overlapping bar features");
    }
    if track.tonal_frames.iter().any(|f| {
        !f.start_sec.is_finite()
            || !f.end_sec.is_finite()
            || f.start_sec < 0.
            || f.end_sec <= f.start_sec
            || f.end_sec > track.duration_sec + 0.1
            || f.chroma.iter().any(|v| !v.is_finite() || *v < 0.)
    }) || track
        .tonal_frames
        .windows(2)
        .any(|p| p[0].end_sec > p[1].start_sec + 0.001)
    {
        return Err("Invalid tonal observations");
    }
    if track.sections.iter().any(|s| {
        !s.start_sec.is_finite()
            || !s.end_sec.is_finite()
            || s.start_sec < 0.
            || s.end_sec <= s.start_sec
            || s.end_sec > track.duration_sec + 0.1
    }) {
        return Err("Invalid section bounds");
    }
    if track.mix_regions.iter().any(|r| {
        ![
            r.start_sec,
            r.end_sec,
            r.anchor_sec,
            r.confidence,
            r.vocal_risk,
            r.kick,
            r.rms,
            r.key_confidence,
        ]
        .iter()
        .all(|v| v.is_finite())
            || r.start_sec < 0.
            || r.end_sec <= r.start_sec
            || r.end_sec > track.duration_sec + 0.1
            || r.anchor_sec < r.start_sec
            || r.anchor_sec > r.end_sec
            || ![r.confidence, r.vocal_risk, r.kick, r.key_confidence]
                .iter()
                .all(|v| (0.0..=1.0).contains(v))
            || r.rms < 0.
    }) {
        return Err("Invalid mix region evidence");
    }
    if !track.duration_sec.is_finite()
        || track.duration_sec <= 0.0
        || track.sample_rate == 0
        || track.tempo.meter_num == 0
        || track.tempo.beats.iter().any(|t| !t.is_finite() || *t < 0.0)
        || track.tempo.beats.windows(2).any(|p| p[1] <= p[0])
        || track
            .tempo
            .downbeats
            .iter()
            .any(|t| !t.is_finite() || *t < 0.0)
        || track.tempo.downbeats.windows(2).any(|p| p[1] <= p[0])
        || track.phrase_boundaries.iter().any(|p| {
            !p.time_sec.is_finite()
                || p.time_sec < 0.
                || p.time_sec > track.duration_sec + 0.1
                || !p.confidence.is_finite()
                || !(0.0..=1.0).contains(&p.confidence)
                || !p.novelty.is_finite()
                || p.novelty < 0.
        })
    {
        return Err("Invalid duration, source sample rate or beat grid");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
