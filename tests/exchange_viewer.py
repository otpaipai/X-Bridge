#!/usr/bin/env python3
"""Use physical shortcuts and native Wine dialogs in a disposable desktop."""
import json
from pathlib import Path
import subprocess as sp
import tempfile
import time

from capture import BUILD, process
from clipboard import provide, read_x
from desktop import source, state, windows, xenv, desktop_ready
from ime import editor
from launcher import wait_for
from lifecycle import session_env
from links import certificates, cli, service, tls, require, ssh_pair, portable
from resize import check_geometry
from viewer import compare, send, screen
from wine import WINE, BIN, wine_display, winpath

KEYS={c:i+start for start,row in [(24,'qwertyuiop'),(38,'asdfghjkl'),(52,'zxcvbnm'),
                                   (10,'1234567890')] for i,c in enumerate(row)}


def chord(env,*keys):
    send(env,''.join(f'k {KEYS.get(k,k)} {down}\n' for down in [1,0]
                     for k in (keys if down else reversed(keys))))


def hot(env,key):
    """Drive viewer actions through the unified F8 popup menu (F8 = X11 keycode 74)."""
    is_fs='1920x1080+0+0' in tree(env)
    base=1 if is_fs else 0
    chord(env,74)
    time.sleep(.2)
    def pick(top,sub=None):
        seq=[110,*([116]*top)]
        if sub is not None:
            seq.extend([114,*([116]*sub)])
        seq.append(36)
        for code in seq:
            chord(env,code)
        time.sleep(.15)
    if key in ('f','w'):
        pick(0)
    elif key=='m':
        pick(1+base)
    elif key=='s':
        pick(2+base,0)
    elif key=='i':
        pick(3+base,6)
    elif key=='fit':
        pick(4+base,0)
    elif key=='1':
        pick(4+base,1)
    elif key=='a':
        pick(4+base,3)
    elif key=='prediction':
        pick(4+base,5)
    elif key=='c':
        pick(5+base,1)
    elif key=='v':
        pick(5+base,2)
    elif key=='u':
        pick(5+base,3)
    elif key=='d':
        pick(5+base,4)
    elif key=='folder':
        pick(5+base,5)
    elif key=='cancel':
        pick(5+base,7)
    elif key=='browse':
        pick(5+base,6)
    elif key=='q':
        for code in (115,36):
            chord(env,code)
        time.sleep(.15)
    else:
        raise ValueError(f'unknown F8 menu action {key!r}')


def tree(env):
    s=sp.run(['xwininfo','-root','-tree'],env=env,text=True,capture_output=True,timeout=5).stdout
    (BUILD/'exchange-tree.log').write_text(s)
    return s


def save_dialog(env,path):
    # Paste a path only into a visible, private Wine common dialog.
    with provide(env,winpath(path).encode()):
        time.sleep(.32)
        chord(env,37,'a')
        chord(env,37,'v')
        time.sleep(.25)
        chord(env,36)


def files(env,work,home,name):
    src=work/(name+' 版图.txt')
    data='版图数据 Ω'.encode()*7000
    src.write_bytes(data)
    hot(env,'u')
    wait_for(lambda:'Send files to' in tree(env))
    save_dialog(env,src)
    inbox=home/'X-Bridge/Inbox'/src.name
    wait_for(lambda:inbox.exists())
    require(inbox.read_bytes()==data,'UI upload differs')
    wait_for(lambda:'Transferred' in tree(env))
    outbox=home/'X-Bridge/Outbox'/src.name
    inbox.rename(outbox)
    if name=='tls':
        # The only matching file sorts beyond the first 128 entries.
        for i in range(130):
            (outbox.parent/f'report-{i:03}.log').write_text(str(i))
    hot(env,'d')
    wait_for(lambda:'"Viewer Exchange  ·  X-Bridge"' in tree(env))
    time.sleep(.3)
    if name=='tls':
        # Open the second page, then search the whole snapshot.
        for key in (110,116,36):
            chord(env,key)
        time.sleep(.3)
        chord(env,110)
        chord(env,36)
        wait_for(lambda:'"Outbox"' in tree(env))
        for key in ('t','l','s',36):
            chord(env,key)
        time.sleep(.3)
        chord(env,110)  # first item is Search
    chord(env,116)
    chord(env,36)
    wait_for(lambda:'Save Outbox file' in tree(env))
    dest=work/(name+'-copy.txt')
    save_dialog(env,dest)
    wait_for(lambda:dest.exists())
    require(dest.read_bytes()==data,'UI download differs')
    outbox.unlink()
    if name=='tls':
        for i in range(130):
            (outbox.parent/f'report-{i:03}.log').unlink()
    return len(data)


