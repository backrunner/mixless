"""Natural-listening perceptual & Live-DJ craft benchmark built atop automix_eval.

Combines:
1. Existing observer v9 + realism v4 metrics. The fault score keeps its realism v3
   meaning and anchors musical integrity; the mixing score is a separate axis.
2. Rendered-PCM psychoacoustic measurements produced by `perceptual-bench`
   (K-weighted momentary/short-term LUFS continuity, 7-band spectral balance &
   mud/vocal masking, PCM anti-flam coherence & punch retention, control-to-audio
   acoustic timing lag, FX tail smoothness, and limiter transparency).
3. Live-DJ musicality & set-flow diagnostics (heard blend/bridge rate vs tail
   play-outs, technique variety/anti-repetition, transposition naturalness vs
   published real-DJ practice, and set energy arc + artist separation).

Every sub-metric and coverage flag is reported verbatim alongside axis summaries
so improvements in one axis can never conceal a regression in another.
"""
from collections import Counter
import math
from . import quality, seam

VERSION = 6


def _clamp01(value):
    return max(0.0, min(1.0, float(value)))


def _score_below(value, good, bad):
    """Map metric where <= good earns 1.0 and >= bad earns 0.0."""
    if value <= good:
        return 1.0
    if value >= bad:
        return 0.0
    return 1.0 - (value - good) / (bad - good)


def _score_above(value, bad, good):
    """Map metric where >= good earns 1.0 and <= bad earns 0.0."""
    if value >= good:
        return 1.0
    if value <= bad:
        return 0.0
    return (value - bad) / (good - bad)


def _mean(values):
    clean = [v for v in values if v is not None and math.isfinite(v)]
    return sum(clean) / len(clean) if clean else None


def _strategy_family(plan):
    summary = plan.get('summary') or {}
    strategy = (summary.get('strategy') or 'unknown').lower()
    length = summary.get('length_bars') or 0
    has_fx = plan.get('send_fx') is not None
    has_loop = bool((plan.get('lanes') or {}).get('loop_a') or (plan.get('lanes') or {}).get('loop_b'))
    if plan.get('drum_build'):
        return 'loop_mix'
    if strategy in ('spinback', 'tape_stop', 'tapestop', 'build_roll', 'buildroll', 'scratch_cut', 'scratchcut', 'drop_cut', 'dropcut'):
        return 'accent_cut'
    if strategy in ('loop_out', 'loopout', 'loop_construct', 'loopconstruct') or has_loop:
        return 'loop_mix'
    if strategy in ('vocal_ride', 'vocalride'):
        return 'vocal_ride'
    if strategy in ('echo_out', 'echoout', 'filter_sweep', 'filtersweep') or (has_fx and length <= 16):
        return 'fx_bridge'
    if strategy in ('stem_swap', 'stemswap'):
        return 'stem_blend'
    if strategy in ('phrase_blend', 'phraseblend', 'bass_swap', 'bassswap', 'break_to_intro', 'breaktointro', 'energy_hold', 'energyhold'):
        return 'beat_blend'
    if strategy in ('dry_cut', 'drycut'):
        return 'dry_cut'
    return strategy


def _track_energy_proxy(analysis):
    """Comparable per-track active energy proxy in dB (prefers active bar RMS)."""
    bars = analysis.get('bars') or []
    rms = sorted(b['rms'] for b in bars if b.get('rms', 0.0) > 0.001)
    if not rms:
        return -40.0
    p75 = rms[int((len(rms) - 1) * 0.75)]
    return 20.0 * math.log10(max(p75, 1e-6))


