#!/usr/bin/env python3
"""Cross-check xfwm4 motion on independent source and viewer screens."""
import argparse
from bisect import bisect_right
from collections import defaultdict
import itertools
from pathlib import Path
from statistics import median

from capture import sha
from flow_report import verify as verify_slots
from rtt_report import numeric,read
from summarize import percentile,read as load,require,write_csv


def quantiles(key,values):
    return {f'{key}_p{q}_us':percentile(values,q/100) for q in (50,90,99)}


def positions(path,obs,origin,send,interval,a,b,key):
    candidates=defaultdict(list)
    for s in send:
        candidates[s['dx']].append(s['sent_us'])
    require(len(obs)>=3 and obs[0]['seen_us']<send[0]['sent_us'] and
            obs[-1]['seen_us']>send[-1]['done_us']+450000 and
            obs[0][key]==obs[-1][key]==origin,'missing stationary endpoints')
    previous=0
    delta=0
    unknown=0
    missing=extra=longest_gap=0
    last_good=obs[0]['seen_us']
    moved=[]
    probes=[]
    instants={}
    for row in obs:
        before,ts=row['before_us'],row['seen_us']
        require(previous<=before<=ts,'observation clock')
        if previous and a<=ts<b:
            probes.append(ts-previous)
        previous=ts
        if row[key]<0:
            unknown+=1
            if key=='body':
                continue
            if row['pixels']<7:
                missing+=1
            elif row['pixels']>7:
                extra+=1
            continue
        longest_gap=max(longest_gap,ts-last_good)
        last_good=ts
        if key=='center':
            require(row['pixels']==7,'partial marker')
        dx=row[key]-origin
        if dx==delta:
            continue
        delta=dx
        items=candidates[dx]
        index=bisect_right(items,ts)-1
        require(index>=0,(path,'uncommanded displacement',dx))
        sent=items[index]
        require((not moved or sent>moved[-1][1]) and ts-sent<128*interval,
                (path,'late or reversed position',dx,ts-sent))
        moved.append((ts,sent))
        if a<=ts<b:
            instants[sent]=ts
    require(moved and moved[-1][1]==send[-1]['sent_us'] and len(instants)>2,'incomplete drag')
    endpoints=[a,*instants.values(),b]
    metrics=dict(samples=len(obs),unknown=unknown,missing=missing,extra=extra,
                 recognizable_max_gap_us=longest_gap,changes=len(instants),
                 hz=round(len(instants)*1e6/(b-a),3),probe_max_us=max(probes),
                 last_us=moved[-1][0]-send[-1]['sent_us'])
    metrics.update(quantiles('probe',probes))
    metrics.update(quantiles('gap',[y-x for x,y in zip(endpoints,endpoints[1:])]))
    metrics.update(quantiles('age',[ts-sent for sent,ts in instants.items()]))
    return metrics,instants


def markers(path,origin,send,interval,a,b,body=False):
    obs=numeric(path)
    original,index=positions(path,obs,origin,send,interval,a,b,'center')
    if not body:
        return original,index
    detail,matched=positions(path,obs,origin,send,interval,a,b,'body')
    # Match a second reference, with no reliance on the marker colour after
    # the stationary first row. Both tests use the same observation times.
    for r in obs:
        left,right,inside=r['left_extra'],r['right_extra'],r['inside']
        require(r['patterns']>=0 and (r['body']>=0)==(r['patterns']==1)
                and min(left,right,inside)>=0 and inside<=7,'body locator')
        if r['body']>=0:
            require(left+right+inside==r['pixels'] and
                    (r['center']<0 or (r['center']==r['body'] and inside==7)),
                    (path,'disagreement between marker and content positions'))
        else:
            require(not (left or right or inside),'position without unique pattern')
    original.update({'body_'+k:v for k,v in detail.items()
                     if k not in ('missing','extra','samples') and not k.startswith('probe_')})
    original.update(body_multiple=sum(r['patterns']>1 for r in obs),
                    body_only=sum(r['center']<0 and r['body']>=0 for r in obs),
                    body_left_extra=sum(r['left_extra']>0 for r in obs),
                    body_right_extra=sum(r['right_extra']>0 for r in obs),
                    body_partial=sum(r['body']>=0 and r['inside']!=7 for r in obs),
                    body_shared_changes=len(set(matched).intersection(index)))
    return original,index


