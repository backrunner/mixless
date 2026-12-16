"""Counterexamples for handoff review on fixed master and original profiles."""
import unittest

from automix_eval import quality
from automix_eval.perceptual import compare_reports, evaluate_set_naturalness
from automix_eval.test_observer import curve, plan, track
from automix_eval.test_quality import inputs, profile


def fixture(duration=8, first=0, last=8, master=None, originals=None, delay=0):
    observer, plans, analyses, pcm = inputs()
    plans[0] = plan(duration + delay)
    plans[0]['incoming_start_bar'] = 4 * delay / (duration + delay) if delay else 0
    analyses[1]['stems'] = track(2, duration=15)['stems']
    pair = observer['runs'][0]['pairs'][0]
    pair['audible_overlap_seconds'] = max(0., last - first)
    pair['metrics']['grid_phase_ms'] = dict(eligible_seconds=0, observed_seconds=0)
    pair['handoff'].update(
        incoming_first_heard=dict(wall_seconds=first + delay + .025, source_seconds=4 + first + .025),
        outgoing_last_heard=dict(wall_seconds=last + delay - .025, source_seconds=4 + last + delay - .025),
        heard_runs_wall_seconds=[[[-1, last + delay]], [[first + delay, duration + delay + 1]]],
        overlap={'runs_wall_seconds': [[first + delay, last + delay]] if first < last else []})
    pcm.update(version=4, source_blake3=['blake3-' + c * 64 for c in 'ab'])
    sources = originals or [profile(duration), profile(duration)]
    data = dict(master or profile(duration), originals=[p['frames'] for p in sources])
    pcm['transitions'][0].update(overlap_seconds=duration, profile=data)
    return observer, plans, analyses, pcm


def review(args):
    return evaluate_set_naturalness(*args)['quality']['transitions'][0]['seam']


def jump(db, when=0):
    return profile(level=lambda t: -18 + (db if t >= when else 0))


