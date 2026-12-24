#!/usr/bin/env python3
"""Certificate routing on one listener, live desktop survival and peer checks.

Use separate user daemons and channels under the test UID. Negative peer
fixtures deliberately announce a different UID. No account changes needed.
"""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import select
import socket
import subprocess as sp
import tempfile
import time
from capture import BUILD, process
from desktop import source, observe, windows, terminal, desktop_ready
from links import SERVER, CLIENT, certificates, cli, require, service, ssh, ssh_pair, tls


def command(work, port=0):
    return [SERVER,'ingress','--listen',f'127.0.0.1:{port}','--ca',work/'ca.crt',
            '--cert',work/'server.crt','--key',work/'server.key','--routes',work/'routes.json']


@contextmanager
def ingress(work, port=0):
    with process(command(work,port), stdout=sp.PIPE, text=True) as listener:
        require(select.select([listener.stdout],[],[],5)[0], 'ingress not ready')
        status = listener.stdout.readline().strip()
        require(status.startswith('ready tls=127.0.0.1:'),status)
        yield int(status.rsplit(':',1)[-1]), listener


def mapping(work, cert, channel, uid=None):
    return dict(uid=os.getuid() if uid is None else uid, channel=channel,
                certificate=str(work/f'{cert}.crt'))


def routes(work, rows):
    path=work/'routes.json'
    path.write_text(json.dumps(rows))
    path.chmod(0o600)


def reject(work, rows, error):
    routes(work,rows)
    proc=sp.run(command(work), timeout=5, text=True, capture_output=True)
    require(proc.returncode and error in proc.stderr, (error,proc.stderr))


def invalid(work):
    chan=work.name+'-peer'
    own=os.getuid()
    a=mapping(work,'client',chan)
    (work/'client.crt').chmod(0o660)
    reject(work,[a],'writable by others')
    (work/'client.crt').chmod(0o600)
    reject(work,[a,a],'duplicate client certificate')
    reject(work,[dict(a,uid=0)],'invalid desktop UID')
    reject(work,[dict(a,channel='../other')],'invalid service channel')
    reject(work,[dict(a,untrusted='admin')],'unknown field')
    # A process with the wrong owner has pre-bound a public socket name.
    routes(work,[dict(a,uid=own+1)])
    with socket.socket(socket.AF_UNIX) as imposter:
        imposter.settimeout(5)
        imposter.bind(f'\0xbridge.{own+1}.{chan}')
        imposter.listen()
        with ingress(work) as (port,_):
            cli(tls(work,port),'list',error='negotiation failed')
            sock,_=imposter.accept()
            with sock:
                sock.settimeout(3)
                require(sock.recv(1)==b'','data sent to wrong user')
    # The reverse check rejects a listener UID outside the configured one.
    routes(work,[a])
    with service(work,'ssh',['--xvfb',BUILD/'xserver/probe/Xvfb','--profiles',work,
                            '--ingress-uid',str(own+1),'--channel',chan]):
        with ingress(work) as (port,_):
            cli(tls(work,port),'list',error='negotiation failed')
    print('ingress mapping errors and both UID checks passed',flush=True)


def exercise(work):
    a,b=[work/name for name in ['one','two']]
    for p in [a,b]:
        p.mkdir(mode=0o700)
        (p/'profiles').mkdir(mode=0o700)
    ca,cb=work.name+'-a',work.name+'-b'
    routes(work,[mapping(work,'client',ca),mapping(work,'second',cb)])
    def src(folder,channel):
        return [*source(folder/'profiles'),'--ingress-uid',str(os.getuid()),'--channel',channel]
    with service(a,'ssh',src(a,ca)) as (path,_), service(b,'ssh',src(b,cb)), ssh_pair(work,path):
        with ingress(work) as (port,listener):
            t1,t2=tls(work,port),tls(work,port,'second')
            cli(tls(work,port,'unmapped'),'list',error='negotiation failed')
            x=cli(t1,'create','User A')['id']
            y=cli(t2,'create','User B')['id']
            for local,own,other in [(t1,x,y),(t2,y,x)]:
                require([i['id'] for i in cli(local,'list')]==[own],'session list leaked')
                cli(local,'info',other,error='session unavailable')
                cli(local,'attach',other,error='session unavailable')
                cli(local,'terminate',other,'--epoch','0',error='session unavailable')
            home=a/'profiles'/x
            identity=(home/'.run/status').read_text()
            first=observe(work,t1,x,165)
            xid=terminal(desktop_ready(home))[0]
            with process([CLIENT,*t1,'observe',x,'--ticks','1000','--interval-ms','25'],
                         stdout=sp.PIPE,stderr=sp.PIPE,text=True) as controller:
                require(select.select([controller.stdout],[],[],10)[0],'controller startup')
                require(controller.stdout.readline(),'no initial frame')
                require(cli(ssh(work),'info',x)['busy'],'missing active controller')
                listener.terminate()
                listener.wait(timeout=5)
                require(controller.wait(timeout=5)!=0,'controller stayed active')
        direct=ssh(work)
        for _ in range(20):
            if not cli(direct,'info',x)['busy']:
                break
            time.sleep(.05)
        second=observe(work,direct,x,8)
        with ingress(work,port):
            third=observe(work,t1,x,8)
            require([r['epoch'] for r in [first,second,third]]==[1,3,4],'lost epoch')
            require((home/'.run/status').read_text()==identity,'desktop replaced')
            require(terminal(windows(home))[0]==xid,'terminal replaced')
            cli(t1,'terminate',x,'--epoch','4')
            require(cli(direct,'list')==[],'SSH stale session')
            cli(t2,'terminate',y,'--epoch','0')
            require(cli(t2,'list')==[],'second user stale session')
    print('two independent catalogues, cross-route denials, live listener loss and SSH/TLS recovery passed')
    for row in [first,second,third]:
        row.pop('id')
    (BUILD/'ingress.json').write_text(json.dumps([first,second,third],indent=2)+'\n')


def main():
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='route-') as temp:
        work=Path(temp)
        certificates(work)
        for cert in work.glob('*.crt'):
            cert.chmod(0o600)
        invalid(work)
        exercise(work)


if __name__=='__main__':
    main()
