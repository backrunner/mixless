import copy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from automix_eval import mixing
from automix_eval.signal import Plan, Track
from automix_eval.test_observer import curve, plan, track

BARS = 16


def record(tid, marks=(0, 16, 32, 48, 64), pickup=0):
    """120 BPM, two-second bars, a kick, a bass line and a pad."""
    t = track(tid, duration=80)
    t['tempo'].update(global_bpm=120, meter_num=4, downbeats=t['tempo']['beats'][pickup::4])
    t['phrase_boundaries'] = [{'time_sec': s + pickup / 2, 'confidence': .9} for s in marks]
    for f in t['stems']['frames']:
        # Bass is the low band of the instruments row, as in real analyses.
        f['band_db'] = [[-120] * 3, [-12, -18, -16], [-12, -16, -22]]
    return t


def blend(swap=8, enter=0, leave=16, offset=0.):
    """B's kit enters above A's low end, the low end swaps, A's kit and pad leave."""
    p = plan()
    p['summary']['length_bars'] = BARS
    p['clock'] = curve((0, 0), (BARS, 2 * BARS))
    p['t_in_a'], p['t_out_a'] = 16, 48
    p['t_in_b'], p['t_end_b'] = 16 + offset, 48 + offset
    p['outgoing_source'] = curve((0, 16), (BARS, 48))
    p['incoming_source'] = curve((0, 16 + offset), (BARS, 48 + offset))
    step = .01
    gate = lambda at, a, b: curve((0, a), (at - step, a), (at, b), (BARS, b)) if at > 0 else curve((0, b))
    one, zero = curve((0, 1)), curve((0, 0))
    p['stem_mix'] = {'outgoing': [one, gate(leave, 1, 0), gate(leave, 1, 0), gate(swap, 1, 0)],
                     'incoming': [one, gate(enter, 0, 1), gate(swap, 0, 1), gate(swap, 0, 1)]}
    p['lanes']['filter_a']['hp_hz'] = gate(swap, 20, 250)
    p['lanes']['filter_b']['hp_hz'] = gate(swap, 250, 20)
    # A centred fader halves each deck's power; real plans restore it.
    p['lanes']['xfader'] = zero
    p['lanes']['gain_a'] = p['lanes']['gain_b'] = curve((0, 3.01))
    return p


def cut(marks=None, at=48, into=16, label='drop'):
    p = plan(0)
    p['t_in_a'] = p['t_out_a'] = at
    p['t_in_b'] = p['t_end_b'] = into
    p['outgoing_source'] = p['incoming_source'] = curve()
    p['lanes']['xfader'] = curve((0, 1))
    return p


class MixingTests(unittest.TestCase):
    def setUp(self):
        self.data = [record(1), record(2)]

    def measure(self, p, data=None):
        return mixing.measure(Plan(p, {t['track_id']: Track(t) for t in data or self.data}))

    def test_a_staged_phrase_blend_earns_full_marks(self):
        m = self.measure(blend())
        self.assertEqual(m['kind'], 'blend')
        self.assertGreater(m['shared_beats'], 60)
        self.assertEqual(m['sync']['value'], 1)
        self.assertEqual(m['low_end']['loss'], 0)
        self.assertGreater(m['placement']['value'], .95)
        self.assertGreater(m['score'], 95)

    def test_each_defect_lowers_the_same_blend(self):
        good = self.measure(blend())['score']
        half_beat, beat, half_bar = (self.measure(blend(offset=v))['score'] for v in (.25, .5, 1.))
        for score in (half_beat, beat, half_bar):
            self.assertLess(score, 5)
        self.assertLess(self.measure(blend(offset=6.))['score'], good - 15)
        self.assertLess(self.measure(blend(swap=9))['score'], good - 10)
        self.assertLess(self.measure(blend(enter=7, leave=9))['score'], good - 30)
        doubled = blend()
        for side in 'ab':
            doubled['lanes']['filter_' + side]['hp_hz'] = curve((0, 20))
        m = self.measure(doubled)
        self.assertGreater(m['low_end']['clash_beats'], 32)
        self.assertLess(m['score'], good * .5)

    def test_one_records_bass_under_the_others_kick_is_not_a_clash(self):
        p = blend()
        one, zero = curve((0, 1)), curve((0, 0))
        p['stem_mix'] = {'outgoing': [one, one, one, zero], 'incoming': [one, zero, zero, one]}
        for side in 'ab':
            p['lanes']['filter_' + side]['hp_hz'] = curve((0, 20))
        m = self.measure(p)
        self.assertEqual(m['low_end']['clash_beats'], 0)
        self.assertGreater(m['shared_beats'], 60)

    def test_pickup_beats_are_read_from_the_downbeats(self):
        # Two records whose bars start on different beats of their files.
        data = [record(1), record(2, pickup=2)]
        self.assertEqual(self.measure(blend(offset=1.), data)['sync']['value'], 1)
        self.assertLess(self.measure(blend(), data)['sync']['value'], .05)

    def test_half_and_double_time_share_bar_lines(self):
        self.assertAlmostEqual(mixing.bar_error((.5, 2.), (0., 1.), 4), 0)
        self.assertAlmostEqual(mixing.bar_error((0., 1.), (.5, 2.), 4), 0)
        self.assertAlmostEqual(mixing.bar_error((.25, 2.), (0., 1.), 4), 2)
        self.assertAlmostEqual(mixing.bar_error((.95, 2.), (.05, 2.), 4), .4)

    def test_cuts_are_told_apart_from_mixes(self):
        self.data[1]['sections'] = [{'start_sec': 16, 'end_sec': 48, 'label': 'drop'}]
        drop = self.measure(cut())
        self.assertEqual(drop['kind'], 'drop_cut')
        plain = self.measure(cut(into=32))
        self.assertEqual(plain['kind'], 'cut')
        early = self.measure(cut(at=42, into=38))
        blended = self.measure(blend())
        self.assertLess(early['score'], plain['score'])
        self.assertLess(plain['score'], drop['score'])
        self.assertLess(drop['score'], blended['score'])

    def test_running_a_record_to_silence_is_a_gap(self):
        for f in self.data[0]['stems']['frames']:
            if f['start_sec'] >= 40:
                f['band_db'] = [[-120] * 3] * 3
        for f in self.data[1]['stems']['frames']:
            if f['start_sec'] < 20:
                f['band_db'] = [[-120] * 3] * 3
        m = self.measure(cut())
        self.assertEqual((m['kind'], m['score']), ('gap', 0))

    def test_missing_evidence_stays_unscored(self):
        for remove in ('phrase_boundaries', 'downbeats'):
            data = copy.deepcopy(self.data)
            (data[1] if remove == 'phrase_boundaries' else data[1]['tempo'])[remove] = []
            m = self.measure(blend(), data)
            self.assertIsNone(m['score'])
            self.assertEqual(m['status'], 'unknown')
        looped = blend()
        looped['lanes']['loop_a'] = {'start': 0}
        self.assertIsNone(self.measure(looped)['score'])

    def test_summary_describes_repetition_without_scoring_it(self):
        m = self.measure(blend())
        pairs = [{'mixing': m, 'strategy': s} for s in ('stem_swap', 'stem_swap', 'dry_cut')]
        summary = mixing.summarize(pairs)
        self.assertEqual(summary['longest_same_strategy_run'], 2)
        self.assertAlmostEqual(summary['score'], m['score'])


if __name__ == '__main__':
    unittest.main()
