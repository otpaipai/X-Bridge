#!/usr/bin/env python3
"""Offline Chromium, navigation buttons and scrolling in an isolated XFCE session."""
import argparse
import browser_motion
import json
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import time

from capture import BUILD,process,on_termination,sha
from desktop import source,desktop_ready,state,xenv,windows,terminal,WIDTH,HEIGHT
from links import CLIENT,SERVER,certificates,cli,require,service,ssh_pair,tls,portable,ssh
from lifecycle import session_env
from files import wait_detach
from viewer import OUTER_WIDTH,compare,screen,send
from wine import BIN,WINE,winpath,wine_display

PALETTE={'first':'18cb76','second':'e55091','scrolled':'39a4fc'}


def page(color,title):
    return f'''<!doctype html>
<html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy"
 content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'">
<title>XBTEST {title}</title>
<style>
body {{margin:0;background:#101e32;color:#dfecff;font:22px sans-serif;}}
a {{position:fixed;display:block;left:28px;top:24px;width:168px;height:70px;
background:#{color};text-decoration:none;z-index:2}}
main {{margin:120px 28px 0;padding:36px 16px;height:4100px;border-left:2px solid #5e8ec0;
background:repeating-linear-gradient(to bottom, #24344c 0 1px,transparent 1px 21px)}}
span {{display:block;margin:12px 0 68px;padding:12px;background:#213561}}
</style>
<a aria-label="second page" href="second.html"></a><main></main>
<script>
const target=document.querySelector('a'), box=document.querySelector('main');
for(let i=1;i<=44;++i){{
 let p=document.createElement("span"); p.textContent="{title} "+String(i)+"  ·  X-Bridge  中文  0123456789";
 box.appendChild(p);
}}
addEventListener("scroll",()=>{{
 target.style.background=scrollY>0?"#{PALETTE['scrolled']}":"#{color}";
 document.title=scrollY>0?"XBTEST scrolled":"XBTEST {title}";
}});
</script></html>'''


def marker(image,name,width=WIDTH):
    color=bytes.fromhex(PALETTE[name])[::-1]+b'\xff'
    start=image.find(color*130)
    if start<0 or start%4:
        return None
    x,y=start//4%width,start//4//width
    if image[start+40*4*width:start+40*4*width+4*100]!=color*100:
        return None
    return x+64,y+32


def ready(home,app):
    for _ in range(160):
        require(app.poll() is None,('browser exited before page',app.returncode))
        if 'XBTEST first' in windows(home):
            point=marker(screen(xenv(home)),'first')
            if point:
                return point
        time.sleep(.1)
    raise RuntimeError('no offline page marker')


def exercise(home,work,sid,point,routes):
    x,y=point
    def wheel(number,count):
        return [number]*count
    paths=[('first',[]),('second',[1]),('first',[8]),('second',[9]),
           ('scrolled',wheel(5,10)),('second',wheel(4,12))]
    results=[]
    for epoch,(expected,actions) in enumerate(paths,1):
        route,ep=routes[(epoch-1)%len(routes)]
        events=[f'1 move {x} {y}']
        for i,button in enumerate(actions):
            tick=3+i*2
            events+=[f'{tick} button {button} down',f'{tick} button {button} up']
        plan=work/'navigation.txt'
        plan.write_text('\n'.join(events)+'\n')
        last=work/f'last{epoch}.bgra'
        result=cli(ep,'observe',sid,'--ticks',str(42+len(actions)*2),'--interval-ms','28',
                   '--paced','--separate-input','--inputs',plan,'--out',last)
        image=last.read_bytes()
        observed=marker(image,expected)
        require(len(image)==WIDTH*HEIGHT*4 and observed==point,
                (epoch,expected,point,observed,{kind:marker(image,kind) for kind in PALETTE}))
        require('XBTEST '+expected in windows(home),('title',expected))
        require(state(home)[2:]==(0,0),'held input')
        require(result['epoch']==epoch and result['resets']==1,'controller continuity')
        row=dict(route=route,epoch=epoch,button=actions[0] if actions else 0,count=len(actions),
                 page=expected,frames=result['frames'],bytes=result['bytes'],marker=list(observed))
        print(row,flush=True)
        results.append(row)
    return results


