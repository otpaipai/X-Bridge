"""Deterministic checks for capture/presentation association and offline tier costs."""
from unittest import TestCase, main
from eda_latency import PREVIEW, displayed_age, pair
from eda_tiers import TIERS, compare


class TraceTests(TestCase):
    def setUp(self):
        self.slot = dict(attachment=1, epoch=1, frame=1, updated=1, **dict.fromkeys(PREVIEW, 0))
        self.view = [dict(event='frame', frame=1), dict(event='paint', frame=1, end_us=12)]

    def test_legacy_requires_explicit_non_strict(self):
        old = {k: v for k, v in self.slot.items() if k not in PREVIEW}
        pair([old], self.view, False)
        with self.assertRaises(ValueError):
            pair([old], self.view, True)

    def test_missing_and_ambiguous_events(self):
        for extra in (dict(epoch=2), dict(attachment=2), dict(frame=2)):
            with self.assertRaises(ValueError):
                pair([self.slot, self.slot | extra], self.view, True)
        with self.assertRaises(ValueError):
            pair([self.slot], [*self.view, dict(event='overflow')], True)
        _, paints = pair([self.slot], [*self.view, dict(event='paint', frame=1, end_us=15)], True)
        self.assertEqual(paints[1]['end_us'], 12)

    def test_no_preview_channel_is_silent(self):
        for key in PREVIEW:
            with self.assertRaises(ValueError):
                pair([self.slot | {key: 1}], self.view, True)

    def test_elapsed_time_quantile_includes_stalls(self):
        decoded = {i: dict(read_us=t) for i, t in enumerate([0, 10, 1010])}
        paints = [dict(frame=i, end_us=t) for i, t in enumerate([2, 12, 1012])]
        age = displayed_age(decoded, paints)
        self.assertEqual(age, dict(duration_us=1010, p50=497, p95=952, max=1002))
        self.assertIsNone(displayed_age(decoded, paints[:1]))

    def test_projection_uses_held_out_cost_and_matched_work(self):
        traces = {tier: [(i, 100, 5000) for i in range(4)] for tier in TIERS}
        traces['zstd1'] = [(i, 300 if i<2 else 500, 1000) for i in range(4)]
        self.assertEqual(compare(traces, 1000)['candidate'], 'lz4')
        result = compare(traces, 100)
        self.assertEqual((result['candidate'], result['excess_us']), ('zstd1', 80))
        traces['auto'].pop()
        with self.assertRaises(ValueError):
            compare(traces, 100)


if __name__ == '__main__':
    main()
