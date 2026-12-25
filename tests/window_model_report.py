#!/usr/bin/env python3
"""Compare two complete window_model CSVs, pairing the same run and phase."""
import argparse
import csv
from itertools import product
from pathlib import Path

from summarize import require,write_csv


KEY='family period_ms scenario seed base_us depth phase seconds'.split()
METRICS='sent ack90_us ack99_us shown held90_us held99_us'.split()
SEEDS={'original':range(50),'extended':range(24),'validation':range(113,177)}


def expected_groups():
    """Require the complete schedule even if both inputs omit the same group."""
    validation=[0,2,6,7,9,10,11,12,14,15,16,17,18,20,21,22,23,24,25,26,27,28,29,30,31]
    for family,periods,cases,bases,depths,seconds in [
        ('original',[16],range(9),[2000,62000],[4,6,8],5),
        ('extended',[16],range(32),[2000,62000],[4,6,8],5),
        ('validation',[8,16,33,100],validation,[3000,26000,60000],range(3,9),6),
    ]:
        for axes in product(periods,cases,bases,depths,range(5)):
            yield (family,*map(str,axes),str(seconds))


def changes(metric,old,new,count=1):
    """Count both improvements and regressions relative to the same baseline."""
    if metric in ('sent','shown'):
        return 100*new<97*old,100*new>103*old
    if metric.endswith('90_us'):
        if abs(new-old)<=3000*count:
            return False,False
        return 100*new>105*old,100*new<95*old
    return 100*new>110*old,100*new<90*old


def compare(left,right,outliers=None):
    groups={}
    offset=None
    for a,b in zip(left,right,strict=True):
        require(a[:8]==b[:8] and len(a)==len(b)==14,('mismatched trials',a,b))
        family,period,scenario,seed,base,depth,phase,seconds=a[:8]
        key=family,period,scenario,base,depth,phase,seconds
        count,totals=groups.setdefault(key,(0,[0]*12))
        seeds=SEEDS[family]
        if offset is None:
            offset=int(seed)-seeds.start
            require(0<=offset<2**32,'invalid seed offset')
        require(count<len(seeds) and int(seed)==seeds[count]+offset,('missing or repeated seed',key))
        for i,value in enumerate(a[8:]+b[8:]):
            v=int(value)
            require(v>0,('invalid measurement',key))
            totals[i]+=v
        if outliers is not None and a[11:]!=b[11:]:
            flags=[name for i,name in enumerate(METRICS[3:],11)
                   if changes(name,int(a[i]),int(b[i]))[0]]
            if flags:
                record=dict(zip(KEY,a[:8],strict=True))
                for prefix,values in [('before_',a),('after_',b)]:
                    record.update((prefix+k,v) for k,v in zip(METRICS,values[8:],strict=True))
                outliers.append(dict(record,flags='.'.join(flags)))
        groups[key]=count+1,totals
    require(groups.keys()==set(expected_groups()),'incomplete or unknown sweep')
    for key,(count,totals) in groups.items():
        require(count==len(SEEDS[key[0]]),('incomplete group',key))
        row=dict(zip([k for k in KEY if k!='seed'],key,strict=True))
        row['seed_offset']=offset
        row['runs']=count
        flags=[]
        for i,name in enumerate(METRICS):
            old,new=totals[i],totals[i+len(METRICS)]
            if changes(name,old,new,count)[0]:
                flags.append(name)
            row['before_'+name]=round(old/count,4)
            row['after_'+name]=round(new/count,4)
        row['flags']=' '.join(flags)
        yield row


