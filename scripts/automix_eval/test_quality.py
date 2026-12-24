"""Counterexamples for engineering scores, not listening labels."""
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from automix_eval import output, progression, quality
from automix_eval.perceptual import compare_reports, evaluate_set_naturalness
from automix_eval.signal import Plan
from automix_eval.test_observer import plan
from automix_eval.test_perceptual import _mock_eval, _mock_pcm


def shape(x):
    return [1 - x, 0., 0., 0., x, 0., 0.]


def profile(duration=8, balance=lambda t: .5, level=lambda t: -18):
    frames = []
    for i in range(-76, int(20 * duration) + 77):
        t = i / 20
        frames.append((level(t), shape(balance(t)) if level(t) > -70 else None))
    return {'first_center_sec': -3.8, 'frames': frames, 'source': {}}


def song(tid, sections=None, gain=1, scale=1, shift=0):
    def sec(i):
        return 2 * i * scale + shift
    return {
        'track_id': tid,
        'bars': [{'start_sec': sec(i), 'end_sec': sec(i + 1),
                  'rms': gain * .2, 'onset_density': .5, 'kick_salience': .25} for i in range(12)],
        'phrase_boundaries': [{'time_sec': sec(i), 'confidence': .8} for i in (2, 6, 10)],
        'sections': [{'start_sec': sec(i), 'end_sec': sec(j), 'label': label}
                     for i, j, label in (sections or [(0, 12, 'verse')])],
    }


def observed():
    return {'pair': [1, 2], 'handoff': {
        'status': 'observed', 'incoming_first_heard': {'source_seconds': 4., 'wall_seconds': 0.},
        'outgoing_last_heard': {'source_seconds': 12., 'wall_seconds': 8.},
        'overlap': {'runs_wall_seconds': [[0, 8]]}},
        'metrics': {'tonal_roughness': {'observed_seconds': 2, 'eligible_seconds': 2,
                                       'mean': .2, 'above_seconds': {'0.4': .1}}},
        'mixing': {'status': 'observed', 'score': 100., 'kind': 'blend', 'shared_beats': 32.},
        'integrity': {}, 'realism': {'levels': {'default': {'deviating': [], 'unknown': []}}}}


def inputs():
    pcm = _mock_pcm()
    t = pcm['transitions'][0]
    t.update(pair=[1, 2], profile=profile(), incoming_start=10., overlap_seconds=8.)
    pcm.update(version=3, transitions=[t], analyses_sha256='refs', plans_sha256='plans')
    observer = _mock_eval()
    observer['runs'][0]['pairs'] = [observed()]
    return observer, [plan()], [song(1), song(2)], pcm


class MasterScoreTests(unittest.TestCase):
    def test_gradual_change_beats_abrupt_swap_at_equal_loudness(self):
        slow = output.measure(profile(balance=lambda t: min(1, max(0, t / 8))), 8)
        cut = output.measure(profile(balance=lambda t: float(t >= 4)), 8)
        self.assertGreater(slow['score'], cut['score'])
        self.assertEqual(cut['level_continuity']['score'], 100)
        self.assertEqual(cut['spectral_naturalness']['largest_contributor']['kind'], 'motion')
        self.assertAlmostEqual(cut['spectral_naturalness']['worst_offset_sec'], 4, delta=.25)

    def test_respects_natural_changes_and_short_rests(self):
        oscillate = lambda t: float(round(t * 5) % 4 < 2)
        busy = output.measure(profile(balance=oscillate), 8)
        intruder = output.measure(profile(balance=lambda t: oscillate(t) if 0 < t < 8 else .5), 8)
        self.assertGreater(busy['score'], intruder['score'])
        short = output.measure(profile(level=lambda t: -40 if 1 <= t < 1.2 else -18), 8)
        long = output.measure(profile(level=lambda t: -40 if 1 <= t < 4 else -18), 8)
        self.assertGreater(short['score'], long['score'])
        self.assertEqual(long['level_continuity']['dip_seconds'], 3)

    def test_colour_is_separate_from_gain_and_cut_is_measured(self):
        score = lambda g: output.measure(profile(0, level=lambda t: g + (8 if t >= 0 else 0)), 0)
        self.assertEqual(score(-18)['score'], score(-30)['score'])
        self.assertEqual(score(-18)['spectral_naturalness']['score'], 100)
        self.assertLess(score(-18)['level_continuity']['score'], 100)
        self.assertEqual(score(-18)['level_continuity']['windows'], 8)

    def test_sub_jnd_level_ripple_scores_full_marks_while_audible_steps_drop(self):
        ripple = output.measure(profile(level=lambda t: -18 + (0.45 if 2 <= t < 5 else 0)), 8)
        self.assertEqual(ripple['level_continuity']['score'], 100)
        self.assertEqual(ripple['level_continuity']['anomaly_seconds'], 0)
        step3 = output.measure(profile(level=lambda t: -18 - (3.1 if 2 <= t < 5 else 0)), 8)
        step6 = output.measure(profile(level=lambda t: -18 - (6.0 if 2 <= t < 5 else 0)), 8)
        self.assertLess(step3['level_continuity']['score'], 95)
        self.assertGreater(step3['level_continuity']['anomaly_seconds'], 2.5)
        self.assertLess(step6['level_continuity']['score'], step3['level_continuity']['score'])

    def test_silence_never_gets_perfect_colour_or_level(self):
        full = output.measure(profile(level=lambda t: -120 if 0 <= t <= 8 else -18), 8)
        self.assertIsNone(full['score'])
        self.assertLess(full['level_continuity']['score'], 20)
        self.assertGreaterEqual(full['level_continuity']['silent_seconds'], 8)
        missing = output.measure(profile(level=lambda t: -120 if t < 0 else -18), 8)
        self.assertEqual(missing['status'], 'insufficient_context')
        self.assertIsNone(missing['score'])

    def test_invalid_profile_rejected(self):
        broken = profile()
        broken['frames'][0] = (-18., [float('nan')] * 7)
        with self.assertRaises(ValueError):
            output.measure(broken, 8)

    def test_bass_does_not_hide_a_sustained_loss_of_upper_bands(self):
        def imbalance(missing):
            data = profile()
            for i in range(len(data['frames'])):
                shares = [.80, .08, .04, .02, .02, .02, .02]
                if 110 <= i < 170:
                    for k in missing:
                        shares[0] += shares[k]
                        shares[k] = 0.
                data['frames'][i] = (-18, shares)
            return output.measure(data, 8)['spectral_naturalness']
        wide = imbalance([3, 4, 5, 6])
        self.assertLess(wide['score'], imbalance([6])['score'])
        self.assertEqual(wide['largest_contributor']['kind'], 'relative_balance')
        self.assertGreater(wide['anomaly_seconds'], 2.)
        self.assertLess(output._band_losses([1e-7], [0.])[0], .001)


