#!/usr/bin/env python3
"""Build shareable per-operation tables from completed private layout tests.

A CLI interval is a fixed number of slots after a command. It may contain
panel or application redraws. Only the separate visible probe measures a
time to a canvas change. Never print site paths, window titles or coordinates.
"""
import argparse
import hashlib
from pathlib import Path
from statistics import median

from capture_stats import read as producer,totals
from eda_motion_report import analyze as motion
from eda_report import check_run,PAN,ZOOM
from rtt_report import numeric
from summarize import percentile,read,require,write_csv


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_cli(root,run,capture):
    client=root/f"client-{run['epoch']}.csv"
    require(run['client_timing_sha256']==digest(client),'timing digest')
    c=numeric(client)
    s=producer(capture,run['epoch'],c)
    step=run['slot_spacing']
    require(step>0 and len(c)==15+step*len(run['steps'])+45 and
            sum(r['updated'] for r in c)==run['frames'] and
            sum(r['bytes'] for r in c)==run['bytes'],'incomplete trace')
    require(s[0]['flags']&1 and s[0]['frame']==1 and
            all(a['applied_us']<=b['start_us']<=b['applied_us'] for a,b in zip(c,c[1:])) and
            all(a['frame']+b['updated']==b['frame'] and a['readback_end_us']<=b['publish_us']
                for a,b in zip(s,s[1:])),'timing or sequence')
    for i,item in enumerate(run['steps']):
        start=15+i*step
        group=slice(start,start+step)
        require(item['producer']==totals(s[group]),'producer trace')
        for key in ('updated','bytes','copied','restored','patched'):
            require(item[key]==sum(v[key] for v in c[group]),('receiver trace',i,key))
        yield dict(route=run['route'],step=i+1,action=item['action'],slots=step,
                   span_us=c[start+step]['start_us']-c[start]['start_us'],
                   pressure_pct=run['host_pressure_pct'],updated=item['updated'],
                   image_bytes=item['bytes'],**item['producer'])


def collect(roots):
    costs=[]
    views=[]
    loops=[]
    for number,root in enumerate(roots,1):
        report=read(root/'report.json')
        check_run(report)
        require(report['manager'] and report['manager_closed'] and report['editors_closed'] and
                report['exit_after'] and report['sources_closed']>=0 and not report['lingering_x11'],'site cleanup')
        meta=dict(run=number,mode=report['mode'],detail=int(report['detail']),
                  scroll=int(report.get('scroll',False)),audit=int(report['audit']),
                  wake=int(report.get('wake',False)),adaptive=int(report.get('adaptive',False)))
        if report['linux']:
            capture=root/'capture.csv'
            require(digest(capture)==report['capture_sha256'],'capture digest')
            for run in report['linux']:
                rows=list(verify_cli(root,run,capture))
                costs.extend({**meta,**r} for r in rows)
                for name,actions in [('pan',PAN),('zoom',ZOOM),('all',None)]:
                    group=[r for r in rows if actions is None or r['action'] in actions]
                    print(run['route'],name,len(group),'image B, translated px, patched px, plan/encode us',
                          *[sum(r[k] for r in group) for k in
                            ('image_bytes','translated','patched','plan_us','encode_us')])
        if report['visible'] or report['mode']=='x11':
            passes=list(report['visible'])
            if not report.get('single_viewer'):
                passes.insert(0,dict(route='X11',steps=report['direct'],
                                     host_pressure_pct=report['direct_pressure_pct']))
            if 'repeat_direct' in report:
                extra=report['repeat_direct']
                passes.append(dict(route='X11-repeat',steps=extra['steps'],
                                   host_pressure_pct=extra['pressure_pct']))
            for run in passes:
                nav=[r['first_us'] for r in run['steps'] if r['action'] in PAN|ZOOM]
                print(run['route'],'first 50/90 us',median(nav),percentile(nav,.9))
                for i,r in enumerate(run['steps'],1):
                    views.append(dict(**meta,route=run['route'],depth=run.get('depth',0),
                                      paint=run.get('paint',''),pressure_pct=run['host_pressure_pct'],
                                      step=i,**r))
            loops.extend({**meta,**r} for r in motion(report))
    return dict(costs=costs,visible=views,motion=loops)


if __name__=='__main__':
    p=argparse.ArgumentParser()
    p.add_argument('runs',nargs='+',type=Path)
    p.add_argument('--prefix',type=Path)
    args=p.parse_args()
    for name,rows in collect(args.runs).items():
        if args.prefix and rows:
            write_csv(args.prefix.with_name(args.prefix.name+'-'+name+'.csv'),rows)
