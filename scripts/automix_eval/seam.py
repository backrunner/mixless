"""Independent listening cues at the heard handoff. Offsets from B's transport start."""
from bisect import bisect_left, bisect_right
from collections import Counter
from math import sqrt

from .originals import active
from .output import HALF, STEP
from .realism import LIMITS
from .power import projected, stem_powers

VERSION = 1
RADIUS = HALF * STEP  # Half a 400 ms master window.
LEVEL_LU = 3.  # Same excess as the master anomaly screen.
BASS_SHARE = .1
RETAINED_SHARE = .25


def timing(plan, handoff):
    if plan.unsupported or handoff['status'] != 'observed':
        return None
    offset = plan.clock.at(plan.data.get('incoming_start_bar', 0))
    edges = tuple(handoff[key]['wall_seconds'] - offset if handoff.get(key) else None
                  for key in ('incoming_first_heard', 'outgoing_last_heard'))
    if edges == (None, None):
        return None
    runs = handoff.get('heard_runs_wall_seconds')
    if runs is None:
        raise ValueError('Re-run evaluate-automix.py for per-deck audible intervals')
    return edges, [[(lo - offset, hi - offset) for lo, hi in side] for side in runs]


def _exposure(metric, limit):
    """An absolute exposure budget cannot test a shorter overlap."""
    if not metric:
        return 'unknown'
    eligible = metric['eligible_seconds']
    if not eligible:
        return 'not_applicable'
    if metric['observed_seconds'] + 1e-8 < eligible:
        return 'partial' if metric['observed_seconds'] else 'unknown'
    return 'limited' if eligible <= limit + 1e-8 else 'observed'


def _attack(plan, incoming, first, offset):
    # Freeze the source at first audibility. An authored snare hit or a silent
    # lane opening should not count as a sudden increase in routed gain.
    frames = (incoming.get('stems') or {}).get('frames', [])
    sec = first['source_seconds']
    i = bisect_right(frames, sec, key=lambda f: f['start_sec']) - 1
    if i < 0 or sec >= frames[i]['end_sec']:
        return None
    powers = stem_powers(frames[i])
    matrix = frames[i].get('power')
    total = projected(matrix, powers)
    if total <= 0:
        return None

    def gain(wall):
        controls = plan.control_gains(1, wall, plan.inverse.at(wall))
        heard = projected(matrix, powers, controls)
        return sqrt(heard / total)

    # Sample automation every 10 ms. The first-heard time is still only
    # localized to a 50 ms observer cell. Keep the full 100 ms rise window.
    times = [first['wall_seconds'] + k / 100 for k in range(-20, 21)]
    gains = [gain(t) for t in times]
    rise, i = max(((b - a, i) for i, (a, b) in enumerate(zip(gains, gains[10:]))),
                  key=lambda item: item[0])
    return {'rise_100ms': max(0., rise), 'start_sec': times[i] - offset,
            'from_gain': round(gains[i], 4), 'to_gain': round(gains[i + 10], 4)}


def _steps(profile, times, runs, edge, reference):
    """Signed steps near this edge, including zero-bar cuts."""
    frames = profile['frames']
    if edge is None or not reference:
        return
    start = max(HALF, bisect_left(times, edge - RADIUS - 1e-8))
    stop = min(len(times) - HALF, bisect_right(times, edge + RADIUS + 1e-8))
    for i in range(start, stop):
        left, right = i - HALF, i + HALF
        a, b = frames[left], frames[right]
        if not active(a) or not active(b):
            continue
        delta = b[0] - a[0]
        # Give credit to a same-direction change on an aligned source only
        # if it participates across the edge. A muted source cannot excuse it.
        allowance = reference['step_lu']
        matched = 0
        for side, raw in zip(runs, profile['originals']):
            if (active(raw[left]) and active(raw[right])
                    and any(lo <= times[left] and hi >= times[right] for lo, hi in side)):
                matched += 1
                motion = raw[right][0] - raw[left][0]
                allowance = max(allowance, motion if delta > 0 else -motion)
        yield {'offset_sec': times[i], 'step_lu': delta, 'allowance_lu': allowance,
               'excess_lu': max(0., abs(delta) - allowance), 'aligned_sources': matched}


