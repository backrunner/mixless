"""Read-only signal/control observer. No planner scores or production decisions."""
from bisect import bisect_right
import math

from .power import power, projected, stem_powers


def quantile(values, q):
    values = sorted(values)
    return values[min(len(values) - 1, int(q * (len(values) - 1)))] if values else None


class Curve:
    def __init__(self, value, default=0, logarithmic=False):
        nodes = value.get('nodes', []) if value else []
        self.x = [p[0] for p in nodes]
        self.y = [p[1] for p in nodes]
        if any(b < a for a, b in zip(self.x, self.x[1:])):
            raise ValueError('Non-monotonic curve coordinates')
        if not all(math.isfinite(v) for p in nodes for v in p):
            raise ValueError('Non-finite curve')
        self.default, self.logarithmic = default, logarithmic

    def at(self, x):
        if not self.x:
            return self.default
        i = bisect_right(self.x, x)
        if i == 0:
            return self.y[0]
        if i == len(self.x):
            return self.y[-1]
        t = (x - self.x[i - 1]) / (self.x[i] - self.x[i - 1])
        a, b = self.y[i - 1:i + 1]
        if self.logarithmic:
            return math.exp(math.log(max(1, a)) * (1 - t) + math.log(max(1, b)) * t)
        return a + t * (b - a)

    def inverse(self, value):
        if any(b <= a for a, b in zip(self.y, self.y[1:])):
            raise ValueError('Clock must be strictly increasing')
        result = Curve(None)
        result.x, result.y = self.y, self.x
        return result.at(value)


class Track:
    def __init__(self, data):
        self.data = data
        self.id = data['track_id']
        self.duration = data['duration_sec']
        self.frames = (data.get('stems') or {}).get('frames', [])
        self.six = (data.get('stems') or {}).get('version') == 3
        if any((f.get('power') is not None) != self.six for f in self.frames):
            raise ValueError('Inconsistent stem layout or missing six-stem power matrix')
        self.starts = [f['start_sec'] for f in self.frames]
        self.beats = data['tempo']['beats']
        self.confidence = data['tempo'].get('pulse_confidence', [])
        self.segments = data['tempo'].get('segments', [])
        self.segment_starts = [s['start_beat'] for s in self.segments]
        all_notes = (data.get('stems') or {}).get('notes', [])
        self.notes = [n for n in all_notes if n['stem'] == 'vocals' and n['confidence'] >= .5]
        self.note_starts = sorted(n['start_sec'] for n in self.notes)
        self.note_ends = sorted(n['end_sec'] for n in self.notes)
        groups = ('vocals', 'instruments', 'bass', 'keys') if self.six else ('vocals', 'instruments')
        self.chroma = [[[0.0] * 12 for _ in groups] for _ in self.frames]
        for note in all_notes:
            if note['stem'] not in groups or 'midi' not in note:
                continue
            group = groups.index(note['stem'])
            lo = max(0, bisect_right(self.starts, note['start_sec']) - 1)
            hi = bisect_right(self.starts, note['end_sec'])
            for i in range(lo, hi):
                f = self.frames[i]
                covered = max(0, min(note['end_sec'], f['end_sec']) - max(note['start_sec'], f['start_sec']))
                self.chroma[i][group][note['midi'] % 12] += note['confidence'] * covered
        lanes = [stem_powers(f) for f in self.frames]
        totals = [projected(f.get('power'), parts) for f, parts in zip(self.frames, lanes)]
        floor = max(totals, default=0) * .001
        active = [v for v in totals if v > floor]
        self.reference = max(quantile(active, .75) or 0, 1e-12)
        self.totals = [v / self.reference for v in totals]
        self.powers = [[[p / self.reference for p in lane] for lane in parts] for parts in lanes]
        self.onsets = [0.0]
        for f in self.frames:
            self.onsets.append(self.onsets[-1] + max(0, f['onset'][2]))

    def at(self, sec):
        i = bisect_right(self.starts, sec) - 1
        if i < 0 or sec >= self.frames[i]['end_sec'] or sec >= self.duration:
            return None
        f = self.frames[i]
        held = bisect_right(self.note_starts, sec) > bisect_right(self.note_ends, sec)
        lo = bisect_right(self.starts, sec - .5)
        hi = min(len(self.frames), bisect_right(self.starts, sec + .5))
        rhythmic_instruments = self.onsets[hi] - self.onsets[lo] > 1e-6
        return {'power': self.powers[i], 'total': self.totals[i], 'matrix': f.get('power'), 'chroma': self.chroma[i],
                'voice': f['vocal_activity'] >= .35 or held,
                'drum_onset': f['onset'][1],
                'rhythmic_instruments': rhythmic_instruments}

    def grid(self, sec, rate):
        i = bisect_right(self.beats, sec) - 1
        if i < 0 or i + 1 >= len(self.beats) or rate <= 0:
            return None
        beat = i + (sec - self.beats[i]) / max(1e-8, self.beats[i + 1] - self.beats[i])
        segment = bisect_right(self.segment_starts, beat) - 1
        if segment < 0 or beat >= self.segments[segment]['end_beat']:
            return None
        # Protocol confidence is per tempo segment (usually sixteen beats),
        # not per beat. Missing pulse evidence is unknown in this observer.
        if segment >= len(self.confidence) or self.confidence[segment] < .15:
            return None
        period = (self.beats[i + 1] - self.beats[i]) / rate
        return period, (sec - self.beats[i]) / rate


