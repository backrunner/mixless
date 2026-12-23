"""Local musical continuity at a change of foreground, independent of planner merit."""
from math import ceil
from statistics import mean

from .metrics import STEP
from .power import tonal_parts
from .signal import heard_chroma, roughness, shift_chroma


def _exchange(plan, handoff):
    """Fit one A -> B change to the relative routed powers in the heard interval.

    Minimize B's share before the split plus A's share after it. A single
    early accent cannot move the split past a sustained return to A.
    When the decks never meet, retain the two sides of the intervening rest.
    """
    runs = handoff['heard_runs_wall_seconds']
    start, end = runs[1][0][0], runs[0][-1][1]
    if end <= start:
        return end, start
    best = cost = 0.
    at = start
    for i in range(ceil((end - start) / STEP)):
        lo = start + i * STEP
        hi = min(lo + STEP, end)
        wall = (lo + hi) / 2
        _, decks = plan.at(wall)
        a, b = [(d['level'] or 0.) if any(x <= wall < y for x, y in intervals) else 0.
                for d, intervals in zip(decks, runs)]
        if a + b > 0:
            cost += (hi - lo) * (b - a) / (a + b)
            if cost < best:
                best, at = cost, hi
    return at, at


def _flank(plan, side, track, wall, fraction):
    """Look outward from the exchange on the two local playback clocks."""
    direction = 1 if side else -1
    deck = plan.at(wall + direction * 1e-6)[1][side]
    sec = deck['source']
    i = track.locate(sec)
    if i is None or not track.marks or not track.complete or not track.scale[2]:
        return None
    bar = track.bars[i]['end_sec'] - track.starts[i]
    boundary = plan.source_wall(side, sec + direction * fraction * bar)
    duration = direction * (boundary - wall)
    if duration <= 0:
        return None
    count = max(1, ceil(duration / STEP))
    roles, activity, shares = [], [], []
    pitch = [0.] * 12
    known = eligible = 0.
    for j in range(count):
        _, decks = plan.at(wall + direction * (j + .5) * duration / count)
        d = decks[side]
        index = track.locate(d['source'])
        if index is None or not d['raw'] or not d['playing']:
            continue
        level = (d['level'] or 0.)
        if not level:
            continue
        share = level / (level + (decks[1 - side]['level'] or 0.))
        # Compare the same four musical roles. The correlated master is
        # used for deck shares, isolated powers for role proportions.
        isolated = [sum(lane) for lane in d['heard']]
        total = sum(isolated)
        if total <= 0:
            continue
        role = [p / total for p in isolated]
        if len(role) == 6:
            role = [role[0], role[1], role[2] + role[4] + role[5], role[3]]
        shares.append(share)
        roles.append(role)
        activity.append(track.vectors[index][2])
        # Attribute notes only to exposed lanes. Give a drum-only bar no
        # pitch weight, and never substitute the full recording's key.
        weight = share * sum(isolated[i] for i in tonal_parts(isolated)) / total
        eligible += weight
        notes = heard_chroma(d)
        if notes:
            known += weight
            for k, value in enumerate(notes):
                pitch[k] += weight * value
    if len(shares) < .8 * count:
        return None
    nearest = min(track.marks, key=lambda mark: abs(mark - sec))
    return {'source_sec': sec, 'phrase_offset_bars': (sec - nearest) / bar,
            'share': mean(shares), 'onset_density': mean(activity),
            'lane_shares': [mean(v) for v in zip(*roles)],
            'tonal_share': eligible / sum(shares),
            'note_coverage': known / eligible if eligible else None,
            'chroma': shift_chroma(pitch, 0)}


def _report(flank):
    return {key: [round(n, 4) for n in value] if isinstance(value, list)
            else round(value, 4) if value is not None else None
            for key, value in flank.items()}


def _tonal_change(a, b):
    # A shift across a cut is weaker evidence than simultaneous dissonance.
    # Subtract the spread within each chord so identical complex material
    # incurs no penalty. A missing transcription is distinct from percussion.
    if not a or not b:
        return 'insufficient_notes', None
    if min(a['tonal_share'], b['tonal_share']) < .1:
        return 'not_applicable', None
    if any(not x['chroma'] or x['note_coverage'] < .5 for x in (a, b)):
        return 'insufficient_notes', None
    left, right = a['chroma'], b['chroma']
    within = (roughness(left, left) + roughness(right, right)) / 2
    excess = max(0., roughness(left, right) - within)
    return 'observed', excess * min(a['tonal_share'], b['tonal_share'])


