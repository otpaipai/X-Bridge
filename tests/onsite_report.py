#!/usr/bin/env python3
"""Audit the dedicated two-host experiment without mixing its clocks."""
import argparse
from pathlib import Path
import re
from statistics import median

from eda_report import CLOSE,END,OVERVIEW,PAN,ZOOM
from eda_motion_report import analyze,single_viewer
import eda_selection
from summarize import percentile,read,require,write_csv


def check_exit(report):
    manager=report.get('manager_request',True)
    require(type(manager) is bool and (manager or report['mode']=='stock') and
            report['manager'] is manager and report['manager_closed'] is manager,
            'unexpected manager lifecycle')
    ciw=report.get('ciw_closes_editors',False)
    opened=report.get('editors_open',0)
    require(type(ciw) is bool and type(opened) is int and
            all(report[k] for k in ('inputs_unchanged','exit_after','readonly')),
            'site exit or inputs')
    if ciw:
        require(opened in (1,2) and report['editors_closed'] is False and
                report['sources_closed'] is None,'incorrect CIW editor status')
    else:
        require(not opened and report['editors_closed'] is True and
                type(report['sources_closed']) is int and report['sources_closed']>=0,
                'missing explicit editor close')
    if 'manager_selected' in report or 'exit_ms' in report:
        require(report.get('manager_selected') is manager and 0<report.get('exit_ms',0)<=46000,
                'missing selection or exit time')
    if ciw or not manager or 'manager_selected' in report or 'windows' in report:
        windows=report['windows']
        live=windows['running']
        require(windows['baseline']>0 and live['opened']>=1+int(manager)
                and live['missing']==0 and live['manager']==int(manager)
                and live['titles']>=live['manager'] and
                windows['after']==dict(opened=0,missing=0,manager=0,titles=0),
                'unexpected managed windows')


def check(report):
    single=single_viewer(report,True)
    visible=report.get('visible')
    programs=['Xvfb','inspect_x11']
    if report['mode']=='stock':
        require(report['clean'] and not visible and report['epochs']==[] and
                report['transport']=='local X11 on system Xvfb' and
                'xb-server' not in report['remote'] and
                not any(report[k] for k in ('scroll','wake','adaptive','audit')),
                'unexpected software in stock reference')
        programs.extend(name+'.xml' for name in ('xfce4-session','xfwm4','xfce4-panel','xfce4-desktop'))
    else:
        require(report['clean'] and report['epochs']==([1,2,3] if visible else [1,2]),
                'service cleanup or epochs')
        programs.append('xb-server')
    for program in programs:
        require(re.fullmatch('[0-9a-f]{64}',report['remote'][program]),'missing runtime hash')
    source=report.get('source_input',False)
    require(type(source) is bool and (not source or
            (visible and 'direct' in report and not report.get('concurrent_server',False))),
            'invalid source input control')
    attached=report.get('exit_attached',False)
    require(type(attached) is bool and (not attached or (visible and 'direct' in report)),
            'missing attached exit')
    idle=report.get('exit_idle_ms',0)
    require(0<=idle<=10000 and (not idle or attached),'invalid idle request')
    if visible:
        elapsed=visible.get('exit_idle_us',0)
        require((elapsed==0 if idle==0 else elapsed>=idle*1000),'missing pre-exit interval')
        require(visible['epoch']==3 and visible['full_checks']==2+int(attached) and visible['frames']>0
                and visible['draws']>0,'missing Win32 check')
    if 'direct' not in report:
        require('site.py' not in report['remote'],'missing application receipt')
        return [],[]
    check_exit(report)
    require(report['hierarchy']==31 and report['display']==['VeryHigh',0,1],
            'layout settings')
    labels=['collapse',*OVERVIEW,*(CLOSE if report['detail'] else END)]
    if report['comparison']:
        labels[2:2]=['medium','maximum']
    selection=report.get('selection',False)
    require(type(selection) is bool and (not selection or report['detail']),'selection fixture')
    isolated=report.get('selection_only',False)
    require(type(isolated) is bool,'isolated selection type')
    if isolated:
        require(selection and not report['comparison'] and not report['motion_intervals_ms']
                and report['blocks']==1 and 'repeat_direct' not in report,'isolated selection')
        labels=['collapse','expand','pick','extend','right','in','fit','clear','clear']
    elif selection:
        eda_selection.insert(labels)
    blocks=report['blocks']
    require(1<=blocks<=10,'block count')
    expected=[(i+1,label) for i in range(blocks) for label in labels]
    periods=report['motion_intervals_ms']
    require(len(set(periods))==len(periods),'duplicate periods')
    steps=[]
    runs=[] if single else [('X11',report['direct'])]
    if 'repeat_direct' in report:
        require(not visible and not source,'extra pass with viewer')
        runs.append(('X11-repeat',report['repeat_direct']['steps']))
    if visible:
        if 'source_input' in report:
            require(all(('inner_first_us' in s)==source and ('inner_last_us' in s)==source
                        for s in visible['steps']),'wrong timing clock')
        runs.append(('X11-attached' if source else 'viewer',visible['steps']))
        extra=1+(4 if report['detail'] else 2)*(6+3*len(periods)) if periods else 0
        require(visible['area_checks']==len(expected)+extra,'missing canvas checks')
    for route,series in runs:
        require([(r['block'],r['action']) for r in series]==expected,'wrong operation order')
        if selection:
            for i in range(blocks):
                eda_selection.check([r for r in series if r['block']==i+1])
        else:
            require(not any('selected' in r or 'selection_ref' in r for r in series),
                    'unexpected selection telemetry')
        for s in series:
            require(s['samples']>=2 and 0<s['max_sample_gap_us'] and
                    0<=s['first_us']<=s['last_us'] and 0<=s['changed_pixels']<=730*410,
                    'invalid observation')
            if s['action'] in PAN|ZOOM|{'fit','detail','expand'} or (
                    report['detail'] and s['action'] in {'toggle','medium','maximum'}):
                require(s['changed_pixels']>=256 and s['first_us']>0,'no visible update')
            steps.append(dict(route=route,**{k:s[k] for k in ['block','action','samples',
                    'first_us','last_us','max_sample_gap_us','changed_pixels']}))
            if selection:
                count,members,center=s['selected']
                steps[-1].update(selected=count,tiles=members,center=center,
                                 selection_ref=s.get('selection_ref',''))
    return steps,analyze(report,separate_hosts=True)


