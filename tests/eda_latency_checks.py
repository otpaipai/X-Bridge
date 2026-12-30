"""Deterministic checks for capture/presentation association and offline tier costs."""
from unittest import TestCase, main
from eda_latency import PREVIEW, displayed_age, pair, transport_summary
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

    def test_transport_summary_and_spikes(self):
        slots = [
            dict(frame=1, updated=1, publish_us=100_000, readback_end_us=105_000,
                 capture_us=5_000, plan_us=3_000, encode_us=2_000, wire_bytes=4096),
            dict(frame=2, updated=1, publish_us=1_020_000, readback_end_us=1_030_000,
                 capture_us=10_000, plan_us=12_000, encode_us=8_000, wire_bytes=512_000),
        ]
        tr_rows = [
            dict(event='admit', frame=1, changed=1, mono_us=112_000, pending=1, client_process_us=0),
            dict(event='written', frame=1, changed=0, mono_us=113_000, pending=0, client_process_us=0),
            dict(event='ack', frame=1, changed=0, mono_us=120_000, pending=0, client_process_us=4_000),
            # Idle keepalive reusing frame 1 must not overwrite the changed frame's timestamps.
            dict(event='admit', frame=1, changed=0, mono_us=500_000, pending=1, client_process_us=0),
            dict(event='written', frame=1, changed=0, mono_us=501_000, pending=0, client_process_us=0),
            dict(event='ack', frame=1, changed=0, mono_us=502_000, pending=0, client_process_us=0),
            dict(event='admit', frame=2, changed=1, mono_us=1_150_000, pending=2, client_process_us=0),
            dict(event='written', frame=2, changed=0, mono_us=1_170_000, pending=0, client_process_us=0),
            dict(event='ack', frame=2, changed=0, mono_us=1_290_000, pending=0, client_process_us=90_000),
        ]
        marks = [(1, 90_000, 160_000), (2, 1_000_000, 1_320_000)]
        summary = transport_summary(slots, tr_rows, marks)
        self.assertEqual(summary['paired_frames'], 2)
        self.assertEqual(summary['server_wait_us']['max'], 120_000)
        self.assertEqual(summary['write_us']['max'], 20_000)
        self.assertEqual(summary['ack_after_write_us']['max'], 120_000)
        self.assertEqual(summary['client_process_us']['max'], 90_000)
        self.assertEqual(len(summary['spikes']), 1)
        sp = summary['spikes'][0]
        self.assertEqual((sp['key'], sp['duration_us'], sp['no_publish']), (2, 320_000, False))
        self.assertEqual(len(sp['frames']), 1)
        f = sp['frames'][0]
        self.assertEqual((f['frame'], f['publish_rel_us'], f['admit_rel_us'], f['written_rel_us'],
                          f['ack_rel_us'], f['pending'], f['client_process_us']),
                         (2, 20_000, 150_000, 170_000, 290_000, 2, 90_000))


if __name__ == '__main__':
    main()
