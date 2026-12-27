"""Fixed-weight transition scores, coverage and paired regression checks."""
from collections import Counter
from math import sqrt
from statistics import mean
import re

from . import content, drop, originals, output, progression, seam
from .signal import Plan, Track

AXES = ('spectral_naturalness', 'level_continuity', 'output_naturalness',
        'progression_match', 'transition_quality')
CONTENT_AXES = ('content_fit', 'quality_before_content', 'sound_quality')


def _score_row(pcm, pair, data, tracks, incoming, sources):
    source_aware = incoming is not None
    plan = Plan(data, sources if source_aware or data.get('six_stem_mix') else tracks)
    original = output.measure(pcm['profile'], pcm['overlap_seconds'])
    audio = original
    if source_aware:
        timing = seam.timing(plan, pair['handoff'])
        # The original v4 loss uses the complete interval only. A single
        # known boundary is still useful for the independent review.
        complete = timing and None not in timing[0]
        gains = originals.deck_gains(plan, pcm['profile']) if complete else None
        audio = output.measure(pcm['profile'], pcm['overlap_seconds'],
                               source_aware=True, timing=timing if complete else None,
                               gains=gains)
    landing = drop.measure(plan, pcm['profile']) if source_aware else pair.get('drop_landing')
    match = progression.measure(plan, pair, tracks, source_aware=source_aware, landing_fit=landing)
    # These checks need separated material. Keep measured exposure and missing
    # time visible even for an otherwise smooth mix or a transition with FX.
    harmony = pair['metrics']['tonal_roughness']
    integrity = pair['integrity']
    checks = pair['realism']['levels']['default']
    # The observer follows transposed, exposed notes. A short known fragment
    # cannot stand in for a whole chord progression.
    known, eligible = harmony['observed_seconds'], harmony['eligible_seconds']
    harmonic_fit = (round(100 * (1 - harmony['mean']), 2)
                    if harmony['mean'] is not None and known > 0 and known >= .8 * eligible else None)
    row = {
        'index': pcm['index'], 'pair': pcm['pair'],
        'incoming_start': pcm['incoming_start'], 'overlap_seconds': pcm['overlap_seconds'],
        'spectral_naturalness': audio.get('spectral_naturalness', {}).get('score'),
        'level_continuity': audio.get('level_continuity', {}).get('score'),
        'output_naturalness': audio['score'],
        'progression_match': match['score'],
        'transition_quality': None,
        'output': audio, 'progression': match,
        **({'unadjusted_output': original} if source_aware else {}),
        **({'drop_landing': landing} if landing is not None else {}),
        'source_controls': pcm['profile']['source'],
        'review': {
            'deviating': checks['deviating'], 'unknown': checks['unknown'],
            'local_harmony_fit': harmonic_fit,
            'harmony_observed_seconds': round(harmony['observed_seconds'], 3),
            'harmony_eligible_seconds': round(harmony['eligible_seconds'], 3),
            'roughness_above_0_4_seconds': round(harmony['above_seconds']['0.4'], 3)
            if harmony['observed_seconds'] else None,
            'vocal_phrase_damage': integrity.get('vocal_phrase_damage'),
        },
    }
    if source_aware:
        row['seam'] = seam.measure(plan, incoming, pair, pcm, audio, timing)
    if audio['score'] is not None and match['score'] is not None:
        row['transition_quality'] = round(.6 * audio['score'] + .4 * match['score'], 2)
    if source_aware:
        fit = content.measure(plan, pair, tracks)
        old = row['transition_quality']
        sound = (.75 * old + .25 * fit['score']
                 if old is not None and fit['score'] is not None else None)
        # Clean sound is not evidence of a mix. Hard cuts and a beat-late B keep
        # their sound score, so the observer's mixing evidence gates the total.
        if 'mixing' not in pair:
            raise ValueError('Rerun evaluate-automix to include mixing evidence')
        mixing = {k: pair['mixing'].get(k) for k in ('status', 'score', 'kind', 'shared_beats')}
        row.update(content=fit, content_fit=fit['score'], quality_before_content=old,
                   sound_quality=round(sound, 2) if sound is not None else None, mixing=mixing,
                   transition_quality=round(sqrt(sound * mixing['score']), 2)
                   if sound is not None and mixing['score'] is not None else None)
    return row


