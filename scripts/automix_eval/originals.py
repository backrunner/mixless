"""Attribute master excursions to time-aligned recordings, never to a plan score."""
import math
from statistics import median
from typing import NamedTuple


def _distance(a, b):
    # Hellinger distance on energy shares. The square root gives quieter
    # audible bands a voice without treating a nearly empty band as full scale.
    return math.sqrt(.5 * sum((math.sqrt(x) - math.sqrt(y)) ** 2 for x, y in zip(a, b)))


def _band_losses(shape, clipped):
    # Relative amplitude catches simultaneous loss of presence and treble
    # under a loud bass line. A soft floor 30 dB below total power keeps near
    # empty bins from dominating. One missing band alone has limited weight.
    return [1 - math.sqrt((min(x, y) + .001) / (max(x, y) + .001))
            for x, y in zip(shape, clipped)]


def check_frame(row):
    level, shape = row
    if (not math.isfinite(level) or (shape is not None and (
            len(shape) != 7 or not all(math.isfinite(x) and x >= 0 for x in shape)
            or abs(sum(shape) - 1) > .0001))):
        raise ValueError('Invalid 400 ms PCM profile')


def active(row):
    return row is not None and row[0] > -70 and row[1] is not None


def deck_gains(plan, profile, step=.05):
    """Broadband dry routing power gains per 400 ms master window."""
    if plan is None or plan.unsupported:
        return None
    frames = profile['frames']
    if not frames:
        return []
    offset = plan.clock.at(plan.data.get('incoming_start_bar', 0))
    first = profile['first_center_sec']
    both_tracks = (plan.a is not None and hasattr(plan.a, 'at')
                   and plan.b is not None and hasattr(plan.b, 'at'))
    point_gains = []
    for i in range(len(frames)):
        wall = offset + first + i * step
        if both_tracks:
            _, decks = plan.at(wall)
            pair = []
            for d in decks:
                if not d['playing']:
                    pair.append(0.)
                    continue
                raw = sum(map(sum, d['raw']['power'])) if d['raw'] else 0.
                if raw > 1e-9 and d['heard'] is not None:
                    pair.append(max(0., sum(map(sum, d['heard'])) / raw))
                else:
                    pair.append(max(0., sum(map(sum, d['gains'])) / 12.))
            point_gains.append((pair[0], pair[1]))
        else:
            u = plan.inverse.at(wall)
            point_gains.append(tuple(
                max(0., sum(map(sum, plan.control_gains(side, wall, u))) / 12.)
                for side in (0, 1)
            ))
    n = len(point_gains)
    smoothed = []
    for i in range(n):
        idxs = (max(0, i - 3), i, min(n - 1, i + 3))
        smoothed.append((
            sum(point_gains[k][0] for k in idxs) / 3.,
            sum(point_gains[k][1] for k in idxs) / 3.,
        ))
    return smoothed


class Residual(NamedTuple):
    depth: float
    colour: float
    jump: float
    motion: float


class References:
    """A source is evidence only where the observer can establish its role."""

    def __init__(self, profile, times, duration, timing, gains=None):
        self.originals = profile.get('originals')
        if not self.originals or len(self.originals) != 2:
            raise ValueError('Expected two original source profiles')
        if gains is not None and len(gains) != len(times):
            raise ValueError('Routing gain and master clocks differ')
        self.gains = gains
        self.trim = []
        for side, frames in enumerate(self.originals):
            if len(frames) != len(times):
                raise ValueError('Source and master clocks differ')
            diffs = []
            for t, raw, master in zip(times, frames, profile['frames']):
                if raw is None:
                    continue
                check_frame(raw)
                # Only use solo playback. A corrective ride or an artificial
                # dip in the transition must not redefine the gain reference.
                solo = t <= -.2 if side == 0 else t >= duration + .2
                if solo and active(raw) and active(master):
                    diffs.append(master[0] - raw[0])
            self.trim.append(median(diffs) if len(diffs) >= 8 else None)
        self.focus = None
        self.support = 0
        self.runs = ()
        if timing is not None:
            edges, runs = timing
            if not all(math.isfinite(t) for t in edges):
                raise ValueError('Non-finite heard boundary')
            if len(runs) != 2 or any(not (math.isfinite(lo) and math.isfinite(hi) and lo < hi)
                                     for side in runs for lo, hi in side):
                raise ValueError('Invalid source activity intervals')
            self.runs = runs
            # Include the silence between non-overlapping decks.
            self.focus = tuple(sorted(max(0., min(t, duration)) for t in edges))

        self.roles = [self._sides(t) for t in times]

    def _sides(self, t):
        # Count any deck heard within this complete 400 ms window. A
        # momentary opening must not excuse a fault in a subsequent solo.
        return tuple(side for side, runs in enumerate(self.runs)
                     if any(lo < t + .2 and hi > t - .2 for lo, hi in runs))

    def _shares(self, i, sides):
        if len(sides) == 1:
            return (1.,)
        if self.gains is not None:
            raw = tuple(max(0., float(self.gains[i][s])) for s in sides)
            total = sum(raw)
            if total > 1e-9:
                return tuple(g / total for g in raw)
        return tuple(1. / len(sides) for _ in sides)

    def _mixture(self, k, sides, shares):
        total_power = 0.
        weighted_bands = [0.] * 7
        for side, share in zip(sides, shares):
            raw, trim = self.originals[side], self.trim[side]
            if trim is None or raw[k] is None:
                return None
            if active(raw[k]):
                level, bands = raw[k]
                p = share * (10. ** ((level + trim) / 10.))
                total_power += p
                for b in range(7):
                    weighted_bands[b] += p * bands[b]
        if total_power <= 1e-7:
            return None
        return 10. * math.log10(total_power), [w / total_power for w in weighted_bands]

    def residual(self, frames, i, half):
        """Source-relative caps on context loss. Never suppress unobserved steps.

        Compare against the power-weighted convex mixture of whole participating
        recordings (never picking different recordings per band). Hold midpoint
        blend shares fixed across flanking windows so authored source dynamics
        are credited without excusing control-induced fader slams.
        """
        sides = self.roles[i]
        if not sides or not active(frames[i]):
            return None
        shares = self._shares(i, sides)
        mid = self._mixture(i, sides, shares)
        if mid is None:
            return None
        master, shape = frames[i]
        ref_level, ref_bands = mid
        depth = abs(master - ref_level)
        colour = max(_distance(shape, ref_bands),
                     math.sqrt(sum(x * x for x in _band_losses(shape, ref_bands)) / len(shape)))
        left, right = i - half, i + half
        jump = motion = math.inf
        if (self.roles[left] == sides == self.roles[right]
                and active(frames[left]) and active(frames[right])):
            lo_ref = self._mixture(left, sides, shares)
            hi_ref = self._mixture(right, sides, shares)
            if lo_ref is not None and hi_ref is not None:
                jump = abs((frames[right][0] - frames[left][0]) - (hi_ref[0] - lo_ref[0]))
                # Signed square-root power motion in the seven bands.
                delta = ((math.sqrt(y) - math.sqrt(x)) - (math.sqrt(v) - math.sqrt(u))
                         for x, y, u, v in zip(frames[left][1], frames[right][1], lo_ref[1], hi_ref[1]))
                motion = math.sqrt(.5 * sum(x * x for x in delta))
        self.support += 1
        return Residual(depth, colour, jump, motion)
