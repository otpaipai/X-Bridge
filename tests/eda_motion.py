"""Closed pan and zoom loops with separate input, application and image observations."""
import time

from grab import line
from links import require

LOOPS={'pan':['right','up','left','down'],'zoom':['in','in','out','out']}


def remember(probe):
    probe.stdin.write(b'C')
    tag,value=line(probe).split()
    require(tag==b'ref' and 1<=int(value)<=12,'invalid reference')
    return int(value)


def read_trace(probe,label):
    tag,*values=line(probe).decode().split()
    require(tag==label and len(values)==6,'invalid trace header')
    initial,final,n,gap,last,count=map(int,values)
    entries=[list(map(int,line(probe).split())) for _ in range(count)]
    return dict(initial=initial,final=final,samples=n,max_gap_us=gap,
                last_change_us=last,changes=entries)


def check_delivery(probe,direct,codes):
    expected=''.join(c+c.upper() for c in codes)
    result={}
    stamps={}
    for label in (['received'] if direct else ['received','injected']):
        tag,_,actual=line(probe,20).decode().partition(' ')
        require(tag==label,('missing physical input observation',label,tag))
        result[label]=actual
        clock,*values=line(probe,5).decode().split()
        times=list(map(int,values))
        require(clock==label+'_ms' and len(times)==len(actual) and times and times[0]==0 and
                all(a<=b for a,b in zip(times,times[1:])), 'invalid physical input clock')
        stamps[label]=times
    if any(actual!=expected for actual in result.values()):
        print('input mismatch',expected,result,flush=True)
        raise RuntimeError('physical inputs changed in transit')
    return {k:len(v) for k,v in result.items()},stamps


def separate_receiver(probe,observer,config):
    # "direct" counts displays per process, not the number of machines.
    # A two-host viewer has a single-display driver just like a local X11
    # control. Arm the remote observer unless it is the driving probe itself.
    if observer is None:
        return False
    separate=observer.remote_probe is not probe
    require(separate!=config.source_input,'unexpected remote input observer')
    return separate


def sequence(probe,app,config,symbols,settle,direct,observer=None):
    rows=[]
    separate=separate_receiver(probe,observer,config)
    for view in ['fit','detail'] if config.detail else ['fit']:
        for kind,loop in LOOPS.items():
            probe.stdin.write(b'Z')
            if separate:
                observer.forget()
            def reference():
                ref=remember(probe)
                if separate:
                    observer.calibrate(ref)
                return ref
            def reset():
                settle(view)
                settle('in')
            reset()
            refs=[reference()]
            for label in loop:
                settle(label)
                refs.append(reference())
            require(all(a!=b for a,b in zip(refs,refs[1:])),('unchanged calibration',kind))
            steps=loop*(config.motion_count//len(loop))
            device='arrows' if kind=='pan' else config.motion_zoom
            mapping={'in':'a','out':'b'} if device=='keys' else symbols
            codes=''.join(mapping[s] for s in steps)
            for period in config.motion:
                reset()
                if separate:
                    observer.arm()
                probe.stdin.write(f'@{period*1000} {codes}\n'.encode())
                started=time.monotonic()
                failure=None
                first=len(app.views)
                try:
                    checked=app.responses(steps)
                except Exception as exc:
                    failure=exc
                    # Let the independent observer finish counting every raw
                    # event before aborting. Do not accept an incomplete run.
                    time.sleep(max(0,started+period*len(steps)/1000+1-time.monotonic()))
                probe.stdin.write(b'.')
                observations,stamps=check_delivery(probe,direct,codes)
                if separate:
                    observed,times,server=observer.delivery(codes)
                    observations=dict(injected=observations['received'],received=observed)
                    stamps=dict(injected=stamps['received'],received=times)
                if failure:
                    callbacks=[r[0] for r in app.views[first:]]
                    print('relative press times (ms)',{k:v[::2] for k,v in stamps.items()},flush=True)
                    print('physical inputs correct',kind,device,period,observations,
                          'callbacks through failure',callbacks,flush=True)
                    raise failure
                tag,*data=line(probe,20).decode().split()
                require(tag=='sent' and len(data)==len(steps)+1,'input schedule')
                row=dict(view=view,kind=kind,device=device,interval_ms=period,reference_ids=refs,
                         checked=checked,physical=observations,physical_ms=stamps,
                         ack_us=int(data[0]),sent_us=list(map(int,data[1:])),
                         source=read_trace(probe,'source'))
                if not direct:
                    row['outer']=read_trace(probe,'outer')
                require(line(probe)==b'equal','motion did not settle')
                if observer:
                    observer.match()
                if separate:
                    row['server']=server
                row['final_diff']=0
                rows.append(row)
                print('motion',view,kind,period,'ms',checked,'inputs',
                      'significant changes',*[sum(c[1] for c in row[k]['changes'])
                                              for k in ('source','outer') if k in row],flush=True)
    probe.stdin.write(b'Z')
    settle('fit')
    return rows
