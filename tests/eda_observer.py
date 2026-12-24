#!/usr/bin/env python3
"""Offline regression for EDA input roles. No display, CAD or SSH required."""
from contextlib import redirect_stdout
from io import BytesIO, StringIO
from types import SimpleNamespace
from unittest import TestCase, main
from unittest.mock import Mock, patch

import eda
import eda_motion as motion
import eda_selection
import eda_report
from onsite_report import check_exit
from virtuoso import lab
from eda_motion_report import analyze


def trial(source=False,attached=False):
    driver=SimpleNamespace(stdin=BytesIO())
    cfg=SimpleNamespace(motion=[16],motion_count=4,motion_zoom='wheel',detail=False,
                        source_input=source)
    app=SimpleNamespace(views=[],responses=len)
    observer=Mock(remote_probe=driver if source else object()) if attached else None
    if observer:
        # Server clock and injection clock deliberately differ.
        observer.delivery.return_value=(8,[0,0,14,14,30,30,47,47],
            dict(initial=1,final=1,samples=17,max_gap_us=13000,last_change_us=70000,
                 changes=[[15000,1,2],[70000,1,1]]))
    replies=[]
    for inputs in [b'rRuUlLdD',b'iIiIoOoO']:
        replies.extend([b'ref 1',b'ref 2',b'ref 3',b'ref 4',b'ref 1',
                        b'received '+inputs,b'received_ms 0 1 16 17 32 33 48 49',
                        b'sent 60000 100 16100 32100 48100',
                        b'source 1 1 15 12000 57000 2',b'14000 1 2',b'57000 1 1',b'equal'])
    keys={action:action[0] for loop in motion.LOOPS.values() for action in loop}
    with patch.object(motion,'line',side_effect=replies),redirect_stdout(StringIO()):
        rows=motion.sequence(driver,app,cfg,keys,lambda _:None,True,observer)
    if observer and not source:
        for r in rows:
            r['viewer']=r.pop('source')
    return rows,observer


class Roles(TestCase):
    def test_two_hosts(self):
        for source in [False,True]:
            with self.subTest(source=source):
                direct,_=trial()
                visible,observer=trial(source,True)
                count=0 if source else 2
                self.assertEqual(observer.arm.call_count,count)
                self.assertEqual(observer.delivery.call_count,count)
                self.assertEqual(observer.match.call_count,2)
                report=dict(direct_motion=direct,visible=dict(motion=visible),source_input=source,
                            detail=False,motion_intervals_ms=[16],motion_count=4,motion_zoom='wheel',
                            concurrent_server=not source)
                results=analyze(report,separate_hosts=True)
                self.assertEqual(len(results),4)
                if source:
                    self.assertTrue(all(r['server_changes'] is None for r in results))
                    self.assertEqual(results[-1]['route'],'X11-attached')
                else:
                    self.assertEqual(results[-1]['server_changes'],2)
                    self.assertEqual(results[-1]['received_min_ms'],14)
                    self.assertEqual(results[-1]['injected_min_ms'],16)
                    del visible[0]['physical']['injected']
                    with self.assertRaisesRegex(ValueError,'physical inputs'):
                        analyze(report,separate_hosts=True)

    def test_single_viewer(self):
        visible,_=trial(False,True)
        report=dict(direct=[],direct_motion=[],visible=dict(motion=visible),source_input=False,
                    single_viewer=True,blocks=1,detail=False,motion_intervals_ms=[16],
                    motion_count=4,motion_zoom='wheel',concurrent_server=True)
        rows=analyze(report,separate_hosts=True)
        self.assertEqual([r['route'] for r in rows],['viewer','viewer'])
        self.assertTrue(all(r['server_changes']==2 for r in rows))
        for change in [dict(direct=[{}]),dict(direct_motion=[{}]),dict(source_input=True),
                       dict(repeat_direct={}),dict(visible=None),dict(blocks=2),dict(single_viewer=1)]:
            with self.subTest(change=change),self.assertRaisesRegex(ValueError,'single viewer'):
                analyze(report|change,separate_hosts=True)
        with self.assertRaisesRegex(ValueError,'single viewer'):
            analyze(report)
        with self.assertRaises(ValueError):
            analyze(report|dict(single_viewer=False),separate_hosts=True)

    def test_fresh_upstream_viewer(self):
        visible,_=trial(False,True)
        for row in visible:
            row['source']=row.pop('server')
            row['outer']=row.pop('viewer')
        steps=[dict(action=action,block=1,first_us=400,last_us=500,inner_first_us=200,
                    inner_last_us=300,max_sample_gap_us=200,changed_pixels=512,samples=4)
               for action in ('collapse',*eda_report.OVERVIEW,*eda_report.END)]
        win=dict(route='tls',epoch=1,steps=steps,motion=visible,screen_checks=2,
                 final_diff=0,draws=1,frames=1)
        report=dict(complete=True,inputs_unchanged=True,readonly=True,
                    mode='optimized',size=[1280,800],hierarchy=31,resolution='VeryHigh',
                    filter_px=0,highest_pr=True,audit=True,lingering_x11=False,comparison=False,
                    direct=[],direct_motion=[],visible=[win],linux=[],source_input=False,
                    single_viewer=True,viewer_route='tls',blocks=1,detail=False,
                    motion_intervals_ms=[16],motion_count=4,motion_zoom='wheel')
        with redirect_stdout(StringIO()):
            eda_report.check_run(report)
            self.assertEqual([r['route'] for r in analyze(report)],['tls','tls'])
            for extra in [dict(viewer_route='ssh'),dict(linux=[{}]),dict(visible=[win,win]),
                          dict(visible=[win|dict(steps=steps[1:])]),dict(direct=steps),
                          dict(reference={}),dict(visible=[win|dict(epoch=2)])]:
                with self.subTest(keys=list(extra)),self.assertRaises(ValueError):
                    eda_report.check_run(report|extra)
        with self.assertRaisesRegex(ValueError,'single viewer'):
            analyze(report,separate_hosts=True)

    def test_inconsistent_roles(self):
        driver=object()
        for same in [False,True]:
            observer=SimpleNamespace(remote_probe=driver if same else object())
            with self.assertRaisesRegex(RuntimeError,'remote input observer'):
                motion.separate_receiver(driver,observer,SimpleNamespace(source_input=not same))


