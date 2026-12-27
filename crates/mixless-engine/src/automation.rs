//! Envelope compilation is host-only. The callback reads immutable 32-frame
//! samples and atomics; replaced buffers are reclaimed by the host.
use super::*;
use mixless_protocol::{LaneId, MixPlan, MixPlanSummary, Polyline};
#[path = "automation/activity.rs"]
mod activity;
#[path = "automation/drum_build.rs"]
mod drum_build;
#[path = "automation/gain.rs"]
mod gain;
#[path = "automation/performance.rs"]
mod performance;
#[cfg(test)]
#[path = "automation/stem_publication.rs"]
mod stem_publication;
pub use performance::{EnginePerformanceLane, EnginePerformanceMove};

const STEP: usize = 32;
/// The outgoing deck's last insert slot carries a planned roll.
const INSERT: usize = 3;
const XF: u32 = 1;
fn bit(index: usize, lane: usize) -> u32 {
    1 << (1 + index * 13 + lane)
}
// per physical deck: gain, EQ, filter, send, rate, pitch, loop, six stems.

#[derive(Default)]
pub(super) struct AutomationShared {
    /// Host eject waits for an in-flight automation tick; the callback only
    /// tries this lock and keeps rendering audio if the host owns it.
    pub(super) control: Mutex<()>,
    published: Mutex<Option<Arc<DensePlan>>>,
    retired: Mutex<Vec<Arc<DensePlan>>>,
    pub(super) enabled: AtomicBool,
    pub(super) paused: AtomicBool,
    /// Eject preserves a paused surviving deck instead of reviving its saved
    /// pre-pause transport state on the next callback.
    pub(super) suppress_resume: AtomicBool,
    pub(super) progress: AtomicU32,
    pub(super) plan_id: AtomicU64,
    pub(super) cancelled: AtomicU32,
    pub(super) rejoin: AtomicU32,
    /// A solo pitch move depends on its masking controls and source clock.
    recovery_dependencies: AtomicU32,
    recovery_pitch: AtomicU32,
    /// With key lock off, a solo tempo glide is also a pitch move.
    recovery_rate: AtomicU32,
    pub(super) gain_cancelled: AtomicBool,
    gain_revision: AtomicU64,
    skip: AtomicBool,
    perf: performance::PerfShared,
    /// Read-only FX telemetry. No callback locks or plan lookup in snapshots.
    drum_decks: AtomicU32,
    send_preset: AtomicBool,
    send_tail_frames: AtomicU32,
}
impl AutomationShared {
    pub(super) fn invalidate_compensation(&self) {
        self.gain_revision.fetch_add(1, Ordering::AcqRel);
        self.gain_cancelled.store(true, Ordering::Release);
    }

    pub(super) fn eq_taken_over(&self, index: usize) -> bool {
        self.cancelled.load(Ordering::Acquire) & bit(index, 1) != 0
    }

    pub(super) fn rate_automated(&self, index: usize) -> bool {
        self.enabled.load(Ordering::Acquire)
            && self.cancelled.load(Ordering::Acquire) & bit(index, 4) == 0
    }

    fn cancel_lanes(&self, mut mask: u32) {
        if mask & self.recovery_dependencies.load(Ordering::Acquire) != 0 {
            mask |= self.recovery_pitch.load(Ordering::Acquire);
        }
        self.cancelled.fetch_or(mask, Ordering::AcqRel);
    }
    pub(super) fn initialize_callback_lock(&self) {
        drop(self.published.lock().expect("plan initialization"));
        drop(
            self.control
                .lock()
                .expect("automation control initialization"),
        );
        self.perf.initialize_callback_lock();
    }
}
#[derive(Default)]
pub(super) struct AutomationRt {
    plan: Option<Arc<DensePlan>>,
    elapsed: usize,
    started: bool,
    paused: bool,
    pub(super) clock_deck: Option<usize>,
    pub(super) tempo: Option<f32>,
    incoming_started: bool,
    start_overshoot_sec: f64,
    resume_playing: [bool; 2],
    send_restore: Option<SendRestore>,
    /// The outgoing deck's insert, held while a planned roll plays.
    insert_restore: Option<(usize, super::fx::SavedFx)>,
    rejoin: RejoinRt,
    perf: performance::PerfRt,
}
#[derive(Clone, Copy, Default)]
struct DeckRejoin {
    gain: u32,
    fader: u32,
    post_gain: u32,
    eq: [u32; 3],
    filter: u32,
    send: u32,
    rate: u32,
    pitch: u32,
    stems: [u32; 6],
}
#[derive(Clone, Copy, Default)]
struct RejoinRt {
    mask: u32,
    remaining: usize,
    total: usize,
    xf: u32,
    decks: [DeckRejoin; 2],
}
fn lerp_u32(from: u32, to: u32, alpha: f32) -> u32 {
    (from as f32 + (to as f32 - from as f32) * alpha)
        .round()
        .max(0.0) as u32
}
impl RejoinRt {
    fn step_alpha(&self) -> f32 {
        if self.remaining <= STEP || self.total == 0 {
            1.0
        } else {
            let done = self.total.saturating_sub(self.remaining) + STEP;
            let t = (done as f32 / self.total as f32).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }
    }

    fn advance(&mut self) {
        self.remaining = self.remaining.saturating_sub(STEP);
        if self.remaining == 0 {
            self.mask = 0;
        }
    }
}
/// The user's sends, held while a planned tail effect rings out.
struct SendRestore {
    saved: [super::fx::SavedFx; 2],
    kind: u32,
    tail_frames: usize,
    /// Counting down once the plan has ended or been cancelled.
    remaining: Option<usize>,
}
#[derive(Clone, Copy)]
struct DeckPoint {
    stems: Option<[u32; 6]>,
    six: bool,
    gain: u32,
    compensation: i32,
    // Temporary dB offsets: low/mid/high, then vocals/drums/instruments/bass.
    // Original EQ and stem envelopes remain available for cancellation.
    tone_compensation: [i32; 7],
    fader: u32,
    post_gain: u32,
    eq: [u32; 3],
    filter: u32,
    send: u32,
    rate: u32,
    display_rate: u32,
    display_bpm_milli: u32,
    pitch: u32,
    loop_on: bool,
    scratch_touch: bool,
    scratch_target: u64,
}
#[derive(Clone, Copy)]
struct Point {
    xf: u32,
    decks: [DeckPoint; 2],
    tempo: f32,
}
#[derive(Clone)]
pub struct PreparedMix(Arc<DensePlan>);

#[derive(Clone)]
struct DensePlan {
    id: u64,
    plan: Arc<MixPlan>,
    outgoing: usize,
    start_frame: f64,
    incoming_frame: u64,
    incoming_frame_fixed: u64,
    incoming_start_frames: usize,
    overlap_frames: usize,
    handoff_frame: Option<usize>,
    insert_frame: Option<usize>,
    drum_build: Option<drum_build::Build>,
    total_frames: usize,
    sample_rate: u32,
    points: Vec<Point>,
    gain_revision: Option<u64>,
    source_ids: Option<gain::SourceIds>,
    reset_incoming: bool,
}
fn db(db: f32) -> u32 {
    ((db.clamp(-96.0, 12.0) + 96.0) * 100.0).round() as u32
}
fn valid_line(line: &Polyline, min: f32, max: f32) -> bool {
    !line.nodes.is_empty()
        && line
            .nodes
            .iter()
            .all(|(u, v)| u.is_finite() && *u >= 0.0 && v.is_finite() && *v >= min && *v <= max)
        && line.nodes.windows(2).all(|p| p[1].0 > p[0].0)
}
fn source_at_seconds(plan: &MixPlan, source: &Polyline, sec: f64) -> f64 {
    let clock = &plan.clock.nodes;
    let j = clock
        .partition_point(|(_, t)| *t as f64 <= sec)
        .saturating_sub(1)
        .min(clock.len() - 2);
    let (a, x) = clock[j];
    let (b, y) = clock[j + 1];
    let u = a as f64 + (sec - x as f64) / (y as f64 - x as f64) * (b as f64 - a as f64);
    let source = &source.nodes;
    let j = source
        .partition_point(|(bar, _)| *bar as f64 <= u)
        .saturating_sub(1)
        .min(source.len() - 2);
    let (a, x) = source[j];
    let (b, y) = source[j + 1];
    x as f64 + (u - a as f64) / (b as f64 - a as f64) * (y as f64 - x as f64)
}
fn bar_at(clock: &Polyline, sec: f32) -> f32 {
    let j = clock
        .nodes
        .partition_point(|(_, t)| *t <= sec)
        .saturating_sub(1)
        .min(clock.nodes.len() - 2);
    let (a, x) = clock.nodes[j];
    let (b, y) = clock.nodes[j + 1];
    a + ((sec - x) / (y - x)).clamp(0.0, 1.0) * (b - a)
}
impl DensePlan {
    fn compile(
        plan: MixPlan,
        outgoing: usize,
        slots: [&DeckSlot; 2],
        sr: u32,
        shared: &Shared,
        revision: u64,
    ) -> Result<Self, EngineError> {
        // Pin the source identities before deriving any envelope state. Host
        // edits and source publication use this short gate; DSP preparation
        // does not hold it. An intervening edit discards only compensation.
        let (sources, controls_current) = {
            let _control = shared.automation.control.lock().expect("prepare sources");
            (
                gain::Sources::capture(slots),
                revision == shared.automation.gain_revision.load(Ordering::Acquire),
            )
        };
        let invalid = || EngineError::Protocol("invalid automix envelope or timing");
        let summary = plan.summary.as_ref().ok_or_else(invalid)?;
        let boundary_cut = summary.length_bars == 0
            && matches!(
                summary.strategy,
                mixless_protocol::StrategyId::DryCut | mixless_protocol::StrategyId::DropCut
            )
            && plan.t_in_a == plan.t_out_a
            && plan.incoming_start_bar == 0.;
        if plan.failure_reason.is_some()
            || (summary.length_bars == 0 && !boundary_cut)
            || !summary.score.is_finite()
            || !(0.0..=1.0).contains(&summary.score)
            || !valid_line(&plan.clock, 0.0, 1800.0)
            || plan.clock.nodes.len() < 2
            || plan.clock.nodes[0] != (0.0, 0.0)
            || plan.clock.nodes.windows(2).any(|p| p[1].1 <= p[0].1)
            || ![plan.t_in_a, plan.t_out_a, plan.t_in_b, plan.t_end_b]
                .iter()
                .all(|s| s.is_finite() && *s >= 0.0)
            || (plan.t_out_a <= plan.t_in_a && !boundary_cut)
            || plan.t_end_b <= plan.t_in_b
        {
            return Err(invalid());
        }
        if !plan.incoming_source.nodes.is_empty()
            && (plan.incoming_source.nodes.len() < 2
                || !valid_line(&plan.incoming_source, 0.0, 86400.0)
                || plan
                    .incoming_source
                    .nodes
                    .windows(2)
                    .any(|p| p[1].1 <= p[0].1))
        {
            return Err(invalid());
        }
        for curve in [&plan.outgoing_source] {
            if !curve.nodes.is_empty()
                && (curve.nodes.len() < 2
                    || !valid_line(curve, 0., 86400.)
                    || curve.nodes.windows(2).any(|p| p[1].1 <= p[0].1))
            {
                return Err(invalid());
            }
        }
        if !plan.incoming_start_bar.is_finite()
            || plan.incoming_start_bar < 0.
            || plan.incoming_start_bar > summary.length_bars as f32
            || plan.clock.sample(plan.incoming_start_bar) >= plan.duration_sec()
        {
            return Err(invalid());
        }
        if !plan.master_bpm.nodes.is_empty() && !valid_line(&plan.master_bpm, 20., 800.) {
            return Err(invalid());
        }
        let last_bar = plan.clock.nodes.last().ok_or_else(invalid)?.0;
        let overlap_bar = plan.overlap_end_bar();
        if overlap_bar > last_bar + 0.001 {
            return Err(invalid());
        }
        let overlap_sec = plan.clock.sample(overlap_bar);
        if plan.stages.iter().any(|s| {
            !s.start_bar.is_finite()
                || !s.end_bar.is_finite()
                || s.start_bar < 0.
                || s.end_bar <= s.start_bar
                || s.end_bar > last_bar + 0.001
                || s.label.is_empty()
        }) || plan
            .stages
            .windows(2)
            .any(|s| s[1].start_bar < s[0].end_bar - 0.001)
        {
            return Err(invalid());
        }
        let lanes = &plan.lanes;
        if plan.stem_mix.is_some() && plan.six_stem_mix.is_some() {
            return Err(invalid());
        }
        for incoming in [false, true] {
            if plan
                .stem_lines(incoming)
                .is_some_and(|lines| lines.iter().any(|l| !valid_line(l, 0., 1.)))
            {
                return Err(invalid());
            }
        }
        if !valid_line(&lanes.xfader, -1.0, 1.0) {
            return Err(invalid());
        }
        for line in [
            &lanes.gain_a,
            &lanes.gain_b,
            &lanes.eq_a.low,
            &lanes.eq_a.mid,
            &lanes.eq_a.high,
            &lanes.eq_b.low,
            &lanes.eq_b.mid,
            &lanes.eq_b.high,
        ] {
            if !valid_line(line, -96.0, 12.0) {
                return Err(invalid());
            }
        }
        for line in [&lanes.rate_a, &lanes.rate_b] {
            if !valid_line(line, 0.5, 2.0) {
                return Err(invalid());
            }
        }
        for line in [&lanes.pitch_a, &lanes.pitch_b] {
            if !valid_line(line, -24.0, 24.0) {
                return Err(invalid());
            }
        }
        for line in [&lanes.fx_send_a, &lanes.fx_send_b] {
            if !valid_line(line, 0.0, 1.0) {
                return Err(invalid());
            }
        }
        if plan.send_fx.is_some_and(|fx| !fx.valid()) {
            return Err(invalid());
        }
        if plan
            .insert_a
            .is_some_and(|fx| !fx.valid() || fx.on_bar > summary.length_bars as f32)
        {
            return Err(invalid());
        }
        for line in [
            &lanes.filter_a.lp_hz,
            &lanes.filter_a.hp_hz,
            &lanes.filter_b.lp_hz,
            &lanes.filter_b.hp_hz,
        ] {
            if !valid_line(line, 20.0, 20000.0) {
                return Err(invalid());
            }
        }
        for (i, op) in [&lanes.loop_a, &lanes.loop_b].into_iter().enumerate() {
            if let Some(op) = op {
                let slot = slots[i];
                if !op.on_bar.is_finite()
                    || !op.off_bar.is_finite()
                    || op.on_bar < 0.0
                    || op.off_bar <= op.on_bar
                    || op.length_src_frames == 0
                    || op.start_src_frame.saturating_add(op.length_src_frames)
                        > slot.frames.load(Ordering::Relaxed)
                {
                    return Err(invalid());
                }
            }
        }
        for (i, op) in [&lanes.scratch_a, &lanes.scratch_b].into_iter().enumerate() {
            if let Some(op) = op {
                let slot = slots[i];
                if !op.on_bar.is_finite()
                    || !op.peak_bar.is_finite()
                    || !op.off_bar.is_finite()
                    || op.on_bar < 0.0
                    || !(op.on_bar < op.peak_bar && op.peak_bar < op.off_bar)
                    || op.off_bar > summary.length_bars as f32
                    || op.start_src_frame >= slot.frames.load(Ordering::Relaxed)
                    || op.peak_delta_frames.unsigned_abs()
                        > (slot.src_sr.load(Ordering::Relaxed) as u64 * 2)
                    || (op.start_src_frame as i128 + op.peak_delta_frames as i128) < 0
                    || (op.start_src_frame as i128 + op.peak_delta_frames as i128)
                        >= slot.frames.load(Ordering::Relaxed) as i128
                {
                    return Err(invalid());
                }
            }
        }
        let [a, b] = slots;
        if a.track_id.load(Ordering::Relaxed) != summary.pair.0 .0 as u64
            || b.track_id.load(Ordering::Relaxed) != summary.pair.1 .0 as u64
        {
            return Err(EngineError::Protocol("automix tracks changed"));
        }
        if b.playing.load(Ordering::Relaxed) {
            return Err(EngineError::Protocol(
                "incoming automix deck must be paused",
            ));
        }
        let start_frame = plan.t_in_a as f64 * a.src_sr.load(Ordering::Relaxed) as f64;
        if a.playhead_frames() > start_frame + 1.0 {
            return Err(EngineError::Protocol(
                "automix start is behind playhead; replan",
            ));
        }
        if plan.t_out_a as f64 * a.src_sr.load(Ordering::Relaxed) as f64
            > a.frames.load(Ordering::Relaxed) as f64 + 2.0
            || plan.t_end_b as f64 * b.src_sr.load(Ordering::Relaxed) as f64
                > b.frames.load(Ordering::Relaxed) as f64 + 2.0
        {
            return Err(invalid());
        }
        let total_frames = (plan.duration_sec() * sr as f32).ceil() as usize;
        if total_frames < STEP || total_frames > sr as usize * 1800 {
            return Err(invalid());
        }
        let upper = 18000.0f32.min(sr as f32 * 0.45);
        let gain_origin = a.gain_milli.load(Ordering::Relaxed) as f32 / 100. - 96.;
        let fader_a = a.fader.load(Ordering::Relaxed) as f32 / 1000.;
        let fader_b = b.fader.load(Ordering::Relaxed) as f32 / 1000.;
        let fader_match = 20. * (fader_a.max(0.001) / fader_b.max(0.001)).log10();
        let mut points = Vec::with_capacity(total_frames.div_ceil(STEP) + 1);
        // Use the same pinned buffers for readiness and preview. A second
        // try_lock during playback could transiently report zero lanes.
        let stem_lanes = sources.as_ref().map_or([0; 2], gain::Sources::lanes);
        let stem_ready = stem_lanes.iter().all(|&n| n >= 3);
        let source_ids = if plan.six_stem_mix.is_some() {
            Some(
                sources
                    .as_ref()
                    .filter(|_| stem_lanes == [6, 6])
                    .map(|s| s.ids.clone())
                    .ok_or(EngineError::Protocol(
                        "six-stem plan requires both six-stem sources",
                    ))?,
            )
        } else {
            None
        };
        if plan.stem_mix.is_some()
            && (shared.stem_layout.load(Ordering::Acquire) == 6 || stem_lanes.contains(&6))
        {
            return Err(EngineError::Protocol(
                "four-stem plan cannot drive a six-stem source",
            ));
        }
        // A stem-layered plan only avoids the tonal clash because stem
        // envelopes suppress it; without both aligned stem buffers it must be
        // rejected rather than silently degraded to full-spectrum overlap.
        if plan.requires_stems && stem_lanes.iter().any(|&n| n < 4) {
            return Err(EngineError::Protocol(
                "automix plan requires stem playback on both decks",
            ));
        }
        let outgoing_grid = a.beat_grid.lock().ok().and_then(|g| g.clone());
        let incoming_grid = b.beat_grid.lock().ok().and_then(|g| g.clone());
        let outgoing_fallback_bpm = a.bpm_milli.load(Ordering::Relaxed) as f32 / 100.0;
        let incoming_fallback_bpm = b.bpm_milli.load(Ordering::Relaxed) as f32 / 100.0;
        for j in 0..=total_frames.div_ceil(STEP) {
            let u = bar_at(&plan.clock, (j * STEP).min(total_frames) as f32 / sr as f32);
            let xf_val = lanes.xfader.sample(u);
            let (xf_a, xf_b) = xfader_gains(xf_val, XfCurve::EqualPower, false);
            let mut decks = std::array::from_fn(|index| {
                let (gain, eq, filter, send, rate, pitch, loop_op) = if index == 0 {
                    (
                        &lanes.gain_a,
                        &lanes.eq_a,
                        &lanes.filter_a,
                        &lanes.fx_send_a,
                        &lanes.rate_a,
                        &lanes.pitch_a,
                        &lanes.loop_a,
                    )
                } else {
                    (
                        &lanes.gain_b,
                        &lanes.eq_b,
                        &lanes.filter_b,
                        &lanes.fx_send_b,
                        &lanes.rate_b,
                        &lanes.pitch_b,
                        &lanes.loop_b,
                    )
                };
                let lp = filter.lp_hz.sample_log(u);
                let hp = filter.hp_hz.sample_log(u);
                let amount = if lp < 19999.0 {
                    -(lp.clamp(30.0, upper) / upper).ln() / (30.0 / upper).ln()
                } else if hp > 20.01 {
                    (hp.clamp(30.0, upper) / 30.0).ln() / (upper / 30.0).ln()
                } else {
                    0.0
                };
                let modern = plan.transition_mode.is_some();
                let origin = if modern {
                    gain_origin + if index == 1 { fader_match } else { 0. }
                } else {
                    0.
                };
                let level = gain.sample(u) + origin;
                let trim = origin
                    + if index == 1 {
                        gain.nodes.last().map_or(0., |n| n.1)
                    } else {
                        0.
                    };
                let delta = level - trim;
                let attenuation = if modern { delta.min(0.) } else { 0. };
                let xf_gain = if index == 0 { xf_a } else { xf_b };
                // Cancel equal-power crossfader dip post-limiter instead of driving
                // pre-limiter TRIM into the channel limiter during centered overlaps.
                let max_post_comp_db = if modern && xf_gain > 0.05 {
                    (-20.0 * xf_gain.log10()).clamp(0.0, 6.0)
                } else {
                    0.0
                };
                let post_comp_db = if modern {
                    delta.clamp(0.0, max_post_comp_db)
                } else {
                    0.0
                };
                let base_fader = if index == 0 { fader_a } else { fader_b };
                DeckPoint {
                    six: plan.six_stem_mix.is_some(),
                    stems: plan
                        .stem_lines(index != 0)
                        .filter(|_| stem_ready)
                        .map(|lines| {
                            std::array::from_fn(|i| {
                                lines
                                    .get(i)
                                    .map_or(1000, |l| (l.sample(u) * 1000.).round() as u32)
                            })
                        }),
                    gain: db(level - attenuation - post_comp_db),
                    compensation: 0,
                    tone_compensation: [0; 7],
                    fader: (base_fader * db_to_lin(attenuation) * 1000.).round() as u32,
                    post_gain: (db_to_lin(post_comp_db) * 1000.).round() as u32,
                    eq: [
                        db(eq.low.sample(u)),
                        db(eq.mid.sample(u)),
                        db(eq.high.sample(u)),
                    ],
                    filter: ((amount + 1.0) * 500.0).round() as u32,
                    send: (send.sample(u) * 1000.0).round() as u32,
                    rate: (rate.sample(u) * 1_000_000.0).round() as u32,
                    display_rate: (rate.sample(u) * 1_000_000.0).round() as u32,
                    display_bpm_milli: 0,
                    pitch: ((pitch.sample(u) + 24.0) * 100.0).round() as u32,
                    loop_on: loop_op.as_ref().is_some_and(|op| {
                        // Release in the control block containing the final
                        // loop edge. Releasing a block late wraps an unwanted
                        // extra cycle; slightly early still plays to the edge
                        // and then continues naturally into the next bar.
                        let off = (plan.clock.sample(op.off_bar) * sr as f32).round() as usize;
                        u >= op.on_bar && j * STEP < off / STEP * STEP
                    }),
                    scratch_touch: {
                        let op = if index == 0 {
                            &lanes.scratch_a
                        } else {
                            &lanes.scratch_b
                        };
                        op.as_ref()
                            .is_some_and(|op| u >= op.on_bar && u < op.off_bar)
                    },
                    scratch_target: {
                        let op = if index == 0 {
                            &lanes.scratch_a
                        } else {
                            &lanes.scratch_b
                        };
                        if let Some(op) = op {
                            let mut phase = if u <= op.peak_bar {
                                (u - op.on_bar) / (op.peak_bar - op.on_bar)
                            } else {
                                (op.off_bar - u) / (op.off_bar - op.peak_bar)
                            };
                            // A spinback eases in and whips back fastest just
                            // before release; the slip return stays linear.
                            if op.accelerate && u <= op.peak_bar {
                                phase = phase.clamp(0.0, 1.0).powi(2);
                            }
                            // A tape stop decelerates evenly from unity speed
                            // and then holds the stopped position.
                            if op.brake {
                                phase = if u <= op.peak_bar {
                                    1.0 - (1.0 - phase.clamp(0.0, 1.0)).powi(2)
                                } else {
                                    1.0
                                };
                            }
                            (op.start_src_frame as i128
                                + (op.peak_delta_frames as f32 * phase.clamp(0.0, 1.0)) as i128)
                                .max(0) as u64
                        } else {
                            0
                        }
                    },
                }
            });
            let overlap = overlap_sec as f64;
            let sec = (j * STEP).min(total_frames) as f64 / sr as f64;
            if sec >= plan.clock.sample(plan.incoming_start_bar) as f64
                && sec < overlap
                && !plan.incoming_source.nodes.is_empty()
            {
                let next_sec = ((j * STEP + STEP) as f64 / sr as f64).min(overlap);
                let rate = (source_at_seconds(&plan, &plan.incoming_source, next_sec)
                    - source_at_seconds(&plan, &plan.incoming_source, sec))
                    / (next_sec - sec);
                if !rate.is_finite() || !(0.4999..=2.0001).contains(&rate) {
                    return Err(invalid());
                }
                decks[1].rate = (rate.clamp(0.5, 2.0) * 1_000_000.0).round() as u32;
            }
            if sec < overlap && !plan.outgoing_source.nodes.is_empty() {
                let next_sec = ((j * STEP + STEP) as f64 / sr as f64).min(overlap);
                let rate = (source_at_seconds(&plan, &plan.outgoing_source, next_sec)
                    - source_at_seconds(&plan, &plan.outgoing_source, sec))
                    / (next_sec - sec);
                if !rate.is_finite() || !(0.4999..=2.0001).contains(&rate) {
                    return Err(invalid());
                }
                decks[0].rate = (rate.clamp(0.5, 2.0) * 1_000_000.0).round() as u32;
            }
            let master_bpm = if !plan.master_bpm.nodes.is_empty() {
                plan.master_bpm.sample(u)
            } else {
                0.0
            };
            if sec < overlap && master_bpm.is_finite() && master_bpm > 0.0 {
                let a_sec = if !plan.outgoing_source.nodes.is_empty() {
                    source_at_seconds(&plan, &plan.outgoing_source, sec)
                } else {
                    plan.t_in_a as f64
                };
                let a_nat = outgoing_grid
                    .as_ref()
                    .map(|g| g.display_bpm(a_sec))
                    .unwrap_or(outgoing_fallback_bpm);
                let a_nom = a_nat * (decks[0].display_rate as f32 / 1_000_000.0);
                if a_nom <= 0.0 || (a_nom / master_bpm - 1.0).abs() < 0.015 {
                    decks[0].display_bpm_milli = (master_bpm * 1000.0).round() as u32;
                }
                let b_sec = if !plan.incoming_source.nodes.is_empty() {
                    source_at_seconds(&plan, &plan.incoming_source, sec)
                } else {
                    plan.t_in_b as f64
                };
                let b_nat = incoming_grid
                    .as_ref()
                    .map(|g| g.display_bpm(b_sec))
                    .unwrap_or(incoming_fallback_bpm);
                let b_nom = b_nat * (decks[1].display_rate as f32 / 1_000_000.0);
                if b_nom > 0.0 {
                    if let Some(factor) = [1.0f32, 0.5, 2.0]
                        .into_iter()
                        .find(|&f| (b_nom / (master_bpm * f) - 1.0).abs() < 0.015)
                    {
                        decks[1].display_bpm_milli = (master_bpm * factor * 1000.0).round() as u32;
                    }
                }
            }
            points.push(Point {
                tempo: plan.master_bpm.sample(u),
                xf: ((xf_val + 1.0) * 500.0).round() as u32,
                decks,
            });
        }
        if a.playhead_frames() > start_frame + 1.0 {
            return Err(EngineError::Protocol(
                "automix start passed during preparation; replan",
            ));
        }
        let mut dense = Self {
            id: {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            start_frame,
            incoming_start_frames: (plan.clock.sample(plan.incoming_start_bar) * sr as f32).round()
                as usize,
            incoming_frame: (plan.t_in_b as f64 * b.src_sr.load(Ordering::Relaxed) as f64).round()
                as u64,
            incoming_frame_fixed: (plan.t_in_b as f64
                * b.src_sr.load(Ordering::Relaxed) as f64
                * 65536.0)
                .round() as u64,
            overlap_frames: (overlap_sec * sr as f32).round() as usize,
            handoff_frame: plan
                .handoff_bar
                .map(|bar| (plan.clock.sample(bar) * sr as f32).round() as usize),
            drum_build: drum_build::Build::prepare(&plan, b, sr)?,
            insert_frame: plan
                .insert_a
                .map(|fx| (plan.clock.sample(fx.on_bar) * sr as f32).round() as usize),
            total_frames,
            sample_rate: sr,
            plan: Arc::new(plan),
            outgoing,
            points,
            gain_revision: None,
            source_ids,
            reset_incoming: false,
        };
        if controls_current {
            gain::compile(&mut dense, slots, shared, sources, revision);
        }
        if a.playhead_frames() > start_frame + 1.0 {
            return Err(EngineError::Protocol(
                "automix start passed during preparation; replan",
            ));
        }
        Ok(dense)
    }
}

impl Engine {
    fn preparation_revision(&self) -> u64 {
        let _control = self
            .shared
            .automation
            .control
            .lock()
            .expect("prepare controls");
        self.shared.automation.gain_revision.load(Ordering::Acquire)
    }