def evaluate_pcm_transition(pcm):
    """Score one rendered-PCM transition across smoothness and precision."""
    loud = pcm['loudness']
    spec = pcm['spectrum']
    tr = pcm['transients']
    dyn = pcm['dynamics']
    lag = pcm.get('timing', {}).get('control_audio_lag_ms')

    # Axis 1: Audio Smoothness & Continuity (rendered PCM)
    step_s = _score_below(loud['excess_step_lu'], 0.6, 4.5)
    dip_s = _score_below(loud['loudness_dip_lu'], 1.0, 6.0)
    surge_s = _score_below(loud['loudness_surge_lu'], 1.2, 5.5)
    seam_s = _score_below(spec['seam_spectral_jump_db'], 2.5, 11.0)
    low_s = _score_below(spec['low_doubling_db'], 1.5, 6.5)
    mud_s = _score_below(spec['mud_buildup_db'], 1.5, 6.5)
    mask_s = _score_below(spec['vocal_masking_db'], 1.5, 6.5)
    lim_s = _score_below(dyn['limiter_gr_max_db'], 0.5, 5.0)
    tp_s = _score_below(loud['true_peak_dbtp'], -1.0, 0.0)

    smoothness = 100.0 * (
        0.18 * step_s
        + 0.16 * dip_s
        + 0.12 * surge_s
        + 0.16 * seam_s
        + 0.12 * low_s
        + 0.10 * mud_s
        + 0.08 * mask_s
        + 0.05 * lim_s
        + 0.03 * tp_s
    )

    # Axis 2: Beat Precision & Punch (rendered PCM)
    precision_parts = []
    if tr['overlap_beats'] >= 3:
        flam_s = _score_below(tr['flam_excess'], 0.04, 0.30)
        width_s = _score_below(tr['width_excess_ms'], 2.0, 14.0)
        punch_s = _score_below(tr['punch_loss_db'], 0.5, 4.0)
        precision_parts.append((0.40, flam_s))
        precision_parts.append((0.30, width_s))
        precision_parts.append((0.30, punch_s))
    if lag is not None:
        lag_s = _score_below(abs(lag), 20.0, 140.0)
        precision_parts.append((0.25, lag_s))

    if precision_parts:
        wsum = sum(w for w, _ in precision_parts)
        precision = 100.0 * sum(w * s for w, s in precision_parts) / wsum
    else:
        precision = None

    return {
        'index': pcm['index'],
        'pair': pcm['pair'],
        'audio_smoothness': round(smoothness, 2),
        'beat_precision_and_punch': round(precision, 2) if precision is not None else None,
        'continuity': pcm.get('continuity'),
        'components': {
            'excess_step_lu': round(loud['excess_step_lu'], 3),
            'loudness_dip_lu': round(loud['loudness_dip_lu'], 3),
            'loudness_surge_lu': round(loud['loudness_surge_lu'], 3),
            'seam_spectral_jump_db': round(spec['seam_spectral_jump_db'], 3),
            'low_doubling_db': round(spec['low_doubling_db'], 3),
            'mud_buildup_db': round(spec['mud_buildup_db'], 3),
            'vocal_masking_db': round(spec['vocal_masking_db'], 3),
            'flam_excess': round(tr['flam_excess'], 4),
            'width_excess_ms': round(tr['width_excess_ms'], 3),
            'punch_loss_db': round(tr['punch_loss_db'], 3),
            'control_audio_lag_ms': round(lag, 2) if lag is not None else None,
            'limiter_gr_max_db': round(dyn['limiter_gr_max_db'], 3),
            'true_peak_dbtp': round(loud['true_peak_dbtp'], 3),
            'tail_flatness': round(pcm['fx']['tail_flatness'], 4)
            if pcm.get('fx', {}).get('tail_flatness') is not None
            else None,
        },
    }


