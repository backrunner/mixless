"""Counterexamples for full-window source attribution and cross-track payoffs."""
from copy import deepcopy
import unittest

from automix_eval import output, perceptual, progression
from automix_eval.perceptual import compare_reports, evaluate_set_naturalness
from automix_eval.signal import Plan
from automix_eval.test_observer import plan
from automix_eval.test_quality import inputs, observed, profile, song


def passage(gain=0, fault=0, shift=0):
    def level(t):
        return -18 - (10 if 1 < t - shift < 3 else 0) + gain + (fault if 1.5 < t < 2.5 else 0)
    return profile(level=level, balance=lambda t: .01 if 1 < t - shift < 3 else .5)


def score(master, a, b, edges=(4, 5), runs=None, gains=None):
    data = dict(master, originals=[a['frames'], b['frames']])
    timing = (edges, runs or [[(-4, edges[1])], [(edges[0], 12)]]) if edges else None
    return output.measure(data, 8, source_aware=True, timing=timing, gains=gains)


class ReferenceTests(unittest.TestCase):
    def test_authored_change_keeps_its_shape_and_level(self):
        result = score(passage(), passage(9), profile())
        self.assertEqual(result['score'], 100)
        self.assertEqual(result['attribution']['source_trim_db'], [-9, 0])
        self.assertEqual(score(passage(-6), passage(9), profile())['score'], 100)
        self.assertLess(score(passage(), passage(shift=1), profile())['score'], 90)
        self.assertLess(score(passage(), profile(), passage())['score'], 90)

    def test_artificial_loss_survives_authored_rest_and_mute(self):
        for db in (-12, 18):
            damaged = score(passage(fault=db), passage(), profile())
            self.assertLess(damaged['level_continuity']['score'], 80)
            self.assertEqual(damaged['spectral_naturalness']['score'], 100)
        muted = score(passage(fault=-90), passage(), profile())
        self.assertGreater(muted['level_continuity']['silent_seconds'], .8)
        self.assertLess(muted['level_continuity']['score'], 70)

    def test_opposed_motion_and_same_colour_gain_are_separate(self):
        # An equally big downward step cannot excuse an upward step.
        opposed = profile(level=lambda t: -8 if 1 < t < 3 else -18,
                          balance=lambda t: .99 if 1 < t < 3 else .5)
        reverse = score(passage(), opposed, profile())
        raw = output.measure(passage(), 8)
        for axis in ('level_continuity', 'spectral_naturalness'):
            self.assertEqual(reverse[axis]['score'], raw[axis]['score'])
        # A shifted arrangement stays aligned when all three clocks move.
        shifted = score(passage(shift=1), passage(shift=1), profile(), edges=(5, 6))
        self.assertEqual(shifted['score'], 100)

    def test_both_sides_must_agree_and_short_entries_do_not_excuse_gaps(self):
        self.assertLess(score(passage(), passage(), profile(), edges=(0, 6))['score'], 90)
        self.assertEqual(score(passage(), passage(), passage(), edges=(0, 6))['score'], 100)
        runs = [[(-4, 5)], [(0, .1), (4, 12)]]
        self.assertEqual(score(passage(), passage(), profile(), (0, 5), runs)['score'], 100)
        self.assertLess(score(passage(), passage(), passage(), (0, 5),
                              [[(-4, .1)], [(4, 12)]])['score'], 90)

    def test_power_weighted_blend_credits_authored_dip_without_excusing_fader_slam(self):
        import math
        from automix_eval.test_quality import shape
        a, b = passage(), profile()
        # Smooth 90%/10% blend: A enters its authored -10 dB breakdown while B holds a soft pad.
        mixed_frames = []
        gains = []
        for (la, sa), (lb, sb) in zip(a['frames'], b['frames']):
            pa, pb = 0.9 * (10 ** (la / 10)), 0.1 * (10 ** (lb / 10))
            p = pa + pb
            s = [(pa * x + pb * y) / p for x, y in zip(sa, sb)]
            mixed_frames.append((10 * math.log10(p), s))
            gains.append((0.9, 0.1))
        mixed = {'first_center_sec': a['first_center_sec'], 'frames': mixed_frames, 'source': {}}
        smooth = score(mixed, a, b, edges=(0, 6), gains=gains)
        self.assertGreaterEqual(smooth['score'], 99)

        # Negative counterexample: stationary loud A (-12) and quiet B (-24), violent fader slam at t=4.
        loud_a = profile(level=lambda t: -12)
        quiet_b = profile(level=lambda t: -24)
        slam_master = profile(level=lambda t: -12 if t < 4 else -24)
        slam_gains = [(1.0, 0.05) if (a['first_center_sec'] + i * .05) < 4 else (0.05, 1.0)
                      for i in range(len(slam_master['frames']))]
        slammed = score(slam_master, loud_a, quiet_b, edges=(0, 8), gains=slam_gains)
        self.assertLess(slammed['level_continuity']['score'], 85)

    def test_loss_before_entry_in_core_and_after_release(self):
        flat = profile()
        for position in (1., 4., 6.):
            muffled = profile(balance=lambda t: .001 if position < t < position + 1 else .5)
            result = score(muffled, flat, flat)
            self.assertLess(result['spectral_naturalness']['score'], 90)
            self.assertEqual(result['level_continuity']['score'], 100)
            self.assertGreaterEqual(result['spectral_naturalness']['anomaly_seconds'], .9)
        central = profile(level=lambda t: -32 if 4 < t < 5 else -18)
        self.assertLess(score(central, flat, flat)['score'], output.measure(central, 8)['score'])

    def test_missing_and_invalid_source_intervals(self):
        p = passage()
        self.assertEqual(score(p, p, p, edges=None)['score'], output.measure(p, 8)['score'])
        unknown = deepcopy(p)
        unknown['frames'] = [None] * len(p['frames'])
        self.assertLess(score(p, unknown, p)['score'], 90)
        unknown['frames'].pop()
        with self.assertRaisesRegex(ValueError, 'clocks'):
            score(p, unknown, p)
        with self.assertRaisesRegex(ValueError, 'intervals'):
            score(p, p, p, runs=[[(4, 2)], []])

    def test_observer_and_hash_guards_and_v3_history(self):
        args = inputs()
        pcm = args[-1]
        old = evaluate_set_naturalness(*args)
        self.assertEqual(old['version'], 3)
        pcm['version'] = 4
        pcm['source_blake3'] = ['blake3-' + c * 64 for c in 'ad']
        pcm['transitions'][0]['profile']['originals'] = [profile()['frames'] for _ in range(2)]
        with self.assertRaisesRegex(ValueError, 'evaluate-automix'):
            evaluate_set_naturalness(*args)
        h = args[0]['runs'][0]['pairs'][0]['handoff']
        h['heard_runs_wall_seconds'] = [[[-1, 8]], [[0, 9]]]
        new = evaluate_set_naturalness(*args)
        self.assertEqual(new['version'], perceptual.VERSION)
        self.assertEqual(new['quality']['summary']['source_attribution']['compared'], 1)
        self.assertEqual(new['quality']['transitions'][0]['unadjusted_output'],
                         old['quality']['transitions'][0]['output'])
        with self.assertRaisesRegex(ValueError, 'versions'):
            compare_reports(old, new)
        pcm['source_blake3'][0] = 'blake3-'
        with self.assertRaisesRegex(ValueError, 'content hashes'):
            evaluate_set_naturalness(*args)
        other = deepcopy(new)
        other['quality']['source_blake3'].reverse()
        with self.assertRaisesRegex(ValueError, 'source recordings'):
            compare_reports(new, other)


