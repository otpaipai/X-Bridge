"""Deterministic checks for capture/presentation association and offline tier costs."""
from pathlib import Path
import tempfile
from unittest import TestCase, main
from eda_latency import PREVIEW, displayed_age, pair, rows, summarize, transport_summary
from eda_tiers import SHADOW_ALL_COLS, TIERS, compare, evaluate_shadow, validate_shadow_slots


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
        def tr(event, frame, serial, mono_us, changed=0, b=12, pending=1,
               wait_us=0, applied=0, cp_valid=0, cp_us=0, att=1, epoch=1):
            return dict(
                event=event, attachment=att, epoch=epoch, frame=frame, serial=serial,
                mono_us=mono_us, changed=changed, reset=0, bytes=b, pending=pending,
                pending_bytes=b, wait_us=wait_us, applied=applied,
                client_process_valid=cp_valid, client_process_us=cp_us,
            )

        slots = [
            dict(attachment=1, epoch=1, frame=1, updated=1, credits=0, publish_us=50_000,
                 readback_end_us=55_000, capture_us=5_000, plan_us=2_000,
                 encode_us=1_000, wire_bytes=2048),
            dict(attachment=1, epoch=1, frame=2, updated=1, credits=6, publish_us=100_000,
                 readback_end_us=105_000, capture_us=5_000, plan_us=3_000,
                 encode_us=2_000, wire_bytes=4096),
            dict(attachment=1, epoch=1, frame=3, updated=1, credits=6, publish_us=1_020_000,
                 readback_end_us=1_030_000, capture_us=10_000, plan_us=12_000,
                 encode_us=8_000, wire_bytes=512_000),
        ]
        tr_rows = [
            tr('admit', 2, 10, 112_000, changed=1, b=4096, pending=1, wait_us=25),
            tr('written', 2, 10, 113_000),
            tr('ack', 2, 10, 120_000, applied=1, cp_valid=1, cp_us=4_000),
            # Idle keepalive reusing frame 2 gets its own serial (11).
            tr('admit', 2, 11, 500_000, changed=0, b=12, pending=1),
            tr('written', 2, 11, 501_000),
            tr('ack', 2, 11, 502_000, applied=1, cp_valid=0, cp_us=0),
            tr('admit', 3, 12, 1_150_000, changed=1, b=512_000, pending=2, wait_us=4_000),
            tr('written', 3, 12, 1_170_000),
            tr('ack', 3, 12, 1_290_000, applied=0, cp_valid=0, cp_us=0),
        ]
        marks = [(1, 90_000, 160_000), (2, 1_000_000, 1_320_000)]
        key_ops = [['k', '1', '90500', '91000', '92000'],
                   ['k', '2', '1001000', '1002000', '1015000']]
        summary = transport_summary(slots, tr_rows, marks, key_ops)
        self.assertEqual(summary['paired_frames'], 2)
        self.assertEqual(summary['untracked_poll_frames'], 1)
        self.assertEqual(summary['client_process_invalid'], 1)
        self.assertEqual(summary['server_wait_us']['max'], 120_000)
        self.assertEqual(summary['write_us']['max'], 20_000)
        self.assertEqual(summary['ack_after_write_us']['max'], 120_000)
        # Unapplied frame 3 must not pollute client_process_us.
        self.assertEqual(summary['client_process_us']['n'], 1)
        self.assertEqual(summary['client_process_us']['max'], 4_000)
        self.assertEqual(len(summary['spikes']), 1)
        sp = summary['spikes'][0]
        self.assertEqual((sp['key'], sp['duration_us'], sp['no_publish']), (2, 320_000, False))
        self.assertEqual((sp['source_pre_rel_us'], sp['source_submit_rel_us'],
                          sp['source_end_rel_us']), (1_000, 2_000, 15_000))
        f = sp['frames'][0]
        self.assertEqual((f['frame'], f['serial'], f['publish_rel_us'], f['admit_rel_us'],
                          f['admit_wait_us'], f['written_rel_us'], f['ack_rel_us'],
                          f['pending'], f['client_process_us']),
                         (3, 12, 20_000, 150_000, 4_000, 170_000, 290_000, 2, None))

        # Dropping frame 2's ACK must fail even though idle serial 11 reuses frame 2.
        dropped_ack = [r for r in tr_rows if not (r['event'] == 'ack' and r['serial'] == 10)]
        with self.assertRaises(ValueError):
            transport_summary(slots, dropped_ack, marks)

        # Dropping all 3 rows of window frame 2 (credits=6) must fail instead of looking like Poll.
        dropped_frame = [r for r in tr_rows if r['serial'] != 10]
        with self.assertRaises(ValueError):
            transport_summary(slots, dropped_frame, marks)

        # Dropping all 3 rows of idle serial 11 must fail due to serial gap (10 -> 12).
        dropped_idle = [r for r in tr_rows if r['serial'] != 11]
        with self.assertRaises(ValueError):
            transport_summary(slots, dropped_idle, marks)

        # Cross-attachment or cross-epoch rows must fail.
        wrong_att = [dict(r, attachment=2) for r in tr_rows]
        with self.assertRaises(ValueError):
            transport_summary(slots, wrong_att, marks)
        wrong_epoch = [dict(r, epoch=2) for r in tr_rows]
        with self.assertRaises(ValueError):
            transport_summary(slots, wrong_epoch, marks)

        # Byte mismatch or non-monotonic clock must fail.
        bad_bytes = [dict(r, bytes=999) if r['event'] == 'admit' and r['serial'] == 10 else r
                     for r in tr_rows]
        with self.assertRaises(ValueError):
            transport_summary(slots, bad_bytes, marks)
        bad_time = [dict(r, mono_us=100_000) if r['event'] == 'written' and r['serial'] == 10 else r
                    for r in tr_rows]
        with self.assertRaises(ValueError):
            transport_summary(slots, bad_time, marks)

        # Invalid client_process_valid flag on unapplied frame must fail.
        bad_cp = [dict(r, client_process_valid=1, client_process_us=10)
                  if r['event'] == 'ack' and r['serial'] == 12 else r for r in tr_rows]
        with self.assertRaises(ValueError):
            transport_summary(slots, bad_cp, marks)

    def test_shadow_summary_and_offline_evaluation(self):
        slots = [
            dict(attachment=1, epoch=1, frame=i, updated=1, wire_bytes=4800,
                 publish_us=100*i, readback_end_us=110*i, capture_us=10, plan_us=10,
                 serialize_image_us=10, outer_compress_us=10, encode_us=25,
                 raw_frame_bytes=8000, lz4_blocks=1,
                 shadow_tier=1, shadow_candidate_tier=1 if i < 4 else 2,
                 shadow_pred_lz4_us=140, shadow_pred_zstd1_us=332, shadow_pred_zstd4_us=625,
                 shadow_pred_lz4_bytes=5000, shadow_pred_zstd1_bytes=1500,
                 shadow_pred_zstd4_bytes=1000,
                 shadow_probe_bytes=65536 if i == 1 else 0,
                 estimated_Bps=125_000_000,
                 **dict.fromkeys(PREVIEW, 0))
            for i in range(1, 5)
        ]
        view = []
        for i in range(1, 5):
            view.append(dict(event='frame', frame=i, begin_us=100*i, read_us=120*i,
                             decoded_us=130*i, applied_us=135*i, decompress_us=4,
                             xeda_us=5, body_us=1, xeda_tiles=4, lz4_parallel=0))
            view.append(dict(event='paint', frame=i, begin_us=136*i, end_us=145*i))
        decoded, painted = pair(slots, view, True)
        summary = summarize(slots, decoded, painted)
        self.assertEqual(summary['shadow_tiers'], {'lz4': 4, 'zstd1': 0, 'zstd4': 0})
        self.assertEqual(summary['shadow_candidates'], {'lz4': 3, 'zstd1': 1, 'zstd4': 0})
        self.assertEqual(summary['shadow_probes'], 1)
        self.assertEqual(summary['shadow_probe_bytes'], 65536)

        traces = {
            'lz4': [(i, 100, 5000) for i in range(4)],
            'zstd1': [(i, 320, 1500) for i in range(4)],
            'zstd4': [(i, 617, 1000) for i in range(4)],
            'auto': [(i, 100, 5000) for i in range(4)],
        }
        for mbps, expected in ((1000, 'lz4'), (100, 'zstd1'), (10, 'zstd4')):
            entry = compare(traces, mbps)
            sh = evaluate_shadow(slots, entry, mbps)
            self.assertEqual(sh['shadow_candidate'], expected)
            self.assertTrue(sh['matches_held_out'])
            self.assertEqual(sh['shadow_excess_us'], 0)

        # Valid active trace without any probe in the phase (probes==0) must still pass.
        no_probe = [dict(s, shadow_probe_bytes=0) for s in slots]
        self.assertTrue(validate_shadow_slots(no_probe))
        self.assertEqual(evaluate_shadow(no_probe, compare(traces, 100), 100)['probes'], 0)

        # Disabled XB_SHADOW_PREDICTOR=0 (all 9 shadow columns zero) or legacy CSV
        # without shadow columns must return False (omit shadow_auto), whereas mixed
        # or partially populated rows must raise ValueError.
        legacy = [{k: v for k, v in s.items() if k not in SHADOW_ALL_COLS} for s in slots]
        self.assertFalse(validate_shadow_slots(legacy))
        disabled = [dict(s, **dict.fromkeys(SHADOW_ALL_COLS, 0)) for s in slots]
        self.assertFalse(validate_shadow_slots(disabled))
        with self.assertRaises(ValueError):
            evaluate_shadow(disabled, compare(traces, 1000), 1000)
        # Mixed enabled + disabled updated rows must fail.
        with self.assertRaises(ValueError):
            validate_shadow_slots([slots[0], disabled[1], slots[2], slots[3]])
        # Corrupt tier codes, zero predicted bytes, non-monotonic bytes, or idle nonzero must fail.
        for corrupt in (
            dict(slots[0], shadow_tier=0),
            dict(slots[0], shadow_candidate_tier=4),
            dict(slots[0], shadow_pred_zstd4_bytes=0),
            dict(slots[0], shadow_pred_zstd4_bytes=2000),
            dict(disabled[0], updated=0, shadow_tier=1),
        ):
            with self.assertRaises(ValueError):
                validate_shadow_slots([corrupt, *slots[1:]])

        # Held-out isolation: shadow_candidate must be chosen strictly from the first
        # half [:split] (`prediction_us`), never flipped by second-half [split:] changes.
        held_traces = {
            'lz4': [(i, 220, 5000) for i in range(4)],     # 1000 Mbit/s -> 260 us (best held-out)
            'zstd1': [(i, 1050, 1250) for i in range(4)],  # 1000 Mbit/s -> 1060 us (+800 us)
            'zstd4': [(i, 1252, 1000) for i in range(4)],  # 1000 Mbit/s -> 1260 us
            'auto': [(i, 220, 5000) for i in range(4)],
        }
        held_entry = compare(held_traces, 1000)
        first_half = [
            dict(slots[i], shadow_probe_bytes=0,
                 shadow_pred_lz4_bytes=5000, shadow_pred_zstd1_bytes=1250,
                 shadow_pred_zstd4_bytes=1000,
                 shadow_pred_lz4_us=260, shadow_pred_zstd1_us=660, shadow_pred_zstd4_us=1260)
            for i in range(2)
        ]
        # Mutate ONLY the held-out second half so full_prediction_us prefers zstd1 (460 < 1260),
        # while first-half prediction_us still prefers lz4 (260 < 660 < 1260).
        second_half_flipped = [
            dict(slots[i], shadow_probe_bytes=0,
                 shadow_pred_lz4_bytes=5000, shadow_pred_zstd1_bytes=1250,
                 shadow_pred_zstd4_bytes=1000,
                 shadow_pred_lz4_us=2260, shadow_pred_zstd1_us=260, shadow_pred_zstd4_us=1260)
            for i in range(2, 4)
        ]
        sh_held = evaluate_shadow(first_half + second_half_flipped, held_entry, 1000)
        self.assertLess(sh_held['tiers']['zstd1']['full_prediction_us'],
                        sh_held['tiers']['lz4']['full_prediction_us'])
        self.assertEqual(sh_held['shadow_candidate'], 'lz4')
        self.assertEqual(sh_held['shadow_excess_us'], 0)

        # Truncated CSV rows and later-row missing keys must raise ValueError.
        missing_later_key = [slots[0], {k: v for k, v in slots[1].items() if k != 'shadow_tier'}]
        with self.assertRaises(ValueError):
            validate_shadow_slots(missing_later_key)
        with tempfile.TemporaryDirectory() as tmp:
            bad_csv = Path(tmp) / 'bad.csv'
            bad_csv.write_text('a,b,c\n1,2\n')
            with self.assertRaises(ValueError):
                rows(bad_csv)


if __name__ == '__main__':
    main()