    /// Compile against resident candidate audio without touching either deck.
    /// Expensive envelope and gain preparation must precede armed cancellation.
    pub fn prepare_replacement(
        &self,
        plan: MixPlan,
        outgoing: DeckId,
        audio: Arc<AudioBuffer>,
        stems: Option<Arc<crate::StemBuffer>>,
        tempo: &mixless_protocol::TempoMap,
    ) -> Result<PreparedMix, EngineError> {
        let revision = self.preparation_revision();
        let candidate = DeckSlot::new();
        let pair = plan
            .summary
            .as_ref()
            .ok_or(EngineError::Protocol("no automix plan"))?
            .pair;
        candidate
            .track_id
            .store(pair.1 .0 as u64, Ordering::Relaxed);
        candidate.frames.store(audio.frames, Ordering::Relaxed);
        candidate.src_sr.store(audio.sample_rate, Ordering::Relaxed);
        candidate
            .bpm_milli
            .store((tempo.global_bpm * 100.).max(0.) as u32, Ordering::Relaxed);
        if tempo.beats.len() >= 2 {
            *candidate.beat_grid.lock().unwrap() =
                Some(sync::BeatGrid::new(pair.1, tempo.clone())?);
        }
        *candidate.buffer.lock().unwrap() = Some(audio.clone());
        let old = &self.shared.decks[1 - outgoing.index()];
        candidate.limiter_gain_centi.store(
            old.limiter_gain_centi.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        for (to, from) in candidate.inserts.iter().zip(&old.inserts) {
            to.revision
                .store(from.revision.load(Ordering::Acquire), Ordering::Release);
            to.restore(&from.save());
        }
        candidate.resonance_milli.store(
            old.resonance_milli.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        candidate.resonance_enabled.store(
            old.resonance_enabled.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        if let Some(stems) = stems {
            if audio.frames != stems.frames || audio.sample_rate != stems.sample_rate {
                return Err(EngineError::Protocol("Stem source alignment mismatch"));
            }
            *candidate.stems.lock().unwrap() = Some(Arc::new(stems::PreparedStems {
                source: audio,
                audio: stems,
            }));
        }
        let mut dense = DensePlan::compile(
            plan,
            outgoing.index(),
            [&self.shared.decks[outgoing.index()], &candidate],
            self.sample_rate(),
            &self.shared,
            revision,
        )?;
        // The candidate uses the incoming reset state. Publish that reset with
        // the plan, without dispatching manual commands that would invalidate
        // its measurements. Intervening user changes still fail gain_revision.
        dense.reset_incoming = true;
        Ok(PreparedMix(Arc::new(dense)))
    }

    pub fn load_plan(&self, plan: MixPlan) -> Result<(), EngineError> {
        let summary = plan
            .summary
            .as_ref()
            .ok_or(EngineError::Protocol("no automix plan"))?;
        let outgoing =
            if self.shared.decks[0].track_id.load(Ordering::Relaxed) == summary.pair.0 .0 as u64 {
                DeckId::A
            } else {
                DeckId::B
            };
        self.load_plan_on(plan, outgoing)
    }
    /// Explicit deck mapping also supports repeated tracks in a playlist.
    pub fn load_plan_on(&self, plan: MixPlan, outgoing: DeckId) -> Result<(), EngineError> {
        let prepared = self.prepare_plan_on(plan, outgoing)?;
        self.commit_plan(prepared)
    }

    pub fn prepare_plan_on(
        &self,
        plan: MixPlan,
        outgoing: DeckId,
    ) -> Result<PreparedMix, EngineError> {
        let revision = self.preparation_revision();
        Ok(PreparedMix(Arc::new(DensePlan::compile(
            plan,
            outgoing.index(),
            [
                &self.shared.decks[outgoing.index()],
                &self.shared.decks[1 - outgoing.index()],
            ],
            self.sample_rate(),
            &self.shared,
            revision,
        )?)))
    }

    /// Short host publication step, separable from compilation for cancellation.
    pub fn commit_plan(&self, prepared: PreparedMix) -> Result<(), EngineError> {
        let _control = self
            .shared
            .automation
            .control
            .lock()
            .expect("publish automation");
        self.commit_plan_locked(prepared)
    }

    /// Replace a pending transition on the same decks without disarming it
    /// first. A slow preparation, skip or changed plan leaves playback alone.
    pub fn replace_armed_plan(
        &self,
        expected_id: u64,
        prepared: PreparedMix,
        lead_seconds: f32,
    ) -> Result<bool, EngineError> {
        let auto = &self.shared.automation;
        let _control = auto.control.lock().expect("replace armed plan");
        let dense = &prepared.0;
        let pair = dense.plan.summary.as_ref().unwrap().pair;
        if auto.plan_id.load(Ordering::Acquire) != expected_id
            || !self.can_replace_armed(dense.outgoing, pair, lead_seconds, dense.start_frame)
        {
            return Ok(false);
        }
        self.commit_plan_locked(prepared)?;
        Ok(true)
    }

    // The caller holds the same control gate as the audio callback.
    fn commit_plan_locked(&self, prepared: PreparedMix) -> Result<(), EngineError> {
        let dense = prepared.0;
        let pair = dense.plan.summary.as_ref().unwrap().pair;
        let a = &self.shared.decks[dense.outgoing];
        let b = &self.shared.decks[1 - dense.outgoing];
        if a.playhead_frames() > dense.start_frame + 1.0 {
            return Err(EngineError::Protocol(
                "automix start passed before publication; replan",
            ));
        }
        // Both checks use the same snapshot under the publication gate.
        // Stale six-lane automation invalidates the plan. On an ordinary
        // mix a source change can only invalidate optional compensation.
        let sources_match = dense.source_ids.as_ref().is_some_and(|s| s.matches([a, b]));
        if a.track_id.load(Ordering::Relaxed) != pair.0 .0 as u64
            || b.track_id.load(Ordering::Relaxed) != pair.1 .0 as u64
            || b.playing.load(Ordering::Relaxed)
            || (dense.plan.six_stem_mix.is_some() && !sources_match)
            || (dense.plan.stem_mix.is_some()
                && (self.shared.stem_layout.load(Ordering::Acquire) == 6
                    || [a, b].iter().any(|d| d.stem_lanes() == 6)))
            || dense
                .drum_build
                .as_ref()
                .is_some_and(|roll| !roll.matches(b))
            || dense.sample_rate != self.shared.sample_rate.load(Ordering::Relaxed)
        {
            return Err(EngineError::Protocol("automix decks changed"));
        }
        // The incoming deck visibly sits at its automatic cue before playback.
        a.automix_cue
            .store(dense.start_frame.round() as u64 + 1, Ordering::Relaxed);
        b.automix_cue
            .store(dense.incoming_frame + 1, Ordering::Relaxed);
        b.seek_to
            .store(dense.incoming_frame_fixed, Ordering::Relaxed);
        b.seek_pending.store(true, Ordering::Release);
        // Cue, tempo, key and tone are visible on the paused incoming deck well
        // before launch. Prime the paused channel to its launch level; the
        // crossfader and stopped transport keep it silent before the first beat.
        let staged = dense.points[0].decks[1];
        if dense.reset_incoming {
            b.balance_milli.store(500, Ordering::Relaxed);
            b.reverse.store(false, Ordering::Relaxed);
            self.shared.configure_loop(1 - dense.outgoing, 4., false);
        }
        a.automix_display_rate_micro.store(0, Ordering::Relaxed);
        a.automix_display_bpm_milli.store(0, Ordering::Relaxed);
        b.rate_micro.store(staged.rate, Ordering::Relaxed);
        b.automix_display_rate_micro
            .store(staged.display_rate, Ordering::Relaxed);
        b.automix_display_bpm_milli
            .store(staged.display_bpm_milli, Ordering::Relaxed);
        b.pitch_centi.store(staged.pitch, Ordering::Relaxed);
        b.keylock
            .store(!dense.plan.incoming_varispeed, Ordering::Relaxed);
        b.gain_milli.store(staged.gain, Ordering::Relaxed);
        b.fader.store(staged.fader, Ordering::Relaxed);
        b.automix_post_milli
            .store(staged.post_gain, Ordering::Relaxed);
        b.filter_milli.store(staged.filter, Ordering::Relaxed);
        b.send_milli.store(0, Ordering::Relaxed);
        for band in 0..3 {
            b.eq_db[band].store(staged.eq[band], Ordering::Relaxed);
            b.eq_kill[band].store(false, Ordering::Relaxed);
        }
        if let Some(stems) = staged.stems {
            for (slot, value) in b.stem_gain.iter().zip(stems) {
                slot.store(value, Ordering::Relaxed);
            }
        }
        let shared = &self.shared.automation;
        let overlap_bar = dense.plan.overlap_end_bar();
        let pitch = &dense.plan.lanes.pitch_b;
        let recovers = pitch.nodes.iter().any(|&(u, value)| {
            u > overlap_bar && (value - pitch.sample(overlap_bar)).abs() > 0.005
        });
        let incoming = 1 - dense.outgoing;
        shared.recovery_pitch.store(
            if recovers { bit(incoming, 5) } else { 0 },
            Ordering::Release,
        );
        let rate = &dense.plan.lanes.rate_b;
        let glides = dense.plan.incoming_varispeed
            && rate.nodes.iter().any(|&(u, value)| {
                u > overlap_bar && (value - rate.sample(overlap_bar)).abs() > 0.00005
            });
        shared
            .recovery_rate
            .store(if glides { bit(incoming, 4) } else { 0 }, Ordering::Release);
        shared.recovery_dependencies.store(
            if recovers {
                let last_stem = if dense.plan.six_stem_mix.is_some() {
                    12
                } else {
                    10
                };
                [1, 2, 4, 6]
                    .into_iter()
                    .chain(7..=last_stem)
                    .fold(0, |mask, lane| mask | bit(incoming, lane))
            } else {
                0
            },
            Ordering::Release,
        );
        let mut published = shared
            .published
            .lock()
            .map_err(|_| EngineError::Protocol("automix lock poisoned"))?;
        let mut retired = shared
            .retired
            .lock()
            .map_err(|_| EngineError::Protocol("automix lock poisoned"))?;
        retired.retain(|p| Arc::strong_count(p) > 1);
        let id = dense.id;
        let gain_valid = dense
            .gain_revision
            .is_none_or(|r| r == shared.gain_revision.load(Ordering::Acquire) && sources_match);
        shared.drum_decks.store(0, Ordering::Release);
        shared
            .send_preset
            .store(dense.plan.send_fx.is_some(), Ordering::Release);
        if let Some(old) = published.replace(dense) {
            retired.push(old);
        }
        shared.cancelled.store(0, Ordering::Release);
        shared.rejoin.store(0, Ordering::Release);
        shared.gain_cancelled.store(!gain_valid, Ordering::Release);
        for slot in [a, b] {
            slot.automix_gain_centi.store(0, Ordering::Relaxed);
            for value in &slot.automix_tone_centi {
                value.store(0, Ordering::Relaxed);
            }
        }
        shared.progress.store(0.0f32.to_bits(), Ordering::Relaxed);
        shared.skip.store(false, Ordering::Release);
        shared.paused.store(false, Ordering::Release);
        shared.suppress_resume.store(false, Ordering::Release);
        self.shared.clear_sync();
        shared.enabled.store(true, Ordering::Release);
        // Publish identity last: a snapshot that sees this ID also sees the
        // reset clock and flags. Older snapshots cannot retrieve the new plan.
        shared.plan_id.store(id, Ordering::Release);
        Ok(())
    }
    pub fn automix_summary(&self) -> Option<MixPlanSummary> {
        self.shared
            .automation
            .published
            .lock()
            .ok()?
            .as_ref()?
            .plan
            .summary
            .clone()
    }

    /// Retrieve the exact host-owned plan named by a playback snapshot. A
    /// delayed UI message cannot combine one plan with another plan's clock.
    pub fn automix_plan(&self, id: u64) -> Option<(DeckId, Arc<MixPlan>)> {
        let published = self.shared.automation.published.lock().ok()?;
        let dense = published.as_ref().filter(|p| p.id == id)?;
        Some((
            if dense.outgoing == 0 {
                DeckId::A
            } else {
                DeckId::B
            },
            dense.plan.clone(),
        ))
    }

    /// Reserve the silent candidate for a replacement. The callback uses the
    /// same non-blocking control gate, so a boundary crossing cannot race this
    /// check and turn a harmless staged load into an audible-deck unload.
    pub fn cancel_armed_plan(
        &self,
        outgoing: DeckId,
        pair: (mixless_protocol::TrackId, mixless_protocol::TrackId),
        lead_seconds: f32,
    ) -> bool {
        let auto = &self.shared.automation;
        let _control = auto.control.lock().expect("replace armed plan");
        if !self.can_replace_armed(outgoing.index(), pair, lead_seconds, f64::INFINITY) {
            return false;
        }
        auto.suppress_resume.store(true, Ordering::Release);
        auto.enabled.store(false, Ordering::Release);
        true
    }

    fn can_replace_armed(
        &self,
        outgoing: usize,
        pair: (mixless_protocol::TrackId, mixless_protocol::TrackId),
        lead_seconds: f32,
        new_start_frame: f64,
    ) -> bool {
        if !lead_seconds.is_finite() || lead_seconds < 0. {
            return false;
        }
        let auto = &self.shared.automation;
        let published = auto.published.lock().expect("replace armed plan");
        let Some(plan) = published.as_ref() else {
            return false;
        };
        let a = &self.shared.decks[outgoing];
        let b = &self.shared.decks[1 - outgoing];
        let margin = lead_seconds as f64
            * a.src_sr.load(Ordering::Relaxed) as f64
            * a.rate_micro.load(Ordering::Relaxed) as f64
            / 1_000_000.;
        if !auto.enabled.load(Ordering::Acquire)
            || auto.paused.load(Ordering::Acquire)
            || auto.skip.load(Ordering::Acquire)
            || f32::from_bits(auto.progress.load(Ordering::Acquire)) > 0.
            || plan.outgoing != outgoing
            || plan.plan.summary.as_ref().map(|s| s.pair) != Some(pair)
            || a.track_id.load(Ordering::Acquire) != pair.0 .0 as u64
            || b.track_id.load(Ordering::Acquire) != pair.1 .0 as u64
            || !a.playing.load(Ordering::Acquire)
            || b.playing.load(Ordering::Acquire)
            || a.playhead_frames() + margin >= plan.start_frame.min(new_start_frame)
        {
            return false;
        }
        true
    }

    pub fn takeover_lane(&self, lane: LaneId) {
        let _control = self
            .shared
            .automation
            .control
            .lock()
            .expect("take over automation");
        let mask = match lane {
            LaneId::Xfader => XF,
            LaneId::GainA => bit(0, 0),
            LaneId::GainB => bit(1, 0),
            LaneId::EqA => bit(0, 1),
            LaneId::EqB => bit(1, 1),
            LaneId::FilterA => bit(0, 2),
            LaneId::FilterB => bit(1, 2),
            LaneId::SendA => bit(0, 3),
            LaneId::SendB => bit(1, 3),
            LaneId::RateA => bit(0, 4),
            LaneId::RateB => bit(1, 4),
            LaneId::PitchA => bit(0, 5),
            LaneId::PitchB => bit(1, 5),
            _ => 0,
        };
        self.shared.automation.cancel_lanes(mask);
        self.shared.automation.invalidate_compensation();
    }

    pub(super) fn stop_automix_for_eject(&self) {
        let auto = &self.shared.automation;
        // The caller holds control through the complete source removal.
        if auto.enabled.load(Ordering::Acquire) {
            if let Some(plan) = auto.published.lock().expect("eject plan").as_ref() {
                let pair = plan.plan.summary.as_ref().unwrap().pair;
                for (relative, index, id) in
                    [(0, plan.outgoing, pair.0), (1, 1 - plan.outgoing, pair.1)]
                {
                    let slot = &self.shared.decks[index];
                    if slot.track_id.load(Ordering::Acquire) != id.0 as u64 {
                        continue;
                    }
                    let (scratch, looping) = if relative == 0 {
                        (&plan.plan.lanes.scratch_a, &plan.plan.lanes.loop_a)
                    } else {
                        (&plan.plan.lanes.scratch_b, &plan.plan.lanes.loop_b)
                    };
                    if scratch.is_some() {
                        slot.jog_touch.store(false, Ordering::Release);
                        slot.slip.store(false, Ordering::Relaxed);
                    }
                    if looping.is_some()
                        && auto.cancelled.load(Ordering::Acquire) & bit(index, 6) == 0
                    {
                        slot.loop_on.store(false, Ordering::Relaxed);
                    }
                }
            }
        }
        auto.suppress_resume.store(true, Ordering::Release);
        self.automation_command(&Command::StopAutomix);
    }

    pub(super) fn automation_command(&self, cmd: &Command) {
        let auto = &self.shared.automation;
        auto.perf.record_user_command(cmd);
        if matches!(
            cmd,
            Command::SetDeckLimiterGain { .. }
                | Command::SetChannelGain { .. }
                | Command::SetChannelFader { .. }
                | Command::SetCrossfader { .. }
                | Command::SetXfCurve { .. }
                | Command::SetXfReverse { .. }
                | Command::SetStemGain { .. }
                | Command::SetStemBacking { .. }
                | Command::SetStemEq { .. }
                | Command::SetStemMuted { .. }
                | Command::SetEq { .. }
                | Command::SetEqKill { .. }
                | Command::SetChannelFilter { .. }
                | Command::SetFilter { .. }
                | Command::SetFilterResonance { .. }
                | Command::SetFilterResonanceEnabled { .. }
                | Command::SetBalance { .. }
                | Command::SetRate { .. }
                | Command::SetPitchSemitones { .. }
                | Command::SetKeyLock { .. }
                | Command::SetLoop { .. }
                | Command::SetLoopBeats { .. }
                | Command::LoopHalve { .. }
                | Command::LoopDouble { .. }
                | Command::BeatJump { .. }
                | Command::Sync { .. }
                | Command::SetReverse { .. }
                | Command::SetJogTouch { touching: true, .. }
                | Command::SetRoll { .. }
                | Command::SetFxAutoFade { .. }
                | Command::SetBrake { .. }
                | Command::PlayPause { .. }
                | Command::JumpCue { .. }
                | Command::TriggerTemporaryCue { .. }
                | Command::BeginCuePreview { .. }
                | Command::EndCuePreview { .. }
                | Command::Jog { .. }
                | Command::Seek { .. }
                | Command::ScrubTo { .. }
                | Command::SetFx { .. }
                | Command::SetFxBypass { .. }
                | Command::SetFxSend { .. }
                | Command::StopAutomix
        ) {
            // Loading the exact PCM used by prepare_replacement stops the
            // old automation, but does not change the measured mixer state.
            // Publication separately verifies both source/stem identities.
            if !matches!(cmd, Command::StopAutomix) {
                auto.invalidate_compensation();
            }
            auto.gain_cancelled.store(true, Ordering::Release);
            for deck in &self.shared.decks {
                deck.automix_gain_centi.store(0, Ordering::Relaxed);
                for value in &deck.automix_tone_centi {
                    value.store(0, Ordering::Relaxed);
                }
            }
        }
        let mask = match *cmd {
            Command::SetCrossfader { .. }
            | Command::SetXfCurve { .. }
            | Command::SetXfReverse { .. } => XF,
            Command::SetChannelGain { deck, .. } | Command::SetChannelFader { deck, .. } => {
                bit(deck.index(), 0)
            }
            Command::SetStemBacking { deck, .. } => [2, 4, 5]
                .into_iter()
                .fold(0, |m, i| m | bit(deck.index(), 7 + i)),
            Command::SetStemGain { deck, stem, .. } | Command::SetStemMuted { deck, stem, .. } => {
                bit(deck.index(), 7 + stem.index())
            }
            // The EQ changes what masks a solo pitch glide. The fader
            // remains automated, including its return to unity.
            Command::SetStemEq { deck, stem, .. }
                if auto.recovery_dependencies.load(Ordering::Acquire)
                    & bit(deck.index(), 7 + stem.index())
                    != 0 =>
            {
                auto.recovery_pitch.load(Ordering::Acquire)
            }
            Command::SetEq { deck, .. } | Command::SetEqKill { deck, .. } => bit(deck.index(), 1),
            Command::SetFilter { deck, .. } | Command::SetChannelFilter { deck, .. } => {
                bit(deck.index(), 2)
            }
            Command::SetFxSend { deck, .. } => bit(deck.index(), 3),
            Command::SetRate { deck, .. } | Command::Sync { deck, .. } => {
                let s = &self.shared.decks[deck.index()];
                s.automix_display_rate_micro.store(0, Ordering::Relaxed);
                s.automix_display_bpm_milli.store(0, Ordering::Relaxed);
                bit(deck.index(), 4)
            }
            Command::SetPitchSemitones { deck, .. } | Command::SetKeyLock { deck, .. } => {
                bit(deck.index(), 5)
            }
            Command::SetLoop { deck, .. }
            | Command::SetLoopBeats { deck, .. }
            | Command::LoopHalve { deck }
            | Command::LoopDouble { deck } => bit(deck.index(), 6),
            Command::PauseAutomix => {
                auto.paused.store(true, Ordering::Release);
                0
            }
            Command::ResumeAutomix => {
                auto.paused.store(false, Ordering::Release);
                0
            }
            Command::RestoreAutomix => {
                if auto.enabled.load(Ordering::Acquire) {
                    let restored = auto.cancelled.swap(0, Ordering::AcqRel);
                    if restored != 0 {
                        self.shared.clear_sync();
                        if let Ok(published) = auto.published.lock() {
                            if let Some(plan) = published.as_ref() {
                                auto.perf.clear_taken_over(plan.outgoing);
                            }
                        }
                        auto.rejoin.fetch_or(restored, Ordering::AcqRel);
                    }
                }
                0
            }
            Command::SkipAutomix => {
                auto.skip.store(true, Ordering::Release);
                auto.paused.store(false, Ordering::Release);
                0
            }
            Command::StopAutomix
            | Command::PlayPause { .. }
            | Command::Seek { .. }
            | Command::ScrubTo { .. }
            | Command::BeatJump { .. }
            | Command::SetReverse { .. }
            | Command::SetJogTouch { touching: true, .. }
            | Command::Jog { .. }
            | Command::JumpCue { .. }
            | Command::TriggerTemporaryCue { .. }
            | Command::BeginCuePreview { .. }
            | Command::SetBrake { on: true, .. } => {
                auto.enabled.store(false, Ordering::Release);
                auto.paused.store(false, Ordering::Release);
                auto.rejoin.store(0, Ordering::Release);
                for (i, slot) in self.shared.decks.iter().enumerate() {
                    if auto.cancelled.load(Ordering::Acquire) & bit(i, 4) == 0 {
                        let nominal = slot.automix_display_rate_micro.load(Ordering::Relaxed);
                        if nominal > 0 {
                            slot.rate_micro.store(nominal, Ordering::Relaxed);
                        }
                    }
                    slot.automix_display_rate_micro.store(0, Ordering::Relaxed);
                    slot.automix_display_bpm_milli.store(0, Ordering::Relaxed);
                    slot.automix_cue.store(0, Ordering::Relaxed);
                    slot.stem_stretch_active.store(false, Ordering::Release);
                }
                0
            }
            _ => 0,
        };
        auto.cancel_lanes(mask);
    }
}
impl Shared {
    fn automation_tick(&self, rt: &mut AutomationRt, stretch_latency: [usize; 2]) -> bool {
        let auto = &self.automation;
        let Ok(_control) = auto.control.try_lock() else {
            return false;
        };
        if !auto.enabled.load(Ordering::Acquire) {
            for deck in &self.decks {
                deck.stem_stretch_active.store(false, Ordering::Release);
                deck.automix_display_rate_micro.store(0, Ordering::Relaxed);
                deck.automix_display_bpm_milli.store(0, Ordering::Relaxed);
            }
            if rt.paused {
                if let Some(plan) = rt
                    .plan
                    .as_ref()
                    .filter(|_| !auto.suppress_resume.load(Ordering::Acquire))
                {
                    let pair = plan.plan.summary.as_ref().unwrap().pair;
                    for (index, id) in [(plan.outgoing, pair.0), (1 - plan.outgoing, pair.1)] {
                        if self.decks[index].track_id.load(Ordering::Relaxed) == id.0 as u64 {
                            self.decks[index]
                                .playing
                                .store(rt.resume_playing[index], Ordering::Relaxed);
                        }
                    }
                }
                rt.paused = false;
            }
            rt.clock_deck = None;
            rt.tempo = None;
            rt.rejoin = RejoinRt::default();
            return false;
        }
        if let Ok(published) = auto.published.try_lock() {
            if let Some(plan) = published.as_ref() {
                if rt.plan.as_ref().is_none_or(|old| !Arc::ptr_eq(old, plan)) {
                    rt.plan = Some(plan.clone());
                    rt.elapsed = 0;
                    rt.started = false;
                    rt.incoming_started = false;
                    rt.start_overshoot_sec = 0.0;
                    rt.paused = false;
                    rt.clock_deck = None;
                    rt.rejoin = RejoinRt::default();
                }
            }
        }
        let Some(plan) = rt.plan.as_ref() else {
            return false;
        };
        let a = &self.decks[plan.outgoing];
        let b = &self.decks[1 - plan.outgoing];
        let summary = plan.plan.summary.as_ref().unwrap();
        if plan.sample_rate != self.sample_rate.load(Ordering::Relaxed)
            || a.track_id.load(Ordering::Relaxed) != summary.pair.0 .0 as u64
            || b.track_id.load(Ordering::Relaxed) != summary.pair.1 .0 as u64
        {
            for deck in &self.decks {
                deck.stem_stretch_active.store(false, Ordering::Release);
                deck.automix_post_milli.store(1000, Ordering::Relaxed);
                deck.automix_display_rate_micro.store(0, Ordering::Relaxed);
                deck.automix_display_bpm_milli.store(0, Ordering::Relaxed);
            }
            auto.enabled.store(false, Ordering::Release);
            return false;
        }
        let paused = auto.paused.load(Ordering::Acquire);
        if paused && !rt.paused {
            for i in 0..2 {
                rt.resume_playing[i] = self.decks[i].playing.swap(false, Ordering::AcqRel);
            }
            rt.paused = true;
        } else if !paused && rt.paused {
            for i in 0..2 {
                self.decks[i]
                    .playing
                    .store(rt.resume_playing[i], Ordering::Relaxed);
            }
            rt.paused = false;
        }
        let cancelled = auto.cancelled.load(Ordering::Acquire);
        rt.rejoin.mask &= !cancelled;
        let new_rejoin = auto.rejoin.swap(0, Ordering::AcqRel);
        if new_rejoin != 0 {
            self.begin_rejoin(&mut rt.rejoin, plan, new_rejoin, cancelled, paused);
        }
        if paused {
            if rt.rejoin.mask != 0 {
                if !rt.started {
                    self.step_prestart_rejoin(&mut rt.rejoin, plan, 1.0);
                } else {
                    let idx = (rt.elapsed / STEP).min(plan.points.len() - 1);
                    self.apply_plan_point(
                        plan,
                        idx,
                        rt.elapsed,
                        stretch_latency,
                        cancelled,
                        &rt.rejoin,
                        Some(1.0),
                    );
                }
                rt.rejoin = RejoinRt::default();
            }
            return false;
        }
        let skip = auto.skip.swap(false, Ordering::AcqRel);
        if !rt.started {
            let natural_end = a.playhead_frames() + 1. >= a.frames.load(Ordering::Relaxed) as f64
                && plan.start_frame <= a.frames.load(Ordering::Relaxed) as f64 + 1.;
            if !a.playing.load(Ordering::Relaxed) && !natural_end {
                return false;
            }
            if !skip && !natural_end && a.playhead_frames() + 0.5 < plan.start_frame {
                self.tick_performance(&mut rt.perf, plan.outgoing);
                if rt.rejoin.mask != 0 {
                    let alpha = rt.rejoin.step_alpha();
                    self.step_prestart_rejoin(&mut rt.rejoin, plan, alpha);
                    rt.rejoin.advance();
                }
                return false;
            }
            self.handoff_performance(&mut rt.perf, plan.outgoing);
            rt.started = true;
            let a_sr = a.src_sr.load(Ordering::Relaxed).max(1) as f64;
            rt.start_overshoot_sec = if skip || natural_end {
                0.0
            } else {
                ((a.playhead_frames() - plan.start_frame) / a_sr).clamp(0.0, 0.005)
            };
            if let Some((deck, saved)) = rt.insert_restore.take() {
                self.decks[deck].inserts[INSERT].restore(&saved);
            }
            // A previous tail is long over by the next transition.
            if let Some(restore) = rt.send_restore.take() {
                self.restore_sends(&restore);
            }
            if let Some(fx) = &plan.plan.send_fx {
                let saved = [self.sends[0].save(), self.sends[1].save()];
                auto.send_tail_frames.store(0, Ordering::Release);
                self.sends[0].apply_send(fx);
                // Only the planned tail may colour the transition.
                self.sends[1].bypass.store(true, Ordering::Release);
                rt.send_restore = Some(SendRestore {
                    saved,
                    kind: fx.kind as u32,
                    tail_frames: (fx.tail_seconds * plan.sample_rate as f32) as usize,
                    remaining: None,
                });
            } else if plan
                .plan
                .lanes
                .fx_send_a
                .nodes
                .iter()
                .any(|(_, v)| *v > 0.0)
            {
                self.sends[0]
                    .beats
                    .store(1.0f32.to_bits(), Ordering::Relaxed);
                self.sends[0].mix.store(1.0f32.to_bits(), Ordering::Relaxed);
                self.sends[0].bypass.store(false, Ordering::Relaxed);
            }
            self.xf_curve.store(1, Ordering::Relaxed);
            self.xf_reverse.store(false, Ordering::Relaxed);

            if cancelled & bit(plan.outgoing, 5) == 0 {
                a.keylock.store(true, Ordering::Relaxed);
            }
            if cancelled & bit(1 - plan.outgoing, 5) == 0 {
                b.keylock
                    .store(!plan.plan.incoming_varispeed, Ordering::Relaxed);
            }
            for slot in [a, b] {
                slot.reverse.store(false, Ordering::Relaxed);
            }
            if plan.plan.lanes.scratch_a.is_some() {
                a.slip.store(true, Ordering::Relaxed);
            }
            if plan.plan.lanes.scratch_b.is_some() {
                b.slip.store(true, Ordering::Relaxed);
            }
        }
        if skip {
            // SKIP ends the handoff now; it must not jump to the pitch of a
            // solo recovery that has not been performed yet. An unlocked
            // deck's tempo is its pitch, so its glide is held the same way.
            auto.cancelled.fetch_or(
                auto.recovery_pitch.load(Ordering::Acquire)
                    | auto.recovery_rate.load(Ordering::Acquire),
                Ordering::AcqRel,
            );
            rt.elapsed = plan.total_frames;
        }
        // Source EOF may precede the next 32-frame automation sample by a
        // fraction of a block. A natural end must hand off to B, never freeze
        // the clock just short of its launch. Manual pause already cancels AUTO.
        if !a.playing.load(Ordering::Relaxed)
            && a.playhead_frames() + 1. >= a.frames.load(Ordering::Relaxed) as f64
            && rt.elapsed < plan.overlap_frames
        {
            rt.elapsed = plan.overlap_frames;
        }
        if let (Some(fx), Some(frame)) = (&plan.plan.insert_a, plan.insert_frame) {
            if rt.insert_restore.is_none() && rt.elapsed >= frame && rt.elapsed < plan.total_frames
            {
                let insert = &self.decks[plan.outgoing].inserts[INSERT];
                rt.insert_restore = Some((plan.outgoing, insert.save()));
                insert.apply(fx.kind, fx.beats, 0.35, 1.6);
            }
        }
        if !rt.incoming_started && rt.elapsed >= plan.incoming_start_frames {
            let overshoot_fixed = if plan.plan.lanes.loop_b.is_some() {
                0
            } else {
                let b_sr = b.src_sr.load(Ordering::Relaxed).max(1) as f64;
                let init_rate = plan.points[(rt.elapsed / STEP).min(plan.points.len() - 1)].decks[1]
                    .rate as f64
                    / 1_000_000.0;
                (rt.start_overshoot_sec * b_sr * init_rate * 65536.0)
                    .round()
                    .max(0.0) as u64
            };
            let max_fixed = b.frames.load(Ordering::Relaxed).saturating_sub(1) * 65536;
            b.seek_to.store(
                plan.incoming_frame_fixed
                    .saturating_add(overshoot_fixed)
                    .min(max_fixed),
                Ordering::Relaxed,
            );
            b.seek_pending.store(true, Ordering::Release);
            b.preview_cue.store(0, Ordering::Release);
            b.playing.store(true, Ordering::Relaxed);
            rt.incoming_started = true;
        }
        let idx = if rt.elapsed >= plan.total_frames {
            plan.points.len() - 1
        } else {
            (rt.elapsed / STEP).min(plan.points.len() - 1)
        };
        let point = plan.points[idx];
        rt.tempo = (point.tempo > 0.).then_some(point.tempo);
        let cancelled = auto.cancelled.load(Ordering::Acquire);
        rt.rejoin.mask &= !cancelled;
        let rejoin_alpha = (rt.rejoin.mask != 0).then(|| {
            if rt.elapsed >= plan.total_frames {
                1.0
            } else {
                rt.rejoin.step_alpha()
            }
        });
        self.apply_plan_point(
            plan,
            idx,
            rt.elapsed,
            stretch_latency,
            cancelled,
            &rt.rejoin,
            rejoin_alpha,
        );
        // Follow the actual send controls, including a rejoin ramp. The
        // return can outlive a send, but never the configured tail window.
        if let Some(restore) = &rt.send_restore {
            if self.decks.iter().enumerate().any(|(i, deck)| {
                cancelled & bit(i, 3) == 0
                    && deck.playing.load(Ordering::Relaxed)
                    && deck.send_milli.load(Ordering::Relaxed) > 0
            }) {
                auto.send_tail_frames
                    .store(restore.tail_frames as u32, Ordering::Release);
            }
        }
        if rt.rejoin.mask != 0 {
            if rt.elapsed >= plan.total_frames {
                rt.rejoin = RejoinRt::default();
            } else {
                rt.rejoin.advance();
            }
        }
        rt.clock_deck = Some(
            if plan.handoff_frame.is_some_and(|frame| rt.elapsed >= frame) {
                1 - plan.outgoing
            } else {
                plan.outgoing
            },
        );
        if rt.elapsed >= plan.overlap_frames {
            a.playing.store(false, Ordering::Relaxed);
        }
        auto.progress.store(
            (rt.elapsed as f32 / plan.total_frames as f32)
                .min(1.0)
                .to_bits(),
            Ordering::Relaxed,
        );
        if rt.elapsed >= plan.total_frames {
            if let Some(restore) = rt.send_restore.as_mut() {
                restore.remaining.get_or_insert(restore.tail_frames);
            }
            if plan.plan.lanes.scratch_a.is_some() {
                a.jog_touch.store(false, Ordering::Release);
                a.slip.store(false, Ordering::Relaxed);
            }
            if plan.plan.lanes.scratch_b.is_some() {
                b.jog_touch.store(false, Ordering::Release);
                b.slip.store(false, Ordering::Relaxed);
            }
            // Back at its recorded speed, locked and unlocked sound the same:
            // hand the deck back with key lock on. Off that speed it stays
            // unlocked, so the pitch the listener hears does not jump.
            if plan.plan.incoming_varispeed
                && cancelled & bit(1 - plan.outgoing, 5) == 0
                && b.rate_micro.load(Ordering::Relaxed).abs_diff(1_000_000) <= 100
            {
                b.keylock.store(true, Ordering::Relaxed);
            }
            for deck in &self.decks {
                deck.stem_stretch_active.store(false, Ordering::Release);
                deck.automix_post_milli.store(1000, Ordering::Relaxed);
                deck.automix_display_rate_micro.store(0, Ordering::Relaxed);
                deck.automix_display_bpm_milli.store(0, Ordering::Relaxed);
            }
            auto.enabled.store(false, Ordering::Release);
            return false;
        }
        // A paused transport freezes the clock before handoff; B owns it after.
        if rt.elapsed < plan.overlap_frames {
            a.playing.load(Ordering::Relaxed)
        } else {
            b.playing.load(Ordering::Relaxed)
        }
    }
    fn begin_rejoin(
        &self,
        rejoin: &mut RejoinRt,
        plan: &DensePlan,
        new_mask: u32,
        cancelled: u32,
        instant: bool,
    ) {
        let combined = (rejoin.mask | new_mask) & !cancelled;
        if combined == 0 {
            *rejoin = RejoinRt::default();
            return;
        }
        if combined & XF != 0 {
            let raw = self.xfader.load(Ordering::Relaxed);
            rejoin.xf = if self.xf_reverse.load(Ordering::Relaxed) {
                1000u32.saturating_sub(raw)
            } else {
                raw
            };
            self.xf_reverse.store(false, Ordering::Relaxed);
            self.xf_curve.store(1, Ordering::Relaxed);
        }
        for index in 0..2 {
            let s = &self.decks[index];
            let d = &mut rejoin.decks[index];
            d.gain = s.gain_milli.load(Ordering::Relaxed);
            d.fader = s.fader.load(Ordering::Relaxed);
            d.post_gain = s.automix_post_milli.load(Ordering::Relaxed);
            for band in 0..3 {
                if combined & bit(index, 1) != 0 && s.eq_kill[band].load(Ordering::Relaxed) {
                    d.eq[band] = 0;
                    s.eq_kill[band].store(false, Ordering::Relaxed);
                } else {
                    d.eq[band] = s.eq_db[band].load(Ordering::Relaxed);
                }
            }
            d.filter = s.filter_milli.load(Ordering::Relaxed);
            d.send = s.send_milli.load(Ordering::Relaxed);
            d.rate = s.rate_micro.load(Ordering::Relaxed);
            d.pitch = s.pitch_centi.load(Ordering::Relaxed);
            if combined & bit(index, 5) != 0 {
                let locked = if index == plan.outgoing {
                    true
                } else {
                    !plan.plan.incoming_varispeed
                };
                if s.keylock.load(Ordering::Relaxed) != locked {
                    // Convert the manual control to the new mode's coordinate
                    // system before interpolating. The rate is still live on
                    // this sample, so flipping the lock alone would step pitch.
                    let speed_cents =
                        100. * mixless_protocol::varispeed_semitones(d.rate as f32 / 1_000_000.);
                    let correction = if locked { speed_cents } else { -speed_cents };
                    d.pitch = (d.pitch as f32 + correction).round().clamp(0., 4800.) as u32;
                    s.pitch_centi.store(d.pitch, Ordering::Relaxed);
                    s.keylock.store(locked, Ordering::Relaxed);
                }
            }
            for stem in 0..6 {
                d.stems[stem] = s.stem_gain[stem].load(Ordering::Relaxed);
            }
        }
        let total = ((0.25 * plan.sample_rate as f32) as usize / STEP).max(1) * STEP;
        rejoin.mask = combined;
        rejoin.total = total;
        rejoin.remaining = if instant { 0 } else { total };
    }
    fn step_prestart_rejoin(&self, rejoin: &mut RejoinRt, plan: &DensePlan, alpha: f32) {
        let out = plan.outgoing;
        let incoming = 1 - out;
        let b = &self.decks[incoming];
        let staged = plan.points[0].decks[1];
        if rejoin.mask & bit(incoming, 0) != 0 {
            b.gain_milli.store(staged.gain, Ordering::Relaxed);
            b.fader.store(staged.fader, Ordering::Relaxed);
            b.automix_post_milli
                .store(staged.post_gain, Ordering::Relaxed);
        }
        if rejoin.mask & bit(incoming, 1) != 0 {
            for band in 0..3 {
                b.eq_db[band].store(staged.eq[band], Ordering::Relaxed);
                b.eq_kill[band].store(false, Ordering::Relaxed);
            }
        }
        if rejoin.mask & bit(incoming, 2) != 0 {
            b.filter_milli.store(staged.filter, Ordering::Relaxed);
        }
        if rejoin.mask & bit(incoming, 3) != 0 {
            b.send_milli.store(0, Ordering::Relaxed);
        }
        if rejoin.mask & bit(incoming, 4) != 0 {
            b.rate_micro.store(staged.rate, Ordering::Relaxed);
            b.automix_display_rate_micro
                .store(staged.display_rate, Ordering::Relaxed);
            b.automix_display_bpm_milli
                .store(staged.display_bpm_milli, Ordering::Relaxed);
        }
        if rejoin.mask & bit(incoming, 5) != 0 {
            b.pitch_centi.store(staged.pitch, Ordering::Relaxed);
            b.keylock
                .store(!plan.plan.incoming_varispeed, Ordering::Relaxed);
        }
        if rejoin.mask & bit(incoming, 6) != 0 {
            b.loop_on.store(false, Ordering::Relaxed);
        }
        for i in 0..6 {
            if rejoin.mask & bit(incoming, 7 + i) != 0 {
                let target = staged.stems.map_or(1000, |s| s[i]);
                b.stem_gain[i].store(target, Ordering::Relaxed);
                b.stem_stretch_gain[i].store(target, Ordering::Relaxed);
            }
        }
        for lane in 0..13 {
            rejoin.mask &= !bit(incoming, lane);
        }
        if rejoin.mask & XF != 0 {
            let target = if out == 0 { 0 } else { 1000 };
            self.xfader
                .store(lerp_u32(rejoin.xf, target, alpha), Ordering::Relaxed);
        }
        let a = &self.decks[out];
        let p0 = plan.points[0].decks[0];
        let from = &rejoin.decks[out];
        if rejoin.mask & bit(out, 0) != 0 {
            let target_fader = if p0.fader > 0 { p0.fader } else { 1000 };
            a.gain_milli
                .store(lerp_u32(from.gain, p0.gain, alpha), Ordering::Relaxed);
            a.fader
                .store(lerp_u32(from.fader, target_fader, alpha), Ordering::Relaxed);
            a.automix_post_milli
                .store(lerp_u32(from.post_gain, 1000, alpha), Ordering::Relaxed);
        }
        if rejoin.mask & bit(out, 1) != 0 {
            for band in 0..3 {
                a.eq_db[band].store(lerp_u32(from.eq[band], 9600, alpha), Ordering::Relaxed);
                a.eq_kill[band].store(false, Ordering::Relaxed);
            }
        }
        if rejoin.mask & bit(out, 2) != 0 {
            a.filter_milli
                .store(lerp_u32(from.filter, 500, alpha), Ordering::Relaxed);
        }
        if rejoin.mask & bit(out, 3) != 0 {
            a.send_milli
                .store(lerp_u32(from.send, 0, alpha), Ordering::Relaxed);
        }
        if rejoin.mask & bit(out, 4) != 0 {
            a.rate_micro
                .store(lerp_u32(from.rate, p0.rate, alpha), Ordering::Relaxed);
            a.automix_display_rate_micro.store(0, Ordering::Relaxed);
            a.automix_display_bpm_milli.store(0, Ordering::Relaxed);
        }
        if rejoin.mask & bit(out, 5) != 0 {
            a.pitch_centi
                .store(lerp_u32(from.pitch, p0.pitch, alpha), Ordering::Relaxed);
            a.keylock.store(true, Ordering::Relaxed);
        }
        if rejoin.mask & bit(out, 6) != 0 {
            a.loop_on.store(false, Ordering::Relaxed);
        }
        for i in 0..6 {
            if rejoin.mask & bit(out, 7 + i) != 0 {
                let value = lerp_u32(from.stems[i], 1000, alpha);
                a.stem_gain[i].store(value, Ordering::Relaxed);
                a.stem_stretch_gain[i].store(value, Ordering::Relaxed);
            }
        }
        if rejoin.mask == 0 {
            rejoin.remaining = 0;
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn apply_plan_point(
        &self,
        plan: &DensePlan,
        idx: usize,
        elapsed: usize,
        stretch_latency: [usize; 2],
        cancelled: u32,
        rejoin: &RejoinRt,
        rejoin_alpha: Option<f32>,
    ) {
        let auto = &self.automation;
        let point = plan.points[idx];
        let blend = |bit_mask: u32, from: u32, target: u32| match rejoin_alpha {
            Some(alpha) if rejoin.mask & bit_mask != 0 => lerp_u32(from, target, alpha),
            _ => target,
        };
        if cancelled & XF == 0 {
            let target = if plan.outgoing == 0 {
                point.xf
            } else {
                1000 - point.xf
            };
            self.xfader
                .store(blend(XF, rejoin.xf, target), Ordering::Relaxed);
        }
        for (relative, p) in point.decks.into_iter().enumerate() {
            let index = if relative == 0 {
                plan.outgoing
            } else {
                1 - plan.outgoing
            };
            let s = &self.decks[index];
            let from = &rejoin.decks[index];
            s.automix_gain_centi.store(
                if auto.gain_cancelled.load(Ordering::Acquire) {
                    0
                } else {
                    p.compensation
                },
                Ordering::Relaxed,
            );
            for (i, value) in s.automix_tone_centi.iter().enumerate() {
                value.store(
                    if auto.gain_cancelled.load(Ordering::Acquire) {
                        0
                    } else {
                        p.tone_compensation[i]
                    },
                    Ordering::Relaxed,
                );
            }
            if let Some(stems) = p.stems {
                let adv_idx = ((elapsed + stretch_latency[index]).min(plan.total_frames) / STEP)
                    .min(plan.points.len() - 1);
                let adv_stems = plan.points[adv_idx].decks[relative].stems.unwrap_or(stems);
                let mut any_stem_auto = false;
                for i in 0..6 {
                    let m = bit(index, 7 + i);
                    if cancelled & m == 0 {
                        s.stem_gain[i].store(blend(m, from.stems[i], stems[i]), Ordering::Relaxed);
                        s.stem_stretch_gain[i]
                            .store(blend(m, from.stems[i], adv_stems[i]), Ordering::Relaxed);
                        any_stem_auto = true;
                    } else {
                        let manual = s.stem_gain[i].load(Ordering::Relaxed);
                        s.stem_stretch_gain[i].store(manual, Ordering::Relaxed);
                    }
                }
                s.stem_stretch_active
                    .store(any_stem_auto, Ordering::Release);
            } else {
                s.stem_stretch_active.store(false, Ordering::Release);
                if rejoin_alpha.is_some() {
                    for i in 0..6 {
                        let m = bit(index, 7 + i);
                        if cancelled & m == 0 && rejoin.mask & m != 0 {
                            let value = blend(m, from.stems[i], 1000);
                            s.stem_gain[i].store(value, Ordering::Relaxed);
                            s.stem_stretch_gain[i].store(value, Ordering::Relaxed);
                        }
                    }
                }
            }
            let m0 = bit(index, 0);
            if cancelled & m0 == 0 {
                s.gain_milli
                    .store(blend(m0, from.gain, p.gain), Ordering::Relaxed);
                s.fader
                    .store(blend(m0, from.fader, p.fader), Ordering::Relaxed);
                s.automix_post_milli
                    .store(blend(m0, from.post_gain, p.post_gain), Ordering::Relaxed);
            }
            let m1 = bit(index, 1);
            if cancelled & m1 == 0 {
                for band in 0..3 {
                    s.eq_db[band].store(blend(m1, from.eq[band], p.eq[band]), Ordering::Relaxed);
                    s.eq_kill[band].store(false, Ordering::Relaxed);
                }
            }
            let m2 = bit(index, 2);
            if cancelled & m2 == 0 {
                s.filter_milli
                    .store(blend(m2, from.filter, p.filter), Ordering::Relaxed);
            }
            let m3 = bit(index, 3);
            if cancelled & m3 == 0 {
                s.send_milli
                    .store(blend(m3, from.send, p.send), Ordering::Relaxed);
            }
            let m4 = bit(index, 4);
            if cancelled & m4 == 0 {
                s.rate_micro
                    .store(blend(m4, from.rate, p.rate), Ordering::Relaxed);
                s.automix_display_rate_micro
                    .store(blend(m4, from.rate, p.display_rate), Ordering::Relaxed);
                s.automix_display_bpm_milli
                    .store(p.display_bpm_milli, Ordering::Relaxed);
            } else {
                s.automix_display_rate_micro.store(0, Ordering::Relaxed);
                s.automix_display_bpm_milli.store(0, Ordering::Relaxed);
            }
            let m5 = bit(index, 5);
            if cancelled & m5 == 0 {
                s.pitch_centi
                    .store(blend(m5, from.pitch, p.pitch), Ordering::Relaxed);
            }
            if cancelled & bit(index, 6) == 0 {
                let op = if relative == 0 {
                    &plan.plan.lanes.loop_a
                } else {
                    &plan.plan.lanes.loop_b
                };
                if let Some(op) = op {
                    s.loop_start
                        .store(op.start_src_frame * 65536, Ordering::Relaxed);
                    s.loop_length_frames
                        .store(op.length_src_frames, Ordering::Relaxed);
                    s.loop_sixteenths
                        .store(op.length_bars as u32 * 64, Ordering::Relaxed);
                }
                s.loop_on.store(p.loop_on, Ordering::Relaxed);
            }
            if p.scratch_touch {
                s.jog_target
                    .store(p.scratch_target * 65536, Ordering::Release);
                s.jog_touch.store(true, Ordering::Release);
            } else if (relative == 0 && plan.plan.lanes.scratch_a.is_some())
                || (relative == 1 && plan.plan.lanes.scratch_b.is_some())
            {
                s.jog_touch.store(false, Ordering::Release);
            }
        }
    }
    /// Hand the sends back once a planned tail has rung out. A send whose
    /// effect the user changed meanwhile stays theirs.
    fn count_send_restore(&self, rt: &mut AutomationRt, frames: usize) {
        let Ok(_control) = self.automation.control.try_lock() else {
            return;
        };
        // The roll ends with the plan; the outgoing deck is silent by then.
        if !self.automation.enabled.load(Ordering::Acquire) {
            if let Some((deck, saved)) = rt.insert_restore.take() {
                self.decks[deck].inserts[INSERT].restore(&saved);
            }
        }
        let Some(restore) = rt.send_restore.as_mut() else {
            return;
        };
        let tail = &self.automation.send_tail_frames;
        let left = tail.load(Ordering::Relaxed);
        if left > 0 {
            tail.store(left.saturating_sub(frames as u32), Ordering::Release);
        }
        if restore.remaining.is_none() && !self.automation.enabled.load(Ordering::Acquire) {
            restore.remaining = Some(restore.tail_frames);
        }
        let Some(remaining) = restore.remaining.as_mut() else {
            return;
        };
        *remaining = remaining.saturating_sub(frames);
        if *remaining == 0 {
            let restore = rt.send_restore.take().unwrap();
            self.restore_sends(&restore);
        }
    }
    fn restore_sends(&self, restore: &SendRestore) {
        if self.sends[0].kind.load(Ordering::Acquire) == restore.kind {
            self.sends[0].restore(&restore.saved[0]);
        }
        self.sends[1].restore(&restore.saved[1]);
    }
    pub(super) fn process_block(&self, rt: &mut AudioRt, out: &mut [f32], channels: usize) {
        self.process_block_observed::<false>(rt, out, channels, &mut []);
    }

    pub(super) fn process_block_observed<const OBSERVE: bool>(
        &self,
        rt: &mut AudioRt,
        out: &mut [f32],
        channels: usize,
        observed: &mut [[f32; 8]],
    ) {
        let channels = channels.max(1);
        self.count_send_restore(&mut rt.automation, out.len() / channels);
        if !self.automation.enabled.load(Ordering::Acquire) && !rt.automation.paused {
            if self.automation.perf.has_any.load(Ordering::Relaxed) {
                self.tick_performance(&mut rt.automation.perf, 0);
                self.tick_performance(&mut rt.automation.perf, 1);
            }
            self.process_audio_block_observed::<OBSERVE>(rt, out, channels, observed);
            return;
        }
        let stretch_latency = [
            rt.decks[0].music.total_latency(),
            rt.decks[1].music.total_latency(),
        ];
        for (i, chunk) in out.chunks_mut(STEP * channels).enumerate() {
            let advance = self.automation_tick(&mut rt.automation, stretch_latency);
            let capture = if OBSERVE {
                &mut observed[i * STEP..i * STEP + chunk.len() / channels]
            } else {
                &mut []
            };
            self.process_audio_block_observed::<OBSERVE>(rt, chunk, channels, capture);
            if advance {
                rt.automation.elapsed += chunk.len() / channels;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::{PerformanceOffset, TempoMap, TempoSegment, TrackAnalysis, TrackId};
    fn analysis(id: i64, sr: u32, seconds: f32) -> TrackAnalysis {
        TrackAnalysis {
            track_id: TrackId(id),
            duration_sec: seconds,
            sample_rate: sr,
            tempo: TempoMap {
                pulse_confidence: vec![],
                global_bpm: 120.,
                meter_num: 1,
                meter_den: 4,
                segments: vec![TempoSegment {
                    start_beat: 0.,
                    end_beat: seconds * 2.,
                    bpm: 120.,
                    confidence: 1.,
                }],
                beats: vec![],
                downbeats: vec![],
            },
            key: None,
            camelot: None,
            key_confidence: 0.,
            sections: vec![],
            bars: vec![],
            phrase_boundaries: vec![],
            mix_regions: vec![],
            moments: vec![],
            tonal_frames: vec![],
            stems: None,
            waveform_path: None,
            partial: true,
        }
    }
    pub(super) fn setup(outgoing: DeckId) -> (Engine, MixPlan) {
        let engine = super::super::tests::test_engine(48000);
        engine.shared.decks[outgoing.index()]
            .track_id
            .store(1, Ordering::Relaxed);
        engine.shared.decks[1 - outgoing.index()]
            .track_id
            .store(2, Ordering::Relaxed);
        let a = analysis(1, 48000, 1.);
        let b = analysis(2, 48000, 4.);
        let plan = mixless_mixplan::Planner::with_options(mixless_mixplan::PlannerOptions {
            smooth: false,
            earliest_outgoing_sec: 0.5,
            ..Default::default()
        })
        .plan_pair(
            &a,
            &b,
            &[],
            &[],
            PerformanceOffset::identity(),
            PerformanceOffset::identity(),
        );
        assert!(plan.summary.is_some());
        engine
            .dispatch(Command::SetCrossfader {
                value: if outgoing == DeckId::A { -1. } else { 1. },
            })
            .unwrap();
        engine
            .dispatch(Command::PlayPause { deck: outgoing })
            .unwrap();
        (engine, plan)
    }
    #[test]
    fn snapshot_identity_changes_even_when_replacing_the_same_pair() {
        let (engine, plan) = setup(DeckId::B);
        engine.load_plan_on(plan.clone(), DeckId::B).unwrap();
        let first = engine.snapshot().automix_plan_id;
        let (out, visible) = engine.automix_plan(first).unwrap();
        assert_eq!(out, DeckId::B);
        assert_eq!(
            visible.summary.as_ref().unwrap().pair,
            plan.summary.as_ref().unwrap().pair
        );
        engine.load_plan_on(plan, DeckId::B).unwrap();
        assert_ne!(engine.snapshot().automix_plan_id, first);
        assert!(engine.automix_plan(first).is_none());
        engine
            .dispatch(Command::SetChannelFader {
                deck: DeckId::A,
                value: 0.3,
            })
            .unwrap();
        assert!(engine.snapshot().automix_modified);
    }

    #[test]
    fn manual_source_clock_changes_cancel_the_committed_schedule() {
        for out in [DeckId::A, DeckId::B] {
            for started in [false, true] {
                for command in [
                    Command::BeatJump { deck: out, bars: 1 },
                    Command::SetReverse {
                        deck: out,
                        on: true,
                    },
                    Command::SetJogTouch {
                        deck: out,
                        touching: true,
                    },
                    Command::Jog {
                        deck: out,
                        delta_frames: 100.,
                    },
                ] {
                    let (engine, plan) = setup(out);
                    engine.load_plan_on(plan, out).unwrap();
                    if started {
                        engine.render_offline(30_000);
                    }
                    assert!(engine.snapshot().automix_on);
                    engine.dispatch(command).unwrap();
                    assert!(!engine.snapshot().automix_on);
                    engine.render_offline(256);
                    assert!(!engine.snapshot().automix_on);
                    assert!(engine
                        .snapshot()
                        .decks
                        .iter()
                        .all(|d| d.automix_cue_frame.is_none()));
                }
            }
        }
    }

    #[test]
    fn eject_preserves_the_other_transport_before_during_and_after_automix() {
        for outgoing in [DeckId::A, DeckId::B] {
            for deck in [DeckId::A, DeckId::B] {
                for frames in [1_000, 30_000, 60_000] {
                    for paused in [false, true] {
                        let (engine, plan) = setup(outgoing);
                        engine.load_plan_on(plan, outgoing).unwrap();
                        engine.render_offline(frames);
                        if paused {
                            engine.dispatch(Command::PauseAutomix).unwrap();
                            engine.render_offline(32);
                        }
                        let before = engine.snapshot();
                        let other = 1 - deck.index();
                        engine.eject(deck);
                        engine.render_offline(256);
                        let after = engine.snapshot();
                        assert!(!after.automix_on && !after.automix_paused);
                        assert!(after.deck(deck).track_id.is_none());
                        assert!(!after.deck(deck).playing);
                        assert_eq!(after.deck(deck).frame, 0);
                        assert_eq!(after.decks[other].track_id, before.decks[other].track_id);
                        assert_eq!(
                            after.decks[other].playing, before.decks[other].playing,
                            "outgoing={outgoing:?} eject={deck:?} frames={frames} paused={paused}"
                        );
                        assert_eq!(after.xfader, before.xfader);
                        assert_eq!(after.decks[other].fader, before.decks[other].fader);
                        assert_eq!(after.decks[other].gain_db, before.decks[other].gain_db);
                        assert_eq!(after.decks[other].eq_db, before.decks[other].eq_db);
                        assert_eq!(
                            after.decks[other].filter_amount,
                            before.decks[other].filter_amount
                        );
                        assert_eq!(after.decks[other].rate, before.decks[other].rate);
                        assert_eq!(
                            after.decks[other].pitch_semitones,
                            before.decks[other].pitch_semitones
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn automix_callback_keeps_rendering_during_host_cancellation_lock() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.render_offline(1000);
        let before = engine.snapshot().decks[0].frame;
        let _control = engine.shared.automation.control.lock().unwrap();
        let audio = engine.render_offline(256);
        assert!(audio.iter().any(|s| s.abs() > 0.01));
        assert!(engine.snapshot().decks[0].frame > before);
    }

    #[test]
    fn fx_activity_follows_the_physical_deck_and_manual_ownership_per_lane() {
        use mixless_protocol::{FxKind, InsertFx, SendFx};
        for out in [DeckId::A, DeckId::B] {
            let (engine, mut plan) = setup(out);
            plan.lanes.fx_send_a = Polyline::constant(0.4);
            plan.lanes.fx_send_b = Polyline::constant(0.);
            plan.send_fx = Some(SendFx {
                kind: FxKind::Echo,
                beats: 1.,
                feedback: 0.4,
                decay_seconds: 2.,
                tail_seconds: 0.1,
            });
            plan.insert_a = Some(InsertFx {
                kind: FxKind::LoopRoll,
                beats: 1.,
                on_bar: 0.,
            });
            engine.load_plan_on(plan, out).unwrap();
            assert_eq!(
                engine.snapshot().automix_fx,
                [mixless_protocol::AutomixFx::default(); 2]
            );
            for _ in 0..2000 {
                engine.render_offline(480);
                if engine.snapshot().automix_progress > 0. {
                    break;
                }
            }
            let i = out.index();
            let active = engine.snapshot();
            assert_eq!(active.automix_fx[i].send, Some(FxKind::Echo));
            assert_eq!(active.automix_fx[i].insert, Some(INSERT));
            assert_eq!(active.automix_fx[1 - i].send, None);
            assert_eq!(active.automix_fx[1 - i].insert, None);
            assert_eq!(active.automix_fx_tail, None);
            engine.dispatch(Command::PauseAutomix).unwrap();
            engine.render_offline(480);
            assert_eq!(
                engine.snapshot().automix_fx,
                [mixless_protocol::AutomixFx::default(); 2]
            );
            assert_eq!(engine.snapshot().automix_fx_tail, None);
            engine.dispatch(Command::ResumeAutomix).unwrap();
            engine.render_offline(480);
            assert_eq!(engine.snapshot().automix_fx[i].send, Some(FxKind::Echo));
            engine
                .dispatch(Command::SetFxSend {
                    deck: out,
                    value: 0.65,
                })
                .unwrap();
            let manual = engine.snapshot();
            assert_eq!(manual.automix_fx[i].send, None);
            assert_eq!(manual.automix_fx[i].insert, Some(INSERT));
            assert_eq!(manual.automix_fx_tail, Some(FxKind::Echo));
            engine
                .dispatch(Command::SetFxBypass {
                    deck: out,
                    slot: FxSlot::INSERTS[INSERT],
                    on: false,
                })
                .unwrap();
            assert!(engine.snapshot().decks[i].fx[INSERT].on);
            assert_eq!(engine.snapshot().automix_fx[i].insert, None);
            engine.render_offline(6000);
            assert_eq!(engine.snapshot().automix_fx_tail, None);
        }
    }

    #[test]
    fn a_planned_send_tail_is_applied_then_returns_the_user_sends() {
        let (engine, mut plan) = setup(DeckId::A);
        let send = &engine.shared.sends[0];
        send.beats.store(0.25f32.to_bits(), Ordering::Relaxed);
        engine.shared.sends[1]
            .bypass
            .store(false, Ordering::Relaxed);
        let user = send.kind.load(Ordering::Relaxed);
        let mut invalid = plan.clone();
        invalid.send_fx = Some(mixless_protocol::SendFx {
            kind: mixless_protocol::FxKind::EchoOut,
            beats: 1.,
            feedback: 0.4,
            decay_seconds: 2.,
            tail_seconds: 1.,
        });
        assert!(engine.load_plan(invalid).is_err());
        plan.send_fx = Some(mixless_protocol::SendFx {
            kind: mixless_protocol::FxKind::Space,
            beats: 1.,
            feedback: 0.4,
            decay_seconds: 3.,
            tail_seconds: 1.,
        });
        plan.lanes.fx_send_a = Polyline::constant(0.4);
        engine.load_plan(plan).unwrap();
        let mut applied = false;
        for _ in 0..2000 {
            engine.render_offline(480);
            if !engine.snapshot().automix_on {
                break;
            }
            applied |= send.kind.load(Ordering::Relaxed) == mixless_protocol::FxKind::Space as u32
                && engine.shared.sends[1].bypass.load(Ordering::Relaxed);
        }
        assert!(applied, "the planned tail never reached the send");
        assert!(!engine.snapshot().automix_on);
        assert_eq!(
            engine.snapshot().automix_fx_tail,
            Some(mixless_protocol::FxKind::Space)
        );
        // Still ringing just after the plan, then handed back.
        assert_eq!(
            send.kind.load(Ordering::Relaxed),
            mixless_protocol::FxKind::Space as u32
        );
        engine.render_offline(48000 + 960);
        assert_eq!(engine.snapshot().automix_fx_tail, None);
        assert_eq!(send.kind.load(Ordering::Relaxed), user);
        assert_eq!(f32::from_bits(send.beats.load(Ordering::Relaxed)), 0.25);
        assert!(!engine.shared.sends[1].bypass.load(Ordering::Relaxed));
    }
    #[test]
    fn manual_fx_edits_survive_planned_tail_and_roll_restoration() {
        let (engine, mut plan) = setup(DeckId::A);
        plan.send_fx = Some(mixless_protocol::SendFx {
            kind: mixless_protocol::FxKind::Echo,
            beats: 1.,
            feedback: 0.4,
            decay_seconds: 2.,
            tail_seconds: 0.1,
        });
        plan.insert_a = Some(mixless_protocol::InsertFx {
            kind: mixless_protocol::FxKind::LoopRoll,
            beats: 1.,
            on_bar: 0.,
        });
        engine.load_plan(plan).unwrap();
        for _ in 0..2000 {
            engine.render_offline(480);
            if engine.shared.decks[0].inserts[INSERT]
                .kind
                .load(Ordering::Acquire)
                == mixless_protocol::FxKind::LoopRoll as u32
            {
                break;
            }
        }
        assert_eq!(
            engine.shared.decks[0].inserts[INSERT]
                .kind
                .load(Ordering::Acquire),
            mixless_protocol::FxKind::LoopRoll as u32
        );
        for slot in [
            FxSlot::SendEcho,
            FxSlot::SendReverb,
            FxSlot::INSERTS[INSERT],
        ] {
            engine
                .dispatch(Command::SetFx {
                    deck: Some(DeckId::A),
                    slot,
                    params: mixless_protocol::FxParams {
                        mix: 0.23,
                        feedback: Some(0.17),
                        ..Default::default()
                    },
                })
                .unwrap();
            engine
                .dispatch(Command::SetFxBypass {
                    deck: DeckId::A,
                    slot,
                    on: false,
                })
                .unwrap();
        }
        let expected = [
            engine.shared.sends[0].save(),
            engine.shared.sends[1].save(),
            engine.shared.decks[0].inserts[INSERT].save(),
        ];
        engine.dispatch(Command::StopAutomix).unwrap();
        engine.render_offline(48_000);
        let actual = [
            engine.shared.sends[0].save(),
            engine.shared.sends[1].save(),
            engine.shared.decks[0].inserts[INSERT].save(),
        ];
        for (a, b) in actual.iter().zip(expected) {
            assert_eq!(a.words, b.words);
            assert_eq!(a.bypass, b.bypass);
        }
    }

    #[test]
    fn mixer_takeover_preserves_the_session_but_source_clock_changes_cancel_it() {
        for cmd in [
            Command::Sync {
                deck: DeckId::B,
                keylock: true,
            },
            Command::SetChannelFilter {
                deck: DeckId::A,
                amount: -0.2,
            },
            Command::SetCrossfader { value: 0.2 },
        ] {
            let (engine, plan) = setup(DeckId::A);
            engine.load_plan(plan).unwrap();
            engine.automation_command(&cmd);
            assert!(engine.snapshot().automix_on, "{cmd:?}");
        }
        for cmd in [
            Command::SetJogTouch {
                deck: DeckId::A,
                touching: true,
            },
            Command::SetReverse {
                deck: DeckId::A,
                on: true,
            },
            Command::BeatJump {
                deck: DeckId::A,
                bars: 1,
            },
            Command::PlayPause { deck: DeckId::A },
            Command::JumpCue {
                deck: DeckId::A,
                index: 0,
            },
            Command::TriggerTemporaryCue { deck: DeckId::A },
            Command::StopAutomix,
        ] {
            let (engine, plan) = setup(DeckId::A);
            engine.load_plan(plan).unwrap();
            engine.automation_command(&cmd);
            assert!(!engine.snapshot().automix_on, "{cmd:?}");
        }
    }
    #[test]
    fn automix_waits_then_renders_and_hands_off_both_deck_directions() {
        for outgoing in [DeckId::A, DeckId::B] {
            let (engine, plan) = setup(outgoing);
            engine.load_plan_on(plan, outgoing).unwrap();
            let before = engine.render_offline(12000);
            assert!(before.iter().any(|v| v.abs() > 0.01));
            assert!(!engine.snapshot().decks[1 - outgoing.index()].playing);
            let mixed = engine.render_offline(48000);
            assert!(mixed.iter().all(|v| v.is_finite() && v.abs() <= 1.));
            assert!(mixed.iter().any(|v| v.abs() > 0.01));
            let snapshot = engine.snapshot();
            assert!(!snapshot.automix_on);
            assert_eq!(snapshot.automix_progress, 1.);
            assert!(!snapshot.deck(outgoing).playing);
            assert!(snapshot.decks[1 - outgoing.index()].playing);
            assert_eq!(
                snapshot.xfader,
                if outgoing == DeckId::A { 1. } else { -1. }
            );
            assert_eq!(snapshot.deck(outgoing).gain_db, -96.);
        }
    }
    #[test]
    fn a_prepared_mix_cannot_publish_after_its_start_has_passed() {
        let (engine, plan) = setup(DeckId::A);
        let prepared = engine.prepare_plan_on(plan, DeckId::A).unwrap();
        engine.render_offline(36000);
        assert!(engine.commit_plan(prepared).is_err());
        assert!(!engine.snapshot().automix_on);
        assert!(!engine.snapshot().decks[1].playing);
    }

    #[test]
    fn deck_limiter_gain_keeps_automix_channel_fades_active() {
        for outgoing in [DeckId::A, DeckId::B] {
            let (engine, plan) = setup(outgoing);
            engine.load_plan_on(plan, outgoing).unwrap();
            for (deck, db) in [(DeckId::A, 6.0), (DeckId::B, -3.0)] {
                engine
                    .dispatch(Command::SetDeckLimiterGain { deck, db })
                    .unwrap();
            }
            assert!(engine.snapshot().automix_on);
            engine.render_offline(60000);
            let snapshot = engine.snapshot();
            assert_eq!(snapshot.automix_progress, 1.0);
            assert_eq!(snapshot.deck(outgoing).gain_db, -96.0);
            assert!(snapshot.decks[1 - outgoing.index()].playing);
            assert_eq!(snapshot.decks[0].limiter_gain_db, 6.0);
            assert_eq!(snapshot.decks[1].limiter_gain_db, -3.0);
        }
    }
    #[test]
    fn disabling_auto_during_a_blend_keeps_both_transports_and_controls() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.render_offline(30000);
        let playing = engine.snapshot();
        assert!(playing.decks.iter().all(|d| d.playing));
        engine.dispatch(Command::StopAutomix).unwrap();
        engine.render_offline(4800);
        let manual = engine.snapshot();
        assert!(!manual.automix_on && manual.decks.iter().all(|d| d.playing));
        assert_eq!(manual.xfader, playing.xfader);
        assert_eq!(
            manual.decks.each_ref().map(|d| d.fader),
            playing.decks.each_ref().map(|d| d.fader)
        );
        assert!(manual
            .decks
            .iter()
            .zip(&playing.decks)
            .all(|(a, b)| a.frame > b.frame));
    }
    #[test]
    fn automix_pause_resume_and_single_lane_takeover() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.render_offline(30000);
        engine.dispatch(Command::PauseAutomix).unwrap();
        engine.render_offline(256);
        let paused = engine.snapshot();
        engine.render_offline(12000);
        let still = engine.snapshot();
        assert_eq!(still.automix_progress, paused.automix_progress);
        assert_eq!(still.xfader, paused.xfader);
        assert!(!still.decks[0].playing && !still.decks[1].playing);
        engine
            .dispatch(Command::SetCrossfader { value: -0.8 })
            .unwrap();
        engine
            .dispatch(Command::SetEq {
                deck: DeckId::B,
                band: mixless_protocol::EqBand::Low,
                db: -9.,
            })
            .unwrap();
        engine.dispatch(Command::ResumeAutomix).unwrap();
        engine.render_offline(30000);
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.xfader, -0.8);
        assert_eq!(snapshot.decks[1].eq_db[0], -9.);
        assert_eq!(snapshot.decks[0].gain_db, -96.);
        assert!(!snapshot.automix_on);
    }
    #[test]
    fn late_rack_events_cannot_override_a_four_stem_performance() {
        use mixless_protocol::{EqBand, StemKind};
        let (engine, plan) = setup(DeckId::A);
        let pause = || {
            engine
                .dispatch(Command::PlayPause { deck: DeckId::A })
                .unwrap()
        };
        pause();
        assert!(engine.try_select_stem_layout(false));
        pause();
        engine.load_plan(plan).unwrap();
        let auto = &engine.shared.automation;
        let revision = auto.gain_revision.load(Ordering::Acquire);
        let deck = DeckId::B;
        for cmd in [
            Command::SetStemGain {
                deck,
                stem: StemKind::Keys,
                value: 0.,
            },
            Command::SetStemMuted {
                deck,
                stem: StemKind::Drums,
                muted: true,
            },
            Command::SetStemEq {
                deck,
                stem: StemKind::Vocals,
                band: EqBand::Mid,
                db: -6.,
            },
            Command::SetStemBacking { deck, value: 0. },
        ] {
            engine.dispatch(cmd).unwrap();
        }
        assert_eq!(auto.cancelled.load(Ordering::Acquire), 0);
        assert_eq!(auto.gain_revision.load(Ordering::Acquire), revision);
        assert_eq!(engine.snapshot().deck(deck).stem_levels(), [1.; 6]);
    }

    #[test]
    fn solo_pitch_recovery_completes_but_mask_takeover_and_skip_hold_actual_pitch() {
        for outgoing in [DeckId::A, DeckId::B] {
            for action in 0..8 {
                use mixless_protocol::{EqBand, SixStemMix, StemKind};
                let (engine, mut plan) = transport_fixture();
                if action >= 4 {
                    for deck in [DeckId::A, DeckId::B] {
                        attach_silent_stems(&engine, deck, true);
                    }
                    plan.six_stem_mix = Some(Box::new(SixStemMix {
                        outgoing: std::array::from_fn(|_| Polyline::constant(1.)),
                        incoming: std::array::from_fn(|_| Polyline::constant(1.)),
                    }));
                    plan.requires_stems = true;
                }
                let incoming = if outgoing == DeckId::A {
                    DeckId::B
                } else {
                    DeckId::A
                };
                if outgoing == DeckId::B {
                    engine.shared.decks[0].track_id.store(2, Ordering::Relaxed);
                    engine.shared.decks[1].track_id.store(1, Ordering::Relaxed);
                }
                plan.clock.nodes.push((8.25, 6.25));
                plan.t_end_b = 4.25;
                plan.lanes.pitch_b = Polyline {
                    nodes: vec![(0., -2.), (4.25, -2.), (8.25, 0.)],
                };
                plan.lanes.filter_b.lp_hz = Polyline {
                    nodes: vec![
                        (0., 20000.),
                        (4.25, 20000.),
                        (5.25, 2000.),
                        (7.25, 2000.),
                        (8.25, 20000.),
                    ],
                };
                engine
                    .dispatch(Command::Seek {
                        deck: outgoing,
                        frame: 4 * 48000,
                    })
                    .unwrap();
                engine
                    .dispatch(Command::PlayPause { deck: outgoing })
                    .unwrap();
                engine.load_plan_on(plan, outgoing).unwrap();
                engine.render_offline(3 * 48000);
                let pitch = engine.snapshot().deck(incoming).pitch_semitones;
                assert!(pitch > -2. && pitch < 0.);
                match action {
                    1 => engine
                        .dispatch(Command::SetChannelFilter {
                            deck: incoming,
                            amount: 0.,
                        })
                        .unwrap(),
                    2 => engine.takeover_lane(if incoming == DeckId::A {
                        LaneId::EqA
                    } else {
                        LaneId::EqB
                    }),
                    3 => engine.dispatch(Command::SkipAutomix).unwrap(),
                    4 => engine
                        .dispatch(Command::SetStemGain {
                            deck: incoming,
                            stem: StemKind::Keys,
                            value: 0.5,
                        })
                        .unwrap(),
                    5 => engine
                        .dispatch(Command::SetStemMuted {
                            deck: incoming,
                            stem: StemKind::Sfx,
                            muted: true,
                        })
                        .unwrap(),
                    6 | 7 => {
                        let deck = if action == 6 { incoming } else { outgoing };
                        engine
                            .dispatch(Command::SetStemEq {
                                deck,
                                stem: StemKind::Keys,
                                band: EqBand::Mid,
                                db: -8.,
                            })
                            .unwrap();
                        assert_eq!(
                            engine.shared.automation.cancelled.load(Ordering::Acquire)
                                & bit(deck.index(), 7 + StemKind::Keys.index()),
                            0
                        );
                    }
                    _ => (),
                }
                let audio = engine.render_offline(4 * 48000);
                assert!(audio.iter().all(|v| v.is_finite() && v.abs() <= 1.));
                let snapshot = engine.snapshot();
                assert!(!snapshot.automix_on);
                assert_eq!(
                    snapshot.deck(incoming).pitch_semitones,
                    if matches!(action, 0 | 7) { 0. } else { pitch }
                );
                assert!(!snapshot.deck(outgoing).playing);
                assert!(snapshot.deck(incoming).playing);
                if action == 1 {
                    assert_eq!(snapshot.deck(incoming).filter_amount, 0.);
                }
            }
        }
    }
    #[test]
    fn solo_tempo_recovery_glides_the_incoming_rate_and_skip_lands_on_its_target() {
        for outgoing in [DeckId::A, DeckId::B] {
            for skip in [false, true] {
                let (engine, mut plan) = transport_fixture();
                let incoming = if outgoing == DeckId::A {
                    DeckId::B
                } else {
                    DeckId::A
                };
                if outgoing == DeckId::B {
                    engine.shared.decks[0].track_id.store(2, Ordering::Relaxed);
                    engine.shared.decks[1].track_id.store(1, Ordering::Relaxed);
                }
                // The incoming deck launches 6% fast and returns to its own
                // tempo over four seconds once it plays alone.
                plan.clock.nodes.push((8.25, 6.25));
                plan.lanes.rate_b = Polyline {
                    nodes: vec![(0., 1.06), (4.25, 1.06), (8.25, 1.)],
                };
                plan.t_end_b = 0.25 * 1.06 + 4. * 1.03;
                engine
                    .dispatch(Command::Seek {
                        deck: outgoing,
                        frame: 4 * 48000,
                    })
                    .unwrap();
                engine
                    .dispatch(Command::PlayPause { deck: outgoing })
                    .unwrap();
                engine.load_plan_on(plan, outgoing).unwrap();
                engine.render_offline(4 * 48000);
                let rate = engine.snapshot().deck(incoming).rate;
                assert!(rate > 1.005 && rate < 1.055, "{rate}");
                if skip {
                    engine.dispatch(Command::SkipAutomix).unwrap();
                }
                let audio = engine.render_offline(3 * 48000);
                assert!(audio.iter().all(|v| v.is_finite() && v.abs() <= 1.));
                let snapshot = engine.snapshot();
                assert!(!snapshot.automix_on);
                assert!((snapshot.deck(incoming).rate - 1.).abs() < 1e-4);
                assert!(!snapshot.deck(outgoing).playing);
                assert!(snapshot.deck(incoming).playing);
            }
        }
    }
    #[test]
    fn a_varispeed_plan_plays_the_incoming_deck_unlocked_and_relocks_at_its_own_speed() {
        // 0: glide back to the recorded speed. 1: stop the glide short.
        // 2: SKIP during the glide. 3: an ordinary plan for comparison.
        for outgoing in [DeckId::A, DeckId::B] {
            for case in 0..4 {
                let (engine, mut plan) = transport_fixture();
                let incoming = if outgoing == DeckId::A {
                    DeckId::B
                } else {
                    DeckId::A
                };
                if outgoing == DeckId::B {
                    engine.shared.decks[0].track_id.store(2, Ordering::Relaxed);
                    engine.shared.decks[1].track_id.store(1, Ordering::Relaxed);
                }
                let semitone = 2f32.powf(1. / 12.);
                let settled = if case == 1 { 1.02 } else { 1. };
                plan.incoming_varispeed = case != 3;
                plan.clock.nodes.push((8.25, 6.25));
                plan.lanes.rate_b = Polyline {
                    nodes: vec![(0., semitone), (4.25, semitone), (8.25, settled)],
                };
                plan.t_end_b = 0.25 * semitone + 2. * (semitone + settled);
                engine
                    .dispatch(Command::Seek {
                        deck: outgoing,
                        frame: 4 * 48000,
                    })
                    .unwrap();
                engine
                    .dispatch(Command::PlayPause { deck: outgoing })
                    .unwrap();
                engine.load_plan_on(plan, outgoing).unwrap();
                // Staged before launch: the paused deck already shows its state.
                let staged = engine.snapshot();
                assert_eq!(staged.deck(incoming).keylock, case == 3);
                assert_eq!(staged.deck(incoming).pitch_semitones, 0.);
                assert!(staged.deck(outgoing).keylock);
                engine.render_offline(4 * 48000);
                let during = engine.snapshot();
                let held = during.deck(incoming).rate;
                assert!(held > settled + 0.005 && held < semitone - 0.005, "{held}");
                assert_eq!(during.deck(incoming).keylock, case == 3);
                if case != 3 {
                    // The speed is the transposition; no KEY offset is set.
                    let sounding = during.deck(incoming).sounding_pitch_semitones();
                    assert!((sounding - 12. * held.log2()).abs() < 1e-4);
                    assert!(sounding > 0.1 && sounding < 0.95);
                }
                if case == 2 {
                    engine.dispatch(Command::SkipAutomix).unwrap();
                }
                let audio = engine.render_offline(3 * 48000);
                assert!(audio.iter().all(|v| v.is_finite() && v.abs() <= 1.));
                let done = engine.snapshot();
                assert!(!done.automix_on);
                let deck = done.deck(incoming);
                assert!(deck.playing && !done.deck(outgoing).playing);
                match case {
                    // Locked and unlocked sound alike at the recorded speed.
                    0 => assert!(deck.keylock && (deck.rate - 1.).abs() < 1e-4),
                    // Off that speed the deck stays unlocked: no pitch jump.
                    1 => assert!(!deck.keylock && (deck.rate - 1.02).abs() < 1e-4),
                    // SKIP holds the speed, and so the pitch, actually reached.
                    2 => assert!(!deck.keylock && (deck.rate - held).abs() < 1e-4),
                    _ => assert!(deck.keylock && (deck.rate - 1.).abs() < 1e-4),
                }
            }
        }
    }
    #[test]
    fn stem_automation_requires_pcm_and_manual_takeover_is_per_voice() {
        use mixless_protocol::{StemKind, StemMix};
        for ready in [false, true] {
            let (engine, mut plan) = setup(DeckId::A);
            if ready {
                for deck in [DeckId::A, DeckId::B] {
                    let id = engine.snapshot().deck(deck).track_id.unwrap();
                    let source = engine.stem_source(deck, id).unwrap();
                    let audio = crate::StemBuffer::new(
                        source.sample_rate,
                        source.samples.iter().map(|s| s * 0.4).collect(),
                        source.samples.iter().map(|s| s * 0.2).collect(),
                    )
                    .unwrap();
                    assert!(engine
                        .attach_stems(deck, id, &source, Arc::new(audio))
                        .unwrap());
                }
            }
            plan.stem_mix = Some(StemMix {
                outgoing: [
                    Polyline::constant(0.4),
                    Polyline::constant(0.6),
                    Polyline::constant(1.),
                    Polyline::constant(1.),
                ],
                incoming: std::array::from_fn(|_| Polyline::constant(1.)),
            });
            engine.load_plan(plan).unwrap();
            engine.render_offline(30000);
            assert_eq!(
                engine.snapshot().decks[0].stem_gain,
                if ready { [0.4, 0.6, 1., 1.] } else { [1.; 4] }
            );
            engine
                .dispatch(Command::SetStemGain {
                    deck: DeckId::A,
                    stem: StemKind::Vocals,
                    value: 0.7,
                })
                .unwrap();
            assert!(engine.snapshot().automix_on);
            engine.render_offline(48000);
            assert_eq!(engine.snapshot().decks[0].stem_gain[0], 0.7);
            engine
                .dispatch(Command::SetStemGain {
                    deck: DeckId::A,
                    stem: StemKind::Bass,
                    value: 0.3,
                })
                .unwrap();
            engine.render_offline(1024);
            assert_eq!(engine.snapshot().decks[0].stem_gain[3], 0.3);
            assert_eq!(
                engine.shared.automation.cancelled.load(Ordering::Relaxed) & bit(1, 0),
                0,
                "A bass takeover must not cancel B gain automation"
            );
            assert_eq!(engine.snapshot().decks[1].stem_gain, [1.; 4]);
        }
    }
    #[test]
    fn a_stem_layered_plan_is_rejected_without_aligned_stem_pcm() {
        use mixless_protocol::StemMix;
        let (engine, mut plan) = setup(DeckId::A);
        plan.stem_mix = Some(StemMix {
            outgoing: [
                Polyline::constant(0.4),
                Polyline::constant(1.),
                Polyline::constant(0.4),
                Polyline::constant(1.),
            ],
            incoming: [
                Polyline::constant(0.),
                Polyline::constant(1.),
                Polyline::constant(0.),
                Polyline::constant(1.),
            ],
        });
        plan.requires_stems = true;
        // Stem envelopes are optional evidence for ordinary plans; a plan that
        // REQUIRES them to avoid a tonal clash must fail, not degrade.
        assert!(engine.prepare_plan_on(plan, DeckId::A).is_err());
        assert!(!engine.snapshot().automix_on);
    }
    pub(super) fn attach_silent_stems(engine: &Engine, deck: DeckId, six: bool) {
        let id = engine.snapshot().deck(deck).track_id.unwrap();
        let source = engine.stem_source(deck, id).unwrap();
        let lane = || vec![0.; source.samples.len()];
        let stems = if six {
            crate::StemBuffer::six(source.sample_rate, lane(), lane(), lane(), lane(), lane())
        } else {
            crate::StemBuffer::with_bass(source.sample_rate, lane(), lane(), lane())
        };
        assert!(engine
            .attach_stems(deck, id, &source, Arc::new(stems.unwrap()))
            .unwrap());
    }

    #[test]
    fn automix_skip_stop_invalid_and_stale_plan() {
        let (engine, plan) = setup(DeckId::A);
        let mut broken = plan.clone();
        broken.lanes.rate_b.nodes[0].1 = f32::NAN;
        assert!(engine.load_plan(broken).is_err());
        assert!(!engine.snapshot().automix_on);
        engine.load_plan(plan.clone()).unwrap();
        engine.dispatch(Command::SkipAutomix).unwrap();
        engine.render_offline(64);
        let snap = engine.snapshot();
        assert!(!snap.automix_on);
        assert_eq!(snap.automix_progress, 1.);
        assert!(snap.decks[1].playing);
        let (engine, _) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.dispatch(Command::StopAutomix).unwrap();
        engine.render_offline(48000);
        assert!(!engine.snapshot().decks[1].playing);
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.shared.decks[1].track_id.store(9, Ordering::Relaxed);
        engine.render_offline(64);
        assert!(!engine.snapshot().automix_on);
    }
    #[test]
    fn automix_published_buffer_contention_keeps_current_plan() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        engine.render_offline(256);
        let _guard = engine.shared.automation.published.lock().unwrap();
        engine.render_offline(60000);
        assert_eq!(engine.snapshot().automix_progress, 1.);
    }

    #[test]
    fn emergency_short_clip_handoff_renders_both_decks_in_both_directions() {
        for (outgoing, known_key) in [DeckId::A, DeckId::B]
            .into_iter()
            .flat_map(|d| [(d, true), (d, false)])
        {
            let (engine, _) = setup(outgoing);
            let mut a = analysis(1, 48000, 1.);
            let mut b = analysis(2, 48000, 4.);
            b.tempo.global_bpm = 97.;
            b.tempo.segments[0].bpm = 97.;
            for t in [&mut a, &mut b] {
                t.camelot = known_key.then(|| "8A".into());
                t.key_confidence = if known_key { 0.95 } else { 0. };
                t.bars = vec![mixless_protocol::BarFeature {
                    bar_index: 0,
                    start_sec: 0.,
                    end_sec: t.duration_sec,
                    rms: 0.2,
                    crest: 2.,
                    low_db: -12.,
                    mid_db: -18.,
                    high_db: -24.,
                    chroma: [0.; 12],
                    chord: None,
                    local_key: None,
                    onset_density: 2.,
                    kick_salience: 0.8,
                    hat_salience: 0.5,
                    vocal_presence: 0.1,
                    vocal_confidence: None,
                    acoustic_live: 0.,
                    ambient_sustained: 0.,
                    energy_slope: 0.,
                    section: mixless_protocol::SectionLabel::Unknown,
                }];
            }
            let plan = mixless_mixplan::short_handoff(
                &mixless_mixplan::PlanContext {
                    outgoing: &a,
                    incoming: &b,
                    cues_out: &[],
                    cues_in: &[],
                    offset_a: Default::default(),
                    offset_b: Default::default(),
                },
                0.,
            );
            let boundary = ((plan.t_in_a + plan.clock.sample(plan.incoming_start_bar)) * 48000.)
                .round() as usize;
            assert!(plan.summary.is_some(), "{:?}", plan.failure_reason);
            // A known compatible key permits a last-beat overlap across the
            // tempo gap. Unknown harmony must wait until A is silent.
            if known_key {
                assert!(plan.incoming_start_bar > 0. && plan.incoming_start_bar < 1.);
            } else {
                assert_eq!(plan.incoming_start_bar, 1.);
                assert!(plan.lanes.gain_a.sample(1.) <= -90.);
            }
            engine.load_plan_on(plan, outgoing).unwrap();
            engine.render_offline(boundary);
            assert!(!engine.snapshot().decks[1 - outgoing.index()].playing);
            let start = engine.render_offline(4800);
            let snap = engine.snapshot();
            if known_key {
                assert!(snap.deck(outgoing).playing);
            }
            assert!(snap.decks[1 - outgoing.index()].playing);
            assert!(snap.decks[1 - outgoing.index()].frame.abs_diff(4800) < 64);
            assert!(start.iter().any(|s| s.abs() > 0.05));
            engine.render_offline(48000);
            assert_eq!(engine.snapshot().automix_progress, 1.);
        }
    }

    #[test]
    fn smooth_render_preserves_beat_phase_across_source_rates_and_deck_directions() {
        render_layered_transition(false);
    }

    #[test]
    fn loop_mix_renders_both_decks_and_releases_at_the_planned_source_frame() {
        render_layered_transition(true);
    }

    fn render_layered_transition(loop_mix: bool) {
        use mixless_protocol::{BarFeature, Section, SectionLabel, StrategyId, TransitionMode};
        for outgoing in [DeckId::A, DeckId::B] {
            let engine = super::super::tests::test_engine(48000);
            let mut analyses = Vec::new();
            for (relative, (sr, bpm)) in [(44100, 128.), (48000, 132.)].into_iter().enumerate() {
                let index = if relative == 0 {
                    outgoing.index()
                } else {
                    1 - outgoing.index()
                };
                let duration = 64. * 240. / bpm;
                let frames = (duration * sr as f32).ceil() as usize;
                let mut samples = Vec::with_capacity(frames * 2);
                for i in 0..frames {
                    let t = i as f32 / sr as f32;
                    let beat_time = (t * bpm / 60.).fract() * 60. / bpm;
                    let sample = 0.15
                        * (-beat_time * 40.).exp()
                        * (std::f32::consts::TAU * 70. * beat_time).sin()
                        + 0.05 * (std::f32::consts::TAU * 220. * t).sin();
                    samples.extend([sample, sample]);
                }
                let slot = &engine.shared.decks[index];
                slot.track_id.store(relative as u64 + 1, Ordering::Relaxed);
                slot.src_sr.store(sr, Ordering::Relaxed);
                slot.frames.store(frames as u64, Ordering::Relaxed);
                *slot.buffer.lock().unwrap() = Some(Arc::new(crate::decode::AudioBuffer {
                    loudness: Default::default(),
                    samples,
                    frames: frames as u64,
                    sample_rate: sr,
                }));
                let mut a = analysis(relative as i64 + 1, sr, duration);
                a.tempo.global_bpm = bpm;
                a.tempo.meter_num = 4;
                a.tempo.segments[0].bpm = bpm;
                a.tempo.segments[0].end_beat = 256.;
                a.tempo.beats = (0..=256).map(|i| i as f32 * 60. / bpm).collect();
                a.tempo.downbeats = a.tempo.beats.iter().step_by(4).copied().collect();
                a.camelot = Some(
                    if relative == 0 || loop_mix {
                        "8A"
                    } else {
                        "3A"
                    }
                    .into(),
                );
                a.key_confidence = 1.;
                a.sections = vec![Section {
                    start_sec: 0.,
                    end_sec: duration,
                    label: SectionLabel::Intro,
                }];
                a.bars = (0..64)
                    .map(|i| BarFeature {
                        bar_index: i,
                        start_sec: i as f32 * 240. / bpm,
                        end_sec: (i + 1) as f32 * 240. / bpm,
                        rms: 0.05,
                        crest: 3.,
                        low_db: -25.,
                        mid_db: -30.,
                        high_db: -60.,
                        chroma: [0.; 12],
                        chord: None,
                        local_key: None,
                        onset_density: 2.,
                        kick_salience: 1.,
                        hat_salience: 0.,
                        vocal_presence: 0.,
                        vocal_confidence: None,
                        acoustic_live: 0.,
                        ambient_sustained: 0.,
                        energy_slope: 0.,
                        section: SectionLabel::Intro,
                    })
                    .collect();
                analyses.push(a);
            }
            let plan = mixless_mixplan::Planner::with_options(mixless_mixplan::PlannerOptions {
                harmonic_key_shift: true,
                strategy: loop_mix.then_some(StrategyId::LoopConstruct),
                earliest_outgoing_sec: 1.,
                ..Default::default()
            })
            .plan_pair(
                &analyses[0],
                &analyses[1],
                &[],
                &[],
                Default::default(),
                Default::default(),
            );
            assert_eq!(
                plan.transition_mode,
                Some(if loop_mix {
                    TransitionMode::LoopRoll
                } else {
                    TransitionMode::BeatBlend
                }),
                "{:?}",
                plan.failure_reason
            );
            engine.shared.decks[outgoing.index()]
                .set_playhead((plan.t_in_a as f64 - 0.25) * 44100.);
            engine
                .dispatch(Command::SetChannelGain {
                    deck: outgoing,
                    db: -3.,
                })
                .unwrap();
            engine
                .dispatch(Command::SetCrossfader {
                    value: if outgoing == DeckId::A { -1. } else { 1. },
                })
                .unwrap();
            engine
                .dispatch(Command::PlayPause { deck: outgoing })
                .unwrap();
            engine.load_plan_on(plan.clone(), outgoing).unwrap();
            let staged = engine.snapshot();
            let b = &staged.decks[1 - outgoing.index()];
            assert!(!b.playing && b.keylock);
            let staged_fader = b.fader;
            assert!(
                staged_fader > 0.,
                "prime the paused receiving channel before the cut"
            );
            assert_eq!(b.pitch_semitones, if loop_mix { 0. } else { -1. });
            assert!((b.rate - 128. / 132.).abs() < 0.0001);
            engine.render_offline(6000);
            let waiting = engine.snapshot();
            let b = &waiting.decks[1 - outgoing.index()];
            assert!(!b.playing && b.fader == staged_fader);
            assert!(b.frame.abs_diff((plan.t_in_b * 48000.).round() as u64) < 2);
            engine.render_offline(6000);
            let total = (plan.duration_sec() * 48000.).ceil() as usize;
            let mut max_phase_error = 0f64;
            for start in (0..total).step_by(1024) {
                let audio = engine.render_offline((total - start).min(1024));
                assert!(audio.iter().all(|s| s.is_finite() && s.abs() <= 1.));
                let snap = engine.snapshot();
                let beat_a =
                    (snap.deck(outgoing).frame as f64 / 44100. - plan.t_in_a as f64) * 128. / 60.;
                let beat_b = (snap.decks[1 - outgoing.index()].frame as f64 / 48000.
                    - plan.t_in_b as f64)
                    * 132.
                    / 60.;
                let error = if loop_mix {
                    let phase = (beat_a - beat_b).rem_euclid(1.);
                    phase.min(1. - phase)
                } else {
                    (beat_a - beat_b).abs()
                };
                max_phase_error = max_phase_error.max(error);
                if loop_mix && beat_a > 4. && beat_a < plan.handoff_bar.unwrap() as f64 * 4. - 1. {
                    assert!(
                        snap.deck(outgoing).playing && snap.decks[1 - outgoing.index()].playing
                    );
                    assert!(snap.decks[1 - outgoing.index()].loop_on);
                }
            }
            assert!(
                max_phase_error < 0.015,
                "beat phase error {max_phase_error}"
            );
            engine.render_offline(64);
            let snap = engine.snapshot();
            assert_eq!(snap.automix_progress, 1.);
            assert!(!snap.deck(outgoing).playing && snap.deck(outgoing).fader == 0.);
            assert!(
                snap.decks[1 - outgoing.index()].playing
                    && snap.decks[1 - outgoing.index()].fader > 0.
            );
            assert_eq!(
                snap.decks[1 - outgoing.index()].pitch_semitones,
                if loop_mix { 0. } else { -1. }
            );
            assert!(
                (snap.decks[1 - outgoing.index()].rate - plan.incoming_offset_end.rate).abs()
                    < 0.00001
            );
            if loop_mix {
                let incoming = &snap.decks[1 - outgoing.index()];
                assert!(!incoming.loop_on);
                assert!(
                    incoming
                        .frame
                        .abs_diff((plan.t_end_b * 48000.).round() as u64)
                        < 128,
                    "loop release source frame {} expected {}",
                    incoming.frame,
                    plan.t_end_b * 48000.
                );
            }
            assert!((snap.decks[1 - outgoing.index()].gain_db + 3.).abs() < 0.011);
            eprintln!("{outgoing:?}: maximum rendered beat phase error {max_phase_error:.6} beats");
        }
    }

    /// Two sine decks and a four-bar bridge plan at 120 BPM: A until bar 4,
    /// then B. Transport tests add their own outgoing operation.
    fn transport_fixture() -> (Engine, MixPlan) {
        let engine = super::super::tests::test_engine(48000);
        for (index, hz) in [440.0f32, 550.].into_iter().enumerate() {
            let frames = 16 * 48000usize;
            let mut samples = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                let v = (std::f32::consts::TAU * hz * f as f32 / 48000.).sin() * 0.4;
                samples.extend([v, v]);
            }
            let slot = &engine.shared.decks[index];
            slot.track_id.store(index as u64 + 1, Ordering::Relaxed);
            slot.src_sr.store(48000, Ordering::Relaxed);
            slot.frames.store(frames as u64, Ordering::Relaxed);
            slot.gain_milli.store(9600, Ordering::Relaxed);
            slot.fader.store(1000, Ordering::Relaxed);
            *slot.buffer.lock().unwrap() = Some(Arc::new(crate::AudioBuffer {
                loudness: Default::default(),
                samples,
                frames: frames as u64,
                sample_rate: 48000,
            }));
        }
        let line = |nodes: &[(f32, f32)]| Polyline {
            nodes: nodes.to_vec(),
        };
        let mut lanes = mixless_protocol::AutomationLanes::default();
        lanes.xfader = line(&[(0., -1.), (3.5, -1.), (4., 1.)]);
        lanes.gain_a = line(&[(0., 0.), (3.5, 0.), (3.97, -9.), (4., -96.)]);
        lanes.gain_b = Polyline::constant(0.);
        lanes.rate_a = Polyline::constant(1.);
        lanes.rate_b = Polyline::constant(1.);
        lanes.pitch_a = Polyline::constant(0.);
        lanes.pitch_b = Polyline::constant(0.);
        lanes.fx_send_a = Polyline::constant(0.);
        lanes.fx_send_b = Polyline::constant(0.);
        lanes.filter_a.lp_hz = Polyline::constant(20000.);
        lanes.filter_a.hp_hz = Polyline::constant(20.);
        lanes.filter_b.lp_hz = Polyline::constant(20000.);
        lanes.filter_b.hp_hz = Polyline::constant(20.);
        lanes.eq_a.low = Polyline::constant(0.);
        lanes.eq_a.mid = Polyline::constant(0.);
        lanes.eq_a.high = Polyline::constant(0.);
        lanes.eq_b.low = Polyline::constant(0.);
        lanes.eq_b.mid = Polyline::constant(0.);
        lanes.eq_b.high = Polyline::constant(0.);
        let plan = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (TrackId(1), TrackId(2)),
                strategy: mixless_protocol::StrategyId::Spinback,
                score: 0.8,
                used_fallback: false,
                length_bars: 4,
            }),
            incoming_offset_end: PerformanceOffset::identity(),
            outgoing_offset: PerformanceOffset::identity(),
            t_in_a: 4.,
            t_out_a: 6.,
            t_in_b: 0.,
            t_end_b: 0.5,
            clock: line(&[(0., 0.), (4., 2.), (4.25, 2.25)]),
            outgoing_source: line(&[(0., 4.), (4., 6.)]),
            incoming_start_bar: 4.,
            transition_mode: Some(mixless_protocol::TransitionMode::PhraseBridge),
            master_bpm: Polyline::constant(120.),
            lanes,
            handoff_bar: Some(4.),
            ..Default::default()
        };
        (engine, plan)
    }

    #[test]
    fn an_accelerated_spinback_pulls_the_outgoing_source_backwards() {
        let (engine, mut plan) = transport_fixture();
        // The last half bar of A is pulled backwards, easing in then whipping
        // back fastest just before the release onto B's downbeat.
        plan.lanes.scratch_a = Some(mixless_protocol::ScratchOp {
            start_src_frame: 276_000, // outgoing source frame at bar 3.5
            peak_delta_frames: -91_200,
            on_bar: 3.5,
            peak_bar: 3.98,
            off_bar: 4.,
            accelerate: true,
            brake: false,
        });
        let prepared = engine.prepare_plan_on(plan, DeckId::A).unwrap();
        let dense = prepared.0.clone();
        let sr = dense.sample_rate as f32;
        // The compiled touch leg must jog the outgoing source strictly
        // backwards, easing in and covering most of the pull in the second
        // half — the accelerating backspin profile.
        let leg: Vec<(f32, u64)> = dense
            .points
            .iter()
            .enumerate()
            .map(|(j, p)| {
                (
                    bar_at(&dense.plan.clock, (j * STEP) as f32 / sr),
                    p.decks[0],
                )
            })
            .filter(|(u, _)| *u >= 3.5 && *u <= 3.98)
            .map(|(u, p)| (u, p.scratch_target))
            .collect();
        assert!(leg.len() > 8, "touch leg covers {leg:?}");
        assert!(
            leg.windows(2).all(|w| w[1].1 <= w[0].1),
            "spinback target must move backwards monotonically"
        );
        assert!(leg.first().unwrap().1 > leg.last().unwrap().1);
        let mid = (3.5 + 3.98) / 2.;
        let at = |u: f32| {
            leg.iter()
                .min_by(|x, y| (x.0 - u).abs().total_cmp(&(y.0 - u).abs()))
                .unwrap()
                .1
        };
        let first_half_pull = leg.first().unwrap().1 - at(mid);
        let second_half_pull = at(mid) - leg.last().unwrap().1;
        assert!(
            second_half_pull > first_half_pull * 2,
            "accelerating pull: {first_half_pull} then {second_half_pull}"
        );
        // The live render applies the same targets through the jog path and
        // the outgoing playhead visibly runs backwards during the last half
        // bar before the release.
        engine
            .dispatch(Command::SetCrossfader { value: -1. })
            .unwrap();
        engine
            .cue_loaded_track(DeckId::A, TrackId(1), 4 * 48000)
            .unwrap();
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.commit_plan(prepared).unwrap();
        let mut rendered = 0usize;
        let mut targets = vec![];
        while rendered < 110_000 {
            engine.render_offline(512);
            rendered += 512;
            if engine.shared.decks[0].jog_touch.load(Ordering::Acquire) {
                targets.push(engine.shared.decks[0].jog_target.load(Ordering::Acquire));
            }
        }
        assert!(targets.len() > 4, "spin touch window produced {targets:?}");
        let peak = targets.iter().min().copied().unwrap();
        assert!(peak < targets[0], "targets never moved backwards");
        let pulling: Vec<_> = targets.iter().take_while(|&&t| t > peak).copied().collect();
        assert!(pulling.windows(2).all(|w| w[1] <= w[0]));
        engine.render_offline(20_000);
        assert!(!engine.snapshot().automix_on);
        assert!(engine.snapshot().decks[1].playing);
    }

    #[test]
    fn a_tape_stop_decelerates_forward_and_holds_until_the_handoff() {
        let (engine, mut plan) = transport_fixture();
        // The fixture clock runs 0.5 s per bar: the 0.45-bar stop lasts
        // 10 800 frames, and braking evenly from unity travels half of that.
        plan.lanes.scratch_a = Some(mixless_protocol::ScratchOp {
            start_src_frame: 276_000,
            peak_delta_frames: 5_400,
            on_bar: 3.5,
            peak_bar: 3.95,
            off_bar: 4.,
            accelerate: false,
            brake: true,
        });
        let dense = engine.prepare_plan_on(plan, DeckId::A).unwrap().0.clone();
        let sr = dense.sample_rate as f32;
        let leg: Vec<u64> = dense
            .points
            .iter()
            .enumerate()
            .filter(|(j, _)| {
                let u = bar_at(&dense.plan.clock, (j * STEP) as f32 / sr);
                (3.5..4.).contains(&u)
            })
            .map(|(_, p)| p.decks[0].scratch_target)
            .collect();
        assert!(leg.len() > 8);
        let steps: Vec<i64> = leg.windows(2).map(|w| w[1] as i64 - w[0] as i64).collect();
        assert!(
            steps.iter().all(|d| *d >= 0),
            "a tape stop never runs backwards"
        );
        let n = steps.len();
        assert!(
            steps[..n / 4].iter().sum::<i64>() > steps[n / 2..3 * n / 4].iter().sum::<i64>() * 2,
            "speed must fall: {steps:?}"
        );
        assert_eq!(
            *leg.last().unwrap(),
            276_000 + 5_400,
            "holds where it stopped"
        );
        // The first steps run at about unity speed: no jump at the touch.
        let first = steps[1] as f32 / STEP as f32;
        assert!((0.8..1.2).contains(&first), "initial speed {first}");
    }

    #[test]
    fn a_planned_roll_engages_the_outgoing_insert_then_returns_it() {
        let (engine, mut plan) = transport_fixture();
        plan.insert_a = Some(mixless_protocol::InsertFx {
            kind: mixless_protocol::FxKind::LoopRoll,
            beats: 1.,
            on_bar: 3.,
        });
        let insert = &engine.shared.decks[0].inserts[INSERT];
        let user = insert.save();
        let mut bad = plan.clone();
        bad.insert_a = Some(mixless_protocol::InsertFx {
            kind: mixless_protocol::FxKind::Echo,
            beats: 1.,
            on_bar: 3.,
        });
        assert!(engine.prepare_plan_on(bad, DeckId::A).is_err());
        engine
            .cue_loaded_track(DeckId::A, TrackId(1), 4 * 48000)
            .unwrap();
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        let prepared = engine.prepare_plan_on(plan, DeckId::A).unwrap();
        engine.commit_plan(prepared).unwrap();
        let roll = mixless_protocol::FxKind::LoopRoll as u32;
        let mut before = false;
        let mut during = false;
        for _ in 0..400 {
            engine.render_offline(512);
            let on = insert.kind.load(Ordering::Acquire) == roll
                && !insert.bypass.load(Ordering::Acquire);
            let snap = engine.snapshot();
            let progress = snap.automix_progress;
            assert_eq!(
                snap.automix_fx[0].insert.is_some(),
                on && snap.automix_on && snap.decks[0].playing
            );
            // Bar 3 of a 4.25-bar clock is 1.5 s of 2.25 s.
            if progress > 0. && progress < 0.6 {
                before |= on;
            }
            during |= on;
            if !engine.snapshot().automix_on {
                break;
            }
        }
        assert!(!before, "the roll waits for its bar");
        assert!(during, "the roll never engaged");
        engine.render_offline(512);
        let after = insert.save();
        assert!(after.words == user.words && after.bypass == user.bypass);
    }

    #[test]
    fn a_live_gesture_does_not_read_as_plan_takeover() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        let auto = &engine.shared.automation;
        engine
            .perform(Command::SetChannelFilter {
                deck: DeckId::A,
                amount: 0.3,
            })
            .unwrap();
        engine
            .perform(Command::SetStemGain {
                deck: DeckId::A,
                stem: mixless_protocol::StemKind::Drums,
                value: 0.,
            })
            .unwrap();
        assert_eq!(auto.cancelled.load(Ordering::Acquire), 0);
        assert!(!auto.gain_cancelled.load(Ordering::Acquire));
        assert_eq!(
            engine.shared.decks[0].filter_milli.load(Ordering::Relaxed),
            650
        );
        assert_eq!(
            engine.shared.decks[0].stem_gain[1].load(Ordering::Relaxed),
            0
        );
        // The user path still registers takeover on the same lanes.
        engine
            .dispatch(Command::SetChannelFilter {
                deck: DeckId::A,
                amount: 0.1,
            })
            .unwrap();
        assert_ne!(auto.cancelled.load(Ordering::Acquire) & bit(0, 2), 0);
        assert!(auto.gain_cancelled.load(Ordering::Acquire));
        // Only the two gesture commands are accepted.
        assert!(engine
            .perform(Command::PlayPause { deck: DeckId::A })
            .is_err());
        assert!(engine
            .perform(Command::SetChannelFilter {
                deck: DeckId::A,
                amount: f32::NAN,
            })
            .is_err());
    }

    #[test]
    fn stem_automation_aligns_with_stretched_playback_without_150ms_lag() {
        let engine = super::super::tests::test_engine(48000);
        for deck in [DeckId::A, DeckId::B] {
            let frames = 48000usize * 8;
            let mut bass = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let b = 0.2 * (std::f32::consts::TAU * 65.0 * i as f32 / 48000.0).sin();
                bass.extend([b, b]);
            }
            let zeros = vec![0.0f32; frames * 2];
            let source = Arc::new(crate::decode::AudioBuffer {
                samples: bass.clone(),
                frames: frames as u64,
                sample_rate: 48000,
                loudness: Default::default(),
            });
            let wave = Arc::new(crate::compute_preview_waveform(&source, 32));
            engine
                .load_buffer_if(
                    deck,
                    TrackId(deck.index() as i64 + 1),
                    source.clone(),
                    wave,
                    "fixture".into(),
                    "".into(),
                    || true,
                )
                .unwrap();
            engine
                .attach_stems(
                    deck,
                    TrackId(deck.index() as i64 + 1),
                    &source,
                    Arc::new(
                        crate::StemBuffer::with_bass(48000, zeros.clone(), zeros, bass).unwrap(),
                    ),
                )
                .unwrap();
        }
        // Play deck A stretched at +6% and swap bass stem out sharply at bar 1 (t = 2.0s).
        let mut plan = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (TrackId(1), TrackId(2)),
                strategy: mixless_protocol::StrategyId::StemSwap,
                score: 0.9,
                used_fallback: false,
                length_bars: 2,
            }),
            transition_mode: Some(mixless_protocol::TransitionMode::BeatBlend),
            requires_stems: true,
            t_in_a: 1.0,
            t_out_a: 5.0,
            t_in_b: 1.0,
            t_end_b: 5.0,
            incoming_start_bar: 0.0,
            clock: Polyline {
                nodes: vec![(0.0, 0.0), (2.0, 4.0)],
            },
            outgoing_source: Polyline {
                nodes: vec![(0.0, 1.0), (2.0, 5.24)],
            },
            incoming_source: Polyline {
                nodes: vec![(0.0, 1.0), (2.0, 5.0)],
            },
            outgoing_offset: PerformanceOffset {
                rate: 1.06,
                pitch_semitones: 0.0,
            },
            incoming_offset_end: PerformanceOffset::identity(),
            lanes: mixless_protocol::AutomationLanes {
                xfader: Polyline::constant(-1.0),
                gain_a: Polyline::constant(0.0),
                gain_b: Polyline::constant(0.0),
                eq_a: mixless_protocol::EqLane {
                    low: Polyline::constant(0.0),
                    mid: Polyline::constant(0.0),
                    high: Polyline::constant(0.0),
                },
                eq_b: mixless_protocol::EqLane {
                    low: Polyline::constant(0.0),
                    mid: Polyline::constant(0.0),
                    high: Polyline::constant(0.0),
                },
                filter_a: mixless_protocol::FilterLane {
                    lp_hz: Polyline::constant(20000.0),
                    hp_hz: Polyline::constant(20.0),
                },
                filter_b: mixless_protocol::FilterLane {
                    lp_hz: Polyline::constant(20000.0),
                    hp_hz: Polyline::constant(20.0),
                },
                fx_send_a: Polyline::constant(0.0),
                fx_send_b: Polyline::constant(0.0),
                rate_a: Polyline::constant(1.06),
                rate_b: Polyline::constant(1.0),
                pitch_a: Polyline::constant(0.0),
                pitch_b: Polyline::constant(0.0),
                ..Default::default()
            },
            stem_mix: Some(mixless_protocol::StemMix {
                outgoing: [
                    Polyline::constant(0.0),
                    Polyline::constant(0.0),
                    Polyline::constant(0.0),
                    // Bass stem cuts cleanly from 1.0 to 0.0 across [0.99, 1.01] bars (~40 ms at t=2.0s)
                    Polyline {
                        nodes: vec![(0.0, 1.0), (0.99, 1.0), (1.01, 0.0), (2.0, 0.0)],
                    },
                ],
                incoming: std::array::from_fn(|_| Polyline::constant(0.0)),
            }),
            ..Default::default()
        };
        plan.master_bpm = Polyline::constant(120.0);
        engine.shared.decks[0].set_playhead(48000.0);
        engine
            .dispatch(Command::SetRate {
                deck: DeckId::A,
                rate: 1.06,
            })
            .unwrap();
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan_on(plan, DeckId::A).unwrap();
        // Render 2.035 s (35 ms past the bar-1 cut at t=2.0s).
        // With the old 150 ms smoother + stretch output_latency, bass would still be loud here.
        let before = engine.render_offline(93_600); // up to 1.95s
        let tail_before: f32 = before[before.len() - 4800..]
            .iter()
            .map(|s| s * s)
            .sum::<f32>()
            / 4800.0;
        let _crossing = engine.render_offline(4_080); // 1.95s .. 2.035s (85 ms)
        let after = engine.render_offline(1_920); // 2.035s .. 2.075s
        let rms_after: f32 = after.iter().map(|s| s * s).sum::<f32>() / after.len() as f32;
        assert!(
            tail_before > 1e-4 && rms_after < tail_before * 0.08,
            "expected prompt latency-aligned stem cut: before={tail_before:.6}, after={rms_after:.6}"
        );
    }

