"""Matched recording checks for comparisons across stem layouts."""
from statistics import mean


def validate(four, six):
    if len(four) < 2 or len(four) != len(six):
        raise ValueError('Expected matching playlists with at least two tracks')
    if len({t['track_id'] for t in six}) != len(six):
        raise ValueError('Use one occurrence per recording in this paired audit')
    for i, (a, b) in enumerate(zip(four, six)):
        for track, version in ((a, 2), (b, 3)):
            stems = track.get('stems') or {}
            if stems.get('version') != version or not stems.get('frames'):
                raise ValueError(f'Expected complete v{version} evidence at index {i}')
            frames = stems['frames']
            # The offline analyzer may omit the UI waveform. Check the
            # actual audio evidence independently of TrackAnalysis.partial.
            if (abs(frames[0]['start_sec']) >= .001
                    or abs(frames[-1]['end_sec'] - track['duration_sec']) >= .05
                    or any(f['end_sec'] <= f['start_sec'] for f in frames)
                    or any(abs(x['end_sec'] - y['start_sec']) >= .001 for x, y in zip(frames, frames[1:]))):
                raise ValueError(f'Incomplete stem coverage at index {i}')
            if any((f.get('power') is not None) != (version == 3) for f in frames):
                raise ValueError(f'Wrong power matrix layout at index {i}')
        if a['stems'].get('notes_sha256') != b['stems'].get('notes_sha256'):
            raise ValueError(f'Different note models at index {i}')
        if any(a[key] != b[key] for key in ('track_id', 'duration_sec', 'sample_rate', 'tempo')):
            raise ValueError(f'Different recording order or clock at index {i}')
        # Vocal confidence and stem-weighted bars can legitimately differ.
        # Require the original mixture measurements on the same source clock.
        left, right = a.get('moments'), b.get('moments')
        if (not left or not right or len(left) != len(right)
                or any(x[k] != y[k] for x, y in zip(left, right)
                       for k in ('start_sec', 'end_sec', 'rms', 'band_db', 'onset'))):
            raise ValueError(f'Different mixture evidence at index {i}')


def paired(left, right, axis):
    if (len(left) != len(right)
            or any(x['pair'] != y['pair'] for x, y in zip(left, right))):
        raise ValueError('Use identical ordered pairs for paired differences')
    known = [(x[axis], y[axis]) for x, y in zip(left, right)
             if x[axis] is not None and y[axis] is not None]
    deltas = [y - x for x, y in known]
    return {
        'total': len(left), 'paired': len(known),
        'missing_four': sum(x[axis] is None for x in left),
        'missing_six': sum(x[axis] is None for x in right),
        'four': round(mean(x for x, _ in known), 2) if known else None,
        'six': round(mean(y for _, y in known), 2) if known else None,
        'six_minus_four': round(mean(deltas), 2) if known else None,
        'higher': sum(d > 0 for d in deltas), 'lower': sum(d < 0 for d in deltas),
        'equal': deltas.count(0),
    }
