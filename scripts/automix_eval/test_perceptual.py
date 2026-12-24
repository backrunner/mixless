import unittest
from automix_eval import perceptual


def _mock_eval(score=85.0, mix=70.0, playouts=0, heard_4bar=4, transposed=0.05, deviating=1):
    return {
        'observer_version': 8,
        'runs': [{
            'realism': {
                'version': 4,
                'score': (score * mix) ** .5,
                'fault_score': score,
                'mix_score': mix,
                'score_bounds': [score, score],
                'unscored_transitions': 0,
                'levels': {'default': {'clean': 4 - deviating, 'deviating': deviating, 'unknown': 0, 'by_check': {}}},
                'overlap': {'played_out': playouts, 'at_least_four_heard_bars': heard_4bar},
                'dj_reference': {'transposed_share': transposed, 'mean_gap_percentage_points': 5.0},
            },
            'pairs': [{'handoff': {'overlap': {'seconds_lower': 8.0}}} for _ in range(4)],
        }],
    }


def _mock_pcm(excess_step=0.5, dip=0.8, seam=2.0, flam=0.03, punch_loss=0.4, lag=15.0, lim=0.2):
    return {
        'version': 1,
        'true_peak_dbtp': -2.0,
        'transitions': [{
            'index': i,
            'pair': [i, i + 1],
            'loudness': {
                'excess_step_lu': excess_step,
                'loudness_dip_lu': dip,
                'loudness_surge_lu': 0.9,
                'true_peak_dbtp': -2.0,
            },
            'spectrum': {
                'low_doubling_db': 1.0,
                'mud_buildup_db': 1.0,
                'vocal_masking_db': 1.0,
                'seam_spectral_jump_db': seam,
            },
            'transients': {
                'overlap_beats': 16,
                'flam_excess': flam,
                'width_excess_ms': 1.5,
                'punch_loss_db': punch_loss,
            },
            'timing': {'control_audio_lag_ms': lag},
            'fx': {'tail_flatness': 0.45},
            'dynamics': {'limiter_gr_max_db': lim},
        } for i in range(4)],
    }