class ProgressionTests(unittest.TestCase):
    def score(self, a, b, pair=None):
        tracks = {r['track_id']: progression.Arrangement(r) for r in (a, b)}
        return progression.measure(Plan(plan(), tracks), pair or observed(), tracks)

    def test_build_resolved_by_other_track_and_mid_drop_exit(self):
        build = song(1, [(0, 6, 'build_up'), (6, 12, 'drop')])
        answer = song(2, [(0, 6, 'build_up'), (6, 12, 'drop')])
        resolved = self.score(build, answer)
        self.assertFalse(resolved['unanswered_build'])
        self.assertEqual(resolved['arrival_section'], 'drop')
        self.assertGreater(resolved['score'], self.score(build, song(2))['score'])
        abandoned = song(1, [(0, 12, 'drop')])
        self.assertGreater(resolved['score'], self.score(abandoned, answer)['score'])

    def test_missing_evidence_and_mid_phrase_entry(self):
        pair = observed()
        pair['handoff']['incoming_first_heard']['source_seconds'] = 8.
        self.assertLess(self.score(song(1), song(2), pair)['phrase_fit'], 100)
        pair['handoff']['incoming_first_heard'] = None
        self.assertIsNone(self.score(song(1), song(2), pair)['score'])
        weak = song(1)
        weak['phrase_boundaries'] = []
        self.assertIsNone(self.score(weak, song(2))['score'])

    def test_timing_and_gain_changes_preserve_relative_bar_position(self):
        reference = progression.Arrangement(song(1))
        moved = progression.Arrangement(song(1, gain=.25, shift=6, scale=.75))
        self.assertEqual(reference.vectors, moved.vectors)
        self.assertEqual(reference.edge(7., True)['phrase_distance_bars'],
                         moved.edge(7. * .75 + 6, True)['phrase_distance_bars'])

    def test_concurrent_versus_opposed_groove_and_short_cut(self):
        a, b = song(1), song(2)
        for i in range(2, 6):
            a['bars'][i]['kick_salience'] = .25 * (i % 2)
            b['bars'][i]['kick_salience'] = .25 * (1 - i % 2)
        self.assertGreater(self.score(a, a | {'track_id': 2})['score'], self.score(a, b)['score'])
        pair = observed()
        pair['handoff']['overlap']['runs_wall_seconds'] = [[0, .2], [5, 5.1]]
        self.assertIsNone(self.score(a, b, pair)['overlap_contour_fit'])