class HandoffReviewTests(unittest.TestCase):
    def test_flat_hard_cut_and_short_overlap_are_legal(self):
        cut = review(fixture(0, last=0))
        self.assertEqual(cut['gap']['seconds'], 0)
        self.assertEqual(cut['beat_sync'], 'not_applicable')
        self.assertEqual(cut['bass']['status'], 'not_applicable')
        self.assertEqual(cut['attack']['rise_100ms'], 1.)
        self.assertEqual(cut['flags'], [])
        short = review(fixture(1, last=.8))
        self.assertEqual(short['flags'], [])
        self.assertEqual(short['harmony'], 'limited')

    def test_launch_clock_gain_and_level_are_independent(self):
        args = fixture(master=jump(4), delay=2)
        hit = review(args)
        self.assertEqual(hit['incoming_first_sec'], .025)
        self.assertEqual(hit['entry']['excess_lu'], 4)
        self.assertEqual(hit['flags'], ['fast_entry'])
        args[1][0]['lanes']['xfader'] = curve((0, -1), (4, 1))
        self.assertLess(review(args)['attack']['rise_100ms'], .5)
        self.assertEqual(review(args)['flags'], [])
        self.assertEqual(review(fixture(master=jump(2.99)))['flags'], [])
        self.assertEqual(review(fixture(master=jump(-6, 8)))['flags'], ['exit_level_step'])
        self.assertEqual(review(fixture(master=jump(9, 4)))['flags'], [])

    def test_only_a_participating_same_direction_accent_can_explain_a_step(self):
        hit = jump(8)
        self.assertEqual(review(fixture(master=hit, originals=[hit, profile()]))['flags'], [])
        for originals in ([jump(-8), profile()], [profile(), hit]):
            result = review(fixture(master=hit, originals=originals))
            self.assertEqual(result['flags'], ['fast_entry', 'entry_level_step'])
            self.assertEqual(result['entry']['excess_lu'], 8)

    def test_attack_is_not_lost_behind_a_larger_opposite_step(self):
        master = profile(level=lambda t: -18 if t < 0 else -14 if t < .25 else -30)
        result = review(fixture(master=master))
        self.assertEqual(result['entry']['step_lu'], -16)
        self.assertEqual(result['attack_step']['step_lu'], 4)
        self.assertIn('fast_entry', result['flags'])

    def test_no_exposure_and_missing_evidence_are_distinct(self):
        args = fixture()
        grid = args[0]['runs'][0]['pairs'][0]['metrics']['grid_phase_ms']
        for eligible, observed, status in ((0, 0, 'not_applicable'), (1, 1, 'limited'),
                                            (2, 2, 'observed'), (2, 1, 'partial'), (2, 0, 'unknown')):
            grid.update(eligible_seconds=eligible, observed_seconds=observed)
            self.assertEqual(review(args)['beat_sync'], status)

    def test_bass_requires_both_recordings_and_consecutive_windows(self):
        loss = profile(balance=lambda t: .875 if 1 <= t < 1.2 else .5)
        result = review(fixture(master=loss))
        self.assertEqual(result['flags'], ['bass_share_loss'])
        self.assertEqual(result['bass']['longest_seconds'], .2)
        self.assertEqual(result['bass']['retained'], .25)
        self.assertEqual(review(fixture(master=loss, originals=[loss, profile()]))['flags'], [])
        rest = profile(balance=lambda t: .99)
        self.assertEqual(review(fixture(master=loss, originals=[profile(), rest]))['flags'], [])
        broken = profile()
        broken['frames'][76 + 22] = None
        short = review(fixture(master=loss, originals=[broken, profile()]))
        self.assertEqual(short['bass']['status'], 'partial')
        self.assertEqual(short['bass']['longest_seconds'], .1)
        self.assertEqual(short['flags'], [])

    def test_gap_uses_cell_edges_and_solo_normalized_originals(self):
        quiet = profile(level=lambda t: -28 if 1.3 <= t < 1.7 else -18)
        args = dict(first=1.7, last=1.3, master=quiet)
        gap = review(fixture(**args))
        self.assertEqual(gap['gap']['seconds'], .4)
        self.assertEqual(gap['gap']['attenuated_seconds'], .4)
        self.assertIn('audibility_gap', gap['flags'])
        louder = profile(level=lambda t: -18 if 1.3 <= t < 1.7 else -8)
        rest = review(fixture(**args, originals=[quiet, louder]))
        self.assertEqual(rest['gap']['seconds'], .4)
        self.assertNotIn('audibility_gap', rest['flags'])

    def test_fragmented_overlap_keeps_internal_gaps_separate(self):
        args = fixture(master=profile(level=lambda t: -28 if 2 <= t < 3 else -18))
        h = args[0]['runs'][0]['pairs'][0]['handoff']
        h['heard_runs_wall_seconds'] = [[[-1, 2], [2.15, 2.3], [2.45, 8]], [[0, 1], [3, 9]]]
        self.assertEqual(review(args)['gap']['seconds'], .15)
        self.assertNotIn('audibility_gap', review(args)['flags'])
        h['heard_runs_wall_seconds'][0].pop(1)
        self.assertIn('audibility_gap', review(args)['flags'])

    def test_partial_evidence_never_fabricates_a_boundary(self):
        args = fixture(master=jump(7))
        h = args[0]['runs'][0]['pairs'][0]['handoff']
        h['outgoing_last_heard'] = None
        h['heard_runs_wall_seconds'][0] = []
        args[2][1].pop('stems')
        single = review(args)
        self.assertIsNone(single['attack'])
        self.assertIsNone(single['gap'])
        self.assertIsNone(single['exit'])
        self.assertEqual(single['flags'], ['entry_level_step'])
        args[1][0]['drum_build'] = True
        missing = review(args)
        self.assertEqual(missing['status'], 'missing_heard_edges')
        self.assertEqual(missing['beat_sync'], 'unknown')
        self.assertEqual(missing['flags'], [])

    def test_pair_changes_are_visible_even_when_numeric_scores_match(self):
        args = fixture(master=jump(4))
        for analysis in args[2]:
            source = track(analysis['track_id'])
            analysis.update({k: source[k] for k in ('stems', 'tempo', 'duration_sec')})
        args[0]['runs'][0]['pairs'][0]['integrity']['vocal_phrase_damage'] = 0
        before = evaluate_set_naturalness(*args)
        # Lose just the attack frame. Removing all stems now also invalidates
        # the foreground score, which is a separate numeric regression.
        args[2][1]['stems']['frames'].pop(80)
        after = evaluate_set_naturalness(*args)
        diff = compare_reports(before, after)
        self.assertTrue(diff['passed_non_regression'])
        self.assertEqual(diff['seam_changes'][0]['lost_measurements'], ['attack'])
        self.assertEqual(diff['seam_changes'][0]['removed'], ['fast_entry'])
        self.assertEqual(compare_reports(after, before)['seam_changes'][0]['added'], ['fast_entry'])
        self.assertEqual(before['quality']['summary']['seam']['flags'], {'fast_entry': 1})
        after['quality']['summary'].pop('seam')
        with self.assertRaisesRegex(ValueError, 'seam review'):
            compare_reports(before, after)
        with self.assertRaisesRegex(ValueError, 'seam review'):
            quality.summarize(before['quality']['transitions'] + [{}])
