"""Matched controls on synthetic evidence, independent of model accuracy."""
from copy import deepcopy
import unittest

from automix_eval.test_observer import curve, plan, track
from automix_eval.test_quality import inputs
from automix_eval import drop, layouts, quality, realism
from automix_eval.metrics import evaluate_set
from automix_eval.power import projected, stem_powers
from automix_eval.signal import Plan, Track, heard_chroma


def six(tid):
    data = track(tid, duration=12)
    stems = data['stems']
    stems['version'] = 3
    stems['notes'] = [dict(stem=name, midi=midi, start_sec=0., end_sec=12., confidence=1.)
                      for name, midi in [('keys', 64), ('instruments', 62), ('bass', 48)]]
    for f in stems['frames']:
        # Equal power in Other and Keys, partial cancellation. SFX has no notes.
        m = [0., 0., 1., .5, 1., 1.] + [0.] * 15
        m[16] = -.5
        f['power'] = {'bands': [m] * 3}
    data['moments'] = [{'start_sec': 0, 'end_sec': .05, 'rms': .2, 'band_db': [-12.] * 3, 'onset': .3}]
    return data


def mix(values):
    lines = [curve((0, g)) for g in values]
    return {'incoming': lines, 'outgoing': lines}


class LayoutTests(unittest.TestCase):
    def test_four_controls_replayed_against_six_match_linked_six(self):
        tracks = {i: Track(six(i)) for i in (1, 2)}
        a, b = plan(), plan()
        a['stem_mix'] = mix([1., 1., .3, .1])
        b['six_stem_mix'] = mix([1., 1., .3, .1, .3, .3])
        def run(p):
            result = evaluate_set([p], tracks)
            realism.annotate(result, [p], tracks)
            return result
        self.assertEqual(run(a), run(b))
        self.assertAlmostEqual(tracks[1].reference, 7.5)
        self.assertAlmostEqual(tracks[1].totals[10], 1.)

    def test_muted_notes_are_excluded_and_sfx_has_no_pitch(self):
        tracks = {i: Track(six(i)) for i in (1, 2)}
        for lane, pitch in [(2, 2), (3, 0), (4, 4), (5, None)]:
            p = plan()
            p['six_stem_mix'] = mix([int(i == lane) for i in range(6)])
            deck = Plan(p, tracks).at(2)[1][1]
            self.assertGreater(deck['level'], .01)
            chroma = heard_chroma(deck)
            if pitch is None:
                self.assertIsNone(chroma)
            else:
                self.assertEqual(chroma[pitch], 1.)
        p['six_stem_mix'] = mix([0] * 6)
        self.assertEqual(Plan(p, tracks).at(2)[1][1]['level'], 0.)

    def test_signed_power_and_bass_are_counted_once(self):
        frame = six(1)['stems']['frames'][0]
        lanes = stem_powers(frame)
        gains = [[v] * 3 for v in (0., 0., 1., 0., .25, 0.)]
        self.assertAlmostEqual(projected(frame['power'], lanes, gains), 3 * (1. + .25 - .5))
        four = track(1)['stems']['frames'][0]
        four['bass_band_db'] = [-10, -13, -120]
        self.assertAlmostEqual(stem_powers(four)[3][1], 10 ** -1.3)
        self.assertAlmostEqual(sum(x[1] for x in stem_powers(four)[2:]), .1)

    def test_missing_or_mixed_evidence_never_becomes_unity(self):
        a, b = six(1), six(2)
        p = plan()
        p['six_stem_mix'] = mix([1.] * 6)
        with self.assertRaisesRegex(ValueError, 'v3'):
            Plan(p, {1: Track(a), 2: Track(track(2))})
        b['stems']['frames'][5].pop('power')
        with self.assertRaisesRegex(ValueError, 'power'):
            Track(b)
        p['stem_mix'] = mix([1.] * 4)
        with self.assertRaisesRegex(ValueError, 'Ambiguous'):
            Plan(p, {1: Track(a), 2: Track(a)})

    def test_render_without_originals_can_use_six_envelopes(self):
        observer, plans, recordings, pcm = inputs()
        plans[0]['six_stem_mix'] = mix([1.] * 6)
        merged = [dict(six(r['track_id']), **r) for r in recordings]
        score = quality.evaluate(pcm, plans, merged, observer['runs'][0]['pairs'])
        self.assertEqual(score['transitions'][0]['transition_quality'], 100.)

    def test_matched_reference_and_paired_coverage(self):
        right = [six(1), six(2)]
        left = deepcopy(right)
        for t in left:
            t['stems']['version'] = 2
            for frame in t['stems']['frames']:
                del frame['power']
        right[0]['partial'] = True  # Standalone analyzer without a library waveform.
        layouts.validate(left, right)
        frame = left[0]['stems']['frames'].pop()
        with self.assertRaisesRegex(ValueError, 'coverage'):
            layouts.validate(left, right)
        left[0]['stems']['frames'].append(frame)
        with self.assertRaisesRegex(ValueError, 'order'):
            layouts.validate(left, right[::-1])
        power = right[1]['stems']['frames'][0].pop('power')
        with self.assertRaisesRegex(ValueError, 'power'):
            layouts.validate(left, right)
        right[1]['stems']['frames'][0]['power'] = power
        left[1]['moments'][0]['rms'] *= .5
        with self.assertRaisesRegex(ValueError, 'mixture'):
            layouts.validate(left, right)
        rows = [{'pair': [i, i+1], 'score': n} for i, n in enumerate([50, 100, None])]
        after = [dict(row, score=n) for row, n in zip(rows, [60, None, 20])]
        comparison = layouts.paired(rows, after, 'score')
        self.assertEqual(comparison['paired'], 1)
        self.assertEqual(comparison['six_minus_four'], 10.)
        with self.assertRaises(ValueError):
            layouts.paired(rows, after[::-1], 'score')