class PerceptualBenchmarkTests(unittest.TestCase):
    def test_continuity_survives_scoring_and_short_releases_have_no_beat_score(self):
        t = _mock_pcm(lag=None)['transitions'][0]
        t['transients']['overlap_beats'] = 0
        t['continuity'] = {'transition': {'shared_spectrum': {'p10': .42}, 'pulse_repetition': None}}
        score = perceptual.evaluate_pcm_transition(t)
        self.assertEqual(score['continuity'], t['continuity'])
        self.assertIsNone(score['beat_precision_and_punch'])

    def test_incompatible_render_windows_are_not_compared(self):
        def report(version):
            return {'version': 2, 'legacy_benchmark': {'observer_version': 9},
                    'pcm_summary': {'pcm_version': version}}
        with self.assertRaisesRegex(ValueError, 'PCM versions'):
            perceptual.compare_reports(report(1), report(2))

    def test_smooth_diverse_mix_outranks_flamming_playout_mix(self):
        analyses = [{'bars': [{'rms': 0.20 + 0.01 * i}]} for i in range(5)]
        good_plans = [
            {'summary': {'strategy': 'StemSwap', 'length_bars': 16}, 'lanes': {}},
            {'summary': {'strategy': 'EchoOut', 'length_bars': 8}, 'send_fx': {'kind': 'LowCutEcho'}, 'lanes': {}},
            {'summary': {'strategy': 'VocalRide', 'length_bars': 16}, 'lanes': {}},
            {'summary': {'strategy': 'LoopOut', 'length_bars': 8}, 'lanes': {'loop_a': {'length_bars': 2}}},
        ]
        bad_plans = [{'summary': {'strategy': 'DryCut', 'length_bars': 0}, 'lanes': {}} for _ in range(4)]

        good = perceptual.evaluate_set_naturalness(
            _mock_eval(score=90.0, playouts=0, heard_4bar=4, transposed=0.05, deviating=0),
            good_plans, analyses, _mock_pcm(),
        )
        bad = perceptual.evaluate_set_naturalness(
            _mock_eval(score=65.0, playouts=3, heard_4bar=0, transposed=0.45, deviating=3),
            bad_plans, analyses, _mock_pcm(excess_step=4.0, dip=5.0, seam=10.0, flam=0.28, punch_loss=3.5, lag=140.0, lim=4.5),
        )
        self.assertGreater(good['axes']['audio_smoothness'], bad['axes']['audio_smoothness'] + 35.0)
        self.assertGreater(good['axes']['beat_precision_and_punch'], bad['axes']['beat_precision_and_punch'] + 40.0)
        self.assertGreater(good['axes']['live_dj_craft'], bad['axes']['live_dj_craft'] + 40.0)

    def test_non_regression_gate_catches_legacy_or_perf_regression(self):
        analyses = [{'bars': [{'rms': 0.25}]} for _ in range(5)]
        plans = [{'summary': {'strategy': 'StemSwap', 'length_bars': 16}, 'lanes': {}} for _ in range(4)]
        base = perceptual.evaluate_set_naturalness(_mock_eval(score=88.0, deviating=1), plans, analyses, _mock_pcm())
        worse = perceptual.evaluate_set_naturalness(_mock_eval(score=80.0, deviating=3), plans, analyses, _mock_pcm())
        cmp_res = perceptual.compare_reports(base, worse, baseline_sec=10.0, candidate_sec=14.0)
        self.assertFalse(cmp_res['passed_non_regression'])
        self.assertTrue(any('realism_score' in r for r in cmp_res['regressions']))
        self.assertTrue(any('planner runtime' in r for r in cmp_res['regressions']))

    def test_poor_mixing_is_reported_without_moving_the_integrity_axis(self):
        analyses = [{'bars': [{'rms': 0.25}]} for _ in range(5)]
        plans = [{'summary': {'strategy': 'StemSwap', 'length_bars': 16}, 'lanes': {}} for _ in range(4)]
        base = perceptual.evaluate_set_naturalness(_mock_eval(), plans, analyses, _mock_pcm())
        worse = perceptual.evaluate_set_naturalness(_mock_eval(mix=40.0), plans, analyses, _mock_pcm())
        self.assertEqual(worse['axes']['musical_integrity_v3'], base['axes']['musical_integrity_v3'])
        self.assertEqual(worse['axes']['mix_score'], 40.0)
        silent = perceptual.evaluate_set_naturalness(_mock_eval(mix=0.0), plans, analyses, _mock_pcm())
        self.assertEqual(silent['axes']['composite_naturalness'], 0.0)
        self.assertTrue(any('axis mix_score' in r for r in perceptual.compare_reports(base, worse)['regressions']))
        older = perceptual.evaluate_set_naturalness(_mock_eval(), plans, analyses, _mock_pcm())
        older['legacy_benchmark']['realism_version'] = 3
        with self.assertRaisesRegex(ValueError, 'realism'):
            perceptual.compare_reports(older, base)

    def test_consistent_smooth_blends_are_not_penalized_and_fixed_queues_ignore_playlist_jumps(self):
        # Consistent PhraseBlend set with erratic fixed-queue track energies and same artist
        erratic_analyses = [{'bars': [{'rms': 0.05 if i % 2 else 0.50}]} for i in range(5)]
        same_artist = [{'artist': 'Same DJ'} for _ in range(5)]
        smooth_plans = [{'summary': {'strategy': 'PhraseBlend', 'length_bars': 16}, 'lanes': {}} for _ in range(4)]
        trick_plans = [{'summary': {'strategy': 'Spinback', 'length_bars': 1}, 'lanes': {}} for _ in range(4)]

        fixed_eval = _mock_eval(score=90.0, playouts=0, heard_4bar=4, transposed=0.02, deviating=0)
        fixed_smooth = perceptual.evaluate_set_naturalness(
            fixed_eval, smooth_plans, erratic_analyses, _mock_pcm(), metadata=same_artist,
        )
        self.assertEqual(fixed_smooth['axes']['live_dj_craft'], 100.0)

        trick_eval = _mock_eval(score=90.0, playouts=0, heard_4bar=0, transposed=0.02, deviating=0)
        for p in trick_eval['runs'][0]['pairs']:
            p['handoff']['overlap']['seconds_lower'] = 0.5
        fixed_tricks = perceptual.evaluate_set_naturalness(
            trick_eval, trick_plans, erratic_analyses, _mock_pcm(),
        )
        self.assertLess(fixed_tricks['axes']['live_dj_craft'], fixed_smooth['axes']['live_dj_craft'] - 25.0)

        # When AutoMix actively chose the order ('order': 'best'), erratic energy jumps and same-artist repeats DO cost points
        best_eval = _mock_eval(score=90.0, playouts=0, heard_4bar=4, transposed=0.02, deviating=0)
        best_eval['runs'][0]['order'] = 'best'
        best_erratic = perceptual.evaluate_set_naturalness(
            best_eval, smooth_plans, erratic_analyses, _mock_pcm(), metadata=same_artist,
        )
        self.assertLess(best_erratic['axes']['live_dj_craft'], 90.0)


if __name__ == '__main__':
    unittest.main()
