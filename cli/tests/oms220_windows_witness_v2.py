"""Isolated Windows x64 NTFS primitive witness, NOT an installer, updater, or CI.
Run from the MSVC Rust environment: py -3 witness.py . No network or admin.
Intentionally returns failure/unsupported rather than claiming success on Linux.
Only synthetic Rust executables; no input paths, installed files, ACL or package changes.
"""
import ctypes as C
from ctypes import wintypes as W
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

def check(ok, msg):
    if not ok:
        raise RuntimeError(msg)

def wait_until_ready(file, proc):
    deadline=time.monotonic()+20
    while not file.exists():
        check(proc.poll() is None, "child exited before its barrier")
        check(time.monotonic() < deadline, "timed out at barrier")
        time.sleep(.01)

class RenameRejected(RuntimeError):
    """Only raised after SetFileInformationByHandle returned FALSE."""
    def __init__(self, source, dest, winerror):
        self.winerror = winerror
        super().__init__(f"FileRenameInfoEx refused {source.name} -> {dest.name} (WinError {winerror})")

def win_api():
    global K, create, close, setinfo, getinfo, open_process, terminate
    K=C.WinDLL('kernel32',use_last_error=True)
    def bind(name,args,restype):
        f=getattr(K,name); f.argtypes=args; f.restype=restype
        return f
    create=bind('CreateFileW',[W.LPCWSTR,W.DWORD,W.DWORD,W.LPVOID,W.DWORD,W.DWORD,W.HANDLE],W.HANDLE)
    close=bind('CloseHandle',[W.HANDLE],W.BOOL)
    setinfo=bind('SetFileInformationByHandle',[W.HANDLE,C.c_int,W.LPVOID,W.DWORD],W.BOOL)
    getinfo=bind('GetFileInformationByHandleEx',[W.HANDLE,C.c_int,W.LPVOID,W.DWORD],W.BOOL)
    open_process=bind('OpenProcess',[W.DWORD,W.BOOL,W.DWORD],W.HANDLE)
    terminate=bind('TerminateProcess',[W.HANDLE,W.UINT],W.BOOL)

def handle(path,access):
    h=create(str(path),access,7,None,3,0x00200000,None)
    if h==C.c_void_p(-1).value: raise C.WinError(C.get_last_error())
    return h

def object_id(path):
    h=handle(path,0x80) # FILE_READ_ATTRIBUTES
    try:
        # FILE_ID_INFO: volume serial number (64) + FILE_ID_128.
        buf=C.create_string_buffer(24)
        if not getinfo(h,18,buf,len(buf)): raise C.WinError(C.get_last_error())
        return buf.raw
    finally: close(h)

