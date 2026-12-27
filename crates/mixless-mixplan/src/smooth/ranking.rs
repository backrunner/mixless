//! Rank candidates only after musical and source constraints have passed.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Evidence {
    pub start: f32,
    pub end: f32,
    pub bin: f32,
    pub n: f32,
    pub mode: TransitionMode,
    pub explicit_out: bool,
    pub phrases: [f32; 4],
    pub voices: [f32; 2],
    pub rms: [Option<f32>; 2],
    pub key: f32,
    pub key_shift: f32,
    pub clash: f32,
    pub groove: f32,
    pub drop_cut: bool,
    pub scratch_cut: bool,
    pub spinback: bool,
    pub loop_out: bool,
    /// Stems are aligned on both decks, so a looped-out strip-down is a
    /// strictly safer handoff than sharing the full outgoing spectrum.
    pub stem_pair: bool,
    pub fx_decision: policy::Decision,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(levels: [f32; 2], master_scale: f32) -> f32 {
        let a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            64,
            0.9,
            0.2 * master_scale,
        );
        let b = crate::tests::track(
            2,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Intro,
            64,
            0.9,
            0.2 * master_scale,
        );
        let ctx = PlanContext {
            outgoing: &a,
            incoming: &b,
            cues_out: &[],
            cues_in: &[],
            offset_a: Default::default(),
            offset_b: Default::default(),
        };
        Evidence {
            start: 96.,
            end: 128.,
            bin: 0.,
            n: 16.,
            mode: TransitionMode::BeatBlend,
            explicit_out: false,
            phrases: [1.; 4],
            voices: [0.1; 2],
            rms: levels.map(|r| Some(r * master_scale)),
            key: 1.,
            key_shift: 0.,
            clash: 0.,
            groove: 1.,
            drop_cut: false,
            scratch_cut: false,
            spinback: false,
            loop_out: false,
            stem_pair: false,
            fx_decision: policy::Decision {
                technique: Technique::DryCut,
                confidence: 1.,
            },
        }
        .score(&ctx, &PlannerOptions::default())
        .unwrap()
    }

    #[test]
    fn equally_quiet_windows_rank_below_a_pair_with_one_strong_source() {
        let quiet = score([0.05, 0.05], 1.);
        assert!(score([0.05, 0.2], 1.) > quiet + 0.1);
        assert!(score([0.2, 0.2], 1.) > quiet + 0.1);
        assert!((score([0.05, 0.05], 0.25) - quiet).abs() < 1e-6);
        assert!(score([0.0001, 0.0001], 1.) <= quiet);
    }
}
impl Evidence {
    pub fn score(self, ctx: &PlanContext<'_>, options: &PlannerOptions) -> Option<f32> {
        let Self {
            start,
            end,
            bin,
            n,
            mode,
            explicit_out,
            phrases: [out_phrase, in_phrase, start_phrase, end_phrase],
            voices: [vocal_a, vocal_b],
            rms: [rms_a, rms_b],
            key,
            key_shift,
            clash,
            groove,
            drop_cut,
            scratch_cut,
            spinback,
            loop_out,
            stem_pair,
            fx_decision,
        } = self;
        let (a, b) = (ctx.outgoing, ctx.incoming);
        let (sa, sb) = (section(a, end - 0.001), section(b, bin + 0.001));
        let blend = mode == TransitionMode::BeatBlend;
        let loop_roll = mode == TransitionMode::LoopRoll;
        let structural = matches!(
            section(a, end - 0.001),
            mixless_protocol::SectionLabel::Outro
                | mixless_protocol::SectionLabel::Break
                | mixless_protocol::SectionLabel::Drop
                | mixless_protocol::SectionLabel::Chorus
        );
        let recovery_overlap = !drop_cut
            && (crate::recovery::contains(a, start, end)
                || (matches!(
                    section(a, start + 0.01),
                    mixless_protocol::SectionLabel::Break
                        | mixless_protocol::SectionLabel::Breakdown
                        | mixless_protocol::SectionLabel::BuildUp
                ) && a
                    .sections
                    .iter()
                    .filter(|s| s.start_sec < end && s.end_sec > start)
                    .all(|s| crate::drops::recovery(s.label))
                    && matches!(
                        sb,
                        mixless_protocol::SectionLabel::Intro
                            | mixless_protocol::SectionLabel::BuildUp
                            | mixless_protocol::SectionLabel::Break
                            | mixless_protocol::SectionLabel::Breakdown
                    )));
        let skipped_major = crate::drops::skipped(b, bin);
        let extra_peaks_skipped = crate::drops::peaks(b)
            .iter()
            .filter(|p| p.1 <= bin + 0.05)
            .count()
            .saturating_sub(skipped_major);
        let late_entry_excess = (bin / b.duration_sec.max(1.) - 0.45).max(0.);
        let position = (if recovery_overlap { 0.12 } else { 0. })
            - 0.03 * bin / b.duration_sec.max(1.)
            - 0.14 * late_entry_excess
            // Each major peak skipped by a late entry is music never heard;
            // earlier lighter choruses/drops skipped past the intro also count.
            - 0.08 * skipped_major as f32
            - 0.035 * extra_peaks_skipped as f32
            - if explicit_out {
                0.
            } else {
                crate::drops::penalty(a, end, options.outgoing_entry_sec)
                    + crate::drops::brief(a, end, options.outgoing_entry_sec)
            };
        // Phrase-compatible pairings are preferred even when BPM/key are equal.
        // The vocal rule is hard: a verse and a chorus with two foregrounds never
        // share the same overlap window.
        if n < 4.
            && sa == mixless_protocol::SectionLabel::Verse
            && sb == mixless_protocol::SectionLabel::Chorus
            && vocal_a > 0.45
            && vocal_b > 0.45
        {
            return None;
        }
        let structural_score = match (sa, sb) {
            (mixless_protocol::SectionLabel::Outro, mixless_protocol::SectionLabel::Intro)
            | (mixless_protocol::SectionLabel::Drop, mixless_protocol::SectionLabel::Intro)
            | (mixless_protocol::SectionLabel::BuildUp, mixless_protocol::SectionLabel::Drop)
            | (mixless_protocol::SectionLabel::Break, mixless_protocol::SectionLabel::Intro) => 1.0,
            (mixless_protocol::SectionLabel::Chorus, mixless_protocol::SectionLabel::Intro)
            | (mixless_protocol::SectionLabel::Breakdown, mixless_protocol::SectionLabel::Intro) => {
                0.85
            }
            (mixless_protocol::SectionLabel::Unknown, _)
            | (_, mixless_protocol::SectionLabel::Unknown) => 0.55,
            _ => 0.35,
        };
        let quality = if blend {
            0.57 + 0.10 * key + 0.10 * structural_score - 0.10 * clash
        } else if loop_roll {
            0.42 + 0.08 * structural_score + 0.05 * (1. - vocal_a.min(vocal_b))
        } else {
            let active_drop_cut = drop_cut
                && (options.live_moves == crate::LiveMoves::Active
                    || options.strategy == Some(S::DropCut));
            0.35 + 0.10 * structural_score
                + 0.02 * fx_decision.confidence
                + 0.08 * (1. - vocal_a.min(vocal_b))
                + if active_drop_cut {
                    0.20
                } else if drop_cut {
                    0.10
                } else {
                    0.
                }
                + if spinback { 0.06 } else { 0. }
                // A handoff that has passed every safety gate as a real
                // overlap is smoother than a dry boundary cut at the same
                // place. Performance cuts carry their own accent reward.
                + if n >= 2. && !drop_cut && !spinback && !scratch_cut {
                    0.05 * (1. - (-n / 4.).exp())
                } else if n < 2. && !drop_cut && !spinback && !scratch_cut {
                    -0.16
                } else {
                    0.
                }
        };
        let phrase = if blend {
            (out_phrase + in_phrase + start_phrase + end_phrase) / 4.
        } else {
            (out_phrase + in_phrase) / 2.
        };
        let energy = crate::energy::balance([rms_a, rms_b]);
        let quiet_pair = if drop_cut {
            0.
        } else {
            crate::energy::weakness(a, rms_a).min(crate::energy::weakness(b, rms_b))
        };
        // A fading outgoing tail followed by an incoming track already at full
        // level is an energy jump with no build to earn it. A cut that lands
        // on an incoming drop, or a transport accent into one, has its build;
        // every other handoff should meet the incoming track at a comparable
        // intensity, so prefer an earlier or quieter entry.
        let into_drop = drop_cut
            || spinback
            || crate::drops::peaks(b)
                .iter()
                .any(|p| (p.0 - bin).abs() < 0.08);
        let surge = if blend || into_drop {
            0.
        } else {
            let ga = crate::grid::Grid(a);
            let earlier = crate::musical::average_rms(
                a,
                ga.sec((ga.beat(end) - 4. * ga.meter()).max(0.)),
                ga.sec((ga.beat(end) - 2. * ga.meter()).max(0.)),
            );
            let falling = rms_a
                .zip(earlier)
                .is_some_and(|(late, early)| late < early * 0.6);
            if falling {
                crate::energy::weakness(a, rms_a) * (1. - crate::energy::weakness(b, rms_b))
            } else {
                0.
            }
        };
        let kick = match (feature(a, end - 0.01), feature(b, bin + 0.01)) {
            (Some(a), Some(b)) => 1. - (a.kick_salience - b.kick_salience).abs(),
            _ => 0.5,
        };
        // A short bridge is a fallback. A complete, compatible recovery overlap
        // earns useful duration even while preserving a vocal foreground.
        let length_fit = if blend {
            // Progressive instrumental Outro/Break -> Intro overlaps earn room
            // up to 32–64 bars; vocal-bearing or compact arrangements peak at an
            // 8–16 bar club sweet spot instead of dragging two songs together.
            let progressive_bed = vocal_a.max(vocal_b) < 0.35
                && matches!(
                    sb,
                    mixless_protocol::SectionLabel::Intro
                        | mixless_protocol::SectionLabel::Break
                        | mixless_protocol::SectionLabel::Breakdown
                );
            let max_natural = (a.bars.len().min(b.bars.len()) as f32 * 0.5).max(16.);
            if progressive_bed && n <= max_natural {
                blend_duration_reward(n, key, clash)
            } else {
                let sweet_bars = if progressive_bed {
                    n.min(max_natural)
                } else {
                    n.min(16.)
                };
                let excess = (n - sweet_bars).max(0.);
                blend_duration_reward(sweet_bars, key, clash) - 0.0025 * excess
            }
        } else if loop_roll {
            0.08 * (1. - (-n / 16.).exp()) * (0.6 + 0.4 * key)
        } else if recovery_overlap && !drop_cut && !scratch_cut && n >= 4. {
            0.10 * (1. - (-n / 16.).exp())
        } else {
            0.
        };
        // Straight-vs-triplet rhythmic clashes hurt whole-track blends more than
        // stem pairs (where drums can swap cleanly instead of overlapping).
        let groove_penalty = if blend || loop_roll {
            let weight = if stem_pair { 0.03 } else { 0.08 };
            (1.0 - groove.clamp(0.0, 1.0)) * weight
        } else {
            0.0
        };
        // Cool down repeating a headline accent or loop move back-to-back;
        // consecutive clean blends are normal DJ craft and never penalized.
        let history_delta = if options.strategy.is_none() && !options.recent_strategies.is_empty() {
            let last = options.recent_strategies.last().copied();
            let is_accent = drop_cut || spinback || scratch_cut;
            let last_was_accent = matches!(
                last,
                Some(S::DropCut | S::Spinback | S::TapeStop | S::BuildRoll | S::ScratchCut)
            );
            let is_loop = loop_out || loop_roll;
            let last_was_loop = matches!(last, Some(S::LoopOut | S::LoopConstruct));
            if is_accent && last_was_accent {
                -0.06
            } else if is_loop && last_was_loop {
                -0.04
            } else {
                0.0
            }
        } else {
            0.0
        };
        let drop_cost = if drop_cut {
            crate::energy::drop::cost(a, b, end, bin)?
        } else {
            0.
        };
        let score = ((quality
            - drop_cost
            + position
            + phrase * 0.12
            + energy * 0.05
            + kick * 0.03
            + length_fit
            + history_delta
            - groove_penalty
            // Price a verified exact correction within the key term. Even
            // at two semitones its cost stays below the neighbour discount.
            - crate::score::shift_cost(key_shift) * if key == 1. { 0.10 } else { 1. }
            - quiet_pair * 0.25
            - surge * 0.15
            - if n < 2. {
                0.35 * crate::energy::unearned_rise(a, b, end, bin)
            } else {
                0.
            }
            - crate::energy::contrast_cost(a, b, end, bin)
            + if structural { 0.03 } else { 0. })
            / 1.4)
            .clamp(0., 1.);
        Some(score)
    }
}

/// Nominal upper bound, replaced by the fitted audible duration for part mixes.
pub(super) fn blend_duration_reward(bars: f32, key: f32, clash: f32) -> f32 {
    let compatibility = (0.55 + 0.45 * key) * (1. - clash * 0.5);
    0.24 * (1. - (-bars / 20.).exp()) * compatibility
}