class PeakHandoffTests(unittest.TestCase):
    def test_percussion_tail_can_carry_an_answered_build(self):
        a = song(1, [(0, 6, 'build_up'), (6, 12, 'chorus')])
        b = song(2, [(0, 6, 'build_up'), (6, 12, 'drop')])
        pair = observed()
        h = pair['handoff']
        h['heard_runs_wall_seconds'] = [[[-1., 9.9]], [[0., 12.]]]
        h['outgoing_last_heard'] = {'source_seconds': 13.9, 'wall_seconds': 9.9}
        h['outgoing_last_tonal'] = {'source_seconds': 12.1, 'wall_seconds': 8.1}
        pair.update(voice_exit_crossing=False, voice_entry_crossing=False,
                    integrity={'vocal_phrase_damage': 0})

        def check(data, left=a, right=b, enabled=True):
            arr = {t['track_id']: progression.Arrangement(t) for t in (left, right)}
            return progression.measure(Plan(plan(12), arr), data, arr, source_aware=enabled)

        good = check(pair)
        self.assertGreater(good['score'], check(pair, enabled=False)['score'])
        self.assertEqual(good['peak_handoff_release']['source_sec'], 12.1)
        self.assertEqual(good['exit']['source_sec'], 13.9)
        for changed in (dict(voice_exit_crossing=True), dict(voice_entry_crossing=True),
                        dict(integrity={'vocal_phrase_damage': 1}), dict(integrity={})):
            self.assertIsNone(check(pair | changed)['peak_handoff_release'])
        self.assertIsNone(check(pair, left=song(1, [(0, 12, 'drop')]))['peak_handoff_release'])
        self.assertIsNone(check(pair, right=song(2, [(0, 12, 'chorus')]))['peak_handoff_release'])
        h['heard_runs_wall_seconds'][1] = [[0., 2.]]
        self.assertIsNone(check(pair)['peak_handoff_release'])
        h['heard_runs_wall_seconds'][1] = [[0., 12.]]
        h['outgoing_last_tonal']['source_seconds'] = 13.7
        self.assertIsNone(check(pair)['peak_handoff_release'])
