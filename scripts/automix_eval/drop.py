"""Resolution of a Drop Cut on the playback clock, independent of planner merit."""
from bisect import bisect_right
from math import log10
from statistics import median

from .output import STEP, HALF
from .power import projected


def _db(value):
    return 10 * log10(max(value, 1e-12))


def _span(track, source, rate, direction):
    """Two local bars, bounded by the four seconds of master context."""
    bars = track.data.get('bars', [])
    i = bisect_right(bars, source + direction * 1e-4, key=lambda b: b['start_sec']) - 1
    if i < 0 or i + direction not in range(len(bars)) or rate <= 0:
        return None
    return min(4., sum(bars[j]['end_sec'] - bars[j]['start_sec'] for j in (i, i + direction)) / rate)


def _dry(deck, reference):
    raw = deck['raw']
    level = deck['level']
    if not level:
        return -120., 0., 0.
    # Freeze the same routing used to decide audibility. Ratios use the
    # actual band projection, including cancellation and separate Keys/SFX.
    def share(band):
        gains = [[v if k == band else 0. for k, v in enumerate(line)] for line in deck['gains']]
        return projected(raw['matrix'], raw['power'], gains) / (level * (reference if raw['matrix'] else 1))
    return _db(level), share(0), share(2)


def _side(plan, side, profile, boundary):
    track = plan.b if side else plan.a
    direction = 1 if side else -1
    deck = plan.at(boundary + direction * 1e-5)[1][side]
    span = _span(track, deck['source'], deck['rate'], direction)
    if not span or span < 1:
        return None
    rows = []
    bars = track.data['bars']
    if profile:
        # Profiles are relative to transport launch, not plan launch.
        origin = plan.clock.at(plan.data.get('incoming_start_bar', 0)) + profile['first_center_sec']
        samples = ((origin + i * STEP, frame) for i, frame in enumerate(profile['frames']))
    else:
        samples = ((boundary + direction * (i + .5) * STEP, None) for i in range(int(span / STEP)))
    for wall, frame in samples:
        distance = direction * (wall - boundary)
        if not HALF * STEP <= distance < span:
            continue  # Exclude 400 ms windows that straddle the join.
        d = plan.at(wall)[1][side]
        if not d['playing'] or not d['raw']:
            return None
        i = bisect_right(bars, d['source'], key=lambda b: b['start_sec']) - 1
        if i < 0 or d['source'] >= bars[i]['end_sec'] or 'onset_density' not in bars[i]:
            return None
        if frame is None:
            level, low, high = _dry(d, track.reference)
        else:
            level, shares = frame
            if shares is None and level > -70:
                return None
            low, high = (sum(shares[:2]), sum(shares[-2:])) if shares else (0., 0.)
        rows.append((level, low, high, bars[i]['onset_density']))
    if len(rows) < .8 * (span / STEP - HALF):
        return None
    level, low, high, flux = map(median, zip(*rows))
    return {'level': level, 'low_share': low, 'high_share': high, 'onset_density': flux,
            'span_seconds': span, 'windows': len(rows)}


def measure(plan, profile=None):
    if plan.data['summary']['strategy'] != 'drop_cut':
        return None
    if plan.unsupported:
        return {'status': 'unsupported_exchange'}
    if not all(hasattr(t, 'at') for t in (plan.a, plan.b)):
        return {'status': 'insufficient_context'}
    start = plan.data.get('incoming_start_bar', 0)
    boundary = plan.mix_end
    if start != plan.mix_bar:
        # The catalogue may pre-roll B and exchange decks at the middle
        # of a short fade. Locate a unique crossing on the real clock.
        x, y = plan.xfader.x, plan.xfader.y
        crosses = [u + (v - u) * (-a) / (b - a)
                   for u, v, a, b in zip(x, x[1:], y, y[1:]) if a < 0 <= b]
        if len(crosses) != 1 or not start <= crosses[0] <= plan.mix_bar:
            return {'status': 'unsupported_exchange'}
        boundary = plan.clock.at(crosses[0])
    a, b = (_side(plan, side, profile, boundary) for side in (0, 1))
    if not a or not b:
        return {'status': 'insufficient_context'}
    # K-weighted master level (or dry normalized level), spectral shares
    # and measured source flux. Brightness alone never certifies a mismatch.
    bass, edge = (_db(b[k] + .001) - _db(a[k] + .001) for k in ('low_share', 'high_share'))
    activity = _db(max(1., b['onset_density'])) - _db(max(1., a['onset_density']))
    step = b['level'] - a['level']
    loss = max(0., -step, 2 * min(-activity, max(-bass, -edge)))
    return {'status': 'observed', 'measurement': 'master_lufs' if profile else 'dry_db',
            'before': a, 'after': b, 'level_step': step, 'bass_share_step_db': bass,
            'high_share_step_db': edge, 'activity_step_db': activity,
            'deficit': loss, 'weak_landing': loss >= 6.}