def shift_chroma(chroma, semitones):
    out = [0.0] * 12
    for i, value in enumerate(chroma):
        x = i + semitones
        lo = math.floor(x)
        out[lo % 12] += value * (1 - (x - lo))
        out[(lo + 1) % 12] += value * (x - lo)
    total = sum(out)
    return [v / total for v in out] if total > 1e-8 else None


def roughness(a, b):
    # Interval-class proxy, not psychoacoustic sensory dissonance: semitone,
    # whole tone and tritone are less stable than thirds/fourths/fifths.
    weights = (0, 1, .7, .25, .2, .15, .9, .15, .2, .25, .7, 1)
    return sum(x * y * weights[(j - i) % 12]
               for i, x in enumerate(a) for j, y in enumerate(b))


def heard_chroma(deck):
    """Do not let a muted vocal's notes certify the remaining instruments."""
    if not deck['raw'] or not deck['heard']:
        return None
    lanes = deck['heard']
    weights = ([sum(lanes[i]) for i in (0, 2, 3, 4)] if len(lanes) == 6
               else (sum(lanes[0]), sum(lanes[2]) + sum(lanes[3])))
    mixed = [0.0] * 12
    known = 0.0
    for notes, weight in zip(deck['raw']['chroma'], weights):
        norm = sum(notes)
        if norm > 1e-8:
            known += weight
            for i, value in enumerate(notes):
                mixed[i] += weight * value / norm
    # Partial note detection is not evidence about all audible tonal material.
    if known < .8 * sum(weights) or known <= 1e-8:
        return None
    return shift_chroma(mixed, deck['pitch'])


def grid_error(a, b):
    pa, xa = a
    pb, xb = b
    ratio = min((.5, 1, 2), key=lambda k: abs(math.log(pa / (pb * k))))
    mismatch = abs(pa / (pb * ratio) - 1)
    # Compare on the faster equivalent pulse lattice. This does not establish
    # downbeat parity when a recording admits a half/double interpretation.
    period = min(pa, pb)
    phase = abs((xa - xb + period / 2) % period - period / 2)
    return mismatch, phase * 1000