def windows_test(home,work,sid,point,routes,output):
    native=routes[0][1]
    rows=[]
    with wine_display(work) as env:
        for epoch,(route,ep) in enumerate(routes,1):
            args=[BIN/'xb-viewer.exe',*ep,'--open',sid]
            if output:
                args+=['--window','6']
            cmd=[WINE]+[winpath(a) if isinstance(a,Path) else a for a in args]
            viewer_env=dict(env,XBRIDGE_PAINT='dirty') if output else env
            with process(cmd,env=viewer_env,stdout=sp.DEVNULL) as viewer:
                for _ in range(200):
                    if cli(native,'info',sid)['busy']:
                        break
                    require(viewer.poll() is None,'viewer exited')
                    time.sleep(.15)
                else:
                    raise RuntimeError('viewer did not attach')
                left,top=compare(env,home)
                x,y=point
                send(env,f'm {left+x} {top+y}\n')
                actions=[(8,'first'),(9,'second'),(5,'scrolled'),(4,'second')]
                if epoch==1:
                    actions.insert(0,(1,'second'))
                for button,expected in actions:
                    count=3 if button==4 else 1
                    send(env,f'b {button} 1\nb {button} 0\n'*count)
                    for _ in range(70):
                        if ('XBTEST '+expected in windows(home)
                                and marker(screen(xenv(home)),expected)==point):
                            break
                        time.sleep(.07)
                    else:
                        raise RuntimeError(('browser did not navigate',route,button,expected))
                    time.sleep(.35)
                    require(compare(env,home)==(left,top),'viewport moved')
                    require(marker(screen(env),expected,OUTER_WIDTH)==(left+x,top+y),'wrong visible browser page')
                    row=dict(route=route,epoch=epoch,button=button,count=count,page=expected,pixel_diff=0)
                    print(row,flush=True)
                    rows.append(row)
                if output:
                    browser_motion.navigation(output,home,env,(left,top),point,epoch,route)
                send(env,'k 64 1\nk 70 1\nk 70 0\nk 64 0\n')
                require(viewer.wait(timeout=10)==0,'viewer detach')
            wait_detach(native,sid)
            require(state(home)[2:]==(0,0),'held input')
            require(cli(native,'info',sid)['epoch']==epoch,'wrong epoch')
    return rows


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--win32',action='store_true')
    parser.add_argument('--motion',action='store_true')
    parser.add_argument('--graphics',choices=['default','pixels','scroll','optimized'],default='default')
    parser.add_argument('--adaptive',action='store_true')
    parser.add_argument('--audit',action='store_true')
    parser.add_argument('--tls-only',action='store_true')
    opt=parser.parse_args()
    require(not opt.motion or opt.win32,'motion requires --win32')
    require(opt.motion or not (opt.adaptive or opt.audit or opt.tls_only or opt.graphics!='default'),
            'non-default settings require --motion')
    output=None
    if opt.motion:
        output=Path(tempfile.mkdtemp(prefix='browser-scroll-',dir=BUILD))
        print('output',output,flush=True)
    chromium=shutil.which('chromium')
    require(chromium,'this optional test requires Chromium')
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='browser-') as temp:
        work=Path(temp)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        for name in ['first','second']:
            html=page(PALETTE[name],name)
            if opt.motion:
                html=browser_motion.ruler_page(html)
            (work/(name+'.html')).write_text(html)
        launch=source(profiles,pixels=opt.graphics=='pixels',audit=opt.audit or not opt.motion)
        if opt.motion:
            launch+=['--idle-wake','--capture-stats',output/'capture.csv']
            if opt.graphics in ('scroll','optimized'):
                launch+=['--pixmaps','--masks','--raster','--xeda','--delta']
            if opt.graphics=='scroll':
                launch.append('--scroll')
            if opt.adaptive:
                launch.append('--adaptive-window')
        with service(work,source=launch) as (path,port),ssh_pair(work,path):
            direct=tls(work,port)
            sid=cli(direct,'create','Browser fixture')['id']
            home=profiles/sid
            xid=terminal(desktop_ready(home))[0]
            env=dict(session_env(home),XDG_SESSION_TYPE='x11',LIBGL_ALWAYS_SOFTWARE='1',NO_AT_BRIDGE='1',
                     XDG_CONFIG_HOME=str(work/'config'),XDG_CACHE_HOME=str(work/'cache'))
            args=[chromium,'--user-data-dir='+str(work/'test-profile'),'--ozone-platform=x11',
                  '--no-first-run','--no-default-browser-check','--disable-background-networking',
                  '--disable-component-update','--disable-sync','--disable-extensions',
                  '--disable-breakpad','--disable-gpu','--disable-default-apps',
                  '--host-resolver-rules=MAP * ~NOTFOUND','--proxy-server=127.0.0.1:1',
                  '--window-size=940,602','--window-position=110,96','--force-device-scale-factor=1',
                  '--app='+(work/'first.html').as_uri()]
            with process(args,env=env,cwd=work,stdout=sp.DEVNULL) as app:
                point=ready(home,app)
                if opt.win32:
                    routes=[('tls',direct),('ssh',portable(work)),('jump',portable(work,True))]
                    rows=windows_test(home,work,sid,point,routes[:1] if opt.tls_only else routes,output)
                else:
                    rows=exercise(home,work,sid,point,[('tls',direct),('ssh',ssh(work)),('jump',portable(work,True))])
                require(terminal(windows(home))[0]==xid and app.poll() is None,'application lifetime')
            cli(direct,'terminate',sid,'--epoch',str(rows[-1]['epoch']))
            require(not cli(direct,'list'),'stale browser session')
    receipt=dict(samples=rows,sha256={p.name:sha(p) for p in [CLIENT,SERVER]+
                 ([BIN/'xb-viewer.exe'] if opt.win32 else [])})
    path=BUILD/('browser-viewer.json' if opt.win32 else 'browser.json')
    if output:
        path=output/'report.json'
        receipt.update(options=vars(opt),capture_sha256=sha(output/'capture.csv'),
                       browser=sp.check_output([chromium,'--version'],text=True).strip())
        receipt['sha256'].update({p.name:sha(p) for p in (browser_motion.DRIVER,browser_motion.RULER)})
    path.write_text(json.dumps(receipt,indent=2)+'\n')
    if output:
        import browser_report
        browser_report.report(output)


if __name__=='__main__':
    main()