class Manager(TestCase):
    @staticmethod
    def new_app():
        instance=eda.Application.__new__(eda.Application)
        instance.proc=SimpleNamespace(stdin=StringIO())
        instance.queue=eda.queue.Queue()
        instance.views=[]
        return instance

    @patch.object(eda.time,'sleep')
    def test_serialized_selection(self,_):
        app=self.new_app()
        for marker in ['START','MANAGER_REQUESTED','MANAGER_STARTED','MANAGER_SELECTED',
                       'READONLY','VIEW fit 1 1 2 2 1 0 VeryHigh 0 1','READY']:
            app.queue.put(marker)
        with redirect_stdout(StringIO()):
            app.ready(None,lambda:True)
        self.assertEqual(app.proc.stdin.getvalue(),'manager\n')
        self.assertTrue(app.manager_selected)

    def test_hidden_title_and_failed_start(self):
        for marker in ['MANAGER_SELECTED','MANAGER_FAILED','MANAGER_TIMEOUT','MANAGER_MISMATCH']:
            app=self.new_app()
            for phase in ['MANAGER_REQUESTED','MANAGER_STARTED',marker]:
                app.queue.put(phase)
            with self.assertRaises(RuntimeError),redirect_stdout(StringIO()):
                app.ready(None,lambda:False)
            self.assertEqual(app.proc.stdin.getvalue(),'')


class EditorExit(TestCase):
    @staticmethod
    def control():
        return dict(mode='stock',manager=True,manager_closed=True,inputs_unchanged=True,
                    exit_after=True,readonly=True,ciw_closes_editors=True,editors_open=2,
                    editors_closed=False,sources_closed=None,
                    windows=dict(baseline=4,running=dict(opened=4,missing=0,manager=1,titles=1),
                                 after=dict(opened=0,missing=0,manager=0,titles=0)))

    def test_disposable(self):
        r=self.control()
        check_exit(r)
        for changes in (dict(exit_after=False),dict(inputs_unchanged=False),
                        dict(editors_closed=True),dict(editors_open=0),dict(editors_open=3),
                        dict(sources_closed=1),dict(manager_closed=False),dict(readonly=False)):
            with self.assertRaises(ValueError):
                check_exit(dict(r,**changes))
        for stage,k,value in [('running','manager',0),('running','opened',1),('running','missing',1),
                              ('after','missing',1),('after','opened',1),('after','titles',1)]:
            r=self.control()
            r['windows'][stage][k]=value
            with self.assertRaises(ValueError):
                check_exit(r)

    def test_manager_title(self):
        root=' 0x2 "library manager": ("a" "b")\n 0x3 "application": ("c" "d")'
        with patch.object(lab,'tree',return_value=root),patch.object(lab.sp,'check_output') as prop, \
                patch.object(lab.sp,'run',return_value=Mock(stdout=b'')) as fields:
            for ids,present in [(b'0x1, 0x3',0),(b'0x2, 0x3',1)]:
                prop.return_value=b'_NET_CLIENT_LIST(WINDOW): window id # '+ids
                status=lab.managed({})
                self.assertEqual(status['manager'],present)
                self.assertEqual(status['titles'],1)
            fields.return_value.stdout=b'_NET_WM_NAME(UTF8_STRING) = "Library Manager"'
            prop.return_value=b'0x3'
            self.assertEqual(lab.managed({})['manager'],1)
            prop.return_value=b'missing atom'
            with self.assertRaises(RuntimeError):
                lab.managed({})


class Selection(TestCase):
    @staticmethod
    def samples():
        labels=['expand','medium','maximum','in','fit']
        eda_selection.insert(labels)
        assert labels[3:10]==['pick','extend','right','in','fit','clear','clear']
        steps=[]
        for i,label in enumerate(labels):
            count=1 if i==3 else 48 if 4<=i<=7 else 0
            row=dict(action=label,selected=[count,count,int(count>0)],
                     changed_pixels=0 if i==9 else 500,first_us=0 if i==9 else 7123)
            if i in (3,4,7,8,9):
                row['selection_ref']={3:2,4:3,7:3,8:1,9:1}[i]
            steps.append(row)
        return steps

    def test_closed_loop(self):
        eda_selection.check(self.samples())

    def test_selection_mismatch(self):
        for i,change in [(3,dict(selected=[1,1,0])),(4,dict(selected=[48,47,1])),
                         (6,dict(selected=[0,0,0])),(8,dict(selected=[1,1,1])),
                         (3,dict(changed_pixels=0)),(4,dict(first_us=0)),
                         (7,dict(selection_ref=4)),(8,dict(selection_ref=3)),
                         (9,dict(changed_pixels=1)),(10,dict(selection_ref=1))]:
            with self.subTest(i=i,change=change):
                rows=self.samples()
                rows[i].update(change)
                with self.assertRaises(ValueError):
                    eda_selection.check(rows)

    def test_missing_state(self):
        for name in ('selected','selection_ref'):
            rows=self.samples()
            del rows[3][name]
            with self.assertRaises(ValueError):
                eda_selection.check(rows)
        with self.assertRaises(ValueError):
            eda_selection.check(self.samples()[:9])


if __name__=='__main__':
    main()
