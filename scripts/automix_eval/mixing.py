"""How well two records are mixed, from the controls the listener hears.

The fault checks in `realism` ask whether anything goes wrong. A set of hard
cuts passes most of them, because nothing overlaps. This module asks whether the
decks are mixed: locked to the same bar, sharing the room for a while, with one
low end at a time, and changing hands on a phrase. It reads the observer's source
clocks, stems and controls, never the planner's scores.

`score = 100 * sync * (1 - LOW_END_SHARE * low_end) * (BLEND_SHARE * blend + (1 - BLEND_SHARE) * placement)`

A pair without the evidence for sync or placement stays unscored.

Sync multiplies everything: a long layer a beat out is worse than no layer. The
only published anchor is the 32-beat spacing of real transition lengths. Every
other limit is an engineering assumption and none of this is listening acceptance.
"""
from bisect import bisect_left, bisect_right
from collections import Counter
import math

from .signal import Plan, quantile

VERSION = 1
STEP = .05
# Kim et al., ISMIR 2020 (arXiv:2008.10267), section 6.3: the histogram of
# transition lengths in 1,557 DJ mixes peaks at every 32 beats. They publish no
# shares or median, so the first peak earns full credit and longer earns no more.
BLEND_BEATS = 32
BLEND_SHARE = .6
LOW_END_SHARE = .6
# A cut that lands a drop is a performed move. Any other cut has nothing mixed.
DROP_CUT_CREDIT = .5
CUT_BEATS = 4
# The quieter deck counts while it is within 12 dB of the louder one.
PRESENCE = 10 ** -1.2
# Two basslines, or two kicks, each within 6 dB of its own record's usual low end.
# One record's bass under the other's kick is an ordinary layer, not a clash.
LOW_CLASH = .25
LOW_BEATS = (2, 8)
# Beats between the two decks' bar positions. Zero to full loss.
BAR_ERROR = (.1, .25)
# Bars between a change of hands and the phrase lattice, and between the two
# records' lattices. Zero to full loss. Each is half of the placement value.
PLACEMENT_BARS = (.125, 1.)
LATTICE_BARS = 4
OFF_MARK = .25
SMOOTH = .2
PEAKS = ('drop', 'chorus')


def ramp(value, limits):
    lo, hi = limits
    return min(1., max(0., (value - lo) / (hi - lo)))