class Plan:
    def __init__(self, data, tracks):
        self.data = data
        self.a, self.b = [tracks[i] for i in data['summary']['pair']]
        self.clock = Curve(data['clock'])
        if any(b <= a for a, b in zip(self.clock.y, self.clock.y[1:])):
            raise ValueError('Clock must be strictly increasing')
        self.duration = self.clock.y[-1] if self.clock.y else 0
        self.end_bar = self.clock.x[-1] if self.clock.x else 0
        self.inverse = Curve(None)
        self.inverse.x, self.inverse.y = self.clock.y, self.clock.x
        self.xfader = Curve(data['lanes']['xfader'])
        self.sources = [Curve(data[k]) for k in ('outgoing_source', 'incoming_source')]
        self.monotone_sources = [all(b >= a for a, b in zip(c.y, c.y[1:])) for c in self.sources]
        # The engine stops A at the scheduled overlap boundary. A source curve
        # may be absent, or include a short post-cut tail / solo recovery.
        self.mix_bar = data['summary']['length_bars']
        # Match MixPlan.overlap_end_bar. In this swap only, n marks the
        # entrance of B and A keeps playing through the measured release.
        if (self.mix_bar > 0 and data.get('incoming_start_bar') == self.mix_bar
                and data['summary'].get('strategy') == 'fallback_swap_filter'
                and self.sources[0].x):
            self.mix_bar = max(self.mix_bar, self.sources[0].x[-1])
        self.mix_end = self.clock.at(self.mix_bar)
        self.curves = []
        six = data.get('six_stem_mix')
        four = data.get('stem_mix')
        if six and four:
            raise ValueError('Ambiguous four- and six-stem envelopes')
        if six and not all(getattr(t, 'six', False) and t.frames for t in (self.a, self.b)):
            raise ValueError('Six-stem envelopes require v3 reference measurements')
        for side, name in zip(('a', 'b'), ('outgoing', 'incoming')):
            l = data['lanes']
            detail = getattr(self.a if side == 'a' else self.b, 'six', False)
            lines = (six or four)[name] if six or four else [None] * 4
            if len(lines) != (6 if six else 4):
                raise ValueError('Invalid mixer lane count')
            if detail and not six:
                # Counterfactual four-lane control on common v3 evidence.
                lines = [*lines, lines[2], lines[2]]
            self.curves.append({
                'gain': Curve(l['gain_' + side]),
                'rate': Curve(l['rate_' + side], 1),
                'pitch': Curve(l['pitch_' + side]),
                'eq': [Curve(l['eq_' + side][band]) for band in ('low', 'mid', 'high')],
                'lp': Curve(l['filter_' + side]['lp_hz'], 20000, True),
                'hp': Curve(l['filter_' + side]['hp_hz'], 20, True),
                'stems': [Curve(v, 1) for v in lines]})
        self.unsupported = [k for k in ('loop_a', 'loop_b', 'scratch_a', 'scratch_b')
                            if data['lanes'].get(k)]
        if data.get('drum_build'):
            self.unsupported.append('drum_build')
        if data.get('insert_a'):
            self.unsupported.append('insert_a')
        if data.get('send_fx'):
            self.unsupported.append('send_fx')
        if not all(self.monotone_sources):
            self.unsupported.append('nonmonotone_source')
        if any(v <= 0 for c in self.curves for v in c['rate'].y):
            self.unsupported.append('nonpositive_rate')

    def advance_source(self, side, start, end):
        """Integrate linear rate against the piecewise-linear device clock."""
        if end <= start:
            return 0.0
        rate = self.curves[side]['rate']
        points = sorted({start, end, *(x for x in self.clock.x + rate.x if start < x < end)})
        return sum((self.clock.at(b) - self.clock.at(a)) * (rate.at(a) + rate.at(b)) / 2
                   for a, b in zip(points, points[1:]))

    def source_at(self, side, u):
        source = self.sources[side]
        if source.x:
            if u <= source.x[-1]:
                return source.at(u)
            return source.y[-1] + self.advance_source(side, source.x[-1], u)
        start = self.data.get('incoming_start_bar', 0) if side else 0
        origin = self.data['t_in_b' if side else 't_in_a']
        return origin + self.advance_source(side, start, u)

    def source_wall(self, side, source):
        """Invert the same source clock used for observation, including launch.

        Only monotone playback is supported. Loop/scratch/FX plans explicitly
        remain unavailable; a fabricated inverse would misplace voice evidence.
        Bisection also handles quadratic advancement under a linear rate ramp.
        """
        if self.unsupported:
            return None
        start_bar = self.data.get('incoming_start_bar', 0) if side else 0
        end_bar = self.end_bar if side else self.mix_bar
        start = self.data['t_in_b' if side else 't_in_a']
        end = self.data['t_end_b' if side else 't_out_a']
        begin_wall, end_wall = self.clock.at(start_bar), self.clock.at(end_bar)
        rate = self.curves[side]['rate']
        if source < start:
            return begin_wall + (source - start) / max(.01, rate.at(start_bar))
        if source >= end:
            return end_wall + (source - end) / max(.01, rate.at(end_bar))
        curve = self.sources[side]
        if not self.monotone_sources[side]:
            return None
        if curve.y and curve.y[0] <= source < curve.y[-1]:
            i = bisect_right(curve.y, source)
            fraction = (source - curve.y[i - 1]) / (curve.y[i] - curve.y[i - 1])
            return self.clock.at(curve.x[i - 1] + fraction * (curve.x[i] - curve.x[i - 1]))
        lo, hi = start_bar, end_bar
        for _ in range(40):
            mid = (lo + hi) / 2
            if self.source_at(side, mid) < source:
                lo = mid
            else:
                hi = mid
        return self.clock.at((lo + hi) / 2)

    def playing(self, side, wall, u):
        if wall < 0 or wall >= self.duration:
            return side == (0 if wall < 0 else 1)
        return u >= self.data.get('incoming_start_bar', 0) if side else wall < self.mix_end

    def control_gains(self, side, wall, u):
        """Dry power gains on the plan clock, including muted pre-roll and solo context."""
        if not self.playing(side, wall, u):
            return [[0.] * 3 for _ in self.curves[side]['stems']]
        if wall < 0 or wall >= self.duration:
            return [[1.] * 3 for _ in self.curves[side]['stems']]
        c = self.curves[side]
        x = max(0, min(1, (self.xfader.at(u) + 1) / 2))
        level = (x if side else 1 - x) * power(c['gain'].at(u))
        lp, hp = max(1, c['lp'].at(u)), max(1, c['hp'].at(u))
        bands = [level * power(c['eq'][band].at(u)) /
                 ((1 + (hz / lp) ** 4) * (1 + (hp / hz) ** 4))
                 for band, hz in enumerate((70, 600, 5000))]
        gains = []
        for lane in c['stems']:
            stem = max(0, min(1, lane.at(u))) ** 2
            gains.append([gain * stem for gain in bands])
        return gains

    def at(self, wall):
        u = self.inverse.at(wall)
        result = []
        for side, track in enumerate((self.a, self.b)):
            c = self.curves[side]
            sec = self.source_at(side, u)
            playing = self.playing(side, wall, u)
            if side == 0 and wall >= self.mix_end:
                sec = self.data['t_out_a'] + self.advance_source(side, self.mix_bar, u)
            # Context makes cuts measurable, and prevents silent preparation
            # from reading a stationary incoming source as audible material.
            if wall < 0:
                sec = (self.data['t_in_a'] + wall * c['rate'].at(0)) if playing else sec
            elif wall >= self.duration:
                end = self.data['t_end_b'] if side else self.data['t_out_a']
                sec = end + (wall - self.duration) * c['rate'].at(u)
            raw = track.at(sec)
            gains = self.control_gains(side, wall, u)
            heard = [[p * g for p, g in zip(r, gs)] for r, gs in zip(raw['power'], gains)] if raw else None
            level = None
            if raw:
                level = (projected(raw['matrix'], raw['power'], gains) / track.reference
                         if raw['matrix'] else sum(map(sum, heard)))
            rate, pitch = c['rate'].at(u), c['pitch'].at(u)
            if side and self.data.get('incoming_varispeed'):
                # Key lock off: the speed is also the transposition.
                pitch += 12 * math.log2(max(.001, rate))
            result.append({'raw': raw, 'heard': heard, 'level': level, 'gains': gains, 'source': sec,
                           'pitch': pitch, 'rate': rate, 'playing': playing})
        return u, result
