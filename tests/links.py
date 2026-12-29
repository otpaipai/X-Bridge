#!/usr/bin/env python3
"""End-to-end loopback tests using disposable, unprivileged servers and keys."""
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import pwd
import select
import shlex
import shutil
import socket
import struct
import subprocess as sp
import tempfile
import time
from capture import BUILD, ROOT, process
from xbr2 import HEADER, MAGIC, VERSION

BIN_DIR = Path(os.environ.get('XBRIDGE_TEST_LINUX', ROOT/'target/release'))
SERVER = BIN_DIR/'xb-server'
CLIENT = BIN_DIR/'xb-client'
SUITE = BUILD/'traces/suite'
SSHD = shutil.which('sshd') or '/usr/sbin/sshd'


def require(ok, detail):
    if not ok:
        raise RuntimeError(str(detail))


def command(*args):
    result = sp.run(args, stdout=sp.PIPE, stderr=sp.PIPE, text=True, timeout=10)
    require(not result.returncode, f'{args[0]}: {result.stderr}')


def certificates(work,days=1):
    require(1<=days<=5,'temporary test certificate lifetime')
    for ca in ['ca', 'other']:
        command('openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
                '-nodes', '-keyout', work/f'{ca}.key', '-out', work/f'{ca}.crt',
                '-subj', f'/CN=Test {ca}', '-days', str(days+1),
                '-addext', 'basicConstraints=critical,CA:TRUE',
                '-addext', 'keyUsage=critical,keyCertSign,cRLSign')
    for serial, name in enumerate(['server', 'client', 'unmapped', 'expired', 'second'], 2):
        command('openssl', 'req', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
                '-nodes', '-keyout', work/f'{name}.key', '-out', work/f'{name}.csr',
                '-subj', f'/CN={name}')
        server = name in ['server', 'expired']
        role = 'serverAuth' if server else 'clientAuth'
        (work/'extensions').write_text(
            'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n'
            f'extendedKeyUsage={role}\n' + ('subjectAltName=DNS:localhost\n' if server else ''))
        validity = ['-not_before','20200101000000Z','-not_after','20200102000000Z'] if name=='expired' else ['-days',str(days)]
        command('openssl', 'x509', '-req', '-in', work/f'{name}.csr',
                '-CA', work/'ca.crt', '-CAkey', work/'ca.key', '-set_serial', str(serial),
                '-extfile', work/'extensions', *validity, '-out', work/f'{name}.crt')


def local_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1',0))
        return s.getsockname()[1]


@contextmanager
def service(work, mode='server', source=None, include_process=False):
    sock = work/f'{mode}.sock'
    args = [SERVER, 'serve', '--socket', sock]
    src_args = source if source else ['--trace', SUITE/'probe']
    args += src_args
    if '--cluster-dir' not in [str(x) for x in src_args]:
        args += ['--cluster-dir', work/'cluster']
    if mode != 'ssh':
        args += ['--listen','127.0.0.1:0','--ca',work/'ca.crt','--cert',work/f'{mode}.crt',
                 '--key',work/f'{mode}.key','--allow-client',work/'client.crt']
    with process(args,stdout=sp.PIPE,text=True) as p:
        require(select.select([p.stdout],[],[],10)[0], 'service startup timed out')
        status = p.stdout.readline().strip()
        require(status.startswith('ready tls='), ('service failed', status))
        port = status.split(':')[-1] if mode!='ssh' else None
        yield (sock, port, p) if include_process else (sock, port)


def tls(work,port,name='client',host='localhost',ca='ca'):
    return ['--tls',f'{host}:{port}','--ca',work/f'{ca}.crt','--cert',work/f'{name}.crt',
            '--key',work/f'{name}.key']


def cli(endpoint, *action, error=None, timeout=40):
    result = sp.run([CLIENT,*endpoint,*action],capture_output=True,text=True,timeout=timeout)
    if error:
        require(result.returncode and error in result.stderr, (action,result.stderr,result.stdout[-300:]))
        return None
    require(not result.returncode, (action, result.stderr,result.stdout[-300:]))
    return json.loads(result.stdout.splitlines()[-1])


def verified(endpoint, session, epoch, reset=False):
    extra = ['--invalidate','4'] if reset else []
    result = cli(endpoint, 'attach',session,'--verify',SUITE/'stock', *extra)
    require(result['verified'] and result['applied']==35 and result['epoch']==epoch and
            result['received']==35+int(reset) and result['resets']==(2 if reset else 1), result)
    print('verified',result,flush=True)
    return result