def _strongest(steps, edge):
    def rank(step):
        return step['excess_lu'], abs(step['step_lu']), -abs(step['offset_sec'] - edge)
    return max(steps, key=rank, default=None)


def _rounded(data):
    return {k: round(v, 3 if k.endswith('_lu') else 4) for k, v in data.items()} if data else None


def _bass(profile, times, duration, edges):
    """Require meaningful 20-80 Hz support on both recordings at the same instant."""
    if duration <= 0:
        return {'status': 'not_applicable'}
    if None in edges:
        return {'status': 'unknown'}
    start, end = min(edges) - RADIUS, max(edges) + RADIUS
    target = measured = eligible = consecutive = longest = count = 0
    worst = None
    for i, t in enumerate(times):
        if not (0 <= t < duration and start <= t <= end):
            continue
        target += 1
        master = profile['frames'][i]
        a, b = (raw[i] for raw in profile['originals'])
        if not all(active(row) for row in (master, a, b)):
            consecutive = 0
            continue
        measured += 1
        floor = min(a[1][0], b[1][0])
        if floor < BASS_SHARE:
            consecutive = 0
            continue
        eligible += 1
        ratio = master[1][0] / floor
        if worst is None or ratio < worst[0]:
            worst = ratio, t, master[1][0], a[1][0], b[1][0]
        if ratio <= RETAINED_SHARE:
            count += 1
            consecutive += 1
            longest = max(longest, consecutive)
        else:
            consecutive = 0
    if measured < target:
        status = 'partial' if measured else 'unknown'
    else:
        status = 'observed' if eligible else 'not_applicable'
    result = {'status': status, 'windows': target, 'measured': measured, 'eligible': eligible}
    if worst:
        ratio, t, share, a, b = worst
        result.update(offset_sec=round(t, 4), master_share=round(share, 7),
                      original_shares=[round(a, 7), round(b, 7)], retained=round(ratio, 6),
                      loss_seconds=round(count * STEP, 3), longest_seconds=round(longest * STEP, 3))
    return result


def _gap(runs, profile, times, trims):
    # Use actual cell edges. Subtracting the two sample centres adds 50 ms
    # to a cut and sorting those centres erases the distinction from a blend.
    if not all(runs):
        return None
    cursor, end = sorted((runs[1][0][0], runs[0][-1][1]))
    gaps = []
    for lo, hi in sorted(runs[0] + runs[1]):
        if lo > end:
            break
        if lo - cursor > 1e-8:
            gaps.append((cursor, lo))
        cursor = max(cursor, hi)
    longest, start = max(((b - a, a) for a, b in gaps), default=(0., None))
    # An original fade or rest can take both decks below the observer
    # threshold. Require sustained attenuation against an aligned recording.
    supported = compared = 0
    supported_start = None
    for lo, hi in gaps:
        consecutive = 0
        for i in range(bisect_left(times, lo - 1e-8), bisect_left(times, hi - 1e-8)):
            levels = [raw[i][0] + trim for raw, trim in zip(profile['originals'], trims)
                      if trim is not None and active(raw[i])]
            compared += bool(levels)
            if levels and max(levels) - profile['frames'][i][0] >= 2 * LEVEL_LU:
                consecutive += 1
                if consecutive > supported:
                    supported = consecutive
                    supported_start = times[i - consecutive + 1]
            else:
                consecutive = 0
    return {'seconds': round(longest, 4), 'start_sec': round(start, 4) if start is not None else None,
            'compared': compared, 'attenuated_seconds': round(supported * STEP, 3),
            'attenuated_start_sec': round(supported_start, 4) if supported_start is not None else None}