class LandingTests(unittest.TestCase):
    def measure(self, density, high, gain=0., first=0, enough=True):
        data = [track(i, duration=12) for i in (1, 2)]
        for i, t in enumerate(data):
            t['bars'] = [dict(start_sec=j, end_sec=j+1, onset_density=density if i else 48.)
                         for j in range(12)]
        p = plan(0)
        p['summary']['strategy'] = 'drop_cut'
        frames = []
        for i in range(-60, 60 if enough else 10):
            treble = .2 if i < first else high
            frames.append([-16 + gain, [.1, .2, 0., .7 - treble, 0., treble, 0.]])
        return drop.measure(Plan(p, {t['track_id']: Track(t) for t in data}),
                            {'first_center_sec': -3., 'frames': frames})

    def test_a_single_impact_does_not_mask_a_weak_drop(self):
        for gain in [-12., 0., 8.]:
            self.assertTrue(self.measure(10., .02, gain, first=8)['weak_landing'])
            self.assertFalse(self.measure(48., .02, gain)['weak_landing'])
            self.assertFalse(self.measure(10., .2, gain)['weak_landing'])
        self.assertEqual(self.measure(10., .02, enough=False)['status'], 'insufficient_context')


    def test_preroll_uses_fader_exchange_inside_the_overlap(self):
        p = plan(8)
        p['summary']['strategy'] = 'drop_cut'
        p['lanes']['xfader'] = curve((0, -1), (3, -1), (3.25, 0), (4, 1))
        tracks = {}
        for i in (1, 2):
            t = track(i)
            t['bars'] = [dict(start_sec=j, end_sec=j+1, onset_density=48.) for j in range(30)]
            tracks[i] = Track(t)
        frames = [[-14. if i < 130 else -21., [.1, .2, .2, .1, .1, .1, .2]] for i in range(240)]
        measured = drop.measure(Plan(p, tracks), {'first_center_sec': 0., 'frames': frames})
        self.assertEqual(measured['level_step'], -7.)
        self.assertTrue(measured['weak_landing'])

    def test_movement_takes_the_worse_loss_only_once(self):
        observer, plans, recordings, pcm = inputs()
        pair = observer['runs'][0]['pairs'][0]
        plans[0]['summary']['strategy'] = 'drop_cut'
        pair['drop_landing'] = {'status': 'observed', 'deficit': 6.}

        def score():
            return quality.evaluate(pcm, plans, recordings, [pair])['transitions'][0]['progression_match']

        self.assertEqual(score(), 82.5)
        pair['drop_landing']['deficit'] = 12.
        self.assertEqual(score(), 65.)
        pair['drop_landing'] = {'status': 'insufficient_context'}
        self.assertIsNone(score())