def resume(env,work,home):
    src=work/'resume.bin'
    data=bytes(range(256))*8192
    src.write_bytes(data)
    inbox=home/'X-Bridge/Inbox'
    outbox=home/'X-Bridge/Outbox'
    dest=work/'resumed.bin'
    def start_upload():
        hot(env,'u')
        wait_for(lambda:'Send files to' in tree(env))
        save_dialog(env,src)
    def start_download():
        hot(env,'d')
        wait_for(lambda:'"Viewer Exchange  ·  X-Bridge"' in tree(env))
        time.sleep(.3)
        chord(env,116)
        chord(env,36)
        wait_for(lambda:'Save Outbox file' in tree(env))
        save_dialog(env,dest)
    for start,parent,path in [(start_upload,inbox,inbox/src.name),(start_download,work,dest)]:
        start()
        wait_for(lambda:any(f.stat().st_size>96_000 for f in parent.glob('.xbridge-*.resume')))
        hot(env,'cancel')
        wait_for(lambda:'Check destination' in tree(env))
        part,=parent.glob('.xbridge-*.resume')
        require(0<part.stat().st_size<len(data) and not path.exists(),'cancellation exposed the file')
        start()
        wait_for(lambda:'Reused' in tree(env))
        require(path.read_bytes()==data and not part.exists(),'incorrect resumed contents')
        if parent==inbox:
            path.rename(outbox/src.name)
    (outbox/src.name).unlink()
    print('Win32 cancel, reselect and resume upload and download passed',flush=True)


def multi_upload(env,work,home):
    src=work/'picked'
    src.mkdir()
    inputs={'first item.txt':b'hello first','second Ω.bin':bytes(range(256))*32}
    for name,data in inputs.items():
        (src/name).write_bytes(data)
    hot(env,'u')
    wait_for(lambda:'Send files to' in tree(env))
    save_dialog(env,src)
    time.sleep(.45)
    # The native multi-select dialog accepts quoted names from the same directory.
    with provide(env,(' '.join('"'+n+'"' for n in inputs)).encode()):
        time.sleep(.32)
        chord(env,37,'a')
        chord(env,37,'v')
        time.sleep(.25)
        chord(env,36)
    wait_for(lambda:'Transferred 2 files' in tree(env))
    inbox=home/'X-Bridge/Inbox'
    require(all((inbox/n).read_bytes()==data for n,data in inputs.items()),'multi-upload differs')
    print('Win32 multi-file picker, spaces and Unicode passed',flush=True)