def summarize(rows):
    result = {}
    if any('seam' in r for r in rows):
        if not all('seam' in r for r in rows):
            raise ValueError('Re-score all inputs to include seam review')
        result['seam'] = seam.summarize(rows)
    with_content = any('content' in r for r in rows)
    if with_content:
        if not all('content' in r for r in rows):
            raise ValueError('Re-score all inputs to include musical content')
        result['tonal_status'] = dict(Counter(r['content'].get('tonal_status', 'unknown') for r in rows))
        result['partial_content'] = dict(Counter(key for r in rows if r['content']['status'] == 'partial'
                                                 for key in r['content']['unknown']))
    for key in AXES + (CONTENT_AXES if with_content else ()):
        known = [r for r in rows if r[key] is not None]
        values = [r[key] for r in known]
        worst = min(known, key=lambda r: r[key], default=None)
        missing = len(rows) - len(known)
        result[key] = {
            'mean': round(mean(values), 2) if values else None,
            'p10': round(output.percentile(values, .1), 2) if values else None,
            'minimum': worst[key] if worst else None,
            'worst_pair': worst['pair'] if worst else None,
            'worst_index': worst['index'] if worst else None,
            'worst_set': worst.get('set') if worst else None,
            'scored': len(values), 'total': len(rows),
            'bounds': [round((sum(values) + missing * fill) / len(rows), 2)
                       for fill in (0, 100)] if rows else None,
        }
    for key in ('spectral_naturalness', 'level_continuity'):
        details = [r['output'].get(key, {}) for r in rows]
        for field in (('anomaly_seconds',) if key == 'spectral_naturalness' else
                      ('anomaly_seconds', 'dip_seconds', 'surge_seconds', 'silent_seconds')):
            times = [d[field] for d in details if field in d]
            result[key][field] = round(sum(times), 3) if times else None
    if any('unadjusted_output' in r for r in rows):
        refs = [r['output'].get('attribution', {}) for r in rows]
        result['source_attribution'] = {
            'total': len(rows),
            'heard_boundaries': sum(r.get('heard_window_sec') is not None for r in refs),
            'compared': sum(r.get('supported_windows', 0) > 0 for r in refs),
            'supported_windows': sum(r.get('supported_windows', 0) for r in refs),
            'total_windows': sum(r.get('total_windows', 0) for r in refs),
        }
    details = ('output', 'progression', 'content', 'mixing') if with_content else ('output', 'progression')
    result['missing'] = dict(Counter(r[key]['status'] for r in rows for key in details
                                     if r[key]['score'] is None))
    return result


def corpus(reports):
    """Pool occurrences, never an unweighted mean of different-sized sets."""
    rows, sets, versions, seen = [], {}, set(), set()
    for name, report in reports:
        item = report.get('quality')
        if not item or not item['transitions']:
            raise ValueError(f'{name} requires a scored PCM v3 or v4 report')
        versions.add((report['version'], report['legacy_benchmark']['observer_version'],
                      report['pcm_summary']['pcm_version']))
        identity = (item['analyses_sha256'], item['plans_sha256'])
        if name in sets or identity in seen:
            raise ValueError(f'Duplicate set or render inputs for {name}')
        seen.add(identity)
        sets[name] = {k: item[k] for k in ('summary', 'analyses_sha256', 'plans_sha256')}
        if 'source_blake3' in item:
            sets[name].update(source_blake3=item['source_blake3'],
                              source_hashes_checked=item['source_hashes_checked'])
        rows.extend(dict(row, set=name) for row in item['transitions'])
    if len(versions) != 1:
        raise ValueError('Supply reports with matching observer, score and PCM versions')
    score, observer, pcm = versions.pop()
    return {'version': score, 'observer_version': observer, 'pcm_version': pcm,
            'summary': summarize(rows), 'sets': sets, 'transitions': rows}


