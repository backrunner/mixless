"""Compare the musical material either side of the heard exchange.

All times below are source seconds except the shared playback clock in
_overlap. No candidate merit or technique preference enters this score.
"""
from bisect import bisect_right
from statistics import mean

from .output import percentile

PEAKS = ('drop', 'chorus')
FEATURES = ('rms', 'kick_salience', 'onset_density')
WEIGHTS = (.5, .25, .25)


class Arrangement:
    def __init__(self, data):
        self.bars = data.get('bars') or []
        self.starts = [b['start_sec'] for b in self.bars]
        self.sections = data.get('sections') or []
        self.marks = [p['time_sec'] for p in data.get('phrase_boundaries', [])
                      if p.get('confidence', 0) >= .5]
        # Normalize each feature within its own track. A quiet master or an
        # isolated loud accent must not define the energy of the whole song.
        self.scale = [percentile([b[k] for b in self.bars if b.get(k, 0) > 0], .75)
                      for k in FEATURES]
        self.complete = all(all(k in b for k in FEATURES) for b in self.bars)
        self.vectors = [tuple(min(1., max(0., b.get(k, 0) / ref)) if ref else 0.
                              for k, ref in zip(FEATURES, self.scale)) for b in self.bars]

    def locate(self, sec):
        i = bisect_right(self.starts, sec) - 1
        if i < 0 or sec >= self.bars[i]['end_sec']:
            return None
        return i

    def edge(self, sec, outgoing):
        # A's final sample belongs before its exit. B enters after its cue.
        pos = sec - .0001 if outgoing else sec
        i = self.locate(pos)
        section = next((s for s in self.sections if s['start_sec'] <= pos < s['end_sec']), None)
        if (i is None or not self.marks or not self.scale[0] or not self.complete or section is None
                or section['label'] in ('unknown', 'silence')):
            return None
        bar = self.bars[i]['end_sec'] - self.starts[i]
        offset = min(abs(t - sec) for t in self.marks) / bar
        inside = min(sec - section['start_sec'], section['end_sec'] - sec) / bar
        # Within a quarter bar, a pickup or a short tail can straddle the mark.
        # Only charge a peak interruption when the bar carries active material.
        interior = min(1., max(0., (inside - .25) / 1.75))
        interrupted = (interior * self.vectors[i][0] if section['label'] in PEAKS else 0.)
        return {'source_sec': round(sec, 3), 'section': section['label'],
                'phrase_distance_bars': round(offset, 3),
                'peak_interruption': round(interrupted, 4)}


def _distance(a, b):
    return sum(w * abs(x - y) for w, x, y in zip(WEIGHTS, a, b))


def _join(a, b, exit_sec, arrival_sec):
    """How much of a change is foreign to *both* songs at this point?"""
    i, j = a.locate(exit_sec - .0001), b.locate(arrival_sec)
    if i is None or j is None:
        return None
    # Look half a local bar either side to tolerate a few frames of onset lag.
    def across(track, index, t):
        half = .5 * (track.bars[index]['end_sec'] - track.starts[index])
        return [track.vectors[k if k is not None else index]
                for k in (track.locate(t - half), track.locate(t + half))]
    before, continued = across(a, i, exit_sec)
    lead, after = across(b, j, arrival_sec)
    # Compare signed motion. A natural build -> drop is allowed, but an
    # equally large collapse in the opposite direction still costs points.
    return sum(w * max(0., min(0., x1 - x0, y1 - y0) - (y1 - x0),
                       (y1 - x0) - max(0., x1 - x0, y1 - y0))
               for x0, x1, y0, y1, w in zip(before, continued, lead, after, WEIGHTS))


def _overlap(plan, runs, a, b):
    """Compare concurrent changes, never two unrelated solo passages."""
    worst = None
    for lo, hi in runs:
        losses = []
        u, end = plan.inverse.at(lo), plan.inverse.at(hi)
        last = None
        # Use the integrated master clock and the two warped source clocks.
        # Reset after gaps. A short cut has no overlap contour to compare.
        while u < end - 1e-6:
            i = a.locate(plan.source_at(0, u))
            j = b.locate(plan.source_at(1, u))
            if i is None or j is None:
                last = None
            else:
                delta = tuple(x - y for x, y in zip(a.vectors[i], b.vectors[j]))
                if last is not None:
                    losses.append(_distance(delta, last) / 2)
                last = delta
            u += 1.
        if losses:
            # A short conflict should remain visible even on a long blend.
            width = min(4, len(losses))
            peak = max(mean(losses[i:i + width]) for i in range(len(losses) - width + 1))
            worst = max(peak, worst or 0.)
    return worst