def folders(env,work,home):
    folder=work/'batch'
    (folder/'nested'/'empty').mkdir(parents=True)
    (folder/'nested'/'signals.txt').write_bytes(b'layout signals')
    hot(env,'folder')
    wait_for(lambda:'Send folder to Inbox' in tree(env))
    save_dialog(env,folder)
    inbox=home/'X-Bridge/Inbox'/folder.name
    wait_for(lambda:inbox.exists())
    require((inbox/'nested'/'empty').is_dir(),'empty directory missing')
    outbox=home/'X-Bridge/Outbox'
    inbox.rename(outbox/folder.name)
    (outbox/'notes.txt').write_bytes(b'text')
    hot(env,'browse')
    wait_for(lambda:'Files and folders' in tree(env))
    time.sleep(.25)
    # Folder rows precede files. Extend the selection with Shift+End.
    chord(env,110)
    chord(env,50,115)
    chord(env,36)
    wait_for(lambda:'Save selection to folder' in tree(env))
    dest=work/'saved'
    dest.mkdir()
    save_dialog(env,dest)
    wait_for(lambda:(dest/'notes.txt').exists())
    require((dest/'notes.txt').read_bytes()==b'text' and
            (dest/'batch/nested/signals.txt').read_bytes()==b'layout signals' and
            (dest/'batch/nested/empty').is_dir(),'incorrect folder selection or data')
    import shutil
    shutil.rmtree(outbox/folder.name)
    (outbox/'notes.txt').unlink()
    print('Win32 folder upload and multi-selection download passed',flush=True)


def manage(env,home):
    outbox=home/'X-Bridge/Outbox'
    (outbox/'first').mkdir()
    (outbox/'first/inside').write_bytes(b'folder data')
    (outbox/'target').mkdir()
    def dialog(name):
        wait_for(lambda:name in tree(env))
        time.sleep(.24)
    def click_after(n):
        for _ in range(n):
            chord(env,23)  # Tab
        chord(env,65)      # Space
    hot(env,'browse')
    dialog('Files and folders')
    click_after(1)
    dialog('Manage remote files')
    chord(env,110)
    click_after(2)
    dialog('Rename remote item')  # The original name should already be selected.
    for k in 'renamed':
        chord(env,k)
    chord(env,36)
    wait_for(lambda:(outbox/'renamed').is_dir())
    dialog('Manage remote files')
    chord(env,110)
    click_after(3)
    dialog('Move remote item')
    chord(env,110)
    click_after(1)
    time.sleep(.6)
    dialog('Move remote item')
    click_after(1)
    wait_for(lambda:(outbox/'target/renamed/inside').exists())
    require((outbox/'target/renamed/inside').read_bytes()==b'folder data','remote move')
    dialog('Manage remote files')
    chord(env,110)
    click_after(4)
    dialog('Delete remote item?')
    chord(env,36)  # non-destructive default
    time.sleep(.25)
    require((outbox/'target/renamed/inside').exists(),'Enter deleted without explicit confirmation')
    chord(env,65)
    dialog('Delete remote item?')
    chord(env,113)
    chord(env,36)
    wait_for(lambda:not (outbox/'target').exists())
    dialog('Manage remote files')
    chord(env,9)
    wait_for(lambda:'Manage remote files' not in tree(env))
    print('Win32 remote rename, browse to move, cancel and confirm folder deletion passed',flush=True)