def evaluate_live_craft(eval_run, plans, analyses, metadata=None):
    """Evaluate smooth Live-DJ mixing craft without penalizing consistent smooth blends."""
    n = len(plans)
    if n == 0:
        return {'live_dj_craft': None, 'details': {}}

    realism = eval_run['realism']
    overlap = realism.get('overlap') or {}
    pairs = eval_run.get('pairs') or []

    # 1. Smooth, purposeful mixing vs tail play-outs / abrupt cuts.
    # Consistent smooth beat/stem blends are never penalized; zero-overlap accent
    # tricks (spinback/scratch cuts) do not earn smooth-blend credit on their own.
    playouts = overlap.get('played_out_pairs', overlap.get('played_out', 0))
    playout_rate = playouts / n
    heard_4bar = overlap.get('heard_blend_pairs', overlap.get('at_least_four_heard_bars', 0))
    purposeful = 0
    families = []
    for i, plan in enumerate(plans):
        fam = _strategy_family(plan)
        families.append(fam)
        summary = plan.get('summary') or {}
        length = summary.get('length_bars') or 0
        pair = pairs[i] if i < len(pairs) else {}
        handoff = pair.get('handoff') or {}
        heard_sec = (handoff.get('overlap') or {}).get('seconds_lower') or 0.0
        if (heard_sec >= 4.0
                or (length >= 4 and fam not in ('dry_cut', 'accent_cut'))
                or (fam in ('fx_bridge', 'loop_mix', 'vocal_ride') and (heard_sec >= 2.0 or length >= 2))):
            purposeful += 1
    purposeful_rate = purposeful / n
    heard_4bar_rate = heard_4bar / n

    # 2. Technique descriptors (retained as telemetry; never used to force trick variety)
    counts = Counter(families)
    if len(counts) > 1:
        entropy = -sum((c / n) * math.log2(c / n) for c in counts.values())
    else:
        entropy = 0.0
    repeats = sum(1 for a, b in zip(families, families[1:]) if a == b)
    repeat_rate = repeats / max(1, n - 1)

    # 3. Transposition restraint (discounting native key clashes demanded by the queue)
    dj_ref = realism.get('dj_reference') or {}
    tr_block = dj_ref.get('transposed')
    if isinstance(tr_block, dict):
        transposed = tr_block.get('share') or 0.0
    else:
        transposed = dj_ref.get('transposed_share') or 0.0
    clash_pairs = ((realism.get('queue') or {}).get('native_key_clash_pairs') or 0)
    clash_allowance = 0.5 * (clash_pairs / max(1, n + 1))
    transposition_s = _score_below(max(0.0, transposed - clash_allowance), 0.08, 0.45)

    # 4. Set-level energy flow & artist separation (scored only when AutoMix chose the order)
    reordered = str(eval_run.get('order') or '').strip().lower() == 'best'
    energies = [_track_energy_proxy(t) for t in analyses]
    if len(energies) >= 3:
        jumps = [abs(b - a) for a, b in zip(energies, energies[1:])]
        mean_jump = sum(jumps) / len(jumps)
        max_jump = max(jumps)
        flow_s = 0.6 * _score_below(mean_jump, 1.8, 5.5) + 0.4 * _score_below(max_jump, 4.0, 10.0)
    else:
        mean_jump, max_jump, flow_s = 0.0, 0.0, 1.0

    artist_repeats = 0
    if metadata and len(metadata) == len(analyses):
        artists = [(m.get('artist') or '').strip().lower() for m in metadata]
        for a, b in zip(artists, artists[1:]):
            if a and b and a == b:
                artist_repeats += 1
        artist_sep_s = _score_below(artist_repeats / max(1, len(artists) - 1), 0.0, 0.35)
    else:
        artist_sep_s = None

    anti_playout_s = _score_below(playout_rate, 0.0, 0.35)
    blend_s = 0.55 * _score_above(purposeful_rate, 0.3, 0.95) + 0.45 * _score_above(heard_4bar_rate, 0.25, 0.80)

    parts = [
        (0.42, anti_playout_s),
        (0.38, blend_s),
        (0.20, transposition_s),
    ]
    if reordered:
        parts.append((0.14, flow_s))
        if artist_sep_s is not None:
            parts.append((0.08, artist_sep_s))
    wsum = sum(w for w, _ in parts)
    craft_score = 100.0 * sum(w * s for w, s in parts) / wsum

    return {
        'live_dj_craft': round(craft_score, 2),
        'details': {
            'transitions': n,
            'order_evaluated': reordered,
            'playouts': playouts,
            'playout_rate': round(playout_rate, 4),
            'heard_4bar_rate': round(heard_4bar_rate, 4),
            'purposeful_mix_rate': round(purposeful_rate, 4),
            'family_counts': dict(counts),
            'technique_entropy_bits': round(entropy, 3),
            'consecutive_repeat_rate': round(repeat_rate, 3),
            'transposed_share': round(transposed, 4),
            'dj_reference_gap_pp': dj_ref.get('mean_gap_percentage_points'),
            'energy_mean_jump_db': round(mean_jump, 3),
            'energy_max_jump_db': round(max_jump, 3),
            'artist_consecutive_repeats': artist_repeats,
        },
    }