def _peak_handoff(plan, pair, a, b, arrival):
    """A build can resolve on B while percussion from A finishes.

    Require marked section boundaries and a measured tonal release. A singer
    still in progress, a late entry or a peak already underway never qualifies.
    """
    h = pair['handoff']
    tonal = h.get('outgoing_last_tonal')
    last = h['outgoing_last_heard']
    runs = h.get('heard_runs_wall_seconds')
    if (not tonal or not runs or not any(lo <= last['wall_seconds'] <= hi for lo, hi in runs[1])
            or tonal['wall_seconds'] >= last['wall_seconds']
            or h['incoming_first_heard']['wall_seconds'] > last['wall_seconds']
            or pair.get('voice_exit_crossing') is not False
            or pair.get('voice_entry_crossing') is not False
            or pair['integrity'].get('vocal_phrase_damage') != 0):
        return None

    def marked_peak(track, pos):
        for i, section in enumerate(track.sections):
            start = section['start_sec']
            if section['label'] not in PEAKS or not start <= pos < section['end_sec']:
                continue
            j = track.locate(start)
            if j is None:
                return None
            bar = track.bars[j]['end_sec'] - track.starts[j]
            if not any(abs(start - mark) <= .25 * bar for mark in track.marks):
                return None
            return i, start, bar
        return None

    left = marked_peak(a, last['source_seconds'] - .0001)
    right = marked_peak(b, arrival)
    if not left or not right:
        return None
    i, downbeat, bar = left
    if (i == 0 or a.sections[i - 1]['label'] != 'build_up'
            or abs(a.sections[i - 1]['end_sec'] - downbeat) > 1e-4
            or abs(tonal['source_seconds'] - downbeat) > .5 * bar):
        return None
    # The incoming peak must take over within a local bar of tonal release
    # and A's final residual drum must leave within its opening bar.
    _, takeover, incoming_bar = right
    at_release = plan.source_at(1, plan.inverse.at(tonal['wall_seconds']))
    if (arrival - takeover > incoming_bar or abs(at_release - takeover) > incoming_bar
            or h['incoming_first_heard']['source_seconds'] > takeover + .25 * incoming_bar):
        return None
    return a.edge(tonal['source_seconds'], True)


def measure(plan, pair, arrangements, *, source_aware=False, landing_fit=None):
    h = pair['handoff']
    first, last = h.get('incoming_first_heard'), h.get('outgoing_last_heard')
    if h.get('status') != 'observed' or not first or not last:
        return {'status': 'missing_heard_edges', 'score': None}
    a, b = [arrangements[i] for i in pair['pair']]
    exit_sec, entry_sec = last['source_seconds'], first['source_seconds']
    exit_edge, entry_edge = a.edge(exit_sec, True), b.edge(entry_sec, False)
    # With a long blend B may be well past its entry by A's departure.
    wall = max(first['wall_seconds'], last['wall_seconds'])
    arrival = entry_sec if wall == first['wall_seconds'] else plan.source_at(1, plan.inverse.at(wall))
    join = _join(a, b, exit_sec, arrival)
    if exit_edge is None or entry_edge is None or join is None:
        return {'status': 'missing_structure', 'score': None, 'exit': exit_edge, 'entry': entry_edge}

    release = _peak_handoff(plan, pair, a, b, arrival) if source_aware else None
    scored_exit = release or exit_edge
    overlap = _overlap(plan, h['overlap']['runs_wall_seconds'], a, b)
    phrase = mean(min(1., max(0., (edge['phrase_distance_bars'] - .25) / 1.75))
                  for edge in (scored_exit, entry_edge))
    interruption = max(scored_exit['peak_interruption'], entry_edge['peak_interruption'])
    # A build ending on an actual peak can be answered across tracks. Check
    # the arrival section, not just B's first (often drums-only) instant.
    landing = next((s['label'] for s in b.sections if s['start_sec'] <= arrival < s['end_sec']), None)
    if landing in (None, 'unknown', 'silence'):
        return {'status': 'missing_landing', 'score': None}
    lost_build = exit_edge['section'] == 'build_up' and landing not in (*PEAKS, 'build_up')
    section = max(interruption, float(lost_build))
    movement = max(join, overlap or 0.)
    if landing_fit:
        if landing_fit['status'] != 'observed':
            return {'status': 'missing_drop_landing', 'score': None}
        # Charge a weak drop once within the existing movement axis.
        movement = max(movement, min(1., max(0., (landing_fit['deficit'] - 3.) / 6.)))
    return {
        'status': 'observed',
        'score': round(100 * (1 - (.30 * phrase + .35 * section + .35 * movement)), 2),
        'exit': exit_edge, 'entry': entry_edge, 'arrival_section': landing,
        **({'peak_handoff_release': release} if source_aware else {}),
        'arrival_source_sec': round(arrival, 3), 'unanswered_build': lost_build,
        'phrase_fit': round(100 * (1 - phrase), 2),
        'section_fit': round(100 * (1 - section), 2),
        'join_fit': round(100 * (1 - join), 2),
        'overlap_contour_fit': round(100 * (1 - overlap), 2) if overlap is not None else None,
    }
