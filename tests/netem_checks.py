#!/usr/bin/env python3
"""Offline checks only. Never change networking or start a desktop here."""
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import Mock, patch

import netem
import bandwidth
import window_model_report as model
from slow_link import Relay
from netem_matrix import scenarios
from rtt_viewer import check_clicks
from switch_report import sampled_ages


class Safety(TestCase):
    @patch.object(netem.sp,'check_output')
    def test_no_host_network_command(self,execute):
        with patch.dict(netem.os.environ,{},clear=True):
            with self.assertRaises(RuntimeError):
                netem.action('ip','link','show','dev','lo')
        with patch.dict(netem.os.environ,{'XB_NETEM_ORIGINAL':'same'}), \
                patch.object(netem.os,'readlink',return_value='same'):
            with self.assertRaises(RuntimeError):
                netem.action('ip','link','show','dev','lo')
        execute.assert_not_called()

    @patch.object(netem.sp,'check_output')
    def test_reject_another_device(self,execute):
        with patch.object(netem.os,'getuid',return_value=123), \
                patch.object(netem.os,'geteuid',return_value=123), \
                patch.dict(netem.os.environ,{'XB_NETEM_ORIGINAL':'old'}), \
                patch.object(netem.os,'readlink',return_value='new'), \
                patch.object(netem.Path,'read_text',return_value='123 123 1'), \
                patch.object(netem.socket,'if_nameindex',return_value=[(1,'lo'),(2,'eth0')]):
            with self.assertRaisesRegex(RuntimeError,'only the private loopback'):
                netem.setup()
        execute.assert_not_called()

    def test_options(self):
        valid=dict(netem=True,jitter_ms=6,loss_ppm=5000,netem_seed=1581,rtt=[60])
        with patch.object(netem.os,'getuid',return_value=123):
            netem.prepare(SimpleNamespace(**valid))
            for wrong in [dict(netem=False),dict(local_only=True),dict(mbps=8),
                          dict(switch_rtt=[25]),dict(netem_seed=0),dict(rtt=[20]),
                          dict(loss_ppm=-1),dict(loss_ppm=50001),dict(jitter_ms=-1)]:
                with self.subTest(wrong=wrong),self.assertRaises(RuntimeError):
                    netem.prepare(SimpleNamespace(**dict(valid,**wrong)))
        with patch.object(netem.os,'getuid',return_value=0):
            with self.assertRaisesRegex(RuntimeError,'ordinary user'):
                netem.prepare(SimpleNamespace(**valid))


class Serialization(TestCase):
    def test_long_pulses_preserve_volume_after_the_last_switch(self):
        plan=bandwidth.RatePlan(1.,2,[500000,250000],[16],200)
        for time,volume in [(3.,1000000),(3.016,1025000),(3.2,1050000),
                            (4.816,1475000),(5.,1500000),(5.1,1525000)]:
            self.assertAlmostEqual(plan.capacity(time),volume)
            self.assertAlmostEqual(plan.instant(volume),time)
        with self.assertRaisesRegex(RuntimeError,'pulse period'):
            bandwidth.RatePlan(1.,2,[1000000,500000],[16],0)

    def test_pulses_conserve_capacity_and_invert_across_boundaries(self):
        plan=bandwidth.RatePlan(1.,2,[1000000,500000,500000],[22,16])
        self.assertEqual(plan.capacity(0.),-1000000)
        for i,pulse in enumerate([.022,.016]):
            for j in range(20):
                start=3.+2*i+j/10
                before=2000000+i*1000000+j*50000
                for offset,amount in [(0,0),(pulse/2,12500),(pulse,25000),
                                      ((pulse+.1)/2,37500),(.1,50000)]:
                    self.assertAlmostEqual(plan.capacity(start+offset),before+amount)
                    self.assertAlmostEqual(plan.instant(before+amount),start+offset)
        # The schedule must be uniform after the final measured phase.
        self.assertAlmostEqual(plan.capacity(7.02),4010000)
        self.assertAlmostEqual(plan.instant(4010000),7.02)
        for wrong in [[10],[0,50],[50,100]]:
            with self.assertRaisesRegex(RuntimeError,'invalid pulse'):
                bandwidth.RatePlan(1.,2,[1,1,1],wrong)

    @staticmethod
    def model():
        # Construct only the scheduler. No listening socket or worker.
        with patch.object(Relay,'__init__',return_value=None):
            link=bandwidth.PathSteps(0,20,8,64,[180,0])
        link.closing=Mock()
        link.streams={0:0,1:0}
        link.peak=[1,1]
        with patch.object(bandwidth.time,'monotonic',return_value=1.):
            link.vary(2000000,2,[4,40])
        return link

    def test_order_across_changes(self):
        model=self.model()
        for direction in [0,1]:
            events=[]
            for when in [2.1,3.999,5.99,6.001]:
                with patch.object(bandwidth.time,'monotonic',return_value=when):
                    events.append(model.schedule(direction,2000))
            # 1,000 bytes at 8 Mbps followed by 1,000 at 4 Mbps.
            self.assertAlmostEqual(events[1][1],4.012)
            # The fourth part takes 0.4 ms at 40 Mbps, but must wait
            # until the earlier one with 90 ms of propagation arrives.
            self.assertAlmostEqual(events[2][1],6.084)
            self.assertEqual(events[2][1],events[3][1])
            for received,due in events:
                with patch.object(bandwidth.time,'monotonic',return_value=due):
                    model.delivered(direction,direction,2000,received,due)
        r=model.stats()
        for label in ['up','down']:
            self.assertEqual(r[label+'_bytes'],8000)
            self.assertEqual(r[label+'_phase_2_us'],94000)
            self.assertEqual(r[label+'_phase_3_us'],83000)

    def test_early_delivery(self):
        model=self.model()
        with patch.object(bandwidth.time,'monotonic',return_value=4.001):
            arrived,due=model.schedule(0,128)
            with self.assertRaisesRegex(RuntimeError,'order or time'):
                model.delivered(0,0,128,arrived,due)


