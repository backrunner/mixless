//! Continuous host orchestration; sample-accurate cue, filter and fader motion
//! stays in the engine. Offline analysis and adjacent plans are prepared early.
mod bootstrap;
mod next;
mod order;
mod pair;
mod performance;
mod preparation;
#[cfg(test)]
mod replay;
mod start;
mod updates;
#[cfg(test)]
pub use preparation::set_best;
pub use preparation::{
    OrderMode, Preparation, QueueEntry, QueueView, arranged, default_to_best, order_ready,
    prefer_cached_best, prepare_playlist, refresh_previews, reset_order_for_playlist,
    set_order_mode,
};

use crate::state::AppCore;
use mixless_protocol::{Command, DeckId, PerformanceOffset, TrackId};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::Sender,
};
use std::time::Duration;

pub(crate) use start::OpeningFilter;

pub enum AutomixMsg {
    OpeningFilter(std::sync::Weak<OpeningFilter>),
    Status(String),
    Preparing(String),
    Planning(String),
    Plan(DeckId, Arc<mixless_protocol::MixPlan>, String),
    Done(Result<(), String>),
}

fn guarded(
    core: &AppCore,
    active: impl Fn() -> bool,
    action: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let _commit = core
        .automix_commit
        .lock()
        .map_err(|_| "Automix commit lock poisoned")?;
    if active() {
        action()?;
    }
    Ok(())
}

fn command(core: &AppCore, cmd: Command) -> Result<(), String> {
    core.engine.dispatch(cmd).map_err(|e| e.to_string())
}

fn load(
    core: &Arc<AppCore>,
    deck: DeckId,
    id: TrackId,
    active: impl Fn() -> bool,
) -> Result<(), String> {
    if !crate::analysis::load(core, deck, id, &active)? {
        return Ok(());
    }
    reset_deck(core, deck, active)
}

fn reset_deck(core: &AppCore, deck: DeckId, active: impl Fn() -> bool) -> Result<(), String> {
    guarded(core, active, || {
        for cmd in [
            Command::SetRate { deck, rate: 1. },
            Command::SetPitchSemitones {
                deck,
                semitones: 0.,
            },
            Command::SetChannelGain { deck, db: 0. },
            Command::SetBalance { deck, value: 0. },
            Command::SetChannelFader { deck, value: 1. },
            Command::SetChannelFilter { deck, amount: 0. },
            Command::SetFxSend { deck, value: 0. },
            Command::SetKeyLock { deck, on: true },
            Command::SetReverse { deck, on: false },
            Command::SetLoopBeats {
                deck,
                beats: 4.,
                on: false,
            },
        ] {
            command(core, cmd)?;
        }
        for band in [
            mixless_protocol::EqBand::Low,
            mixless_protocol::EqBand::Mid,
            mixless_protocol::EqBand::High,
        ] {
            command(core, Command::SetEq { deck, band, db: 0. })?;
            command(
                core,
                Command::SetEqKill {
                    deck,
                    band,
                    on: false,
                },
            )?;
        }
        Ok(())
    })
}

fn cue_frame(core: &AppCore, track: &crate::analysis::PreparedTrack) -> Result<u64, String> {
    let seconds = track
        .analysis
        .sections
        .iter()
        .find(|s| s.label != mixless_protocol::SectionLabel::Silence)
        .map_or(0., |s| s.start_sec);
    let hard_in = core
        .library
        .cues_for(track.track.id, track.six)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|c| c.user_set && c.kind == mixless_protocol::CueKind::In)
        .map(|c| c.frame)
        .min();
    let frame = hard_in.unwrap_or((seconds * track.analysis.sample_rate as f32).round() as u64);
    Ok(frame)
}

fn offset(d: &mixless_protocol::DeckSnapshot) -> PerformanceOffset {
    PerformanceOffset {
        rate: d.rate,
        pitch_semitones: d.sounding_pitch_semitones(),
    }
}

pub(crate) fn live_offset_changed(
    live_deck: &mixless_protocol::DeckSnapshot,
    armed: PerformanceOffset,
) -> (bool, bool) {
    let rate_changed = (live_deck.rate - armed.rate).abs() >= 0.025;
    let pitch_changed =
        (live_deck.sounding_pitch_semitones() - armed.pitch_semitones).abs() >= 0.25;
    (rate_changed || pitch_changed, rate_changed)
}