def evaluate_set_naturalness(eval_report, plans, analyses, pcm_report=None, metadata=None):
    """Build complete multi-axis Natural Listening & Live-DJ Realism report."""
    if len(eval_report['runs']) != 1:
        raise ValueError('Supply a single observer run matching the plans')
    run = eval_report['runs'][0]
    measured = quality.evaluate(pcm_report, plans, analyses, run['pairs'])
    realism = run['realism']
    realism_score = realism.get('score')

    # Axis 3: Musical & Harmonic Integrity (anchored to the observer's fault score, unchanged since realism v3)
    levels_default = realism['levels']['default']
    check_dev = levels_default.get('by_check') or {}
    scored = len(plans) - realism.get('unscored_transitions', 0)
    integrity_score = realism.get('fault_score')
    mix_score = realism.get('mix_score')

    # Axis 4: Live-DJ Craft & Set Flow
    craft = evaluate_live_craft(run, plans, analyses, metadata=metadata)

    # Axes 1 & 2: Rendered-PCM Audio Smoothness + Beat Precision & Punch
    pcm_transitions = []
    audio_smoothness = None
    beat_precision = None
    pcm_summary = None
    if pcm_report is not None:
        pcm_transitions = [evaluate_pcm_transition(t) for t in pcm_report['transitions']]
        audio_smoothness = _mean([t['audio_smoothness'] for t in pcm_transitions])
        beat_precision = _mean([t['beat_precision_and_punch'] for t in pcm_transitions])
        pcm_summary = {
            'pcm_version': pcm_report.get('version'),
            'true_peak_dbtp': round(pcm_report['true_peak_dbtp'], 3),
            'mean_excess_step_lu': _mean([t['components']['excess_step_lu'] for t in pcm_transitions]),
            'max_excess_step_lu': max((t['components']['excess_step_lu'] for t in pcm_transitions), default=0.0),
            'mean_loudness_dip_lu': _mean([t['components']['loudness_dip_lu'] for t in pcm_transitions]),
            'mean_seam_jump_db': _mean([t['components']['seam_spectral_jump_db'] for t in pcm_transitions]),
            'mean_low_doubling_db': _mean([t['components']['low_doubling_db'] for t in pcm_transitions]),
            'mean_mud_buildup_db': _mean([t['components']['mud_buildup_db'] for t in pcm_transitions]),
            'mean_flam_excess': _mean([t['components']['flam_excess'] for t in pcm_transitions]),
            'mean_width_excess_ms': _mean([t['components']['width_excess_ms'] for t in pcm_transitions]),
            'mean_punch_loss_db': _mean([t['components']['punch_loss_db'] for t in pcm_transitions]),
            'mean_abs_control_lag_ms': _mean(
                [abs(t['components']['control_audio_lag_ms']) for t in pcm_transitions if t['components']['control_audio_lag_ms'] is not None]
            ),
            'max_limiter_gr_db': max((t['components']['limiter_gr_max_db'] for t in pcm_transitions), default=0.0),
            'mean_tail_flatness': _mean([t['components']['tail_flatness'] for t in pcm_transitions]),
        }

    # A plan-only run cannot stand in for a measured composite. The four axes hear
    # tone, level and faults, so a mix whose bars never line up still sounds clean
    # to them. The mixing score gates them as it gates the fault score.
    weighted = [(0.30, audio_smoothness), (0.25, beat_precision),
                (0.25, integrity_score), (0.20, craft['live_dj_craft'])]
    composite = (round(math.sqrt(sum(w * s for w, s in weighted) * mix_score), 2)
                 if mix_score is not None and all(s is not None for _, s in weighted) else None)

    version = {3: 3, 4: VERSION}.get((pcm_report or {}).get('version'), 4)
    return {
        'version': version,
        'quality': measured,
        'axes': {
            **{key: measured['summary'][key]['mean'] if measured else None for key in quality.AXES},
            **{key: measured['summary'][key]['mean'] for key in quality.CONTENT_AXES
               if measured and key in measured['summary']},
            'audio_smoothness': round(audio_smoothness, 2) if audio_smoothness is not None else None,
            'beat_precision_and_punch': round(beat_precision, 2) if beat_precision is not None else None,
            'musical_integrity_v3': round(integrity_score, 2) if integrity_score is not None else None,
            'mix_score': round(mix_score, 2) if mix_score is not None else None,
            'live_dj_craft': craft['live_dj_craft'],
            'composite_naturalness': composite,
        },
        'legacy_benchmark': {
            'observer_version': eval_report['observer_version'],
            'realism_version': realism.get('version'),
            'realism_score': realism_score,
            'realism_fault_score': integrity_score,
            'realism_mix_score': mix_score,
            'realism_bounds': realism.get('score_bounds'),
            'unscored_transitions': realism.get('unscored_transitions'),
            'clean_default': levels_default.get('clean'),
            'deviating_default': levels_default.get('deviating'),
            'by_check_default': check_dev,
            'scored_transitions': scored,
            'dj_reference': realism.get('dj_reference'),
            'overlap': realism.get('overlap'),
        },
        'live_craft': craft['details'],
        'pcm_summary': pcm_summary,
        'pcm_transitions': pcm_transitions,
    }