    #[test]
    fn centered_overlap_cancels_crossfader_loss_post_limiter_without_driving_trim() {
        let engine = super::super::tests::test_engine(48000);
        let frames = 48000usize * 6;
        let mut vocals = Vec::with_capacity(frames * 2);
        let mut drums = Vec::with_capacity(frames * 2);
        let mut bass = Vec::with_capacity(frames * 2);
        let mut mix = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / 48000.0;
            let v = 0.25 * (std::f32::consts::TAU * 440.0 * t).sin();
            let d = 0.30 * (std::f32::consts::TAU * 100.0 * t).sin();
            let b = 0.25 * (std::f32::consts::TAU * 55.0 * t).sin();
            vocals.extend([v, v]);
            drums.extend([d, d]);
            bass.extend([b, b]);
            mix.extend([v + d + b, v + d + b]);
        }
        for deck in [DeckId::A, DeckId::B] {
            let source = Arc::new(crate::decode::AudioBuffer {
                samples: mix.clone(),
                frames: frames as u64,
                sample_rate: 48000,
                loudness: Default::default(),
            });
            let wave = Arc::new(crate::compute_preview_waveform(&source, 32));
            engine
                .load_buffer_if(
                    deck,
                    TrackId(deck.index() as i64 + 1),
                    source.clone(),
                    wave,
                    "fixture".into(),
                    "".into(),
                    || true,
                )
                .unwrap();
            engine
                .attach_stems(
                    deck,
                    TrackId(deck.index() as i64 + 1),
                    &source,
                    Arc::new(
                        crate::StemBuffer::with_bass(
                            48000,
                            vocals.clone(),
                            drums.clone(),
                            bass.clone(),
                        )
                        .unwrap(),
                    ),
                )
                .unwrap();
        }
        let xf_center_comp_db = -20.0 * std::f32::consts::FRAC_1_SQRT_2.log10();
        let mut plan = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (TrackId(1), TrackId(2)),
                strategy: mixless_protocol::StrategyId::StemSwap,
                score: 0.9,
                used_fallback: false,
                length_bars: 2,
            }),
            transition_mode: Some(mixless_protocol::TransitionMode::BeatBlend),
            requires_stems: true,
            t_in_a: 0.5,
            t_out_a: 4.5,
            t_in_b: 0.5,
            t_end_b: 4.5,
            incoming_start_bar: 0.0,
            clock: Polyline {
                nodes: vec![(0.0, 0.0), (2.0, 4.0)],
            },
            outgoing_source: Polyline {
                nodes: vec![(0.0, 0.5), (2.0, 4.5)],
            },
            incoming_source: Polyline {
                nodes: vec![(0.0, 0.5), (2.0, 4.5)],
            },
            outgoing_offset: PerformanceOffset::identity(),
            incoming_offset_end: PerformanceOffset {
                rate: 1.0,
                pitch_semitones: 2.0,
            },
            send_fx: Some(mixless_protocol::SendFx {
                kind: mixless_protocol::FxKind::Space,
                beats: 1.0,
                feedback: 0.4,
                decay_seconds: 2.0,
                tail_seconds: 2.0,
            }),
            lanes: mixless_protocol::AutomationLanes {
                xfader: Polyline {
                    nodes: vec![(0.0, 0.0), (1.5, 0.0), (2.0, 1.0)],
                },
                gain_a: Polyline {
                    nodes: vec![
                        (0.0, xf_center_comp_db),
                        (1.5, xf_center_comp_db),
                        (2.0, -96.0),
                    ],
                },
                gain_b: Polyline {
                    nodes: vec![(0.0, -96.0), (1.5, xf_center_comp_db), (2.0, 0.0)],
                },
                eq_a: mixless_protocol::EqLane {
                    low: Polyline::constant(0.0),
                    mid: Polyline::constant(0.0),
                    high: Polyline::constant(0.0),
                },
                eq_b: mixless_protocol::EqLane {
                    low: Polyline::constant(0.0),
                    mid: Polyline::constant(0.0),
                    high: Polyline::constant(0.0),
                },
                filter_a: mixless_protocol::FilterLane {
                    lp_hz: Polyline::constant(20000.0),
                    hp_hz: Polyline::constant(20.0),
                },
                filter_b: mixless_protocol::FilterLane {
                    lp_hz: Polyline::constant(20000.0),
                    hp_hz: Polyline::constant(20.0),
                },
                fx_send_a: Polyline::constant(0.25),
                fx_send_b: Polyline::constant(0.0),
                rate_a: Polyline::constant(1.0),
                rate_b: Polyline::constant(1.0),
                pitch_a: Polyline::constant(0.0),
                pitch_b: Polyline::constant(2.0),
                ..Default::default()
            },
            stem_mix: Some(mixless_protocol::StemMix {
                outgoing: std::array::from_fn(|_| Polyline::constant(1.0)),
                incoming: std::array::from_fn(|_| Polyline::constant(1.0)),
            }),
            ..Default::default()
        };
        plan.master_bpm = Polyline::constant(120.0);
        engine.shared.decks[0].set_playhead(24000.0);
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan_on(plan, DeckId::A).unwrap();
        let mut rt = engine.rt.lock().unwrap();
        let mut out = [0.0f32; 512];
        for _ in 0..8 {
            engine.shared.process_block(&mut rt, &mut out, 2);
        }
        let allocs = super::super::tests::allocation::measure(|| {
            for _ in 0..32 {
                engine.shared.process_block(&mut rt, &mut out, 2);
            }
        });
        drop(rt);
        assert_eq!(allocs, [0; 3], "zero callback allocations during overlap");
        let snap = engine.snapshot();
        assert!(
            snap.deck(DeckId::A).gain_db.abs() < 0.05,
            "pre-limiter TRIM must remain at 0 dB instead of +3 dB: {}",
            snap.deck(DeckId::A).gain_db
        );
        assert!(
            (engine.shared.decks[0]
                .automix_post_milli
                .load(Ordering::Relaxed) as f32
                / 1000.0
                - std::f32::consts::SQRT_2)
                .abs()
                < 0.01,
            "post-limiter crossfader compensation cancels -3 dB equal-power dip"
        );
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn automix_overlap_keeps_sounding_bpm_stable_without_hundredths_jitter() {
        let engine = Engine::new(EngineConfig {
            offline: true,
            sample_rate: 48_000,
            ..Default::default()
        })
        .unwrap();
        let sr = 48_000u32;
        let bpm = 226.75f32;
        let period = 60.0 / bpm as f64;
        for i in 0..2 {
            let slot = &engine.shared.decks[i];
            let frames = sr as usize * 90;
            *slot.buffer.lock().unwrap() = Some(Arc::new(crate::decode::AudioBuffer {
                loudness: Default::default(),
                samples: vec![0.1; frames * 2],
                frames: frames as u64,
                sample_rate: sr,
            }));
            slot.frames.store(frames as u64, Ordering::Relaxed);
            slot.src_sr.store(sr, Ordering::Relaxed);
            slot.track_id.store(i as u64 + 1, Ordering::Relaxed);
            // Realistic refined beat grid with ±2 ms per-beat timing variation
            // around a constant 226.75 BPM segment.
            let beats: Vec<f32> = (0..320)
                .map(|k| {
                    let jitter = ((k % 5) as f64 - 2.0) * 0.0008;
                    (k as f64 * period + jitter).max(0.0) as f32
                })
                .collect();
            let tempo = TempoMap {
                global_bpm: bpm,
                meter_num: 4,
                meter_den: 4,
                downbeats: beats.iter().step_by(4).copied().collect(),
                beats,
                segments: vec![mixless_protocol::TempoSegment {
                    start_beat: 0.0,
                    end_beat: 320.0,
                    bpm,
                    confidence: 1.0,
                }],
                ..Default::default()
            };
            engine
                .set_beat_grid(DeckId::from_index(i).unwrap(), TrackId(i as i64 + 1), tempo)
                .unwrap();
            engine.set_bpm(DeckId::from_index(i).unwrap(), bpm);
        }
        // Build a 64-nodes/bar dense smooth overlap around 61 seconds (1:01),
        // matching timing.rs where f32 source timestamps otherwise cause
        // hundredths-place BPM flutter.
        let start_a = 61.0f64;
        let start_b = 12.0f64;
        let bars = 4usize;
        let bar_sec = 4.0 * period;
        let mut clock = Polyline::default();
        let mut source_a = Polyline::default();
        let mut source_b = Polyline::default();
        for j in 0..=bars * 64 {
            let u = j as f32 / 64.0;
            let t = u as f64 * bar_sec;
            let micro = ((j % 7) as f64 - 3.0) * 0.00002;
            clock.nodes.push((u, t as f32));
            source_a.nodes.push((u, (start_a + t + micro) as f32));
            source_b.nodes.push((u, (start_b + t - micro) as f32));
        }
        let mut lanes = mixless_protocol::AutomationLanes {
            xfader: Polyline {
                nodes: vec![(0.0, -1.0), (bars as f32, 1.0)],
            },
            gain_a: Polyline::constant(0.0),
            gain_b: Polyline::constant(0.0),
            rate_a: Polyline::constant(1.0),
            rate_b: Polyline::constant(1.0),
            pitch_a: Polyline::constant(0.0),
            pitch_b: Polyline::constant(0.0),
            ..Default::default()
        };
        lanes.eq_a = mixless_protocol::EqLane {
            low: Polyline::constant(0.0),
            mid: Polyline::constant(0.0),
            high: Polyline::constant(0.0),
        };
        lanes.eq_b = lanes.eq_a.clone();
        lanes.filter_a = mixless_protocol::FilterLane {
            lp_hz: Polyline::constant(20000.0),
            hp_hz: Polyline::constant(20.0),
        };
        lanes.filter_b = lanes.filter_a.clone();
        lanes.fx_send_a = Polyline::constant(0.0);
        lanes.fx_send_b = Polyline::constant(0.0);
        let plan = MixPlan {
            summary: Some(MixPlanSummary {
                pair: (TrackId(1), TrackId(2)),
                strategy: mixless_protocol::StrategyId::PhraseBlend,
                score: 0.9,
                used_fallback: false,
                length_bars: bars as u16,
            }),
            transition_mode: Some(mixless_protocol::TransitionMode::BeatBlend),
            t_in_a: start_a as f32,
            t_out_a: (start_a + bars as f64 * bar_sec) as f32,
            t_in_b: start_b as f32,
            t_end_b: (start_b + bars as f64 * bar_sec) as f32,
            clock,
            outgoing_source: source_a,
            incoming_source: source_b,
            master_bpm: Polyline::constant(bpm),
            lanes,
            ..Default::default()
        };
        engine.shared.decks[0].set_playhead(start_a * sr as f64);
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan_on(plan, DeckId::A).unwrap();
        for block in 0..160 {
            engine.render_offline(512);
            let snap = engine.snapshot();
            if !snap.automix_on {
                break;
            }
            for deck in [DeckId::A, DeckId::B] {
                let shown = format!("{:.2}", snap.deck(deck).sounding_bpm);
                assert_eq!(
                    shown, "226.75",
                    "block {block} {deck:?} BPM jittered to {shown}"
                );
            }
        }
    }

    #[test]
    fn master_and_non_lane_edits_do_not_put_automix_into_manual_mode() {
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        let mut chain = mixless_protocol::MasterChainSettings::default();
        chain.eq_enabled = true;
        chain.eq[0].gain_db = 2.0;
        for cmd in [
            Command::SetMaster { value: 0.45 },
            Command::SetMasterGain { db: -3.5 },
            Command::SetMasterChain { settings: chain },
            Command::SetDeckLimiterGain {
                deck: DeckId::A,
                db: -2.0,
            },
            Command::SetBalance {
                deck: DeckId::A,
                value: -0.25,
            },
            Command::SetPfl {
                deck: DeckId::B,
                on: true,
            },
        ] {
            engine.dispatch(cmd.clone()).unwrap();
            engine.render_offline(256);
            let snap = engine.snapshot();
            assert!(snap.automix_on, "{cmd:?}");
            assert!(!snap.automix_modified, "{cmd:?}");
        }
    }

    #[test]
    fn a_missed_live_replacement_leaves_the_original_armed_for_retry() {
        let (engine, plan) = transport_fixture();
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan(plan.clone()).unwrap();
        let original = engine.snapshot().automix_plan_id;
        let prepared = engine.prepare_plan_on(plan, DeckId::A).unwrap();
        // Neither an insufficient lead nor a stale plan ID can cancel AUTO.
        assert!(!engine
            .replace_armed_plan(original, prepared.clone(), 4.)
            .unwrap());
        engine.render_offline(256);
        let still_armed = engine.snapshot();
        assert!(still_armed.automix_on);
        assert_eq!(still_armed.automix_plan_id, original);
        assert!(engine
            .replace_armed_plan(original, prepared.clone(), 2.)
            .unwrap());
        let next = engine.snapshot().automix_plan_id;
        assert_ne!(next, original);
        assert!(!engine.replace_armed_plan(original, prepared, 2.).unwrap());
        assert_eq!(engine.snapshot().automix_plan_id, next);
    }

    #[test]
    fn incoming_pitch_is_applied_once_and_survives_the_automix_handoff() {
        for (pitch, unlocked) in [
            (-2., false),
            (-1., false),
            (-0.5, false),
            (0.5, false),
            (1., false),
            (2., false),
            (-1., true),
            (1., true),
        ] {
            let (engine, mut plan) = transport_fixture();
            let rate = if unlocked {
                2f32.powf(pitch / 12.)
            } else {
                1.04
            };
            plan.incoming_start_bar = 0.;
            plan.incoming_varispeed = unlocked;
            plan.lanes.rate_b = Polyline::constant(rate);
            plan.lanes.pitch_b = Polyline::constant(if unlocked { 0. } else { pitch });
            plan.t_end_b = plan.duration_sec() * rate;
            plan.incoming_offset_end = PerformanceOffset {
                rate,
                pitch_semitones: pitch,
            };
            engine
                .dispatch(Command::PlayPause { deck: DeckId::A })
                .unwrap();
            engine.load_plan(plan).unwrap();
            // A begins at source second 4. B has sole ownership after 6.25.
            engine.render_offline(48_000 * 7);
            let audio = engine.render_offline(48_000);
            let samples: Vec<_> = audio.chunks_exact(2).map(|lr| lr[0]).collect();
            let actual = crate::stretch::frequency(&samples, 48_000.);
            let expected = 550. * 2f64.powf(pitch as f64 / 12.);
            assert!(
                (actual - expected).abs() < expected * 0.0015,
                "shift={pitch} unlocked={unlocked} {actual} Hz vs {expected} Hz"
            );
            let state = engine.snapshot();
            assert!(!state.automix_on);
            assert!((state.deck(DeckId::B).sounding_pitch_semitones() - pitch).abs() < 0.01);
        }
    }

    #[test]
    fn restore_key_lock_glides_from_the_sounding_pitch() {
        let (engine, plan) = transport_fixture();
        let deck = DeckId::A;
        engine.dispatch(Command::PlayPause { deck }).unwrap();
        engine.load_plan_on(plan, deck).unwrap();
        engine
            .dispatch(Command::SetRate {
                deck,
                rate: 2f32.powf(1. / 12.),
            })
            .unwrap();
        engine
            .dispatch(Command::SetKeyLock { deck, on: false })
            .unwrap();
        let before = engine.render_offline(48_000);
        let hz = |buf: &[f32]| {
            let crossings: Vec<_> = buf
                .chunks_exact(2)
                .map(|lr| lr[0])
                .collect::<Vec<_>>()
                .windows(2)
                .enumerate()
                .filter_map(|(i, p)| {
                    (p[0] < 0. && p[1] >= 0.).then(|| i as f32 - p[0] / (p[1] - p[0]))
                })
                .collect();
            48_000. * (crossings.len() - 1) as f32 / (crossings[crossings.len() - 1] - crossings[0])
        };
        let live = hz(&before[48_000..]);
        assert!((live - 466.16).abs() < 1.);
        engine.dispatch(Command::RestoreAutomix).unwrap();
        engine.render_offline(32);
        let start = engine.snapshot();
        assert!(start.decks[0].keylock);
        assert!((start.decks[0].sounding_pitch_semitones() - 1.).abs() < 0.02);
        let audio = engine.render_offline(24_000);
        let first = hz(&audio[..4800]);
        assert!(
            (first - live).abs() < 8.,
            "start of glide: {first} Hz from {live} Hz"
        );
        assert!((hz(&audio[38_400..]) - 440.).abs() < 1.);
        assert_eq!(engine.snapshot().decks[0].sounding_pitch_semitones(), 0.);
    }

    #[test]
    fn restore_to_varispeed_cancels_the_speed_pitch_before_gliding() {
        let (engine, mut plan) = transport_fixture();
        let rate = 2f32.powf(1. / 12.);
        plan.incoming_varispeed = true;
        plan.incoming_start_bar = 0.;
        plan.lanes.rate_b = Polyline::constant(rate);
        plan.incoming_offset_end = PerformanceOffset {
            rate,
            pitch_semitones: 1.,
        };
        plan.t_end_b = plan.duration_sec() * rate;
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan(plan).unwrap();
        engine.render_offline(48_000 * 5);
        let deck = DeckId::B;
        assert!(!engine.snapshot().deck(deck).keylock);
        engine
            .dispatch(Command::SetKeyLock { deck, on: true })
            .unwrap();
        engine.render_offline(4800);
        let manual = engine.snapshot();
        assert!(manual.deck(deck).keylock);
        assert!(manual.deck(deck).sounding_pitch_semitones().abs() < 0.01);
        engine.dispatch(Command::RestoreAutomix).unwrap();
        engine.render_offline(32);
        let start = engine.snapshot();
        assert!(!start.deck(deck).keylock);
        assert!(start.deck(deck).sounding_pitch_semitones().abs() < 0.02);
        engine.render_offline(14_400);
        assert!((engine.snapshot().deck(deck).sounding_pitch_semitones() - 1.).abs() < 0.01);
    }

    #[test]
    fn outgoing_deck_plays_its_fractional_tail_but_not_the_incoming_solo() {
        let (engine, mut plan) = transport_fixture();
        plan.summary.as_mut().unwrap().strategy = mixless_protocol::StrategyId::FallbackSwapFilter;
        plan.clock.nodes = vec![(0., 0.), (4., 2.), (4.75, 3.5), (5., 4.)];
        plan.outgoing_source.nodes.push((4.75, 7.5));
        plan.t_out_a = 7.5;
        plan.t_end_b = 2.;
        plan.incoming_source.nodes = vec![(4., 0.), (4.75, 1.5), (5., 2.)];
        plan.lanes.xfader.nodes = vec![(0., -1.), (4., -1.), (4.75, 1.)];
        plan.lanes.gain_a.nodes = vec![(0., 0.), (4., 0.), (4.75, -96.)];
        engine
            .dispatch(Command::PlayPause { deck: DeckId::A })
            .unwrap();
        engine.load_plan(plan).unwrap();
        engine.render_offline(48_000 * 7);
        let tail = engine.snapshot();
        assert!(tail.decks[0].playing && tail.decks[1].playing);
        engine.render_offline(36_000);
        let solo = engine.snapshot();
        assert!(!solo.decks[0].playing && solo.decks[1].playing);
        assert!(solo.automix_on);
    }

    #[test]
    fn restore_automix_glides_taken_over_lanes_smoothly_during_and_before_transition() {
        // 1. Pre-transition restore: solo deck glides back to neutral and paused
        // incoming deck re-stages immediately, releasing any manual loop.
        let (engine, plan) = setup(DeckId::A);
        engine.load_plan(plan).unwrap();
        let staged_high_eq = engine.snapshot().decks[1].eq_db[2];
        engine
            .dispatch(Command::SetCrossfader { value: 0.25 })
            .unwrap();
        engine
            .dispatch(Command::SetChannelFilter {
                deck: DeckId::A,
                amount: -0.7,
            })
            .unwrap();
        engine
            .dispatch(Command::SetEqKill {
                deck: DeckId::A,
                band: mixless_protocol::EqBand::Low,
                on: true,
            })
            .unwrap();
        engine
            .dispatch(Command::SetLoopBeats {
                deck: DeckId::A,
                beats: 4.0,
                on: true,
            })
            .unwrap();
        engine
            .dispatch(Command::SetEq {
                deck: DeckId::B,
                band: mixless_protocol::EqBand::High,
                db: -18.0,
            })
            .unwrap();
        assert!(engine.snapshot().automix_modified);
        engine.dispatch(Command::RestoreAutomix).unwrap();
        assert!(!engine.snapshot().automix_modified);

        engine.render_offline(4_000);
        let early = engine.snapshot();
        assert!(!early.decks[0].loop_on);
        assert!(!early.decks[0].eq_kill[0]);
        assert_eq!(early.decks[1].eq_db[2], staged_high_eq);
        // One-third through the 250 ms glide: partway back, not snapped immediately.
        assert!(
            early.xfader > -0.9 && early.xfader < 0.2,
            "{}",
            early.xfader
        );
        assert!(
            early.decks[0].filter_amount < -0.1 && early.decks[0].filter_amount > -0.65,
            "{}",
            early.decks[0].filter_amount
        );

        engine.render_offline(8_000);
        let settled = engine.snapshot();
        assert!((settled.xfader - (-1.0)).abs() < 1e-3);
        assert!(settled.decks[0].filter_amount.abs() < 1e-3);
        assert!(settled.decks[0].eq_db[0].abs() < 0.05);

        // 2. Mid-transition restore: overridden lanes rejoin the moving curves
        // smoothly with zero callback allocations, then complete the handoff.
        engine.render_offline(18_000);
        assert!(engine.snapshot().automix_progress > 0.05);
        engine.dispatch(Command::SetXfReverse { on: true }).unwrap();
        engine
            .dispatch(Command::SetCrossfader { value: 0.8 })
            .unwrap();
        engine
            .dispatch(Command::SetChannelFader {
                deck: DeckId::B,
                value: 0.15,
            })
            .unwrap();
        engine
            .dispatch(Command::SetStemGain {
                deck: DeckId::B,
                stem: mixless_protocol::StemKind::Vocals,
                value: 0.1,
            })
            .unwrap();
        assert!(engine.snapshot().automix_modified);
        engine.dispatch(Command::RestoreAutomix).unwrap();
        assert!(!engine.snapshot().automix_modified);
        {
            let mut rt = engine.rt.lock().unwrap();
            let mut out = [0.0f32; 512];
            assert_eq!(
                super::super::tests::allocation::measure(|| {
                    engine.shared.process_block(&mut rt, &mut out, 2)
                }),
                [0; 3]
            );
        }
        let mid_rejoin = engine.snapshot();
        assert!(!mid_rejoin.xf_reverse);
        assert!(mid_rejoin.decks[1].fader > 0.15 && mid_rejoin.decks[1].fader < 0.95);
        let tail = engine.render_offline(48_000);
        assert!(tail.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let done = engine.snapshot();
        assert!(!done.automix_on);
        assert_eq!(done.automix_progress, 1.0);
        assert!(!done.decks[0].playing && done.decks[1].playing);
        assert_eq!(done.xfader, 1.0);
        assert_eq!(done.decks[1].stem_gain[0], 1.0);
    }
}