def rename_one(source,dest):
    name=str(dest.absolute())
    class Rename(C.Structure):
        _fields_=[('flags',W.DWORD),('root',W.HANDLE),('length',W.DWORD),('name',W.WCHAR*(len(name.encode('utf-16-le'))//2+1))]
    p=Rename(); p.flags=3; p.length=len(name.encode('utf-16-le')); p.name=name
    h=handle(source,0x10000) # DELETE, not privileged or ignore-readonly flags
    try:
        if not setinfo(h,22,C.byref(p),C.sizeof(p)):
            raise RenameRejected(source,dest,C.get_last_error())
    finally: close(h)

def local_ntfs(p):
    root=C.create_unicode_buffer(32768); typ=C.create_unicode_buffer(64)
    if not K.GetVolumePathNameW(W.LPCWSTR(str(p)),root,len(root)): raise C.WinError(C.get_last_error())
    if not K.GetVolumeInformationW(root,None,0,None,None,None,typ,len(typ)): raise C.WinError(C.get_last_error())
    check(K.GetDriveTypeW(root)==3 and typ.value.upper()=='NTFS','witness requires local fixed NTFS; unsupported, not a pass')
    return typ.value

def compile_binary(root,label):
    src=root/('fixture_'+label+'.rs'); exe=src.with_suffix('.exe')
    src.write_text('use std::{env, fs, io}; fn main() { if let Some(p)=env::args().nth(1) { fs::write(p, b"ready").unwrap(); let mut line=String::new(); io::stdin().read_line(&mut line).unwrap(); } println!("'+label+'"); }',encoding='utf8')
    subprocess.run(['rustc',str(src),'-o',str(exe)],check=True,timeout=240,cwd=root)
    return exe

def result(exe):
    return subprocess.check_output([str(exe)],text=True,timeout=10).strip()

def prep(root,stage,channel):
    # Simplified receipt oracle, NOT the production reader, lock, GC or schema.
    # These private install dirs use sequential names ONLY inside this single test.
    bank=root/'anchors'; cfg=root/'config'
    n=str(len(list(cfg.iterdir()))); anchor=bank/n
    os.link(stage,anchor)
    (cfg/n).write_text(channel,encoding='ascii')

def current(root):
    exe=root/'oms.exe'
    matches=[record.read_text(encoding='ascii') for record in (root/'config').iterdir()
             if object_id(root/'anchors'/record.name)==object_id(exe)]
    check(len(matches)<=1,"ambiguous fixture receipts")
    return matches[0] if matches else 'stable'

def scenario(base,stem,generation='A'):
    root=base/stem; root.mkdir(); (root/'anchors').mkdir(); (root/'config').mkdir()
    shutil.copyfile(base/('fixture_'+generation+'.exe'),root/'oms.exe')
    return root

def stage(root,source):
    target=root/'stage.exe'
    shutil.copyfile(source,target)
    return target

def state(root,label,channel):
    assert result(root/'oms.exe')==label
    assert current(root)==channel

def barrier_child():
    # Parent only starts children within its scratch scenario and outputs a file
    # barrier that the parent observes before killing this process at that point.
    root=Path.cwd(); check(root.name in ('kill_pre','kill_post') and root.parent.name.startswith('oms220-windows-'),"scratch scenario required")
    exe=root/'oms.exe'; pending=root/'stage.exe'
    prep(root,pending,'nightly')
    if root.name=='kill_post': rename_one(pending,exe)
    (root/'barrier').write_text('ready')
    # A pipe held open by the parent makes this a rendezvous, not a timer.
    sys.stdin.buffer.read(1)
    raise SystemExit(3) # ordinary exit cannot be mistaken for the kill sentinel

def force_termination(p):
    check(p.poll() is None,'barrier child was already gone')
    h=open_process(0x0001,False,p.pid) # PROCESS_TERMINATE, own isolated child only
    if not h: raise C.WinError(C.get_last_error())
    try:
        check(p.poll() is None,'barrier child exited before termination')
        if not terminate(h,0x220): raise C.WinError(C.get_last_error())
        code=p.wait(timeout=10)
        check(code==0x220,f'barrier child exit {code!r} was not the forced-termination sentinel')
    finally:
        close(h)

def run():
    import stat
    with tempfile.TemporaryDirectory(prefix='oms220-windows-') as td:
        base=Path(td)
        print('Volume:', local_ntfs(base), 'Windows:', sys.getwindowsversion(), flush=True)
        a=compile_binary(base,'A'); b=compile_binary(base,'B')
        # A real, mapped, executing Rust PE is the destination, not just a handle.
        root=scenario(base,'running'); target=root/'oms.exe'; ready=root/'ready'
        state(root,'A','stable')
        with subprocess.Popen([str(target),str(ready)],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True) as old:
            try:
                wait_until_ready(ready,old)
                new=stage(root,b)
                prep(root,new,'nightly')
                state(root,'A','stable') # old image and channel still active
                rename_one(new,target)
                state(root,'B','nightly') # fresh process opens new, old still executes A
                check(old.poll() is None,'did not keep original process alive through commit')
                ans=old.communicate('continue\n',timeout=10)[0].strip()
                check(old.returncode==0 and ans=='A','mapped image did not remain the old image')
            finally:
                if old.poll() is None: old.kill()
        # Reverse switch; fails if old active record needed overwriting before commit.
        new=stage(root,a); prep(root,new,'stable'); state(root,'B','nightly')
        rename_one(new,target); state(root,'A','stable'); print('PASS mapped PE promotion, rollback-free reverse transition')
        for checkpoint in ('kill_pre','kill_post'):
            root=scenario(base,checkpoint); stage(root,b)
            p=subprocess.Popen([sys.executable,str(Path(__file__).resolve()),'--barrier-child'],cwd=root,stdin=subprocess.PIPE)
            try:
                wait_until_ready(root/'barrier',p)
                force_termination(p)
                expected=('B','nightly') if checkpoint=='kill_post' else ('A','stable')
                state(root,*expected)
            finally:
                if p.poll() is None: p.kill(); p.wait(timeout=10)
                p.stdin.close()
            print('PASS',checkpoint)
        # Active nightly then failed promotion of a distinct stable object.
        root=scenario(base,'refused','B'); target=root/'oms.exe'
        prep(root,target,'nightly')
        orig=object_id(target); old_bytes=target.read_bytes()
        new=stage(root,a); prep(root,new,'stable')
        intended=object_id(new); new_bytes=new.read_bytes()
        os.chmod(target,stat.S_IREAD) # DOS readonly attribute on own TEMP fixture, never an ACL
        try:
            check(target.stat().st_file_attributes & stat.FILE_ATTRIBUTE_READONLY,'fixture did not set readonly')
            try: rename_one(new,target)
            except RenameRejected as e:
                # A source-open error is not a rename refusal and aborts the test.
                check(e.winerror in (5,32), 'unexpected promotion refusal '+str(e))
                print('Observed',str(e))
            else: raise RuntimeError('single rename unexpectedly replaced read-only target')
            check(object_id(target)==orig and target.read_bytes()==old_bytes,'refused operation changed original')
            check(object_id(new)==intended and new.read_bytes()==new_bytes,'refused operation changed staged source')
            state(root,'B','nightly')
        finally:
            os.chmod(target,stat.S_IWRITE|stat.S_IREAD)
        check(not target.stat().st_file_attributes & stat.FILE_ATTRIBUTE_READONLY,'fixture did not clear readonly')
        rename_one(new,target)
        check(object_id(target)==intended,'positive control did not promote the intended staged source')
        state(root,'A','stable')
        print('PASS refused promotion preserves bytes, file identity, and active channel; unchanged retry succeeds')
        # Byte-identical external copy does not activate an abandoned staged receipt.
        root=scenario(base,'samebytes'); new=stage(root,a); prep(root,new,'nightly')
        oldid=object_id(root/'oms.exe')
        ext=root/'same-bytes.exe'; shutil.copyfile(new,ext)
        rename_one(ext,root/'oms.exe'); state(root,'A','stable')
        check(object_id(root/'oms.exe')!=oldid,'external copy was not a different object')
        rename_one(new,root/'oms.exe'); state(root,'A','nightly')
        check(object_id(root/'oms.exe')==object_id(root/'anchors'/'0'),'prepared generation was not promoted')
        print('PASS independent byte-identical reinstall stays stable; actual intended generation opts in')
        print('Primitive witness only: not production entry points, sudden power loss, alternate filesystems, ACL policy, or release verification.')

if __name__=='__main__':
    if sys.platform!='win32' or C.sizeof(C.c_void_p)!=8:
        raise SystemExit('UNSUPPORTED: native 64-bit Windows on local NTFS required (not a pass)')
    if not __debug__: raise SystemExit('Do not run Python with -O')
    win_api()
    if sys.argv[1:]==['--barrier-child']: barrier_child()
    elif len(sys.argv)==1: run()
    else: raise SystemExit('No paths or overrides accepted.')