def analyze(root):
    from drag_visible import offsets
    check=load(root/'report.json')
    cfg=check['options']
    support={'capture.csv'}
    if 'capture-transport.csv' in check['files']:
        support.add('capture-transport.csv')
    for i in range(1,len(check['runs'])+1):
        support.update(f'{i:04d}.'+suffix for suffix in ['tx','source','outer','log'])
    require(support==set(check['files']) and
            all(sha(root/k)==v for k,v in check['files'].items()),'trace digest')
    steps=list(itertools.product(cfg['routes'],cfg['rtt'],cfg['depths'],cfg['paint'],cfg['scene'],cfg.get('align_us') or [None]))
    wanted=[(block+1,*v) for block in range(cfg['blocks'])
            for v in (steps if block%2==0 else reversed(steps))]
    require(len(check['runs'])==len(wanted),'missing runs')
    streams=defaultdict(list)
    for slot in numeric(root/'capture.csv'):
        streams[slot['epoch']].append(slot)
    require(sorted(streams)==list(range(1,len(wanted)+1)),'missing epochs')
    period=cfg['period_ms']*1000
    count=(cfg['warm']+cfg['seconds'])*1000000//period
    reference=offsets(cfg['width'],count)+[0]
    for epoch,(case,run) in enumerate(zip(wanted,check['runs']),1):
        if cfg.get('netem'):
            from netem import verify
            verify(cfg,run)
        route=tuple(run[k] for k in ['block','route','rtt_ms','depth','paint'])
        require(case==(*route,'covered' if run['covered'] else 'managed',run.get('align_us')) and
                run['epoch']==epoch and run['final_diff']==0,'case mismatch')
        base=root/f'{epoch:04d}'
        tx=numeric(base.with_suffix('.tx'))
        require([r['dx'] for r in tx]==reference,'trajectory')
        t0=tx[0]['scheduled_us']
        extra=0
        if run.get('align_us') is not None:
            ref=run['ref_us']
            recent=[s['publish_us'] for s in streams[epoch] if s['publish_us']<=ref][-24:]
            require(len(recent)==24 and recent[-1]==ref and period==16000,'phase reference')
            phase=(ref+int(median((v-ref+8000)%16000-8000 for v in recent)))%16000
            target=(phase+run['align_us'])%16000
            extra=(target-t0)%16000
            require(phase==run['phase_us'] and target==run['target_us'] and
                    tx[49]['scheduled_us']%16000==target,'phase check')
        last=0
        for i,r in enumerate(tx):
            require(r['serial']==i and r['scheduled_us']==t0+i*period+(extra if i>=49 else 0) and
                    max(last,r['scheduled_us'])<=r['sent_us']<=r['done_us'],'input clock')
            last=r['done_us']
        a=t0+cfg['warm']*1000000+extra
        b=t0+count*period+extra
        measured=[s for s in tx if a<=s['sent_us']<b]
        jitter=[s['sent_us']-s['scheduled_us'] for s in measured]
        row={k:v for k,v in run.items() if k not in ('marker','left','ref_us','phase_us','target_us')}
        row.setdefault('align_us',None)
        row.update(width=cfg['width'],period_ms=cfg['period_ms'],warm=cfg['warm'],
                   seconds=cfg['seconds'],graphics=cfg['graphics'],audit=int(cfg['audit']),
                   wake=int(cfg['idle_wake']),adaptive=int(cfg.get('adaptive',run['depth']>=3)),
                   inputs=len(measured),duration_us=b-a,late_max_us=max(jitter))
        row.update(quantiles('late',jitter))
        positions=[]
        require(0<=run['left']<=384,'viewport')
        for label in ['source','outer']:
            origin=run['marker']+(run['left'] if label=='outer' else 0)
            result,index=markers(base.with_suffix('.'+label),origin,tx,period,a,b,cfg.get('body'))
            positions.append(index)
            row.update({label+'_'+k:v for k,v in result.items()})
        row['common']=len(set(positions[0]).intersection(positions[1]))
        log=read(base.with_suffix('.log'))
        frames=[int(r['frame']) for r in log if r['event']=='frame']
        paints=[int(r['end_us'])-int(r['begin_us']) for r in log if r['event']=='paint']
        require(frames==list(range(1,len(frames)+1)) and len(frames)>=row['outer_changes']
                and paints and min(paints)>=0 and not any(r['event']=='skipped' for r in log),
                'presentation sequence')
        row.update(logged_frames=len(frames),logged_paints=len(paints),
                   distinct_paints=len({int(r['frame']) for r in log if r['event']=='paint'}))
        row.update(quantiles('draw',paints))
        if cfg.get('body'):
            require(len(frames)>=row['outer_body_changes'],'unexplained user-visible positions')
        stream=streams[epoch]
        verify_slots(stream,row)
        slots=[s for s in stream if a<=s['publish_us']<b]
        require(slots and all(s['credits']==(run['depth'] if run['depth']>1 else 0)
                              for s in slots),'credits')
        row.update(slots=len(slots),move_slots=sum(s['from_move']>0 for s in slots),
                   shift_us=sum(s.get('phase_shift_us',0) for s in slots),
                   whole_shift_us=sum(s.get('phase_shift_us',0) for s in stream),
                   move_groups=sum(s['move_groups'] for s in slots) if 'move_groups' in slots[0] else None,
                   pending_max=max(s['pending_bytes'] for s in slots),
                   cap_min=min(s['window_limit'] for s in slots))
        for key in ['updated','wire_bytes','copied','patched','translated','restored',
                    'dirty','read_bytes','capture_us','plan_us','encode_us','admission_wait_us']:
            row[key]=sum(s[key] for s in slots)
        if cfg.get('merge_moves') or 'merge_tried' in stream[0]:
            enabled=cfg.get('merge_moves',False)
            reasons=['merge_clipped','merge_conflict','merge_missing','merge_unchanged']
            if 'merge_clipped' not in stream[0]:
                reasons=[]
            for s in stream:
                if reasons:
                    require(s['merge_tried']==s['merge_pairs']+s['merge_bounded']+
                            sum(s[name] for name in reasons),'copy decline counters')
                require(0<=s['merge_pairs']+s['merge_bounded']<=s['merge_tried'] and
                        (s['merge_pairs']>0)==(s['merge_saved']>0)
                        and (not s['merge_tried'] or (enabled and s['move_groups']>=2)),
                        'copy composition counters')
            row['merge_moves']=int(enabled)
            for name in ['merge_tried','merge_pairs','merge_saved','merge_bounded',*reasons]:
                row[name]=sum(s[name] for s in slots)
        # Align frame replay to the source's measurement interval, excluding
        # warmup, baselines and idle replies. This time includes lock waits.
        if cfg.get('body'):
            applied={int(r['frame']):int(r['applied_us'])-int(r['decoded_us'])
                     for r in log if r['event']=='frame'}
            replay=[applied[s['frame']] for s in slots if s['updated']]
            require(replay and min(replay)>=0,'invalid replay duration')
            row.update(quantiles('replay',replay))
            row['replay_us']=sum(replay)
        yield row


def report(root):
    rows=list(analyze(root))
    if load(root/'report.json')['options'].get('require_merge'):
        require(rows and rows[0].get('merge_moves'),'no requested composition diagnostics')
        require(sum(r['merge_pairs'] for r in rows)>0,'no copy pairs actually merged')
    write_csv(root/'summary.csv',rows)
    print('route width RTT depth paint covered | input source Hz outer Hz | age90 gap99 ms | B')
    for row in rows:
        print(*(row[k] for k in ['route','width','rtt_ms','depth','paint','covered','inputs',
              'source_hz','outer_hz']),row['outer_age_p90_us']/1000,
              row['outer_gap_p99_us']/1000,row['wire_bytes'])


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('path',type=Path)
    report(parser.parse_args().path)
