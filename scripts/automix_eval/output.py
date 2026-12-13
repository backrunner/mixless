"""Context-relative master measurements. No plan, key or section labels."""
import math
from statistics import mean

# The v3 profile contains complete 400 ms windows on a 50 ms grid.
STEP = .05
HALF = 4
BAND_EDGES = (20, 80, 160, 400, 1000, 3500, 8000, 16000)


def percentile(values, q):
    xs = sorted(values)
    if not xs:
        return None
    at = (len(xs) - 1) * q
    i = int(at)
    return xs[i] + (xs[math.ceil(at)] - xs[i]) * (at - i)


def _distance(a, b):
    # Hellinger distance on energy shares. The square root gives quieter
    # audible bands a voice without treating a nearly empty band as full scale.
    return math.sqrt(.5 * sum((math.sqrt(x) - math.sqrt(y)) ** 2 for x, y in zip(a, b)))


def _amplitude_loss(lu):
    return 1 - 10 ** (-max(0., lu) / 20)


def _band_losses(shape, clipped):
    # Relative amplitude catches simultaneous loss of presence and treble
    # under a loud bass line. A soft floor 30 dB below total power keeps near
    # empty bins from dominating. One missing band alone has limited weight.
    return [1 - math.sqrt((min(x, y) + .001) / (max(x, y) + .001))
            for x, y in zip(shape, clipped)]


def _summary(rows, threshold):
    """Balance whole-window loss with the worst continuous second and peak."""
    values = [x for _, x in rows if x is not None]
    result = {'windows': len(rows), 'measured': len(values), 'score': None}
    if not values:
        return result
    worst_at, peak = max(((t, x) for t, x in rows if x is not None), key=lambda r: r[1])
    # Keep missing samples on the timeline. Never join two unrelated events.
    width = min(len(rows), 20)
    runs = []
    for i in range(len(rows) - width + 1):
        part = [x for _, x in rows[i:i + width] if x is not None]
        if 2 * len(part) >= width:
            runs.append(sum(part) / len(part))
    result.update(worst_offset_sec=round(worst_at, 3), peak_loss=round(peak, 4),
                  mean_loss=round(mean(values), 4),
                  anomaly_seconds=round(STEP * sum(x >= threshold for x in values), 3))
    if runs and len(values) * 2 >= len(rows):
        loss = .3 * mean(values) + .5 * max(runs) + .2 * peak
        result['worst_window_loss'] = round(max(runs), 4)
        result['score'] = round(100 * (1 - min(1., loss)), 2)
    return result


def measure(profile, duration):
    """Use two local references. A cut still has a seam and a 400 ms footprint."""
    frames = profile['frames']
    if not math.isfinite(duration) or duration < 0 or not math.isfinite(profile['first_center_sec']):
        raise ValueError('Invalid PCM timing')
    times = [profile['first_center_sec'] + i * STEP for i in range(len(frames))]
    for level, bands in frames:
        if not math.isfinite(level) or (bands is not None and (
                len(bands) != 7 or not all(math.isfinite(x) and x >= 0 for x in bands)
                or abs(sum(bands) - 1) > .0001)):
            raise ValueError('Invalid 400 ms PCM profile')
    # Adjacent 400 ms windows centred 200 ms either side of a test point.
    # No reference window can straddle a boundary.
    edges = []
    for i in range(HALF, len(frames) - HALF):
        a, x = frames[i - HALF]
        b, y = frames[i + HALF]
        if min(a, b) > -70 and x is not None and y is not None:
            edges.append((times[i], abs(a - b), _distance(x, y)))
    refs = []
    for before in (True, False):
        def outside(t, radius):
            return t <= -radius if before else t >= duration + radius
        solo = [(v, b) for t, (v, b) in zip(times, frames)
                if outside(t, .2) and v > -70 and b is not None]
        steps = [(v, d) for t, v, d in edges if outside(t, .4)]
        if len(solo) < 8 or len(steps) < 8:
            return {'status': 'insufficient_context', 'score': None}
        levels, shapes = zip(*solo)
        refs.append({
            'range': [percentile(levels, q) for q in (.1, .9)],
            'bands': [[percentile(xs, q) for q in (.1, .9)] for xs in zip(*shapes)],
            'step': percentile((v for v, _ in steps), .9),
            'change': percentile((d for _, d in steps), .9),
        })

    def envelope(a, b):
        return min(a[0], b[0]), max(a[1], b[1])
    low, high = envelope(*(r['range'] for r in refs))
    limits = [envelope(a, b) for a, b in zip(*(r['bands'] for r in refs))]
    step = max(r['step'] for r in refs)
    change = max(r['change'] for r in refs)
    level_rows, colour_rows = [], []
    peak_colour = 0.
    cause = None
    dips = surges = silent = 0
    for i, t in enumerate(times):
        if not -.2 <= t < duration + .2 or i < HALF or i + HALF >= len(frames):
            continue
        level, shape = frames[i]
        a, x = frames[i - HALF]
        b, y = frames[i + HALF]
        dips += level <= low - 3
        surges += level >= high + 3
        silent += level <= -70
        # A planned rest should not look like two extra discontinuities.
        jump = abs(a - b) - step if min(a, b) > -70 else 0.
        depth = max(low - level, level - high)
        level_rows.append((t, 1. if level <= -70 else _amplitude_loss(max(depth, jump))))
        loss = None
        if shape is not None:
            # Any intermediate balance is legitimate. Penalize only excursions
            # outside *both* songs and excess local motion, even inside a blend.
            clipped = [min(hi, max(lo, p)) for p, (lo, hi) in zip(shape, limits)]
            imbalance = _distance(shape, clipped)
            losses = _band_losses(shape, clipped)
            relative = math.sqrt(sum(x * x for x in losses) / len(losses))
            motion = _distance(x, y) - change if x is not None and y is not None else 0.
            loss = max(imbalance, motion, relative)
            if loss > peak_colour:
                peak_colour = loss
                old, new = (x, y) if loss == motion else (clipped, shape)
                if loss == relative:
                    band = max(range(7), key=losses.__getitem__)
                    kind = 'relative_balance'
                else:
                    band = max(range(7), key=lambda k: abs(math.sqrt(new[k]) - math.sqrt(old[k])))
                    kind = 'motion' if loss == motion else 'balance'
                cause = {'kind': kind,
                         'band_hz': list(BAND_EDGES[band:band + 2]),
                         'share_delta_pp': round(100 * (new[band] - old[band]), 3)}
        colour_rows.append((t, loss))

    colour = _summary(colour_rows, .25)
    colour['largest_contributor'] = cause
    level = _summary(level_rows, _amplitude_loss(3))
    level.update(dip_seconds=round(dips * STEP, 3), surge_seconds=round(surges * STEP, 3),
                 silent_seconds=round(silent * STEP, 3))
    score = None
    if level['score'] is not None and colour['score'] is not None:
        score = round((level['score'] + colour['score']) / 2, 2)
    return {'status': 'observed' if score is not None else 'insufficient_transition',
            'score': score, 'spectral_naturalness': colour, 'level_continuity': level,
            'reference': {'level_range_lufs': [round(low, 3), round(high, 3)],
                          'step_lu': round(step, 3), 'shape_change': round(change, 4)}}