def compare_reports(baseline, candidate, *, realism_tolerance=2.0, axis_tolerance=2.0, pair_tolerance=5.5, perf_ratio_limit=1.20, baseline_sec=None, candidate_sec=None):
    """Verify non-regression on legacy benchmarks, planner speed, and perceptual axes."""
    regressions = []
    improvements = []

    def versions(report):
        return (report.get('version'), report['legacy_benchmark'].get('observer_version'),
                report['legacy_benchmark'].get('realism_version'),
                (report.get('pcm_summary') or {}).get('pcm_version'))

    if versions(baseline) != versions(candidate):
        raise ValueError('Re-evaluate both reports with the same observer, realism and PCM versions')
    if baseline.get('quality') or candidate.get('quality'):
        regressions.extend(quality.compare(baseline.get('quality'), candidate.get('quality'),
                                           axis_tolerance, pair_tolerance=pair_tolerance))

    b_real = baseline['legacy_benchmark'].get('realism_score')
    c_real = candidate['legacy_benchmark'].get('realism_score')
    if b_real is not None and c_real is not None:
        delta = c_real - b_real
        if delta < -realism_tolerance:
            regressions.append(f'legacy realism_score dropped {b_real:.2f} -> {c_real:.2f} ({delta:+.2f})')
        elif delta > 1.0:
            improvements.append(f'legacy realism_score improved {b_real:.2f} -> {c_real:.2f} ({delta:+.2f})')

    b_dev = baseline['legacy_benchmark'].get('deviating_default') or 0
    c_dev = candidate['legacy_benchmark'].get('deviating_default') or 0
    if c_dev > b_dev + 1:
        regressions.append(f'default deviating transitions grew {b_dev} -> {c_dev}')

    for axis in (*quality.AXES, *quality.CONTENT_AXES, 'audio_smoothness', 'beat_precision_and_punch',
                 'musical_integrity_v3', 'mix_score', 'live_dj_craft', 'composite_naturalness'):
        bv = baseline['axes'].get(axis)
        cv = candidate['axes'].get(axis)
        if bv is not None and cv is not None:
            delta = cv - bv
            if delta < -axis_tolerance:
                regressions.append(f'axis {axis} regressed {bv:.2f} -> {cv:.2f} ({delta:+.2f})')
            elif delta > 1.0:
                improvements.append(f'axis {axis} improved {bv:.2f} -> {cv:.2f} ({delta:+.2f})')

    perf = None
    if baseline_sec is not None and candidate_sec is not None and baseline_sec > 0:
        ratio = candidate_sec / baseline_sec
        perf = {'baseline_seconds': round(baseline_sec, 3), 'candidate_seconds': round(candidate_sec, 3), 'ratio': round(ratio, 3)}
        if ratio > perf_ratio_limit:
            regressions.append(f'planner runtime regressed {baseline_sec:.2f}s -> {candidate_sec:.2f}s ({ratio:.2f}x)')
        elif ratio < 0.92:
            improvements.append(f'planner runtime faster {baseline_sec:.2f}s -> {candidate_sec:.2f}s ({ratio:.2f}x)')

    complete = all(r.get('quality') and r['quality']['transitions']
                   and not r['quality']['summary']['missing']
                   and not r['quality']['summary'].get('partial_content') for r in (baseline, candidate))
    return {
        'passed_non_regression': not regressions and complete,
        **({'seam_changes': seam.compare(baseline['quality'], candidate['quality'])}
           if baseline.get('quality') and 'seam' in baseline['quality']['summary'] else {}),
        'incomplete_evidence': not complete,
        'regressions': regressions,
        'improvements': improvements,
        'planner_perf': perf,
        'deltas': {
            axis: round(candidate['axes'][axis] - baseline['axes'][axis], 2)
            for axis in baseline['axes']
            if baseline['axes'].get(axis) is not None and candidate['axes'].get(axis) is not None
        },
    }