def evaluate(pcm, plans, analyses, pairs):
    if not pcm or pcm.get('version') not in (3, 4):
        return None
    if not len(plans) == len(pcm['transitions']) == len(pairs):
        raise ValueError('Plan, observer and PCM counts differ')
    source_aware = pcm['version'] == 4
    hashes = pcm.get('source_blake3')
    if source_aware and (not isinstance(hashes, list) or len(hashes) != len(plans) + 1
                         or not all(isinstance(x, str) and re.fullmatch(r'blake3-[a-f0-9]{64}', x)
                                    for x in hashes)):
        raise ValueError('Expected source content hashes in playback order')
    tracks = {a['track_id']: progression.Arrangement(a) for a in analyses}
    if len(tracks) != len(analyses):
        raise ValueError('Expected one reference analysis per track')
    lookup = {a['track_id']: a for a in analyses}
    rows = []
    sources = {}
    for i, (t, pair, plan) in enumerate(zip(pcm['transitions'], pairs, plans)):
        if (t['index'] != i or t['pair'] != pair['pair'] or t['pair'] != plan['summary']['pair']
                or not all(tid in tracks for tid in t['pair'])):
            raise ValueError(f'Unmatched transition at index {i}')
        if source_aware and t['pair'] != [a['track_id'] for a in analyses[i:i + 2]]:
            raise ValueError('Originals require playback-ordered analyses')
        if source_aware or plan.get('six_stem_mix'):
            # Reuse B when it becomes A without retaining an entire set of stem frames.
            sources = {tid: sources.get(tid) or _source(lookup[tid]) for tid in t['pair']}
        rows.append(_score_row(t, pair, plan, tracks, analyses[i + 1] if source_aware else None, sources))
    return {'summary': summarize(rows), 'transitions': rows,
            **({'source_blake3': hashes, 'source_hashes_checked': pcm.get('source_hashes_checked', False)}
               if source_aware else {}),
            'analyses_sha256': pcm['analyses_sha256'], 'plans_sha256': pcm['plans_sha256']}


def _source(analysis):
    if (not (analysis.get('stems') or {}).get('frames') or 'duration_sec' not in analysis
            or 'beats' not in (analysis.get('tempo') or {})):
        return None
    return Track(analysis)


def compare(before, after, tolerance, *, pair_tolerance=None):
    if not before or not after:
        raise ValueError('Both reports require PCM v3 or v4 for transition comparison')
    pair_limit = max(tolerance, 5.5) if pair_tolerance is None else pair_tolerance
    left, right = before['transitions'], after['transitions']
    if before['summary'].get('seam', {}).get('version') != after['summary'].get('seam', {}).get('version'):
        raise ValueError('Re-score with matching seam review versions')
    if before.get('source_blake3') != after.get('source_blake3'):
        raise ValueError('Use identical source recordings for comparison')
    if (before.get('reference_sha256', before['analyses_sha256'])
            != after.get('reference_sha256', after['analyses_sha256'])
            or [(r['index'], r['pair']) for r in left] != [(r['index'], r['pair']) for r in right]):
        raise ValueError('Use the same reference analysis and ordered pairs for both renders')
    flags = []
    if ('content_fit' in before['summary']) != ('content_fit' in after['summary']):
        raise ValueError('Re-score with matching musical content versions')
    if 'content_fit' in before['summary']:
        for old, new in zip(left, right):
            lost = set(new['content'].get('unknown', [])) - set(old['content'].get('unknown', []))
            if lost:
                flags.append(f"content_fit index {old['index']} {old['pair']} lost {sorted(lost)}")
    for key in AXES + (CONTENT_AXES if 'content_fit' in before['summary'] else ()):
        a, b = before['summary'][key], after['summary'][key]
        if not a['scored'] or not b['scored']:
            flags.append(f'{key} unavailable')
        for field, limit in (('mean', tolerance), ('p10', tolerance), ('minimum', pair_limit)):
            if a[field] is not None and b[field] is not None and b[field] < a[field] - limit:
                flags.append(f"{key} {field} dropped {a[field]:.2f} -> {b[field]:.2f}")
        for old, new in zip(left, right):
            if old[key] is not None and (new[key] is None or new[key] < old[key] - pair_limit):
                flags.append(f"{key} index {old['index']} {old['pair']} {old[key]} -> {new[key]}")
    return flags
