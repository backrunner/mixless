//! Plan every adjacent pair of a playlist the way desktop AUTO does and
//! summarize how often the result is a boundary cut or a played-out track.
//! cargo run -p mixless-mixplan --features trace --example automix-audit -- ANALYSES.json [--stems] [--active] [--drop-cut] [--summary] [--best]
//! Time cold AUTO calls on the playback worker pool, emitting JSONL on stderr:
//! cargo run --release -p mixless-mixplan --features audit --example automix-audit -- ANALYSES.json --stems --playback-timing --json
use mixless_mixplan::{short_handoff, PlanContext, Planner, PlannerOptions};
use mixless_protocol::{MixPlan, PerformanceOffset, TrackAnalysis};
use std::error::Error;
use std::io::Write;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let path = args
        .first()
        .ok_or("Usage: automix-audit ANALYSES.json [--stems] [--active] [--drop-cut] [--summary] [--best] [--json] [--playback-timing]")?;
    let playback_timing = args.iter().any(|a| a == "--playback-timing");
    if playback_timing && cfg!(feature = "trace") {
        return Err("Use --features audit without trace to time the production search".into());
    }
    let stems = args.iter().any(|a| a == "--stems");
    let json_out = args.iter().any(|a| a == "--json");
    let quiet = args.iter().any(|a| a == "--summary") || json_out;
    let mut tracks: Vec<TrackAnalysis> = serde_json::from_slice(&std::fs::read(path)?)?;
    // The layout is a property of the evidence, even in a dry planning run.
    // Reject mixed layouts before a planner failure becomes a short handoff.
    let mut layouts = tracks
        .iter()
        .filter_map(|t| t.stems.as_ref())
        .map(|s| s.six_lanes());
    let six_stems = layouts.next().unwrap_or(false);
    if layouts.any(|six| six != six_stems)
        || (six_stems
            && tracks
                .iter()
                .any(|t| t.stems.as_ref().is_none_or(|s| !s.valid(t.duration_sec))))
    {
        return Err("Expected one complete stem layout per set".into());
    }
    let options = PlannerOptions {
        harmonic_key_shift: true,
        stem_playback: stems,
        six_stems,
        strategy: args
            .iter()
            .any(|a| a == "--drop-cut")
            .then_some(mixless_protocol::StrategyId::DropCut),
        live_moves: if args.iter().any(|a| a == "--active") {
            mixless_mixplan::LiveMoves::Active
        } else {
            mixless_mixplan::LiveMoves::Subtle
        },
        ..Default::default()
    };
    if args.iter().any(|a| a == "--best") {
        let refs: Vec<_> = tracks.iter().collect();
        let order = mixless_mixplan::order::best_cycle(&refs, &options);
        if let Ok(out) = std::env::var("AUDIT_ORDER_OUT") {
            std::fs::write(out, serde_json::to_vec(&order)?)?;
        }
        tracks = order.into_iter().map(|i| tracks[i].clone()).collect();
    }
    let (mut cuts, mut played_out, mut fallbacks, mut overlaps, mut bars) = (0, 0, 0, 0, 0u32);
    let mut offset = PerformanceOffset::identity();
    let mut entry = 0.;
    // Like the app: a track cannot start leaving before its own entrance has
    // finished, plus one second of staging.
    let mut earliest = 0f32;
    // Continue from an actually completed handoff, including a solo retune.
    if let Ok(path) = std::env::var("AUDIT_PREVIOUS_PLAN") {
        let previous: MixPlan = serde_json::from_slice(&std::fs::read(path)?)?;
        if previous.summary.as_ref().map(|s| s.pair.1) != tracks.first().map(|t| t.track_id) {
            return Err("Previous plan does not enter the first audit track".into());
        }
        offset = previous.incoming_offset_end;
        entry = mixless_mixplan::established_entry(&previous, &tracks[0]);
        earliest = previous.t_end_b + offset.rate;
    }
    let mut sites = std::collections::BTreeMap::<&str, u32>::new();
    let mut pair_data = Vec::new();
    let mut plans = Vec::new();
    let mut recent_strategies: Vec<mixless_protocol::StrategyId> = Vec::new();
    // Optional durable progress for long corpus runs; the final plans file
    // remains an atomic-at-completion result for the whole input sequence.
    let mut progress = std::env::var_os("AUDIT_PROGRESS_OUT")
        .map(std::fs::File::create)
        .transpose()?;
    for (i, pair) in tracks.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        let ctx = PlanContext {
            outgoing: a,
            incoming: b,
            cues_out: &[],
            cues_in: &[],
            offset_a: offset,
            offset_b: PerformanceOffset::identity(),
        };
        let planner = Planner::with_options(PlannerOptions {
            outgoing_entry_sec: entry,
            earliest_outgoing_sec: earliest,
            recent_strategies: recent_strategies.clone(),
            ..options.clone()
        });
        let plan_pair = || planner.plan_with_following(&ctx, tracks.get(i + 2));
        let mut plan = if playback_timing {
            let started = std::time::Instant::now();
            let plan = mixless_mixplan::with_playback_workers(plan_pair);
            let elapsed = started.elapsed();
            eprintln!(
                "{}",
                serde_json::json!({
                    "index": i, "pair": [a.track_id, b.track_id],
                    "plan_ms": elapsed.as_secs_f64() * 1000.,
                    "earliest_outgoing_sec": earliest,
                    "planned_start_sec": plan.failure_reason.is_none().then_some(plan.t_in_a),
                })
            );
            plan
        } else {
            plan_pair()
        };
        #[cfg(feature = "trace")]
        let rejected = mixless_mixplan::trace::take();
        #[cfg(not(feature = "trace"))]
        let rejected: Vec<(&'static str, u32)> = Vec::new();
        let failure = plan.failure_reason.is_some();
        let fallback = failure
            || plan.summary.as_ref().is_some_and(|s| {
                s.used_fallback
                    && s.strategy == mixless_protocol::StrategyId::DryCut
                    && s.length_bars == 1
            });
        if failure {
            plan = short_handoff(&ctx, earliest);
        }
        let summary = describe(&plan);
        // Reaching the last 8% (or 8 s) of A without a real overlap is playing
        // the track out; a long blend that ends there is mixing through the outro.
        let length = plan.summary.as_ref().map_or(0, |s| s.length_bars);
        let terminal =
            plan.t_out_a >= (a.duration_sec * 0.92).min(a.duration_sec - 8.) && length < 4;
        // The engine accepts a zero-bar plan only as a boundary cut.
        if plan.summary.as_ref().is_some_and(|s| {
            s.length_bars == 0
                && !matches!(
                    s.strategy,
                    mixless_protocol::StrategyId::DryCut | mixless_protocol::StrategyId::DropCut
                )
        }) {
            eprintln!(
                "pair {i}: zero-bar plan that is not a cut: {:?}",
                plan.summary
            );
        }
        plans.push(plan.clone());
        if let Some(progress) = &mut progress {
            serde_json::to_writer(&mut *progress, &plan)?;
            writeln!(progress)?;
            progress.flush()?;
        }
        cuts += (length == 0) as u32;
        played_out += terminal as u32;
        fallbacks += fallback as u32;
        overlaps += (length >= 4) as u32;
        bars += length as u32;

        if let Some(s) = &plan.summary {
            recent_strategies.push(s.strategy);
            if recent_strategies.len() > 4 {
                recent_strategies.remove(0);
            }
            pair_data.push(serde_json::json!({
                "pair": [a.track_id, b.track_id],
                "strategy": format!("{:?}", s.strategy).to_lowercase(),
                "score": s.score,
                "used_fallback": fallback,
                "length_bars": s.length_bars,
                "tempo_a": a.tempo.global_bpm,
                "tempo_b": b.tempo.global_bpm,
            }));
        }

        if quiet {
            offset = plan.incoming_offset_end;
            entry = mixless_mixplan::established_entry(&plan, b);
            earliest = plan.t_end_b + plan.incoming_offset_end.rate;
            continue;
        }
        println!(
            "{i:2} {:6.1}->{:6.1}  {summary:28} {length:3} bars  out {:5.1}/{:5.1}s{}{}",
            a.tempo.global_bpm,
            b.tempo.global_bpm,
            plan.t_out_a,
            a.duration_sec,
            if fallback { "  FALLBACK" } else { "" },
            if terminal { "  PLAYED OUT" } else { "" },
        );
        let detail = std::env::var("PAIR")
            .ok()
            .and_then(|p| p.parse::<usize>().ok())
            == Some(i);
        for (site, count) in rejected.iter().take(if detail { 40 } else { 3 }) {
            println!("      {count:6} {site}");
            *sites.entry(site).or_default() += count;
        }
        offset = plan.incoming_offset_end;
        entry = mixless_mixplan::established_entry(&plan, b);
        earliest = plan.t_end_b + plan.incoming_offset_end.rate;
    }

    if let Ok(out) = std::env::var("AUDIT_PLANS_OUT") {
        std::fs::write(out, serde_json::to_vec(&plans)?)?;
    }
    if json_out {
        let output = serde_json::json!({
            "pairs": pair_data,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    let pairs = tracks.len().saturating_sub(1).max(1) as f32;
    println!(
        "\n{} pairs: cut {:.0}%  played out {}  fallback {}  >=4 bar overlap {:.0}%  mean {:.1} bars",
        pairs,
        100. * cuts as f32 / pairs,
        played_out,
        fallbacks,
        100. * overlaps as f32 / pairs,
        bars as f32 / pairs
    );
    if quiet {
        return Ok(());
    }
    let mut sites: Vec<_> = sites.into_iter().collect();
    sites.sort_by_key(|s| std::cmp::Reverse(s.1));
    for (site, count) in sites.iter().take(8) {
        println!("  {count:7} {site}");
    }
    Ok(())
}

fn describe(plan: &MixPlan) -> String {
    match &plan.summary {
        Some(s) => format!(
            "{:?}/{:?}{}",
            plan.transition_mode,
            s.strategy,
            plan.send_fx
                .map_or(String::new(), |fx| format!("+{:?}", fx.kind))
        )
        .replace("Some(", "")
        .replace(')', ""),
        None => plan.failure_reason.clone().unwrap_or_default(),
    }
}