def follow_up(left,right):
    """Validate the exact schedule, including the order of clock shifts."""
    trials=zip(left,right,strict=True)
    for family,period,scenario,base,depth,target in [
        ('validation',16,11,60000,8,139),('extended',16,11,62000,8,1),
        ('validation',33,7,60000,8,136),('validation',8,21,60000,5,132),
        ('validation',8,29,3000,7,4000118),('validation',16,11,60000,5,170),
        ('validation',33,7,26000,6,123),('validation',8,7,60000,6,1000174),
        ('validation',8,6,60000,7,1000113),('validation',8,7,60000,5,8000127),
        ('validation',8,6,60000,6,32000156),('validation',8,7,60000,6,121),
        ('validation',8,14,60000,4,1000173),('validation',8,18,3000,4,8000119),
        ('validation',8,21,60000,5,1000122),('validation',16,29,3000,4,4000116),
    ]:
        seconds=5 if family=='extended' else 6
        for study,plan in [
            ('target',[(0,target)]),
            ('adjacent',[(sign*dt,target) for dt in range(25,1001,25) for sign in (-1,1)]),
            ('independent',[(0,seed) for seed in range(16000000,16004096)]),
        ]:
            values=[[] for _ in range(5)]
            for (shift,seed),phase in product(plan,range(5)):
                axes=[shift,family,period,scenario,seed,base,depth,phase,seconds]
                a,b=next(trials,([],[]))
                require(len(a)==len(b)==15 and a[:9]==b[:9]==list(map(str,axes)),
                        ('missing or mismatched follow-up',axes))
                pair=list(map(int,a[12:]+b[12:]))
                require(min(pair)>0,('invalid follow-up measurement',axes))
                values[phase].append(pair)
            for phase,pairs in enumerate(values):
                row=dict(family=family,period_ms=period,scenario=scenario,base_us=base,
                         depth=depth,phase=phase,seconds=seconds,study=study,
                         first_seed=plan[0][1],trials=len(plan))
                worse=[]
                for i,name in enumerate(METRICS[3:]):
                    for j,prefix in enumerate(('before_','after_')):
                        row[prefix+name]=round(sum(pair[i+3*j] for pair in pairs)/len(plan),4)
                    counts=[changes(name,pair[i],pair[i+3]) for pair in pairs]
                    row['worse_'+name]=sum(bad for bad,good in counts)
                    row['better_'+name]=sum(good for bad,good in counts)
                    worse.append([bad for bad,good in counts])
                row['fewer_and_older']=sum(fewer and (older90 or older99)
                                           for fewer,older90,older99 in zip(*worse,strict=True))
                yield row
    require(next(trials,None) is None,'excess follow-up data')


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('before',type=Path)
    parser.add_argument('after',type=Path)
    parser.add_argument('--out',type=Path)
    parser.add_argument('--outliers',type=Path,help='individual visible regressions in a full sweep')
    args=parser.parse_args()
    with args.before.open() as a,args.after.open() as b:
        left,right=csv.reader(a),csv.reader(b)
        header=next(left)
        require(header==next(right),'different formats')
        if header==['shift_us']+KEY+METRICS:
            require(not args.outliers,'--outliers is for full sweeps')
            rows=list(follow_up(left,right))
            print(len(rows),'groups from',sum(r['trials'] for r in rows),'follow-up pairs')
            if args.out:
                write_csv(args.out,rows)
            return
        require(header==KEY+METRICS,'unexpected format')
        outliers=[] if args.outliers else None
        rows=list(compare(left,right,outliers))
        if args.outliers:
            print(len(outliers),'individual pairs to inspect')
            if outliers:
                write_csv(args.outliers,outliers)
            else:
                columns=KEY+[p+k for p in ('before_','after_') for k in METRICS]+['flags']
                args.outliers.write_text(','.join(columns)+'\n')
    print(len(rows),'groups from',sum(r['runs'] for r in rows),'paired phase records')
    for name in METRICS:
        affected=[r for r in rows if name in r['flags'].split()]
        faster=sum(r['after_shown']>1.03*r['before_shown'] for r in affected)
        print(name,len(affected),'to inspect,',faster,'with >3% higher visible rate')
    if args.out:
        write_csv(args.out,rows)


if __name__=='__main__':
    main()