/// When AUTO is enabled during a manual overlap, gently finish that overlap
/// before using the free deck. Disabling AUTO itself preserves both transports.
fn settle_overlap(
    core: &AppCore,
    outgoing: DeckId,
    active: impl Fn() -> bool,
) -> Result<(), String> {
    let snapshot = core.engine.snapshot();
    let incoming = if outgoing == DeckId::A {
        DeckId::B
    } else {
        DeckId::A
    };

    let from = if snapshot.xf_reverse {
        -snapshot.xfader
    } else {
        snapshot.xfader
    };
    let target = if outgoing == DeckId::A { -1. } else { 1. };
    guarded(core, &active, || {
        command(core, Command::SetXfReverse { on: false })?;
        command(
            core,
            Command::SetXfCurve {
                curve: mixless_protocol::XfCurve::EqualPower,
            },
        )
    })?;
    let d = snapshot.deck(outgoing);
    let remaining = d.frames.saturating_sub(d.frame) as f32
        / d.src_sample_rate.max(1) as f32
        / d.rate.max(0.01);
    let other = snapshot.deck(incoming);
    if !other.playing || (from - target).abs() < 0.001 {
        return Ok(());
    }
    let other_remaining = other.frames.saturating_sub(other.frame) as f32
        / other.src_sample_rate.max(1) as f32
        / other.rate.max(0.01);
    let steps = (remaining.min(other_remaining) * 0.5 * 100.).clamp(1., 400.) as u32;
    for step in 1..=steps {
        if !active() {
            return Ok(());
        }
        let t = step as f32 / steps as f32;
        let t = t * t * (3. - 2. * t);
        guarded(core, &active, || {
            command(
                core,
                Command::SetCrossfader {
                    value: from + (target - from) * t,
                },
            )
        })?;
        std::thread::sleep(Duration::from_millis(10));
    }
    guarded(core, active, || {
        if core.engine.snapshot().deck(incoming).playing {
            command(core, Command::PlayPause { deck: incoming })?;
        }
        Ok(())
    })
}