def measure(plan, pair, arrangements):
    h = pair['handoff']
    if plan.a is None or plan.b is None:
        return {'status': 'missing_content', 'score': None}
    runs = h.get('heard_runs_wall_seconds')
    if (plan.unsupported or h['status'] != 'observed' or not h.get('incoming_first_heard')
            or not h.get('outgoing_last_heard') or not runs or len(runs) != 2 or not all(runs)):
        return {'status': 'missing_foreground', 'score': None}
    walls = _exchange(plan, h)

    def flanks(fraction):
        return [_flank(plan, side, arrangements[tid], walls[side], fraction)
                for side, tid in enumerate(pair['pair'])]

    a, b = flanks(1.)
    if not a or not b:
        return {'status': 'missing_content', 'score': None}
    # Total variation is the share of the foreground that changes roles.
    roles = sum(abs(x - y) for x, y in zip(a['lane_shares'], b['lane_shares'])) / 2
    density = abs(a['onset_density'] - b['onset_density'])
    # A phrase mark on B alone cannot resolve an unfinished phrase on A.
    # Allow a beat of pickup/tail, reaching full exposure one bar inside.
    distance = max(abs(x['phrase_offset_bars']) for x in (a, b))
    interior = min(1., max(0., (distance - .25) / .75))
    replacement = max(0., a['share'] + b['share'] - 1)
    change = replacement * max(roles, density) * (.25 + .75 * interior)
    # A final note can differ from the most prominent note over the bar.
    # The shorter interval is additional evidence. The bar remains required.
    status, tonal = _tonal_change(a, b)
    beat = flanks(.25)
    beat_status, immediate = _tonal_change(*beat)
    beat_replacement = max(0., sum(d['share'] for d in beat) - 1) if all(beat) else 0.
    harmony = pair['metrics']['tonal_roughness']
    overlap = None
    observed = harmony['observed_seconds']
    if (harmony['mean'] is not None and observed > 0
            and observed + 1e-8 >= .8 * harmony['eligible_seconds']):
        # A single passing cell is weaker evidence than four measured cells.
        overlap = max(0., (harmony['mean'] - .4) / .6) * min(1., observed / (4 * STEP))
    # A nearby mark does not excuse exposing the first syllable of a phrase
    # and then closing its lane. Use only measured phrase loss.
    damage = pair['integrity'].get('vocal_phrase_damage')
    losses = {'unprepared_change': change,
              'bar_pitch': replacement * tonal if tonal is not None else None,
              'beat_pitch': beat_replacement * immediate if immediate is not None else None,
              'overlap': overlap, 'vocal_phrase': damage}
    driver = max((key for key, value in losses.items() if value is not None), key=losses.get)
    loss = min(1., losses[driver])
    missing = status == 'insufficient_notes'
    unknown = []
    if beat_status == 'insufficient_notes':
        unknown.append('beat_notes')
    if harmony['eligible_seconds'] > 0 and overlap is None:
        unknown.append('overlap_notes')
    if damage is None:
        unknown.append('vocal_phrase_damage')
    return {'status': status if missing else 'partial' if unknown else 'observed',
            'unknown': unknown, 'score': None if missing else round(100 * (1 - loss), 2),
            'losses': _report(losses), 'largest_loss': driver if loss and not missing else None,
            'outgoing': _report(a), 'incoming': _report(b), 'replacement': round(replacement, 4),
            'role_change': round(roles, 4), 'density_change': round(density, 4),
            'unprepared_change': round(change, 4), 'tonal_status': status,
            'tonal_change': round(tonal, 4) if tonal is not None else None,
            'beat': {'tonal_status': beat_status, 'replacement': round(beat_replacement, 4),
                     'tonal_change': round(immediate, 4) if immediate is not None else None,
                     'flanks': [_report(d) if d else None for d in beat]},
            'vocal_phrase_damage': damage,
            'overlap_excess': round(overlap, 4) if overlap is not None else None}
