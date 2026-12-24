#!/usr/bin/env python3
"""Validate motion telemetry independently. A significant change is a sample
with >=256 changed RGB pixels. It may be a partial redraw. 'matches' count
transitions into byte-exact calibration images, also excluding repeat visits
to the same image with only unrecognized samples in between.
"""
import argparse
from pathlib import Path
from statistics import median

from summarize import percentile,read,require,write_csv


def observations(row,trace):
    known={0,*row['reference_ids']}
    last=trace['initial']
    require(last in known and trace['final'] in known,'unknown image index')
    require(trace['samples']>=max(2,len(trace['changes'])) and trace['max_gap_us']>0,'sample count')
    previous=matches=0
    significant=[]
    current=last
    for t,changed,current in trace['changes']:
        require(previous<t<=trace['last_change_us'] and changed in (0,1) and current in known,
                'unordered or unknown observation')
        if changed:
            significant.append(t)
        if current and last!=current:
            last=current
            matches+=1
        previous=t
    require(current==trace['final'],'inconsistent final image')
    gaps=[b-a for a,b in zip(significant,significant[1:])]
    return significant,matches,gaps


def observe(row,trace):
    significant,matches,gaps=observations(row,trace)
    begin=row['sent_us'][0]
    end=row['sent_us'][-1]+row['interval_ms']*1000
    active=sum(begin<=t<end for t in significant)
    return dict(samples=trace['samples'],changes=len(significant),active=active,matches=matches,
                active_hz=round(active*1e6/(end-begin),3),
                first_us=significant[0]-begin if significant else None,
                change_gap90_us=percentile(gaps,.9) if gaps else None,
                change_max_gap_us=max(gaps,default=None),
                sample_max_gap_us=trace['max_gap_us'],
                last_change_us=trace['last_change_us'],
                tail_us=max(0,trace['last_change_us']-row['sent_us'][-1]))


def single_viewer(report,separate_hosts):
    single=report.get('single_viewer',False)
    if single is False:
        return False
    viewer=report.get('visible')
    require(single is True and viewer and report.get('source_input') is False and
            'repeat_direct' not in report and report.get('blocks')==1 and
            report.get('direct')==[] and report.get('direct_motion')==[],
            'invalid single viewer trajectory')
    if separate_hosts:
        require(isinstance(viewer,dict) and 'viewer_route' not in report,
                'single viewer requires an observer on the application host')
    else:
        require(isinstance(viewer,list) and len(viewer)==1 and
                report.get('viewer_route') in ('tls','ssh','jump') and
                viewer[0].get('route')==report['viewer_route'] and report.get('linux')==[] and
                'reference' not in report and 'direct_pressure_pct' not in report,
                'single viewer requires exactly one X-Bridge route')
    return True