@contextmanager
def ssh_pair(work, gateway):
    """The target only accepts the fixed gateway. The jump permits one TCP destination and no shell."""
    account=pwd.getpwuid(os.getuid()).pw_name
    require(os.getuid()!=0,'run unprivileged')
    ports = {'target':local_port(),'jump':local_port()}
    while ports['jump']==ports['target']:
        ports['jump']=local_port()
    for key in ['target','jump','identity','wrong']:
        command('ssh-keygen','-q','-t','ed25519','-N','','-f',work/key)
    configs = {}
    for role, port in ports.items():
        config = [f'Port {port}', 'ListenAddress 127.0.0.1', f'HostKey "{work/role}"',
                  f'PidFile "{work/(role+".pid")}"',f'AllowUsers {account}',
                  'UsePAM no','PasswordAuthentication no','KbdInteractiveAuthentication no',
                  'AuthenticationMethods publickey','PermitUserEnvironment no','PermitUserRC no',
                  'PermitTTY no','X11Forwarding no','AllowAgentForwarding no','AllowStreamLocalForwarding no',
                  'PermitTunnel no','LoginGraceTime 10','PrintMotd no',
                  f'AuthorizedKeysFile "{work/"identity.pub"}"']
        if role=='target':
            fixed = shlex.join([str(SERVER),'gateway','--socket',str(gateway)])
            config += ['DisableForwarding yes',f'Subsystem xbridge {fixed}', f'ForceCommand {fixed}']
        else:
            config += ['MaxSessions 0','AllowTcpForwarding local',f"PermitOpen 127.0.0.1:{ports['target']}"]
        path = work/f'{role}.conf'
        path.write_text('\n'.join(config)+'\n')
        command(SSHD,'-t','-f',path)
        configs[role] = path

    for wrong in ['none','target','jump']:
        hosts = work/f'hosts-{wrong}'
        entries = []
        aliases=[]
        profile=[]
        for role, port in ports.items():
            pub = 'wrong' if wrong==role else role
            profile.append(dict(alias=role,host='127.0.0.1',port=port,user=account,
                                identity='identity',host_key=pub+'.pub'))
            key = (work/(pub+'.pub')).read_text().strip()
            entries.append(f'[127.0.0.1]:{port} {key}')
            aliases.extend([f'Host {role}', '  HostName 127.0.0.1',f'  Port {port}'])
        hosts.write_text('\n'.join(entries)+'\n')
        aliases += ['Host *',f'  User {account}','  BatchMode yes','  IdentitiesOnly yes',
                    f'  IdentityFile "{work/"identity"}"', '  StrictHostKeyChecking yes',
                    '  UpdateHostKeys no','  VerifyHostKeyDNS no','  GlobalKnownHostsFile /dev/null',
                    f'  UserKnownHostsFile "{hosts}"', '  ConnectTimeout 5']
        (work/f'ssh-{wrong}').write_text('\n'.join(aliases)+'\n')
        (work/f'portable-{wrong}.json').write_text(json.dumps(profile))
    for s in profile:
        if s['alias']=='target':
            s['identity']='wrong'
    (work/'portable-wrong-user.json').write_text(json.dumps(profile))
    (work/'ssh-insecure').write_text((work/'ssh-none').read_text().replace(
        'StrictHostKeyChecking yes','StrictHostKeyChecking no'))
    with ExitStack() as stack:
        for role, path in configs.items():
            log = stack.enter_context((work/f'{role}.log').open('w'))
            proc=stack.enter_context(process([SSHD,'-D','-e','-f',path],stderr=log,stdin=sp.DEVNULL))
            for _ in range(100):
                if proc.poll() is not None:
                    raise RuntimeError((work/f'{role}.log').read_text())
                if (work/(role+'.pid')).exists():
                    break
                time.sleep(.02)
        try:
            yield
        except BaseException:
            for role in configs:
                print((work/f'{role}.log').read_text()[-800:])
            raise


def ssh(work,jump=False,wrong='none'):
    return ['--ssh','target','--ssh-config',work/f'ssh-{wrong}'] + (['--jump','jump'] if jump else [])


def portable(work,jump=False,wrong='none'):
    return ['--ssh','target','--ssh-profile',work/f'portable-{wrong}.json'] + (['--jump','jump'] if jump else [])