def check(env,work,home,name):
    inner=xenv(home)
    pos=compare(env,home)
    x,y=pos
    send(env,f'm {x+80} {y+180}\nb 1 1\nb 1 0\n')
    value=f'输入 {name} 🖱\nΩ'.encode()
    with provide(env,value):
        hot(env,'v')
        wait_for(lambda:'Text sent.' in tree(env))
        require(read_x(inner)==value,'remote text')
    other=f'远端 {name} ③\n第二行'.encode()
    with provide(inner,other):
        hot(env,'c')
        wait_for(lambda:'Remote text copied' in tree(env))
        require(read_x(env).replace(b'\r\n',b'\n')==other,'local text')
    if name=='tls':
        resume(env,work,home)
    received=files(env,work,home,name)
    if name=='tls':
        multi_upload(env,work,home)
        folders(env,work,home)
        manage(env,home)
        # Unscaled placement on a large monitor and both fullscreen modes.
        hot(env,'1')
        hot(env,'f')
        wait_for(lambda:'1920x1080+0+0' in tree(env))
        require(compare(env,home)==(320,140),'unscaled fullscreen not centered')
        hot(env,'m')
        require(compare(env,home)==(320,140),'virtual screen placement')
        hot(env,'w')
        require(compare(env,home)==pos,'restore placement')
        hot(env,'s')
        wait_for(lambda:'1920x1080+0+0' in tree(env))
        require(compare(env,home)==(320,140),'selected monitor placement')
        hot(env,'s')
        require(compare(env,home)==pos,'selected monitor uncheck restore')
        hot(env,'fit')
    hot(env,'a')
    hot(env,'f')
    wait_for(lambda:'1920 × 1080' in tree(env))
    check_geometry(home,'1920x1080')
    wait_for(lambda:screen(inner)==screen(env))
    hot(env,'f')
    wait_for(lambda:'1280 × 800' in tree(env))
    check_geometry(home,'1280x800')
    require(compare(env,home)==pos,'resized window restore')
    hot(env,'a')
    sizes=['1280x800','1920x1080','1280x800']
    if name=='tls':
        # F8 > Display > Remote resolution. Select Ultrawide, then
        # restore the original size from the common choices.
        for keys,size in [((115,111,114,110,116),'3440x1440'),
                          ((110,116,116),'1280x800')]:
            chord(env,74)
            time.sleep(.2)
            for code in (110,116,116,116,116,114,110,116,116,116,116,114,*keys,36):
                chord(env,code)
            wait_for(lambda:size.replace('x',' × ') in tree(env))
            check_geometry(home,size)
            sizes.append(size)
        require(compare(env,home)==pos,'preset restore changed placement')
    path=home/'Documents'/(name+'-ime.txt')
    path.touch()
    with process(['mousepad','--disable-server',path],env=session_env(home)):
        editor(home,path)
        from ime import im
        if im(session_env(home))==b'1':
            hot(env,'i')
        time.sleep(.4)
        for c in 'nihao':
            chord(env,c)
        time.sleep(.4)
        chord(env,65)
        time.sleep(.4)
        chord(env,37,'s')
        wait_for(lambda:path.read_text().rstrip('\n')=='你好',5)
    require(state(home)[2:]==(0,0),'held input')
    return dict(route=name,clipboard=True,ime=True,each_direction=received,layout=name=='tls',
                sizes=sizes,pixel_diff=0)


def main():
    rows=[]
    with tempfile.TemporaryDirectory(dir=BUILD,prefix='exchange-') as d:
        work=Path(d)
        profiles=work/'profiles'
        profiles.mkdir(mode=0o700)
        certificates(work)
        with wine_display(work) as env, service(work,source=source(profiles)+['--pinyin']) as (sock,port),ssh_pair(work,sock):
            env['XBRIDGE_LANG']='en'
            direct=tls(work,port)
            sid=cli(direct,'create','Viewer Exchange')['id']
            home=profiles/sid
            desktop_ready(home)
            for name,ep in [('tls',direct),('ssh',portable(work)),('jump',portable(work,True))]:
                args=[BIN/'xb-viewer.exe',*ep,'--open',sid]
                if name=='tls':
                    env['XBRIDGE_FILE_MBPS']='4'
                else:
                    env.pop('XBRIDGE_FILE_MBPS',None)
                cmd=[WINE]+[winpath(p) if isinstance(p,Path) else p for p in args]
                with process(cmd,env=env,stdout=sp.DEVNULL) as p:
                    wait_for(lambda:cli(direct,'info',sid)['busy'])
                    try:
                        row=check(env,work,home,name)
                        rows.append(row)
                        chord(env,64,70)
                        require(p.wait(timeout=10)==0,'viewer exit')
                        print(row,flush=True)
                    except BaseException:
                        (BUILD/'exchange.bgra').write_bytes(screen(env))
                        (BUILD/'exchange-home.log').write_text(windows(home))
                        tree(env)
                        raise
            cli(direct,'terminate',sid,'--epoch','3')
    (BUILD/'exchange.json').write_text(json.dumps(rows,indent=2)+'\n')


if __name__=='__main__':
    main()