def analyze(report,*,separate_hosts=False):
    periods=report.get('motion_intervals_ms',[])
    views=['fit','detail'] if report['detail'] else ['fit']
    required=[(v,kind,p) for v in views for kind in ('pan','zoom') for p in periods]
    output=[]
    runs=[] if single_viewer(report,separate_hosts) else [('X11',report.get('direct_motion',[]))]
    if 'repeat_direct' in report:
        require(not report.get('visible') and (separate_hosts or report['mode']=='x11'),
                'extra direct pass with viewer')
        runs.append(('X11-repeat',report['repeat_direct']['motion']))
    if separate_hosts:
        if 'visible' in report:
            name='X11-attached' if report.get('source_input') else 'viewer'
            runs.append((name,report['visible']['motion']))
    else:
        runs.extend((r['route'],r.get('motion',[])) for r in report['visible'])
    for name,rows in runs:
        viewer_only=separate_hosts and name=='viewer'
        direct=name in ('X11','X11-attached','X11-repeat')
        require([(v['view'],v['kind'],v['interval_ms']) for v in rows]==required,
                ('unexpected motion trials',name))
        for row in rows:
            times=row['sent_us']
            n=report['motion_count']
            refs=row['reference_ids']
            period=row['interval_ms']
            require(len(refs)==5 and set(refs)==set(range(1,max(refs)+1)) and
                    all(a!=b for a,b in zip(refs,refs[1:])), 'calibration')
            require(12<=period<=200 and 4<=n<=128 and n%4==0 and len(times)==row['checked']==n,
                    'wrong input count')
            require(0<=times[0]<times[-1]<=row['ack_us'] and row['final_diff']==0,'motion end')
            expected=({'viewer'} if viewer_only else
                      {'source'} if direct else {'source','outer'})
            require(set(row)&{'source','outer','viewer'}==expected,'wrong observer')
            if 'physical' in row:
                require(row['physical']==({'received':2*n} if direct else
                        {'received':2*n,'injected':2*n}),'physical inputs')
            if 'outer' in row:
                require(row['outer']['final']==row['source']['final'],'final mismatch')
            intervals=[b-a for a,b in zip(times,times[1:])]
            require(min(intervals)>0,'input clock')
            device='arrows' if row['kind']=='pan' else report.get('motion_zoom','wheel')
            require(device in ('keys','arrows','wheel') and row.get('device',device)==device,
                    'input device')
            if 'motion_zoom' in report:
                require('physical' in row and 'device' in row,'missing input verification')
            result=dict(route=name,view=row['view'],kind=row['kind'],device=device,
                        period_ms=period,inputs=n,
                        input50_us=median(intervals),input90_us=percentile(intervals,.9),
                        input_max_us=max(intervals),ack_tail_us=row['ack_us']-times[-1],
                        final_diff=row['final_diff'])
            for endpoint in ['received','injected']:
                trace=row.get('physical_ms',{}).get(endpoint)
                if trace is not None:
                    require((not direct or endpoint=='received') and len(trace)==2*n and
                            trace[0]==0 and trace[-1]<52000 and
                            all(a<=b for a,b in zip(trace,trace[1:])), 'raw clock')
                elif 'motion_zoom' in report:
                    require(endpoint=='injected' and direct,'missing raw clock')
                gaps=[b-a for a,b in zip(trace[::2],trace[2::2])] if trace else []
                result[endpoint+'_min_ms']=min(gaps) if gaps else None
                result[endpoint+'_max_ms']=max(gaps) if gaps else None
                result[endpoint+'_same_ms']=gaps.count(0) if gaps else None
            if separate_hosts:
                # Each row has exactly one local time origin for injection
                # and observed pixels, even when the raw inputs cross hosts.
                result.update(observe(row,row['viewer' if viewer_only else 'source']))
                concurrent=viewer_only and report.get('concurrent_server',False)
                require(('server' in row)==concurrent,'unexpected remote telemetry')
                if concurrent:
                    server=row['server']
                    changes,matches,gaps=observations(row,server)
                    require(server['final']==row['viewer']['final'],'different final calibration')
                    result.update(server_changes=len(changes),server_matches=matches,
                                  server_change_gap90_us=percentile(gaps,.9) if gaps else None,
                                  server_change_max_gap_us=max(gaps,default=None),
                                  server_sample_max_gap_us=server['max_gap_us'])
                else:
                    result.update(server_changes=None,server_matches=None,
                                  server_change_gap90_us=None,server_change_max_gap_us=None,
                                  server_sample_max_gap_us=None)
            else:
                src=observe(row,row['source'])
                outer=observe(row,row['outer']) if 'outer' in row else {}
                for k in src:
                    result['source_'+k]=src[k]
                    result['outer_'+k]=outer.get(k)
            output.append(result)
    return output


def main():
    import eda_report
    p=argparse.ArgumentParser()
    p.add_argument('report',type=Path)
    p.add_argument('--out',type=Path)
    args=p.parse_args()
    report=read(args.report)
    eda_report.check_run(report)
    result=analyze(report)
    require(result,'missing motion observations')
    if args.out:
        write_csv(args.out,result)
    print('route view kind ms inputs | source changes, matches | outer changes, matches | tail ms')
    for r in result:
        tail=r['outer_tail_us'] if r['outer_tail_us'] is not None else r['source_tail_us']
        print(*[r[k] for k in ('route','view','kind','period_ms','inputs','source_changes',
                               'source_matches','outer_changes','outer_matches')],round(tail/1000,2))


if __name__=='__main__':
    main()