class ScoringTests(unittest.TestCase):
    def test_plan_only_and_missing_harmony(self):
        observer, plans, analyses, pcm = inputs()
        report = evaluate_set_naturalness(observer, plans, analyses)
        self.assertIsNone(report['axes']['transition_quality'])
        self.assertIsNone(report['axes']['composite_naturalness'])
        self.assertFalse(compare_reports(report, report)['passed_non_regression'])
        observer['runs'][0]['pairs'][0]['metrics']['tonal_roughness']['observed_seconds'] = .2
        report = evaluate_set_naturalness(observer, plans, analyses, pcm)
        self.assertIsNone(report['quality']['transitions'][0]['review']['local_harmony_fit'])

    def test_weighting_and_missing_bounds(self):
        observer, plans, analyses, pcm = inputs()
        plans[0]['summary']['score'] = -999
        first = evaluate_set_naturalness(observer, plans, analyses, pcm)
        self.assertEqual(first['axes']['transition_quality'], 100)
        self.assertTrue(compare_reports(first, first)['passed_non_regression'])
        observer['runs'][0]['pairs'][0]['handoff']['status'] = 'unavailable'
        second = evaluate_set_naturalness(observer, plans, analyses, pcm)
        self.assertIsNone(second['axes']['transition_quality'])
        self.assertEqual(second['axes']['output_naturalness'], 100)
        self.assertFalse(compare_reports(first, second)['passed_non_regression'])
        summary = quality.summarize(first['quality']['transitions'] + second['quality']['transitions'])
        self.assertEqual(summary['transition_quality']['bounds'], [50., 100.])
        self.assertEqual(summary['transition_quality']['scored'], 1)

    def test_pair_mismatch_and_missing_occurrences_rejected(self):
        observer, plans, analyses, pcm = inputs()
        pcm['transitions'][0]['pair'] = [2, 1]
        with self.assertRaisesRegex(ValueError, 'Unmatched transition'):
            evaluate_set_naturalness(observer, plans, analyses, pcm)
        with self.assertRaisesRegex(ValueError, 'counts differ'):
            evaluate_set_naturalness(observer, plans * 2, analyses, pcm)

    def test_corpus_preserves_occurrences_and_rejects_duplicate_evidence(self):
        a = evaluate_set_naturalness(*inputs())
        b = deepcopy(a)
        with self.assertRaisesRegex(ValueError, 'Duplicate'):
            quality.corpus([('a', a), ('b', b)])
        b['quality']['analyses_sha256'] = 'different'
        b['quality']['transitions'][0]['transition_quality'] = 40.
        b['quality']['transitions'].append(dict(b['quality']['transitions'][0], index=1))
        pooled = quality.corpus([('a', a), ('b', b)])['summary']['transition_quality']
        self.assertEqual(pooled['mean'], 60.)
        self.assertEqual(pooled['worst_set'], 'b')
        b['version'] += 1
        with self.assertRaisesRegex(ValueError, 'matching'):
            quality.corpus([('a', a), ('b', b)])

    def test_hash_mismatch_refused_by_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            args = [sys.executable, '-B', str(Path(__file__).parents[1] / 'benchmark-natural-mix.py'), 'score']
            for key, contents in zip(('eval', 'plans', 'analyses', 'pcm'), inputs()):
                path = Path(tmp) / key
                path.write_text(json.dumps(contents))
                args.extend(['--' + key, str(path)])
            result = subprocess.run(args + ['--output', str(Path(tmp) / 'out')], capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('differ from', result.stderr)

    def test_pair_regression_visible_with_identical_mean_and_minimum(self):
        report = evaluate_set_naturalness(*inputs())
        base = report['quality']
        other = deepcopy(base['transitions'][0])
        other.update(index=1, transition_quality=60.)
        base['transitions'].append(other)
        base['summary'] = quality.summarize(base['transitions'])
        candidate = deepcopy(base)
        x, y = candidate['transitions']
        x['transition_quality'], y['transition_quality'] = y['transition_quality'], x['transition_quality']
        self.assertTrue(any('index 0' in flag for flag in quality.compare(base, candidate, 2.5)))
        # Minor single-pair trade-off (< 5.5 pts) does not fail when aggregate mean/p10 improve,
        # while an aggregate drop > 2.0 pts still flags immediately.
        improved = deepcopy(base)
        improved['transitions'][0]['transition_quality'] = 97.0
        improved['transitions'][1]['transition_quality'] = 72.0
        improved['summary'] = quality.summarize(improved['transitions'])
        self.assertEqual(quality.compare(base, improved, 2.0, pair_tolerance=5.5), [])
        regressed_mean = deepcopy(base)
        regressed_mean['transitions'][0]['transition_quality'] = 96.5
        regressed_mean['transitions'][1]['transition_quality'] = 58.0
        regressed_mean['summary'] = quality.summarize(regressed_mean['transitions'])
        self.assertTrue(any('mean dropped' in f for f in quality.compare(base, regressed_mean, 2.0, pair_tolerance=5.5)))
        candidate['analyses_sha256'] = 'different'
        with self.assertRaises(ValueError):
            quality.compare(base, candidate, 2.5)