def measure(plan, incoming, pair, pcm, audio, timing):
    metrics = pair['metrics'] if pair['handoff']['status'] == 'observed' and not plan.unsupported else {}
    review = {'version': VERSION, 'status': 'missing_heard_edges', 'flags': [],
              'beat_sync': _exposure(metrics.get('grid_phase_ms'), LIMITS['beat_sync']),
              'harmony': _exposure(metrics.get('tonal_roughness'), LIMITS['harmony'])}
    if timing is None:
        return review
    edges, runs = timing
    first = pair['handoff'].get('incoming_first_heard')
    profile = pcm['profile']
    times = [profile['first_center_sec'] + i * STEP for i in range(len(profile['frames']))]
    attack = _attack(plan, incoming, first, first['wall_seconds'] - edges[0]) if first else None
    arrivals, departures = (list(_steps(profile, times, runs, t, audio.get('reference'))) for t in edges)
    entry, release = _strongest(arrivals, edges[0]), _strongest(departures, edges[1])
    bass = _bass(profile, times, pcm['overlap_seconds'], edges)
    gap = _gap(runs, profile, times, audio.get('attribution', {}).get('source_trim_db', []))
    flags = review['flags']
    # A larger drop next to the attack must not hide a coincident rise.
    rise = None
    if attack and attack['rise_100ms'] >= .5:
        middle = attack['start_sec'] + .05
        rise = _strongest((s for s in arrivals if s['step_lu'] > 0
                           and abs(s['offset_sec'] - middle) <= RADIUS + 1e-8), middle)
        if rise and rise['excess_lu'] >= LEVEL_LU:
            flags.append('fast_entry')
    for name, level in (('entry', entry), ('exit', release)):
        if level and level['excess_lu'] >= 2 * LEVEL_LU:
            flags.append(name + '_level_step')
    if bass.get('longest_seconds', 0.) >= RADIUS:
        flags.append('bass_share_loss')
    if gap and gap['seconds'] >= RADIUS and gap['attenuated_seconds'] >= RADIUS:
        flags.append('audibility_gap')
    complete = attack and entry and release and gap and bass['status'] != 'unknown'
    overlap = pair.get('audible_overlap_seconds')
    review.update(status='review' if flags else 'observed' if complete else 'partial',
                  incoming_first_sec=round(edges[0], 4) if first else None,
                  outgoing_last_sec=round(edges[1], 4) if edges[1] is not None else None,
                  overlap_seconds=round(overlap, 4) if overlap is not None else None, gap=gap,
                  attack=_rounded(attack), attack_step=_rounded(rise),
                  entry=_rounded(entry), exit=_rounded(release), bass=bass)
    return review


def summarize(rows):
    reviews = [r['seam'] for r in rows]
    versions = {s['version'] for s in reviews}
    if len(versions) != 1:
        raise ValueError('Re-score with matching seam review versions')
    return {
        'version': versions.pop(), 'total': len(rows),
        'status': dict(Counter(s['status'] for s in reviews)),
        'flags': dict(Counter(flag for s in reviews for flag in s['flags'])),
        'beat_sync': dict(Counter(s['beat_sync'] for s in reviews)),
        'harmony': dict(Counter(s['harmony'] for s in reviews)),
        'attack_measured': sum(s.get('attack') is not None for s in reviews),
        'both_edges': sum(s.get('gap') is not None for s in reviews),
        'bass_eligible': sum(bool(s.get('bass', {}).get('eligible')) for s in reviews),
        'cases': [{'set': r.get('set'), 'index': r['index'], 'pair': r['pair'],
                   'flags': r['seam']['flags']} for r in rows if r['seam']['flags']],
    }


def compare(before, after):
    """Pairing and source identity are checked by quality.compare first."""
    changes = []
    for left, right in zip(before['transitions'], after['transitions']):
        a, b = left['seam'], right['seam']
        old, new = set(a['flags']), set(b['flags'])
        lost = [k for k in ('attack', 'entry', 'exit', 'gap')
                if a.get(k) is not None and b.get(k) is None]
        if a.get('bass', {}).get('eligible') and not b.get('bass', {}).get('eligible'):
            lost.append('bass')
        if ((a.get('gap') or {}).get('compared') and b.get('gap')
                and b['gap']['seconds'] >= RADIUS and not b['gap']['compared']):
            lost.append('gap_reference')
        if old != new or lost:
            changes.append({'index': left['index'], 'pair': left['pair'],
                            'added': sorted(new - old), 'removed': sorted(old - new),
                            'lost_measurements': lost})
    return changes