class Evidence(TestCase):
    def test_queued_chunks_keep_their_due_time_after_a_path_change(self):
        before=(3,1.97,1.98,2.07,2.071)
        after=(4,2.01,2.02,2.07,2.072)
        link=SimpleNamespace(samples=[[before,after],[before,after]])
        fields=bandwidth.PathSteps.crossing(link,2000000)
        self.assertEqual(fields['up_old_arrived_us'],-30000)
        self.assertEqual(fields['up_old_due_us'],70000)
        self.assertEqual(fields['down_after_due_us'],70000)
        self.assertEqual(fields['down_previous_chunks'],1)

    def test_return_clicks_require_all_releases_and_ordered_markers(self):
        cut=2000000
        presses=[dict(seq=0)]
        clicks=[]
        for i,offset in enumerate((-1500,0,500,1500),1):
            t=cut+offset*1000
            presses.append(dict(seq=i,button=1,received_us=t+2,submitted_us=t+3,
                                synced_us=t+4,released_us=t+5))
            clicks.append(dict(seq=i,button=1,sent_us=t,flushed_us=t+1,
                               previous_us=t+6,seen_us=t+7))
        self.assertEqual(check_clicks(presses,clicks,cut)['click_2_visible_us'],7)
        with self.assertRaisesRegex(RuntimeError,'missing button event'):
            check_clicks(presses[:-1],clicks,cut)
        presses[2]['released_us']=0
        with self.assertRaisesRegex(RuntimeError,'button timestamps'):
            check_clicks(presses,clicks,cut)

    def test_model_requires_matching_complete_seed_sets(self):
        row='original 16 8 0 2000 8 2 5 100 8000 9000 100 4000 6000'.split()
        for second,reason in [([row],'incomplete'),([row,row],'repeated')]:
            with self.assertRaisesRegex(ValueError,reason):
                list(model.compare(second,second))
        with self.assertRaisesRegex(ValueError,'mismatched'):
            list(model.compare([row],[[*row[:3],'1',*row[4:]]]))
        self.assertEqual(len(set(model.expected_groups())),10230)

    def test_model_flags_distinguish_delivery_and_held_age(self):
        axes='original 16 8 2000 8 2 5'.split()
        def trials(values):
            for seed in model.SEEDS['original']:
                yield [*axes[:3],str(seed),*axes[3:],*values.split()]
        with patch.object(model,'expected_groups',return_value=[tuple(axes)]):
            result,=model.compare(trials('100 60000 80000 100 30000 50000'),
                                  trials('97 63000 88000 96 33001 55001'))
        self.assertEqual(result['flags'],'shown held90_us held99_us')

    def test_individual_regression_survives_a_faster_group_mean(self):
        axes='original 16 8 2000 8 2 5'.split()
        def trials(changed):
            for seed in model.SEEDS['original']:
                shown=100 if not changed else 94 if seed==1 else 104
                yield [*axes[:3],str(seed),*axes[3:],'100','60000','80000',
                       str(shown),'30000','50000']
        alerts=[]
        with patch.object(model,'expected_groups',return_value=[tuple(axes)]):
            result,=model.compare(trials(False),trials(True),alerts)
        self.assertEqual(result['flags'],'')
        self.assertEqual([(r['seed'],r['flags']) for r in alerts],[('1','shown')])
        self.assertEqual(model.changes('held90_us',30000,33000),(False,False))
        self.assertEqual(model.changes('held99_us',50000,44999),(False,True))

    def test_replay_checks_the_clocks_even_when_inputs_match(self):
        def first():
            for phase in range(5):
                yield ['0','validation','16','11','139','60000','8',str(phase),
                       '6','100','60000','80000','100','30000','50000']
        rows=list(first())
        # The next clock should be -25 us. Repeating shift zero in both
        # files must not pass just because the paired keys match.
        with self.assertRaisesRegex(ValueError,'mismatched follow-up'):
            list(model.follow_up(rows+rows,rows+rows))

    @patch.object(netem.time,'sleep')
    @patch.object(netem,'stats')
    def test_late_close_still_requires_a_clean_queue(self,stats,sleep):
        empty=dict(packets=5,drops=0,backlog=0)
        busy=dict(empty,backlog=52)
        stats.side_effect=[busy,empty]
        self.assertEqual(netem.drained_stats(5000),empty)
        sleep.assert_called_once_with(.05)
        stats.side_effect=None
        for counters in (busy,dict(empty,drops=1),dict(empty,packets=0)):
            stats.return_value=counters
            with self.assertRaisesRegex(RuntimeError,'did not drain'):
                netem.drained_stats(0)

    def test_sampling_counts_held_frames_across_phase_boundaries(self):
        events=[(0,500),(2400,700),(4000,200)]
        self.assertEqual(list(sampled_ages(events,1000,5000)),[1500,2500,1300,200])
        self.assertEqual(list(sampled_ages(events,4000,6000)),[200,1200])
        with self.assertRaisesRegex(ValueError,'initial marker'):
            list(sampled_ages(events,-1,1000))

    def test_counters(self):
        params=dict(jitter_ms=0,loss_ppm=0,netem_seed=1581)
        record=dict(jitter_ms=0,loss_ppm=0,seed=1581,net_mtu=1500,tcp_samples=5,
                    tcp_rtt_p50_us=60000,tcp_rtt_p90_us=61000,net_packets=400,net_bytes=120000,
                    net_retrans=0,net_drops=0,up_peak=1,down_peak=4)
        netem.verify(params,record)
        for field,v in [('seed',7),('loss_ppm',50),('net_mtu',65536),('net_retrans',-1),
                        ('net_packets',0),('tcp_samples',0),('tcp_rtt_p90_us',41000),
                        ('net_drops',1),('up_peak',0),('down_peak',128)]:
            with self.subTest(field=field),self.assertRaises(RuntimeError):
                netem.verify(params,dict(record,**{field:v}))

    def test_xbr3_scenarios(self):
        trials=list(scenarios(5,30,5))
        self.assertEqual(len(trials),20)
        for block in range(1,6):
            cases=[(label,cfg) for i,label,cfg in trials if i==block]
            self.assertEqual({name for name,_ in cases},{'delay','jitter','loss','both'})
            for _,cfg in cases:
                self.assertTrue(cfg['adaptive'])
                self.assertEqual(cfg['depths'],[8])
                self.assertEqual(sorted(cfg['routes']),['jump','ssh','tls'])

    def test_archived_matching_scenarios(self):
        trials=list(scenarios(5,30,5,legacy_pairs=True))
        self.assertEqual(len(trials),40)
        seen=set()
        for (a,label,left),(b,other,right) in zip(trials[::2],trials[1::2],strict=True):
            self.assertEqual((a,label),(b,other))
            self.assertNotEqual(left.pop('adaptive'),right.pop('adaptive'))
            self.assertEqual(left,right)
            self.assertEqual(sorted(left['routes']),['jump','ssh','tls'])
            seen.add((left['netem_seed'],left['loss_ppm'],left['jitter_ms']))
        self.assertEqual(len(seen),20)


if __name__=='__main__':
    main()