pub fn run(
    core: Arc<AppCore>,
    mut tracks: Vec<TrackId>,
    shuffle: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    generation: u64,
    tx: Sender<AutomixMsg>,
) {
    let active = || epoch.load(Ordering::Acquire) == generation;
    if !core.mix_preparation.has_selection() {
        set_order_mode(
            &core,
            if shuffle.load(Ordering::Acquire) {
                OrderMode::Shuffle
            } else {
                OrderMode::Order
            },
            tracks.clone(),
        );
    }
    preparation::reset_session(&core);
    let result = (|| -> Result<(), String> {
        if tracks.is_empty() {
            return Err("Import a track to start Automix".into());
        }
        let Some((mut outgoing, mut order, mut played_from)) =
            bootstrap::begin(&core, &tracks, &active, &tx)?
        else {
            return Ok(());
        };
        let load_order_meta = |ids: &[TrackId]| {
            let mut map = std::collections::HashMap::with_capacity(ids.len());
            for &id in ids {
                if let Ok(t) = core.library.get_track(id) {
                    map.insert(
                        id,
                        order::TrackMeta {
                            bpm: t.bpm,
                            camelot: t.camelot,
                            artist: t.artist,
                        },
                    );
                }
            }
            map
        };
        order.set_metadata(load_order_meta(&tracks));
        while active() {
            let (current, intent) = core.mix_preparation.queue_input();
            if current.is_empty() && core.mix_preparation.has_selection() {
                let _ = tx.send(AutomixMsg::Status("Waiting for playlist tracks".into()));
                while active() && core.mix_preparation.tracks().is_empty() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            if !current.is_empty() && current != tracks {
                tracks = current;
                order.replace(tracks.clone());
                order.set_metadata(load_order_meta(&tracks));
            }
            let incoming = if outgoing == DeckId::A {
                DeckId::B
            } else {
                DeckId::A
            };
            let staged_revision = intent.revision;
            let shuffled = intent.mode == OrderMode::Shuffle;
            let outgoing_entry = order.current_entry().unwrap_or(QueueEntry {
                track: core
                    .engine
                    .snapshot()
                    .deck(outgoing)
                    .track_id
                    .ok_or("Deck unloaded")?,
                occurrence: 0,
            });
            let Some(next) = next::stage(
                &core,
                outgoing,
                played_from,
                &mut order,
                tracks.len(),
                shuffled,
                &active,
                &tx,
            )?
            else {
                return Ok(());
            };
            let mut b = next.incoming;
            let mut a = next.outgoing;
            if next.transition.is_none() {
                // A cold load may finish after EOF. Continue with the prepared
                // track instead of leaving AUTO stranded on an ended deck.
                played_from = start::fade_in(&core, incoming, &b, None, &active, &tx)?;
                outgoing = incoming;
                continue;
            }
            let mut plan = next.transition.unwrap();
            core.mix_preparation.publish_queue_on(
                intent,
                order.queue_rows(outgoing_entry, shuffled),
                outgoing,
            );
            let mut start = plan.t_in_a;
            let mut next_entry = mixless_mixplan::established_entry(&plan, &b.analysis);
            let _ = tx.send(AutomixMsg::Plan(
                outgoing,
                plan.clone(),
                b.track.title.clone(),
            ));
            preparation::following(&core, b.track.id, &order, tracks.len(), shuffled);
            let mut updates = updates::Watch::new(staged_revision);
            // Engine-timed live gestures on the playing deck evaluated inside
            // the audio callback at 32-frame precision until the plan starts.
            let publish_moves = |track: &crate::analysis::PreparedTrack, until: f32| {
                let snapshot = core.engine.snapshot();
                let d = snapshot.deck(outgoing);
                let now = d.frame as f32 / d.src_sample_rate.max(1) as f32;
                let moves = mixless_mixplan::performance_moves(
                    &track.analysis,
                    now,
                    until,
                    track.performance_stems_ready(d),
                    core.settings.get().live_moves,
                );
                core.engine
                    .set_performance_moves(outgoing, performance::to_engine_moves(moves));
            };
            publish_moves(&a, start);
            let release = || {
                core.engine.clear_performance_moves(outgoing, true);
            };
            // Look one track ahead while the staged pair plays. Decode is
            // bounded by the shared PCM cache, independent of the UI clock.
            let mut lookahead = order.clone();
            let next = lookahead.next(shuffled);
            let warm_core = core.clone();
            std::thread::spawn(move || {
                if let Ok(track) = crate::analysis::prepare(&warm_core, next) {
                    let _ = crate::analysis::decode(&warm_core, &track);
                }
            });
            let mut phase = String::new();
            let mut live_replan_at = std::time::Instant::now();
            loop {
                if !active() {
                    release();
                    return Ok(());
                }
                if let Some(update) = updates.poll(
                    &core,
                    outgoing,
                    played_from,
                    &order,
                    core.mix_preparation.queue_intent().mode == OrderMode::Shuffle,
                ) {
                    let update_intent = update.intent;
                    let update_shuffle = update_intent.mode == OrderMode::Shuffle;
                    let proposed_order = update.order.clone();
                    let mut deferred_order = order.clone();
                    update.defer(&mut deferred_order);
                    if update.unchanged(&plan) {
                        order = proposed_order;
                        core.mix_preparation.publish_queue_on(
                            update_intent,
                            order.queue_rows(outgoing_entry, update_shuffle),
                            outgoing,
                        );
                    } else if let Some(next) = update.publish(&core, outgoing, &plan, &active)? {
                        release();
                        a = next.outgoing;
                        b = next.incoming;
                        if let Some(replacement) = next.transition {
                            plan = replacement;
                            start = plan.t_in_a;
                            next_entry = mixless_mixplan::established_entry(&plan, &b.analysis);
                            publish_moves(&a, start);
                            let _ = tx.send(AutomixMsg::Plan(
                                outgoing,
                                plan.clone(),
                                b.track.title.clone(),
                            ));
                        }
                        order = proposed_order;
                        core.mix_preparation.publish_queue_on(
                            update_intent,
                            order.queue_rows(outgoing_entry, update_shuffle),
                            outgoing,
                        );
                    } else {
                        order = deferred_order;
                    }
                    tracks = core.mix_preparation.tracks();
                    preparation::following(&core, b.track.id, &order, tracks.len(), update_shuffle);
                }
                let snapshot = core.engine.snapshot();
                if !snapshot.automix_on {
                    let completed = snapshot.automix_progress >= 1.0;
                    core.engine.clear_performance_moves(outgoing, !completed);
                    if !completed {
                        return Err("Automix stopped after a playback change".into());
                    }
                    break;
                }
                let seconds = snapshot.deck(outgoing).frame as f32
                    / snapshot.deck(outgoing).src_sample_rate.max(1) as f32;
                // Adapt the armed transition and smart-shuffle affinity if the
                // user manually shifts the live deck's tempo or sounding pitch
                // (KEY knob or Key Lock toggle) while playing solo.
                let live_deck = snapshot.deck(outgoing);
                let (offset_changed, rate_changed) =
                    live_offset_changed(live_deck, plan.outgoing_offset);
                if snapshot.automix_progress == 0.
                    && !snapshot.automix_paused
                    && seconds < start - 4.0
                    && offset_changed
                    && live_replan_at.elapsed() >= Duration::from_secs(1)
                {
                    live_replan_at = std::time::Instant::now();
                    let mut proposed_order = order.clone();
                    if rate_changed {
                        proposed_order.adapt_live_bpm(a.analysis.tempo.global_bpm * live_deck.rate);
                    }
                    let following_id = proposed_order.preview(1, shuffled).first().copied();
                    let earliest = seconds + 2.0 * live_deck.rate;
                    let stems = a.deck_stems_ready(live_deck)
                        && b.deck_stems_ready(snapshot.deck(incoming));
                    if let Ok(repl) = pair::scheduled_pair(
                        &core,
                        &a,
                        &b,
                        earliest,
                        played_from,
                        offset(live_deck),
                        PerformanceOffset::identity(),
                        following_id,
                        stems,
                    ) {
                        let repl_plan = repl.plan;
                        if repl_plan.t_in_a > earliest
                            && let Ok(prepared) =
                                core.engine.prepare_plan_on((*repl_plan).clone(), outgoing)
                        {
                            // Keep comparing against the published plan on a miss.
                            // Preparation can span another manual key or rate edit.
                            let mut replaced = false;
                            guarded(&core, &active, || {
                                let now = core.engine.snapshot();
                                let deck = now.deck(outgoing);
                                if !deck.loop_on
                                    && !live_offset_changed(deck, repl_plan.outgoing_offset).0
                                {
                                    replaced = core
                                        .engine
                                        .replace_armed_plan(snapshot.automix_plan_id, prepared, 2.0)
                                        .map_err(|e| e.to_string())?;
                                    if replaced {
                                        preparation::committed(&core, repl_plan.clone());
                                    }
                                }
                                Ok(())
                            })?;
                            if replaced {
                                release();
                                order = proposed_order;
                                plan = repl_plan;
                                start = plan.t_in_a;
                                next_entry = mixless_mixplan::established_entry(&plan, &b.analysis);
                                publish_moves(&a, start);
                                let _ = tx.send(AutomixMsg::Plan(
                                    outgoing,
                                    plan.clone(),
                                    b.track.title.clone(),
                                ));
                            }
                        }
                    }
                }
                let next_phase = if snapshot.automix_paused {
                    "Paused".into()
                } else if seconds < start && snapshot.automix_progress == 0. {
                    format!("Next: {}", b.track.title)
                } else {
                    format!(
                        "{} → {}",
                        if outgoing == DeckId::A { "A" } else { "B" },
                        if incoming == DeckId::A { "A" } else { "B" }
                    )
                };
                if next_phase != phase {
                    phase = next_phase;
                    let _ = tx.send(AutomixMsg::Status(phase.clone()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            played_from = next_entry;
            outgoing = incoming;
        }
        Ok(())
    })();
    if active() {
        let _ = tx.send(AutomixMsg::Done(result));
    }
}

#[cfg(test)]
pub(crate) mod tests;
