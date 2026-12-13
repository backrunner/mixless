"""Fixed-weight transition scores, coverage and paired regression checks."""
from collections import Counter
from statistics import mean

from . import output, progression
from .signal import Plan

AXES = ('spectral_naturalness', 'level_continuity', 'output_naturalness',
        'progression_match', 'transition_quality')


def _score_row(pcm, pair, data, tracks):
    audio = output.measure(pcm['profile'], pcm['overlap_seconds'])
    match = progression.measure(Plan(data, tracks), pair, tracks)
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
    if audio['score'] is not None and match['score'] is not None:
        row['transition_quality'] = round(.6 * audio['score'] + .4 * match['score'], 2)
    return row


def summarize(rows):
    result = {}
    for key in AXES:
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
    result['missing'] = dict(Counter(detail['status'] for r in rows
                                     for detail in (r['output'], r['progression'])
                                     if detail['score'] is None))
    return result


def corpus(reports):
    """Pool occurrences, never an unweighted mean of different-sized sets."""
    rows, sets, versions, seen = [], {}, set(), set()
    for name, report in reports:
        item = report.get('quality')
        if not item or not item['transitions']:
            raise ValueError(f'{name} requires a scored PCM v3 report')
        versions.add((report['version'], report['legacy_benchmark']['observer_version'],
                      report['pcm_summary']['pcm_version']))
        identity = (item['analyses_sha256'], item['plans_sha256'])
        if name in sets or identity in seen:
            raise ValueError(f'Duplicate set or render inputs for {name}')
        seen.add(identity)
        sets[name] = {k: item[k] for k in ('summary', 'analyses_sha256', 'plans_sha256')}
        rows.extend(dict(row, set=name) for row in item['transitions'])
    if len(versions) != 1:
        raise ValueError('Supply reports with matching observer, score and PCM versions')
    score, observer, pcm = versions.pop()
    return {'version': score, 'observer_version': observer, 'pcm_version': pcm,
            'summary': summarize(rows), 'sets': sets, 'transitions': rows}


def evaluate(pcm, plans, analyses, pairs):
    if not pcm or pcm.get('version') != 3:
        return None
    if not len(plans) == len(pcm['transitions']) == len(pairs):
        raise ValueError('Plan, observer and PCM counts differ')
    tracks = {a['track_id']: progression.Arrangement(a) for a in analyses}
    if len(tracks) != len(analyses):
        raise ValueError('Expected one reference analysis per track')
    rows = []
    for i, (t, pair, plan) in enumerate(zip(pcm['transitions'], pairs, plans)):
        if (t['index'] != i or t['pair'] != pair['pair'] or t['pair'] != plan['summary']['pair']
                or not all(tid in tracks for tid in t['pair'])):
            raise ValueError(f'Unmatched transition at index {i}')
        rows.append(_score_row(t, pair, plan, tracks))
    return {'summary': summarize(rows), 'transitions': rows,
            'analyses_sha256': pcm['analyses_sha256'], 'plans_sha256': pcm['plans_sha256']}


def compare(before, after, tolerance):
    if not before or not after:
        raise ValueError('Both reports require PCM v3 for transition comparison')
    left, right = before['transitions'], after['transitions']
    if (before['analyses_sha256'] != after['analyses_sha256']
            or [(r['index'], r['pair']) for r in left] != [(r['index'], r['pair']) for r in right]):
        raise ValueError('Use the same reference analysis and ordered pairs for both renders')
    flags = []
    for key in AXES:
        a, b = before['summary'][key], after['summary'][key]
        if not a['scored'] or not b['scored']:
            flags.append(f'{key} unavailable')
        for field in ('p10', 'minimum'):
            if a[field] is not None and b[field] is not None and b[field] < a[field] - tolerance:
                flags.append(f"{key} {field} dropped {a[field]:.2f} -> {b[field]:.2f}")
        for old, new in zip(left, right):
            if old[key] is not None and (new[key] is None or new[key] < old[key] - tolerance):
                flags.append(f"{key} index {old['index']} {old['pair']} {old[key]} -> {new[key]}")
    return flags
