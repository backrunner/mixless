"""Projection of measured stem power through linear mixer controls."""
from math import isfinite, sqrt


def power(db):
    return 0.0 if db <= -90 else 10 ** (db / 10)


def stem_powers(frame, reference=1.):
    """Isolated lane powers, in persisted StemKind order."""
    matrix = frame.get('power')
    if matrix is not None:
        bands = matrix['bands']
        if len(bands) != 3 or any(len(m) != 21 or not all(map(isfinite, m))
                                  or min(m[:6]) < 0 for m in bands):
            raise ValueError('Malformed six-stem power matrix')
        return [[m[i] / reference for m in bands] for i in range(6)]
    voice, drums, backing = [[power(db) / reference for db in band] for band in frame['band_db']]
    # v2 measures Bass + Other together. Never add the bass a second time.
    bass = [backing[0], 0., 0.]
    if frame.get('bass_band_db') is not None:
        bass = [min(p, power(db) / reference) for p, db in zip(backing, frame['bass_band_db'])]
    return [voice, drums, [p - b for p, b in zip(backing, bass)], bass]


def projected(matrix, lanes, gains=None):
    """Total deck power, including signed correlations. Gains are power ratios.

    V2 returns the sum in the same units as the lanes. V3 returns raw
    power from the matrix. Only the diagonal belongs to solo measurements.
    """
    if len(lanes) != (6 if matrix is not None else 4) or (gains is not None and len(gains) != len(lanes)):
        raise ValueError('Inconsistent lane count in power projection')
    if matrix is None:
        if gains is None:
            return sum(map(sum, lanes))
        return sum(p * g for lane, line in zip(lanes, gains) for p, g in zip(lane, line))
    result = 0.
    for b, m in enumerate(matrix['bands']):
        amps = [sqrt(line[b]) for line in gains] if gains is not None else [1.] * 6
        value = sum(g * g * p for g, p in zip(amps, m))
        k = 6
        for i, g in enumerate(amps):
            for other in amps[i + 1:]:
                value += 2 * g * other * m[k]
                k += 1
        result += max(0., value)
    return result


def tonal_parts(lanes):
    return (0, 2, 3, 4) if len(lanes) == 6 else (0, 2, 3)


def backing_mid_high(lanes):
    return sum(lanes[2][1:]) + (sum(lanes[4][1:]) if len(lanes) == 6 else 0.)