def negative_packets(path):
    # No account, secret, or session ID on this pre-negotiation path.
    cases = [
        (MAGIC, VERSION, 16, 0xffffffff, 0),
        (MAGIC, VERSION, 18, 0, 0),
        (MAGIC, VERSION, 16, 0, 1),
        (b'XBR1', 1, 16, 0, 0),
    ]
    for magic, version, tag, count, flags in cases:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(3)
            s.connect(str(path))
            s.sendall(HEADER.pack(magic, version, tag, count, flags, 0, 0))
            require(s.recv(1)==b'', 'accepted malformed negotiation')


def main():
    result=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='links-') as temp:
        work=Path(temp)
        certificates(work)
        with service(work, 'expired') as (_, port):
            cli(tls(work,port), 'list',error='certificate expired')
        with service(work) as (path, port):
            native=tls(work,port)
            negative_packets(path)
            cli(tls(work,port,ca='other'), 'list',error='UnknownIssuer')
            cli(tls(work,port,host='127.0.0.1'), 'list',error='not valid for name')
            cli(tls(work,port,name='unmapped'), 'list',error='negotiation failed')
            require(cli(native,'list')==[], 'non-empty registry')
            a=cli(native,'create','版图 A')
            b=cli(native,'create','编辑器 B')
            require(a!=b and a['id']!=b['id'] and len(cli(native,'list'))==2,'multiple sessions')
            sid=a['id']
            result.append(verified(native,sid,1))
            print('TLS identity checks passed', flush=True)
            with ssh_pair(work,path):
                direct=ssh(work)
                via=ssh(work,True)
                cli(ssh(work,False,'target'),'list',error='Host key verification failed')
                cli(ssh(work,True,'jump'),'list',error='Host key verification failed')
                cli(ssh(work,True,'insecure'),'list',error='explicit strict OpenSSH profile')
                require(cli(direct,'info',sid)['epoch']==1, 'not shared')
                result.append(verified(direct,sid,2))
                result.append(verified(via,sid,3))
                result.append(verified(native,sid,4,reset=True))
                cli(via,'terminate',sid,'--epoch','2',error='epoch changed')
                with process([CLIENT,*native,'attach',sid,'--hold-ms','5000'],
                             stdout=sp.PIPE,text=True) as controller:
                    require(select.select([controller.stdout],[],[],10)[0], 'controller failed')
                    require(json.loads(controller.stdout.readline())['attached']['epoch']==5, 'epoch')
                    # A second primary takes ownership. The previous epoch cannot end it.
                    result.append(verified(direct,sid,6))
                    cli(via,'terminate',sid,'--epoch','5',error='epoch changed')
                for _ in range(100):
                    if not cli(native,'info',sid)['busy']:
                        break
                    time.sleep(.02)
                info=cli(native,'info',sid)
                require(not info['busy'] and info['epoch']==6,info)
                result.append(verified(direct,sid,7))
                cli(direct,'terminate',sid,'--epoch','7')
                cli(native,'info',sid,error='session unavailable')
                cli(via,'attach',sid,error='session unavailable')
                cli(via,'terminate',b['id'],'--epoch','0')
                require(cli(native,'list')==[], 'session leak')
        with service(work,'ssh') as (path,_):
            other = work/'only-ssh'
            other.mkdir(mode=0o700)
            with ssh_pair(other,path):
                endpoint=ssh(other,True)
                item=cli(endpoint,'create','ssh only')
                result.append(verified(endpoint,item['id'],1))
                cli(ssh(other),'terminate',item['id'],'--epoch','1')
                cli(portable(other,False,'target'),'list',error='SSH target')
                cli(portable(other,True,'jump'),'list',error='SSH jump')
                cli(portable(other,True,'target'),'list',error='SSH target')
                cli(portable(other,False,'wrong-user'),'list',error='authentication rejected')
                item=cli(portable(other),'create','portable SSH')
                result.append(verified(portable(other),item['id'],1))
                result.append(verified(portable(other,True),item['id'],2))
                cli(ssh(other,True),'terminate',item['id'],'--epoch','2')
    for entry in result:
        entry.pop('id')
    (BUILD/'links.json').write_text(json.dumps(result,indent=2)+'\n')
    print('TLS, direct SSH, SSH jump, identity failures, ownership, reattach and termination passed')


if __name__=='__main__':
    main()