class Source:
    """Short means of stem power, so a gap between two kicks is not silence."""

    def __init__(self, track):
        self.track = track
        self.sums = [[0.] for _ in range(12)]
        for bands in track.powers:
            for k, total in enumerate(self.sums):
                total.append(total[-1] + bands[k // 3][k % 3])
        low = [sum(self.mean(i)[k] for k in (0, 3, 6, 9)) for i in range(len(track.frames))]
        active = [v for v in low if v > max(low, default=0) * .001]
        self.low_reference = quantile(active, .75)
        tempo = track.data['tempo']
        beats, downbeats = track.beats, tempo.get('downbeats') or []
        self.meter = tempo.get('meter_num') or 4
        self.downbeats = [bisect_left(beats, t - .02) for t in downbeats]
        self.marks = [p['time_sec'] for p in track.data.get('phrase_boundaries') or []
                      if p.get('confidence', 0) >= .5]
        self.sections = track.data.get('sections') or []

    def mean(self, i):
        starts = self.track.starts
        lo = bisect_left(starts, starts[i] - SMOOTH)
        hi = bisect_right(starts, starts[i] + SMOOTH)
        return [(s[hi] - s[lo]) / (hi - lo) for s in self.sums]

    def heard(self, sec, gains):
        i = bisect_right(self.track.starts, sec) - 1
        if i < 0 or sec >= self.track.frames[i]['end_sec']:
            return None
        power = self.mean(i)
        return [[power[3 * part + band] * gains[part][band] for band in range(3)] for part in range(4)]

    def beat(self, sec):
        beats = self.track.beats
        i = bisect_right(beats, sec) - 1
        if i < 0 or i + 1 >= len(beats):
            return None
        return i + (sec - beats[i]) / max(1e-8, beats[i + 1] - beats[i])

    def bar(self, sec, rate):
        """(position within the bar, sounding seconds per bar)."""
        grid, beat = self.track.grid(sec, rate), self.beat(sec)
        if not grid or beat is None or not self.downbeats:
            return None
        i = max(0, bisect_right(self.downbeats, beat + 1e-6) - 1)
        return ((beat - self.downbeats[i]) / self.meter) % 1, grid[0] * self.meter

    def phrase(self, sec):
        """Signed bars past the nearest phrase mark."""
        at = self.beat(sec)
        marks = [b for b in (self.beat(m) for m in self.marks) if b is not None]
        if at is None or not marks:
            return None
        return min((at - m for m in marks), key=abs) / self.meter


def source(track):
    if not hasattr(track, '_mixing_source'):
        track._mixing_source = Source(track)
    return track._mixing_source


def bar_error(a, b, meter):
    """Beats between two bar positions; half and double time are the same bar."""
    (pa, la), (pb, lb) = a, b
    ratio = min((.5, 1, 2), key=lambda k: abs(math.log(la / (lb * k))))
    if ratio == 2:
        pa = 2 * pa % 1
    elif ratio == .5:
        pb = 2 * pb % 1
    return abs((pa - pb + .5) % 1 - .5) * meter


def rhythm(power, raw):
    return sum(power[1]) + (sum(power[2]) + sum(power[3]) if raw['rhythmic_instruments'] else 0)


def observe(plan, audible):
    """One row per 50 ms from a bar before the plan to a bar after the overlap."""
    decks = [source(t) for t in (plan.a, plan.b)]
    pad = 2.
    count = math.ceil((plan.mix_end + 2 * pad) / STEP)
    rows = []
    for i in range(count):
        wall = -pad + (i + .5) * STEP
        _, state = plan.at(wall)
        inside = 0 <= wall < plan.mix_end
        beats = 0.
        if inside:
            lo, hi = max(0., wall - STEP / 2), min(plan.mix_end, wall + STEP / 2)
            beats = (plan.inverse.at(hi) - plan.inverse.at(lo)) * decks[0].meter
        power = [s.heard(d['source'], d['gains']) if d['playing'] else [[0.] * 3] * 4
                 for s, d in zip(decks, state)]
        rows.append({'wall': wall, 'beats': beats, 'state': state, 'power': power,
                     'total': [sum(map(sum, p)) if p else None for p in power],
                     'kick': [p[1][0] / s.low_reference if p and s.low_reference else None
                              for p, s in zip(power, decks)],
                     'bass': [(p[0][0] + p[2][0] + p[3][0]) / s.low_reference if p and s.low_reference else None
                              for p, s in zip(power, decks)]})
    return decks, rows


def sync(decks, rows, audible):
    eligible = known = lost = 0.
    worst = None
    for row in rows:
        a, b = row['state']
        if not row['beats'] or not a['raw'] or not b['raw'] or None in row['total']:
            continue
        if min(rhythm(p, d['raw']) for p, d in zip(row['power'], (a, b))) <= audible:
            continue
        eligible += STEP
        bars = [s.bar(d['source'], d['rate']) for s, d in zip(decks, (a, b))]
        if None in bars:
            continue
        known += STEP
        error = bar_error(*bars, decks[0].meter)
        worst = max(worst or 0., error)
        lost += STEP * ramp(error, BAR_ERROR)
    if not eligible:
        return {'status': 'not_applicable', 'value': 1., 'shared_rhythm_seconds': 0.}
    if known < .5 * eligible:
        return {'status': 'unknown', 'value': None, 'shared_rhythm_seconds': eligible}
    # A pickup of a few hits cannot establish that two grooves disagree.
    return {'status': 'observed', 'value': 1 - lost / known * min(1., known),
            'shared_rhythm_seconds': eligible, 'worst_beats': worst}


def low_end(rows):
    clash = sum(r['beats'] for r in rows if any(
        None not in r[k] and min(r[k]) >= LOW_CLASH for k in ('kick', 'bass')))
    return {'clash_beats': clash, 'loss': ramp(clash, LOW_BEATS)}


def shared(rows, audible):
    """Beats in which a listener can hear both records."""
    return sum(r['beats'] for r in rows if None not in r['total'] and min(r['total']) > audible
               and min(r['total']) >= PRESENCE * max(r['total']))


def change_of_hands(rows, key, floor):
    """The span in which B takes over, from its last 10% to its first 90% share."""
    shares = [(r, r[key][1] / sum(r[key])) for r in rows
              if None not in r[key] and sum(r[key]) > floor]
    if not shares or shares[0][1] > .5 or shares[-1][1] < .5:
        return None
    # The split that best separates A before from B after, so one accent of B
    # during A's phrase cannot move the change of hands.
    best = cost = 0.
    at = 0
    for i, (_, share) in enumerate(shares):
        cost += share - .5
        if cost < best:
            best, at = cost, i + 1
    at = min(at, len(shares) - 1)
    lo = next((i for i in range(at - 1, -1, -1) if shares[i][1] < .1), 0)
    hi = next((i for i in range(at, len(shares)) if shares[i][1] > .9), len(shares) - 1)
    return shares[lo][0], shares[hi][0]


def cycle(value, length):
    return abs((value + length / 2) % length - length / 2)


def edges(rows, audible):
    """From A's last sound to B's first, when no takeover can be measured."""
    last = next((r for r in reversed(rows) if (r['total'][0] or 0) > audible), None)
    first = next((r for r in rows if (r['total'][1] or 0) > audible), None)
    return (last, first) if last and first and last['wall'] <= first['wall'] else None


def landing(plan, decks, span):
    """Where one change of hands falls on each record's phrases, in its own bars."""
    lo, hi = [r['wall'] for r in span]
    # Read each record only while it plays: A before the change, B after.
    launch = plan.clock.at(plan.data.get('incoming_start_bar', 0))
    a_at, b_at = min(lo, plan.mix_end), max(hi, launch)
    ends = [plan.at(t)[1][side] for side, t in ((0, a_at), (1, b_at))]
    bars = [d.bar(e['source'], e['rate']) for d, e in zip(decks, ends)]
    phase = [d.phrase(e['source']) for d, e in zip(decks, ends)]
    if None in bars or None in phase:
        return None
    lengths = [b[1] for b in bars]
    # The change covers [phase, phase + reach] on A and [phase - reach, phase] on B.
    reach = [(b_at - a_at) / length for length in lengths]
    spans = [(phase[0], phase[0] + reach[0]), (phase[1] - reach[1], phase[1])]

    def nearest(x, y, length):
        return 0. if math.floor(y / length) > math.floor(x / length) else min(cycle(x, length), cycle(y, length))
    lattice = min(nearest(x, y, LATTICE_BARS) for x, y in spans)
    mark = min(0. if x <= 0 <= y else min(abs(x), abs(y)) for x, y in spans)
    ratio = min((.5, 1, 2), key=lambda k: abs(math.log(lengths[1] / (lengths[0] * k))))
    apart = cycle(spans[0][1] - phase[1] * ratio, LATTICE_BARS * min(1, ratio))
    return {'span_seconds': hi - lo, 'lattice_bars': lattice, 'mark_bars': mark, 'phrases_apart_bars': apart,
            'value': 1 - .5 * ramp(apart, PLACEMENT_BARS)
            - .5 * max(ramp(lattice, PLACEMENT_BARS), OFF_MARK * ramp(mark, PLACEMENT_BARS))}


def placement(plan, decks, rows, audible):
    """Kick and bass may change hands separately, so each one is placed."""
    spans = {k: change_of_hands(rows, k, .1) for k in ('kick', 'bass')}
    spans = {k: v for k, v in spans.items() if v}
    if not spans:
        span = change_of_hands(rows, 'total', audible) or edges(rows, audible)
        if span is None and all(None not in r['total'] for r in rows):
            # A ran down to silence and B crept in. There is no change to place.
            return {'status': 'gap', 'value': 0., 'changes': {}}
        spans = {'level': span} if span else {}
    changes = {k: v for k, v in ((k, landing(plan, decks, v)) for k, v in spans.items()) if v}
    if not changes:
        return {'status': 'unknown', 'value': None, 'changes': {}}
    return {'status': 'observed', 'value': sum(c['value'] for c in changes.values()) / len(changes),
            'changes': changes}


def lands_a_drop(plan, decks, rows, audible):
    """B's first sound is the downbeat of a peak and A stops on a phrase."""
    first = next((r for r in rows if (r['total'][1] or 0) > audible), None)
    if first is None:
        return False
    arrival = plan.at(max(0., first['wall']))[1][1]['source']
    bar = 60 / max(1., decks[1].track.data['tempo'].get('global_bpm') or 120) * decks[1].meter
    leave = decks[0].phrase(plan.data['t_out_a'])
    return bool(leave is not None and cycle(leave, LATTICE_BARS) <= PLACEMENT_BARS[0] and any(
        s['label'] in PEAKS and abs(s['start_sec'] - arrival) <= max(.1, bar / 8) for s in decks[1].sections))


def measure(plan, audible=.02):
    if plan.unsupported or not plan.a.frames or not plan.b.frames:
        return {'version': VERSION, 'status': 'unavailable', 'score': None,
                'reason': plan.unsupported or ['missing_stems']}
    decks, rows = observe(plan, audible)
    beats = shared(rows, audible)
    locked, low = sync(decks, rows, audible), low_end(rows)
    placed = placement(plan, decks, rows, audible)
    cut = beats < CUT_BEATS
    drop = cut and lands_a_drop(plan, decks, rows, audible)
    blend = max(min(1., beats / BLEND_BEATS), DROP_CUT_CREDIT if drop else 0.)
    kind = 'gap' if placed['status'] == 'gap' and cut else 'drop_cut' if drop else 'cut' if cut else 'blend'
    result = {'version': VERSION, 'status': 'observed', 'kind': kind, 'shared_beats': beats, 'blend': blend,
              'sync': locked, 'low_end': low, 'placement': placed}
    missing = [k for k, v in (('sync', locked), ('placement', placed)) if v['value'] is None]
    if missing:
        return {**result, 'status': 'unknown', 'score': None, 'reason': missing}
    base = BLEND_SHARE * blend + (1 - BLEND_SHARE) * placed['value']
    result['score'] = 100 * locked['value'] * (1 - LOW_END_SHARE * low['loss']) * base
    return result


def summarize(pairs):
    """Per-set view. Variety is described, not scored: repetition can be a style."""
    known = [p['mixing'] for p in pairs if p['mixing']['score'] is not None]
    beats = sorted(m['shared_beats'] for m in known)
    names = [p['strategy'] for p in pairs]
    longest = run = 0
    for i, name in enumerate(names):
        run = run + 1 if i and name == names[i - 1] else 1
        longest = max(longest, run)
    return {'version': VERSION, 'interpretation': 'proxy_score_not_listening_acceptance',
            'score': sum(m['score'] for m in known) / len(known) if known else None,
            'scored_transitions': len(known), 'unscored_transitions': len(pairs) - len(known),
            'kinds': dict(Counter(m['kind'] for m in known)),
            'median_shared_beats': beats[len(beats) // 2] if beats else None,
            'shared_16_beats': sum(b >= 16 for b in beats), 'shared_32_beats': sum(b >= 32 for b in beats),
            'off_bar': sum(m['sync']['value'] < .5 for m in known),
            'low_end_clashes': sum(m['low_end']['loss'] > 0 for m in known),
            'off_phrase': sum((m['placement']['value'] or 0) < .5 for m in known
                              if m['placement']['value'] is not None),
            'strategies': dict(Counter(names)), 'longest_same_strategy_run': longest}


def annotate(result, plans, tracks, audible=.02):
    for pair, plan in zip(result['pairs'], plans):
        pair['mixing'] = measure(Plan(plan, tracks), audible)
    result['mixing'] = summarize(result['pairs'])
    return result
