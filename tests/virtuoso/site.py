"""Runs only in the authorized SSH process. Compatible with Python 3.6."""
import hashlib
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess as sp
import sys
import tempfile
import time


def stamp(paths):
    def digest(path):
        with path.open('rb') as f:
            h=hashlib.sha256()
            for block in iter(lambda:f.read(1024*1024),b''):
                h.update(block)
            return h.hexdigest()
    return [(p.stat().st_mtime_ns,p.stat().st_size,digest(p)) for p in paths]


def event(s):
    print('XB:',s,flush=True)


def main():
    os.umask(0o077)
    data=json.loads(sys.stdin.readline())
    for name in ('lib','cell','tech','layer'):
        if not re.fullmatch('[a-zA-Z0-9_.-]{1,128}',data[name]) or data[name] in ('.','..'):
            raise ValueError('invalid test name')
    site=Path(data['site']).expanduser().resolve(strict=True)
    os.chdir(str(site))
    # A private vsrun project maps its library to "oa" in the same directory.
    # Reject mismatches instead of checksumming an unrelated cell.
    catalog=site/'cds.lib'
    libraries=[line.split()[2] for line in catalog.read_text().splitlines()
               if len(line.split())==3 and line.split()[0].upper()=='DEFINE' and
               line.split()[1]==data['lib']]
    if len(libraries)!=1:
        raise ValueError('need a single explicit DEFINE in this test project')
    library=Path(libraries[0]).resolve(strict=True)
    if library not in (site/'oa',site/data['lib']):
        raise ValueError('test library must be in the project')
    inputs=[catalog,library/data['cell']/'layout'/'layout.oa']
    before=stamp(inputs)
    if not os.environ.get('SSH_CONNECTION') or not os.environ.get('DISPLAY'):
        raise ValueError('X11 forwarding required')
    extensions=sp.check_output(['xdpyinfo'],timeout=30)
    shared=bool(data.get('xshm'))
    if shared:
        # Only the co-located lab validates the owning Xvfb and its profile.
        sid=os.environ.get('XB_EDA_LOCAL_SESSION','')
        if not (re.fullmatch('[0-9a-f]{32}',sid) and b'MIT-SHM' in extensions and
                re.fullmatch(':[0-9]+',os.environ['DISPLAY']) and
                Path(os.environ['XAUTHORITY']).parent.parent.name==sid):
            raise ValueError('shared memory requires the private local X server')
        event('LOCAL_SHM_ALLOWED')
    ciw=bool(data.get('ciw_editors'))
    if ciw and not (re.fullmatch('[0-9a-f]{32}',os.environ.get('XB_EDA_LOCAL_SESSION',''))
                    and re.fullmatch(':[0-9]+',os.environ['DISPLAY'])):
        raise ValueError('CIW control requires a local isolated test display')
    home=Path.home()
    work=Path(tempfile.mkdtemp(prefix='xbridge-eda.',dir=str(home/'temp')))
    event('WORK '+work.name)
    for name in ('main.il','layout.il','start.il'):
        (work/name).write_text(data[name],encoding='utf-8')
    env=dict(os.environ,HOME=str(work),TMPDIR=str(work),
             XAUTHORITY=os.environ.get('XAUTHORITY') or str(home/'.Xauthority'),
             XDG_CONFIG_HOME=str(work/'.config'),XDG_CACHE_HOME=str(work/'.cache'),
             XB_MAIN=str(work/'main.il'),XB_LAYOUT=str(work/'layout.il'),
             XB_EVENTS=str(work/'events'),XB_STOP=str(work/'stop'),
             XB_SELECTION='yes' if data.get('selection') else 'no',
             XB_MANAGER_SEEN=str(work/'manager'),
             XB_CIW_EDITORS='yes' if ciw else 'no',
             XB_DISPOSABLE='layout-test',XB_MANAGER='yes' if data['manager'] else 'no')
    for k in ('lib','cell','tech','layer'):
        env['XB_'+k.upper()]=data[k]
    # Cross-host X11 cannot share a SysV segment even if the display
    # advertises MIT-SHM. Keep the same control available for local runs.
    command=['virtuoso','-nocdsinit',*([] if shared else ['-noxshm']),'-cdslib',str(inputs[0]),
             '-log',str(work/'run.CDS.log'),'-replay',str(work/'start.il')]
    with (work/'console').open('wb') as log:
        proc=sp.Popen(command,env=env,stdin=sp.DEVNULL,stdout=log,stderr=sp.STDOUT,
                      start_new_session=True)

    def stop(sig,frame):
        raise SystemExit(128+sig)
    for sig in (signal.SIGHUP,signal.SIGTERM):
        signal.signal(sig,stop)
    stream=None
    done=False
    deadline=time.monotonic()+1800
    try:
        while proc.poll() is None and time.monotonic()<deadline:
            if stream is None and (work/'events').is_file():
                stream=(work/'events').open()
            if stream:
                for line in stream:
                    event(line.strip())
            if select.select([sys.stdin],[],[],.04)[0]:
                cmd=sys.stdin.readline()
                if not cmd or cmd.strip()=='stop':
                    done=True
                    break
                if data['manager'] and cmd.strip()=='manager':
                    (work/'manager').touch(mode=0o600,exist_ok=False)
                else:
                    raise ValueError('unexpected command')
    finally:
        (work/'stop').touch()
        # Application exit callbacks precede native shutdown. Keep the X
        # transport alive and expose progress without accepting a callback
        # alone as a successful process exit.
        start=time.monotonic()
        deadline=start+45
        while proc.poll() is None and time.monotonic()<deadline:
            if stream:
                for line in stream:
                    event(line.strip())
            time.sleep(.1)
        if proc.poll() is None:
            event('EXIT_TIMEOUT')
            # Limit cleanup to our own subprocess group.
            os.killpg(proc.pid,signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except sp.TimeoutExpired:
                os.killpg(proc.pid,signal.SIGKILL)
                proc.wait(timeout=4)
        if stream:
            for line in stream:
                event(line.strip())
            stream.close()
        event('EXIT_MS %d'%round((time.monotonic()-start)*1000))
        ok=before==stamp(inputs)
        event('EXIT %d %d'%(proc.returncode,int(ok)))
    if not done or not ok or proc.returncode:
        raise SystemExit(1)


if __name__=='__main__':
    main()
