#!/usr/bin/env python3
"""Opt-in, isolated SSH test on a host running its own X-Bridge Xvfb.

A disposable loopback sshd exposes the normal client subsystem locally.
A strict host-checked stream-local SSH tunnel connects it to the remote
user service. No system SSH configuration changes and no remote TCP port.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import re
import shlex
import subprocess as sp
import tempfile
import time

from capture import BUILD, ROOT, on_termination, process, sha
from files import wait_detach
from grab import line
import onsite_report
import onsite_view
from wine import BIN
from links import CLIENT, SERVER, cli, portable, require, ssh_pair

LAB=ROOT/'tests'/'virtuoso'/'lab.py'
SSH=['ssh','-T','-x','-oBatchMode=yes','-oForwardAgent=no','-oControlPath=none',
     '-oConnectTimeout=12','-oStrictHostKeyChecking=yes','-oUpdateHostKeys=no',
     '-oServerAliveInterval=15','-oServerAliveCountMax=3']


def remote(host,*roles):
    return [*SSH,'-oClearAllForwardings=yes',host,
            shlex.join(['python3','-I','-u','-c',LAB.read_text(),*map(str,roles)])]


def send_data(proc,data):
    proc.stdin.write((json.dumps(data)+'\n').encode())
    proc.stdin.flush()


class Lab:
    def __init__(self,proc):
        self.proc=proc

    def read(self,timeout=30):
        deadline=time.monotonic()+timeout
        while time.monotonic()<deadline:
            msg=line(self.proc,max(.1,deadline-time.monotonic()))
            if msg.startswith(b'XB-LAB '):
                return json.loads(msg[7:])
            require(self.proc.poll() is None,'lab process stopped')
        raise RuntimeError('host timeout')

    def request(self,command,**values):
        send_data(self.proc,dict(command=command,**values))
        return self.read(65 if command=='select' else 10)

    def upload(self,config):
        require(self.read()=='hello','test host not ready')
        if config.mode=='stock':
            files={name+'.xml':ROOT/'server/config'/(name+'.xml')
                   for name in ('xfce4-session','xfwm4','xfce4-panel','xfce4-desktop')}
            files['inspect_x11']=config.bin/'inspect_x11'
        else:
            files={k:config.bin/k for k in ('xb-server','Xvfb','inspect_x11')}
        if config.application:
            files.update({'site.py':LAB.parent/'site.py','eda_probe':config.bin/'eda_probe'})
        headers={k:(p.stat().st_size,sha(p)) for k,p in files.items()}
        info={k:getattr(config,k) for k in ['scratch','application','mode','scroll','audit','wake','adaptive']}
        send_data(self.proc,dict(files=headers,**info))
        for name in sorted(files):
            with files[name].open('rb') as stream:
                for block in iter(lambda:stream.read(65536),b''):
                    view=memoryview(block)
                    while view:
                        sent=self.proc.stdin.write(view)
                        require(sent,'SSH upload stalled')
                        view=view[sent:]
            self.proc.stdin.flush()
        self.host=config.host
        self.files={k:v[1] for k,v in headers.items()}
        if config.mode=='stock':
            ready=self.read(75)
            path=ready['stock']
            require(re.fullmatch(r'/[a-zA-Z0-9_./-]*/xb-lab-[a-z0-9_]+',path) and
                    '..' not in Path(path).parts and re.fullmatch('[0-9a-f]{32}',ready['session'])
                    and re.fullmatch('[0-9a-f]{64}',ready['Xvfb']),'invalid control display')
            self.root=Path(path)
            self.session=ready['session']
            self.files['Xvfb']=ready['Xvfb']
            print('host system Xvfb ready',flush=True)
            return None
        sock=self.read(45)['socket']
        require(re.fullmatch(r'/[a-zA-Z0-9_./-]*/xb-lab-[a-z0-9_]+/bridge',sock)
                and '..' not in Path(sock).parts,'invalid service path')
        self.root=Path(sock).parent
        print('isolated Unix service ready',flush=True)
        return sock


@contextmanager
def host_lab(work,config):
    # The tunnel has exactly one explicit destination. Reject an alias which
    # would also open unrelated ports or run a local login hook.
    settings=sp.check_output([*SSH,'-G',config.host],text=True,timeout=8).splitlines()
    require(not any(k.startswith(('localforward ','remoteforward ','dynamicforward ','localcommand '))
                    for k in settings),'use a dedicated SSH alias without additional forwards')
    with process(remote(config.host),stdin=sp.PIPE,stdout=sp.PIPE,bufsize=0) as remote_proc:
        lab=Lab(remote_proc)
        sock=lab.upload(config)
        try:
            if config.mode=='stock':
                yield lab
                return
            gateway=work/'lab.sock'
            args=[*SSH,'-N','-oExitOnForwardFailure=yes','-oStreamLocalBindMask=0177',
                  '-L',f'{gateway}:{sock}',config.host]
            with process(args,stdin=sp.DEVNULL,stdout=sp.DEVNULL) as tunnel:
                deadline=time.monotonic()+25
                while not gateway.is_socket():
                    require(tunnel.poll() is None and time.monotonic()<deadline,'SSH tunnel unavailable')
                    time.sleep(.05)
                with ssh_pair(work,gateway):
                    yield lab
        finally:
            if remote_proc.poll() is None:
                remote_proc.stdin.close()
                require(lab.read(30)=='clean','missing cleanup confirmation')
            require(remote_proc.wait(timeout=10)==0,'SSH test host failed')
            print('test host clean',flush=True)


def run(work,config):
    with host_lab(work,config) as lab:
        if config.mode=='stock':
            report=dict(mode='stock',scroll=False,wake=False,audit=False,adaptive=False,
                        remote=lab.files,local={LAB.name:sha(LAB)},epochs=[],
                        transport='local X11 on system Xvfb')
            if config.application:
                onsite_view.test_layout(work,config,lab,None,lab.session,report,remote)
            require(lab.request('held')==[0,0],'held input on control display')
            return dict(report,clean=True)
        ep=portable(work)
        require(cli(ep,'list')==[],'expected a private test service')
        sid=cli(ep,'create','Layout Lab')['id']
        try:
            require(lab.request('select',session=sid)=='ready','desktop startup')
            require([s['id'] for s in cli(ep,'list')]==[sid],'session list mismatch')
            print('test desktop ready',flush=True)
            report=dict(mode=config.mode,scroll=config.scroll,wake=config.wake,audit=config.audit,
                        adaptive=config.adaptive,
                        remote=lab.files,local={p.name:sha(p) for p in [CLIENT,SERVER,LAB]},
                        transport='isolated SSH subsystem + SSH streamlocal',epochs=[])
            for i in range(2):
                result=cli(ep,'observe',sid,'--ticks','18','--window','6','--interval-ms','16')
                wait_detach(ep,sid)
                require(result['resets']==1 and result['epoch']==i+1 and
                        result['frames']+result['idle']==18,'reconnect baseline')
                report['epochs'].append(result['epoch'])
            print('two observer epochs verified',flush=True)
            if config.visible:
                report['local'].update({p.name:sha(p) for p in
                    (BIN/'xb-viewer.exe',BUILD/'view_control.exe',BUILD/'inspect_x11')})
            if config.application:
                onsite_view.test_layout(work,config,lab,ep,sid,report,remote)
            elif config.visible:
                report['visible']=onsite_view.client(work,config,lab,ep,sid)
            if config.visible:
                require(report['visible']['epoch']==3,'viewer epoch')
                report['epochs'].append(3)
            require(lab.request('held')==[0,0],'held input')
        finally:
            wait_detach(ep,sid)
            epoch=cli(ep,'info',sid)['epoch']
            cli(ep,'terminate',sid,'--epoch',str(epoch))
            require(cli(ep,'list')==[],'session not retired')
        require(lab.request('retired')=='retired','test session still running')
    return dict(report,clean=True)


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--host',required=True)
    parser.add_argument('--scratch',default='/tmp')
    parser.add_argument('--bin',type=Path,required=True)
    parser.add_argument('--mode',choices=['default','optimized','pixels','stock'],default='default',
                        help='stock uses host Xvfb and no X-Bridge service or viewer')
    for flag in ('audit','wake','scroll','adaptive'):
        parser.add_argument('--'+flag,action='store_true')
    parser.add_argument('--visible',action='store_true',help='also verify a local Win32 viewer')
    parser.add_argument('--exit-idle-ms',type=int,default=0,metavar='MS',
                        help='measure a controlled idle period before exiting the connected application')
    parser.add_argument('--single-viewer',action='store_true',
                        help='send one trajectory from Win32 only, using a fresh application')
    parser.add_argument('--repeat-direct',action='store_true',
                        help='repeat steps and bursts in the same application with no viewer')
    parser.add_argument('--source-input',action='store_true',
                        help='keep the viewer connected and drive steps and bursts on the X server')
    parser.add_argument('--exit-attached',action='store_true',
                        help='exit the application while the viewer is connected, then check the desktop')
    parser.add_argument('--paint',choices=['full','dirty'],default='dirty')
    parser.add_argument('--depth',type=int,default=6,choices=range(1,9))
    parser.add_argument('--detail',action='store_true')
    parser.add_argument('--selection',action='store_true',
                        help='select, extend and clear the known array on the detailed test fixture')
    parser.add_argument('--selection-only',action='store_true',
                        help='one short selection loop, without other layout commands')
    parser.add_argument('--xshm',action='store_true',
                        help='allow local MIT-SHM by omitting -noxshm on this verified display')
    parser.add_argument('--compare-resolution',action='store_true')
    parser.add_argument('--blocks',type=int,default=1,choices=range(1,11))
    parser.add_argument('--motion',nargs='+',type=int,default=[])
    parser.add_argument('--motion-count',type=int,default=24)
    parser.add_argument('--motion-zoom',choices=['wheel','keys'],default='wheel')
    fields=['site','lib','cell','tech','layer']
    for key in fields:
        parser.add_argument('--'+key)
    parser.add_argument('--ciw-closes-editors',action='store_true',
                        help='control exit through CIW while verified read-only editors remain open')
    parser.add_argument('--without-manager',dest='manager',action='store_false',
                        help='stock exit control only, open the layout without Library Manager')
    config=parser.parse_args()
    config.application=bool(config.site)
    require(not config.ciw_closes_editors or config.application,'CIW exit requires a test layout')
    require(config.manager or (config.mode=='stock' and config.application),
            'without-manager requires a stock layout control')
    require(config.mode!='stock' or not any((config.visible,config.scroll,config.audit,config.wake,
            config.adaptive)),'stock requires no viewer or X-Bridge controls')
    require(all(bool(getattr(config,k))==config.application for k in fields),'specify all site settings')
    require(0<=config.exit_idle_ms<=10000 and (not config.exit_idle_ms or config.exit_attached),
            'a nonzero exit-idle-ms requires exit-attached')
    require(not config.single_viewer or (config.application and config.visible and
            not config.source_input and not config.repeat_direct and config.blocks==1),
            'single-viewer requires a single viewer-driven block on a layout')
    require(not config.repeat_direct or (config.application and not config.visible),
            'repeat-direct requires a layout without a viewer')
    require(not config.source_input or (config.application and config.visible),
            'source-input requires a visible application test')
    require(not config.exit_attached or (config.application and config.visible),
            'exit-attached requires an application and viewer')
    require(not config.detail or config.cell=='XBridgeStress','detail needs the test fixture')
    if config.selection_only:
        require(not config.motion and not config.compare_resolution and config.blocks==1 and
                not config.repeat_direct,'isolated selection excludes other trajectories')
        config.selection=True
    require(not config.selection or (config.detail and config.application),
            'selection requires --detail on the isolated array')
    require(not (config.compare_resolution or config.xshm) or config.application,'option requires site')
    require(not config.motion or (config.application and len(set(config.motion))==len(config.motion)
            and all(12<=v<=200 for v in config.motion) and 4<=config.motion_count<=128 and
            config.motion_count%4==0),'motion requires site, 12..200 ms intervals and 4n inputs')
    require(re.fullmatch('[a-zA-Z0-9][a-zA-Z0-9_.-]*',config.host),'invalid SSH alias')
    require(not config.scroll or config.mode=='optimized','scroll requires optimized mode')
    out=Path(tempfile.mkdtemp(dir=BUILD,prefix='eda-onsite-'))
    print('output',out,flush=True)
    with on_termination(),tempfile.TemporaryDirectory(dir=BUILD,prefix='lab-') as work:
        data=run(Path(work),config)
    payload=json.dumps(data,indent=2)+'\n'
    # The application may have exited cleanly without a complete input or
    # display trace. Validate the serialized receipt before publishing it.
    onsite_report.check(json.loads(payload))
    (out/'report.json').write_text(payload)
    print('complete',flush=True)


if __name__=='__main__':
    main()