def main():
    p=argparse.ArgumentParser()
    p.add_argument('runs',nargs='+',type=Path)
    p.add_argument('--prefix',type=Path)
    args=p.parse_args()
    steps=[]
    motion=[]
    reports=[read(path/'report.json') for path in args.runs]
    include_single=any(r.get('single_viewer') for r in reports)
    for i,report in enumerate(reports,1):
        operations,bursts=check(report)
        print('verified',i,'epochs',len(report['epochs']),'steps',len(operations),
              'motion inputs',sum(r['inputs'] for r in bursts))
        for route in ['X11','viewer','X11-attached','X11-repeat']:
            nav=[s['first_us'] for s in operations if s['action'] in PAN|ZOOM and s['route']==route]
            if nav:
                print(route,len(nav),'first 50/90 ms',median(nav)/1000,percentile(nav,.9)/1000)
        mode=dict(run=i,mode=report['mode'],scroll=int(report['scroll']),audit=int(report['audit']),
                  wake=int(report['wake']),adaptive=int(report.get('adaptive',False)),
                  xshm=int(report.get('xshm_allowed',False)),
                  concurrent=int(report.get('concurrent_server',False)),
                  exit_attached=int(report.get('exit_attached',False)),
                  exit_idle_ms=report.get('exit_idle_ms',0),
                  depth=report.get('visible',{}).get('depth',0),
                  paint=report.get('visible',{}).get('paint',''))
        if include_single:
            mode['single_viewer']=int(report.get('single_viewer',False))
        steps.extend(dict(**mode,**s) for s in operations)
        motion.extend(dict(**mode,**s) for s in bursts)
    if args.prefix:
        if any('selected' in row for row in steps):
            for row in steps:
                for key in ('selected','tiles','center','selection_ref'):
                    row.setdefault(key,'')
        for label,rows in [('steps',steps),('motion',motion)]:
            if rows:
                write_csv(args.prefix.with_name(args.prefix.name+'-'+label+'.csv'),rows)


if __name__=='__main__':
    main()
