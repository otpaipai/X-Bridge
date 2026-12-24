"""Exercise Chromium's real wheel scrolling. A narrow synthetic ruler is
part of the page content, so it moves in the same paint as the text below
it. No DevTools channel or application scroll callbacks are used as clocks.
"""
from contextlib import ExitStack
import json
import select
import subprocess as sp
import time

from capture import BUILD,process
from desktop import state,xenv
from eda_motion import check_delivery,read_trace,remember
from grab import line
from links import require
from viewer import compare,send

RULER=BUILD/'ruler'
DRIVER=BUILD/'eda_probe'


def ruler_page(html):
    insert='''<canvas width="48" height="14400" style="position:absolute;left:220px;top:0"></canvas>
<script>
const ctx=document.querySelector("canvas").getContext("2d",{alpha:false});
const ruler=ctx.createImageData(48,14400);
for(let y=0;y<14400;y++) {
  for(let x=0;x<48;x++) {
    const k=(y*48+x)*4;
    ruler.data[k]=122;
    ruler.data[k+1]=y>>8;
    ruler.data[k+2]=y&255;
    ruler.data[k+3]=255;
  }
}
ctx.putImageData(ruler,0,0);
</script>'''
    return html.replace('i<=44','i<=120').replace('</html>',insert+'</html>')


def measure(out,name,envs,probe,code,n,period):
    commands=code*n
    duration=2+(period*n+999)//1000
    meters=[]
    with ExitStack() as stack:
        for label,env,x,y in envs:
            path=out/f'{name}-{label}.csv'
            log=stack.enter_context(path.open('x'))
            meter=stack.enter_context(process([RULER,str(x),str(y),str(duration)],
                                                env=env,stdout=log,stderr=sp.PIPE))
            require(select.select([meter.stderr],[],[],3)[0] and meter.stderr.readline()==b'ready\n',
                    ('missing ruler',name,label,meter.poll()))
            meters.append(meter)
        time.sleep(.15)
        # The dot is a barrier after scheduling, not an application reply.
        start=time.monotonic_ns()//1000
        probe.stdin.write(f'@{period*1000} {commands}\n.'.encode())
        physical,clocks=check_delivery(probe,False,commands)
        tag,*schedule=line(probe,12).decode().split()
        require(tag=='sent' and len(schedule)==n+1,'input schedule')
        series={k:read_trace(probe,k) for k in ('source','outer')}
        require(line(probe)==b'equal','canvas did not settle')
        for meter in meters:
            require(meter.wait(timeout=duration+3)==0,'ruler failed')
    return dict(name=name,code=code,count=n,interval_ms=period,begin_us=start,
                physical=physical,physical_ms=clocks,barrier_us=int(schedule[0]),
                sent_us=list(map(int,schedule[1:])),**series)


def navigation(out,home,outer,pos,point,epoch,route):
    inner=xenv(home)
    env=dict(outer,XB_EDA_DISPLAY=inner['DISPLAY'],XB_EDA_GUARD=inner['XB_TEST_DISPLAY'],
             XB_EDA_AUTHORITY=inner['XAUTHORITY'],XB_EDA_ACTIVE='1')
    x,y=point[0]+136,point[1]+36
    envs=[('source',inner,x,y),('outer',outer,x+pos[0],y+pos[1])]
    results=[]
    with process([DRIVER,*map(str,pos)],env=env,stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as probe:
        require(line(probe)==b'ready','wheel driver unavailable')
        time.sleep(.3)
        for ms in (32,16):
            for code in 'oi':
                probe.stdin.write(b'Z')
                require(remember(probe)==1,'missing first reference')
                row=measure(out,f'{epoch}-{ms}-{code}',envs,probe,code,48,ms)
                require(compare(outer,home)==pos and state(home)[2:]==(0,0),'browser final state')
                row.update(epoch=epoch,route=route,final_diff=0)
                results.append(row)
                print('browser wheel',route,ms,code,row['physical'],flush=True)
            # Home resets any sub-pixel residual before the next round.
            send(outer,'k 110 1\nk 110 0\n')
            time.sleep(.4)
            require(compare(outer,home)==pos,'different viewport')
        probe.stdin.close()
        require(probe.wait(timeout=5)==0,'wheel driver exit')
    (out/f'{epoch}.json').write_text(json.dumps(results,indent=2)+'\n')
    return results
