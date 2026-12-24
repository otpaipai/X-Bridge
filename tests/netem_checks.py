#!/usr/bin/env python3
"""Offline checks only. Never change networking or start a desktop here."""
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import Mock, patch

import netem
import bandwidth
from slow_link import Relay
from netem_matrix import scenarios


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

    def test_matching_scenarios(self):
        trials=list(scenarios(5,30,5))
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
