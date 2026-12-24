"""Counterfactual musical changes with exactly the same rendered master profile."""
import unittest

from automix_eval.perceptual import compare_reports, evaluate_set_naturalness
from automix_eval.test_observer import curve, track
from automix_eval.test_seam import fixture


def material(pitch=0, duration=0, first=0, last=0):
    args = fixture(duration, first, last)
    for analysis, note in zip(args[2], (0, pitch)):
        source = track(analysis['track_id'], note)
        analysis.update({k: source[k] for k in ('stems', 'tempo', 'duration_sec')})
    pair = args[0]['runs'][0]['pairs'][0]
    pair['integrity']['vocal_phrase_damage'] = 0
    pair['metrics']['tonal_roughness'].update(mean=None, observed_seconds=0., eligible_seconds=0.)
    return args


def transition(args):
    return evaluate_set_naturalness(*args)['quality']['transitions'][0]


class ContentTests(unittest.TestCase):
    def test_sequential_pitch_without_overlap_and_performed_transposition(self):
        same = transition(material())
        args = material(1)
        clash = transition(args)
        self.assertEqual(same['quality_before_content'], clash['quality_before_content'])
        self.assertEqual(same['content_fit'], 100)
        self.assertIsNone(clash['review']['local_harmony_fit'])
        self.assertIsNone(clash['content']['overlap_excess'])
        self.assertLess(clash['content_fit'], transition(material(7))['content_fit'])
        self.assertLess(clash['transition_quality'], same['transition_quality'])
        args[1][0]['lanes']['pitch_b'] = curve((0, -1))
        self.assertEqual(transition(args)['content_fit'], 100)
        args[1][0]['lanes']['pitch_b'] = curve((0, 0))
        args[1][0]['lanes']['rate_b'] = curve((0, 2 ** (-1 / 12)))
        args[1][0]['incoming_varispeed'] = True
        self.assertEqual(transition(args)['content_fit'], 100)

    def test_clean_sound_without_a_mix_does_not_score_as_a_good_transition(self):
        args = material()
        blend = evaluate_set_naturalness(*args)
        mixing = args[0]['runs'][0]['pairs'][0]['mixing']
        mixing.update(score=25., kind='cut', shared_beats=0.)
        cut = evaluate_set_naturalness(*args)
        a, b = (r['quality']['transitions'][0] for r in (blend, cut))
        self.assertEqual(a['sound_quality'], b['sound_quality'])
        self.assertEqual(b['transition_quality'], a['transition_quality'] / 2)
        self.assertTrue(any('transition_quality index 0' in r
                            for r in compare_reports(blend, cut)['regressions']))
        mixing.update(score=None, status='unknown')
        unknown = evaluate_set_naturalness(*args)
        self.assertIsNone(unknown['axes']['transition_quality'])
        self.assertEqual(unknown['quality']['summary']['missing'], {'unknown': 1})
        del args[0]['runs'][0]['pairs'][0]['mixing']
        with self.assertRaisesRegex(ValueError, 'evaluate-automix'):
            evaluate_set_naturalness(*args)

    def test_last_beat_can_differ_from_the_rest_of_the_bar(self):
        args = material()
        notes = args[2][0]['stems']['notes']
        notes[0]['end_sec'] = 3.5
        notes.append(dict(notes[0], start_sec=3.5, end_sec=4., midi=66))
        row = transition(args)
        self.assertGreater(row['content']['beat']['tonal_change'], row['content']['tonal_change'])
        self.assertLess(row['content_fit'], 80)

    def test_unfinished_phrase_needs_actual_contrast(self):
        args = material()
        a = args[2][0]
        a['phrase_boundaries'][0]['time_sec'] = 6
        self.assertEqual(transition(args)['content_fit'], 100)
        a['bars'][1]['onset_density'] = .01
        middle = transition(args)
        self.assertLess(middle['content_fit'], 10)
        self.assertEqual(middle['content']['outgoing']['phrase_offset_bars'], -1.)
        a['phrase_boundaries'][0]['time_sec'] = 4
        aligned = transition(args)
        self.assertGreater(aligned['content_fit'], 70)
        self.assertEqual(aligned['output'], middle['output'])

    def test_heard_position_and_gap_do_not_collapse_to_nominal_cue(self):
        args = material(duration=8, first=2.5, last=2)
        result = transition(args)['content']
        self.assertEqual(result['outgoing']['source_sec'], 6.)
        self.assertEqual(result['incoming']['source_sec'], 6.5)
        self.assertEqual(result['incoming']['phrase_offset_bars'], 1.25)

    def test_muted_voice_does_not_create_a_pitch_or_role_change(self):
        args = material(duration=8, last=8)
        p = args[1][0]
        p['lanes']['xfader'] = curve((0, -1), (1.999, -1), (2, 1), (4, 1))
        b = args[2][1]
        b['stems'] = track(2, voice=True)['stems']
        b['stems']['notes'][0]['midi'] = 61
        exposed = transition(args)
        p['stem_mix'] = {'outgoing': [curve((0, 1))] * 4,
                         'incoming': [curve((0, 0))] + [curve((0, 1))] * 3}
        muted = transition(args)
        self.assertEqual(muted['content_fit'], 100)
        self.assertLess(exposed['content_fit'], muted['content_fit'])
        self.assertEqual(muted['content']['incoming']['source_sec'], 8.)

    def test_truncated_lyric_and_sustained_overlap_are_separate_risks(self):
        args = material(duration=8, last=8)
        pair = args[0]['runs'][0]['pairs'][0]
        harmony = pair['metrics']['tonal_roughness']
        harmony.update(mean=.7, eligible_seconds=1., observed_seconds=1.)
        self.assertEqual(transition(args)['content_fit'], 50)
        harmony.update(eligible_seconds=.05, observed_seconds=.05)
        self.assertEqual(transition(args)['content_fit'], 87.5)
        harmony['eligible_seconds'] = 1.
        harmony['observed_seconds'] = .1
        self.assertIsNone(transition(args)['content']['overlap_excess'])
        pair['integrity']['vocal_phrase_damage'] = .9
        self.assertEqual(transition(args)['content_fit'], 10)

    def test_insufficient_concurrent_notes_cannot_be_a_clean_improvement(self):
        args = material(duration=8, last=8)
        metric = args[0]['runs'][0]['pairs'][0]['metrics']['tonal_roughness']
        metric.update(mean=.8, eligible_seconds=1., observed_seconds=.8)
        old = evaluate_set_naturalness(*args)
        metric['observed_seconds'] = .5
        new = evaluate_set_naturalness(*args)
        self.assertGreater(new['axes']['content_fit'], old['axes']['content_fit'])
        self.assertEqual(new['quality']['summary']['partial_content'], {'overlap_notes': 1})
        diff = compare_reports(old, new)
        self.assertFalse(diff['passed_non_regression'])
        self.assertTrue(diff['incomplete_evidence'])
        self.assertTrue(any('overlap_notes' in r for r in diff['regressions']))

    def test_master_gain_and_arrangement_gain_do_not_change_the_content_score(self):
        args = material(pitch=7)
        before = transition(args)
        for frame in args[2][0]['stems']['frames']:
            frame['band_db'] = [[db - 6 for db in lane] for lane in frame['band_db']]
        profile = args[3]['transitions'][0]['profile']
        profile['frames'] = [(db + 3, bands) for db, bands in profile['frames']]
        self.assertEqual(before['content'], transition(args)['content'])

    def test_unknown_is_distinct_from_drums_and_does_not_pass_comparison(self):
        args = material()
        old = evaluate_set_naturalness(*args)
        args[2][1]['stems']['notes'] = []
        new = evaluate_set_naturalness(*args)
        row = new['quality']['transitions'][0]
        self.assertIsNone(row['content_fit'])
        self.assertIsNone(row['transition_quality'])
        self.assertEqual(row['quality_before_content'], 100)
        self.assertEqual(new['quality']['summary']['missing'], {'insufficient_notes': 1})
        diff = compare_reports(old, new)
        self.assertFalse(diff['passed_non_regression'])
        self.assertTrue(any('content_fit index 0' in r for r in diff['regressions']))
        for f in args[2][1]['stems']['frames']:
            f['band_db'][2] = [-100.] * 3
        drums = transition(args)
        self.assertEqual(drums['content']['tonal_status'], 'not_applicable')
        self.assertIsNotNone(drums['content_fit'])
        args[2][0].pop('stems')
        self.assertIsNone(transition(args)['content_fit'])
