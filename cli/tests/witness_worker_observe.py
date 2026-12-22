"""Separate worker feasibility on fixed local NTFS, NOT production self-update.
Uses the frozen v2 witness's synthetic executable and receipt oracle only.
Runs no installed executable, accesses no account/network, and changes no ACLs.
Run with wall-clock timeout on native x64 Windows: python -B -u witness_worker.py
"""
import contextlib
import ctypes as C
from ctypes import wintypes as W
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

V2_SHA = '2b56043ad932d72c9b213850fc9de4b8c8286d024c56d048a326393989b64f4b'
WAIT_OBJECT_0=0
SYNCHRONIZE=0x00100000
QUERY_LIMITED_INFORMATION=0x1000
ERROR_SHARING_VIOLATION=32
EXIT_REFUSED=23

def setup():
    global V, G, K, bind, exit_code, winwait, close_handle
    p=Path(__file__).resolve().with_name('witness_v2.py')
    v2_bytes=p.read_bytes()
    if hashlib.sha256(v2_bytes).hexdigest()!=V2_SHA: raise RuntimeError('frozen companion witness mismatch')
    G={'__name__':'frozen_synthetic_fixture_only'}
    exec(compile(v2_bytes,str(p),'exec'),G)
    V=G['check']
    G['win_api']()
    K=G['K']
    def bind(name,args,ret):
        f=getattr(K,name); f.argtypes=args; f.restype=ret
        return f
    winwait=bind('WaitForSingleObject',[W.HANDLE,W.DWORD],W.DWORD)
    exit_code=bind('GetExitCodeProcess',[W.HANDLE,C.POINTER(W.DWORD)],W.BOOL)
    close_handle=G['close']
    self_handle=bind('GetCurrentProcess',[],W.HANDLE)
    machine_2=bind('IsWow64Process2',[W.HANDLE,C.POINTER(W.USHORT),C.POINTER(W.USHORT)],W.BOOL)
    process_machine=W.USHORT()
    native_machine=W.USHORT()
    if not machine_2(self_handle(),C.byref(process_machine),C.byref(native_machine)):
        raise C.WinError(C.get_last_error())
    V(process_machine.value==0 and native_machine.value==0x8664,
      'native x64 Windows required (not x64 emulation or ARM64)')

def close_all(*handles):
    # Try all worker-owned handles without obscuring a primary exception.
    primary=sys.exc_info()[1]
    failures=[]
    for h in handles:
        if h is not None and not close_handle(h):
            failures.append(C.WinError(C.get_last_error()))
    if failures:
        if primary is not None:
            if hasattr(primary,'add_note'):
                primary.add_note('Cleanup also failed: '+repr(failures))
        else:
            raise failures[0]

def user_volume_rename(source,dest):
    # Class 3 FileRenameInfo uses ReplaceIfExists. Unlike the failed first
    # approach it does not use class 22 FileRenameInfoEx/POSIX semantics.
    # No rename-aside, ReplaceFileW, or flags altering readonly/permission.
    name=str(dest.absolute())
    count=len(name.encode('utf-16-le'))//2
    class Rename(C.Structure):
        _fields_=[('replace',W.BOOL),('root',W.HANDLE),
                  ('length',W.DWORD),('name',W.WCHAR*(count+1))]
    p=Rename()
    p.replace=True
    p.length=count*2
    p.name=name
    h=G['handle'](source,0x10000)
    try:
        if not G['setinfo'](h,3,C.byref(p),C.sizeof(p)):
            raise G['RenameRejected'](source,dest,C.get_last_error())
    finally:
        close_all(h)

def take_lock(root):
    # Installer-style exclusive Win32 sidecar. A live inherited duplicate
    # keeps the open alive even after the launching process closes its copy.
    h=G['create'](str(root/'oms.exe.lock'),0xC0000000,0,None,4,0,None)
    if h==C.c_void_p(-1).value: raise C.WinError(C.get_last_error())
    return h

def assert_lock_held(root):
    try: h=take_lock(root)
    except OSError as e:
        V(e.winerror==ERROR_SHARING_VIOLATION,'unexpected result opening lock '+str(e))
    else:
        try:
            raise RuntimeError('writer lock no longer held after transfer')
        finally:
            close_all(h)

def work(root,parent_h,lock_h,old_id,prepared_id,attempt):
    # Fixed names and private temp scenarios only, no configurable target.
    V(root.parent.name.startswith('oms220-windows-worker-') and root.name in ('sole','second'),
      'worker requires its own private test path')
    V(attempt in ('first','retry'),'unknown attempt')
    ready=root/('worker-ready-'+attempt)
    outcome=root/('outcome-'+attempt)
    try:
        initial_wait=winwait(parent_h,0)
        print(f'OBS worker phase=waiting case={root.name} attempt={attempt} initial_wait={initial_wait}',flush=True)
        V(initial_wait==258,'updater not live at handoff')
        ready.write_text('pending')
        finished_wait=winwait(parent_h,60000)
        print(f'OBS worker phase=wait-return case={root.name} attempt={attempt} wait={finished_wait}',flush=True)
        V(finished_wait==WAIT_OBJECT_0,'updater exit not observed')
        code=W.DWORD()
        if not exit_code(parent_h,C.byref(code)): raise C.WinError(C.get_last_error())
        print(f'OBS worker phase=parent-exit case={root.name} attempt={attempt} parent_rc={code.value}',flush=True)
        V(code.value==0,'updater did not deliberately hand off and exit')
        assert_lock_held(root)
        target=root/'oms.exe'
        staged=root/'stage.exe'
        V(G['object_id'](target).hex()==old_id,'installed object changed')
        V(G['object_id'](staged).hex()==prepared_id,'prepared object changed')
        print(f'OBS worker phase=rename-enter case={root.name} attempt={attempt} info_class=3',flush=True)
        try:
            user_volume_rename(staged,target)
        except G['RenameRejected'] as e:
            print(f'OBS worker phase=rename-return case={root.name} attempt={attempt} accepted_by_api=false winerror={e.winerror}',flush=True)
            V(e.winerror in (5,32),'unexpected promotion error '+str(e).replace('FileRenameInfoEx','FileRenameInfo'))
            V(G['object_id'](target).hex()==old_id,'failed native call changed old identity')
            V(G['object_id'](staged).hex()==prepared_id,'failed native call changed staged identity')
            outcome.write_text('refused:'+str(e.winerror))
            return EXIT_REFUSED
        print(f'OBS worker phase=rename-return case={root.name} attempt={attempt} accepted_by_api=true',flush=True)
        V(G['object_id'](target).hex()==prepared_id,'promoted file is not the intended staged object')
        outcome.write_text('committed')
        return 0
    finally:
        close_all(lock_h,parent_h)

@contextlib.contextmanager
def process(*args,**kwargs):
    p=subprocess.Popen(*args,**kwargs)
    try: yield p
    finally:
        if p.poll() is None: p.kill()
        p.wait(timeout=15)
        if p.stdin is not None: p.stdin.close()
        if p.stdout is not None: p.stdout.close()

def release_program(p,label):
    got=p.communicate('controlled exit\n',timeout=15)[0].strip()
    V(p.returncode==0 and got==label,'synthetic mapped program did not exit cleanly')

def diagnostics(path,old,prepared):
    # No bytes or raw file IDs in the log. Report unavailable vs observed.
    values={}
    for name,observe,i in (('id',G['object_id'],0),('bytes',lambda p:p.read_bytes(),1)):
        try:
            seen=observe(path)
            values[name]={'old':seen==old[i],'prepared':seen==prepared[i]}
        except OSError as e:
            values[name]={'error':type(e).__name__,'winerror':getattr(e,'winerror',None)}
    return values

def observed_channel(root):
    try: return G['current'](root)
    except OSError as e: return f'{type(e).__name__}(winerror={getattr(e,"winerror",None)})'
    except RuntimeError as e: return type(e).__name__

def attempt(root,old_label,old_channel,new_label,new_channel,name,second=None):
    target=root/'oms.exe'
    new=root/'stage.exe'
    before=(G['object_id'](target),target.read_bytes())
    stage=(G['object_id'](new),new.read_bytes())
    ready=root/('updater-ready-'+name)
    with process([str(target),str(ready)],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True) as updater:
        G['wait_until_ready'](ready,updater)
        V(updater.poll() is None,'same binary as updater not mapped')
        # In this synthetic test the supervisor can open a known, live child,
        # then give the worker the *exact* process handle, not a PID to look up.
        # Production should duplicate its own wait-only process handle.
        parent_h=G['open_process'](SYNCHRONIZE|QUERY_LIMITED_INFORMATION,False,updater.pid)
        if not parent_h: raise C.WinError(C.get_last_error())
        lock_h=None
        try:
            lock_h=take_lock(root)
            os.set_handle_inheritable(parent_h,True)
            os.set_handle_inheritable(lock_h,True)
            si=subprocess.STARTUPINFO(lpAttributeList={'handle_list':[parent_h,lock_h]})
            args=[sys.executable,str(Path(__file__).resolve()),'--worker',str(parent_h),str(lock_h),
                  before[0].hex(),stage[0].hex(),name]
            p=subprocess.Popen(args,cwd=root,close_fds=True,startupinfo=si)
        finally:
            close_all(lock_h,parent_h)
        try:
            G['wait_until_ready'](root/('worker-ready-'+name),p)
            V(updater.poll() is None and p.poll() is None,'handoff barrier not live')
            assert_lock_held(root) # worker's inherited copy only
            G['state'](root,old_label,old_channel)
            V(not (root/('outcome-'+name)).exists(),'worker reported result before updater exit')
            print(f'OBS supervisor phase=pre-parent-exit case={root.name} attempt={name} '
                  f'updater_rc={updater.poll()!r} worker_rc={p.poll()!r} '
                  f'second_present={second is not None} second_rc={second.poll() if second is not None else None!r}',flush=True)
            release_program(updater,old_label)
            rc=p.wait(timeout=30)
            marker=root/('outcome-'+name)
            try:
                outcome=marker.read_text()
                marker_seen=repr(outcome)
            except OSError as e:
                marker_seen=f'{type(e).__name__}(winerror={getattr(e,"winerror",None)})'
                raise
            finally:
                # Log actual result, independently from the strict assertions below.
                print(f'OBS supervisor phase=post-worker case={root.name} attempt={name} '
                      f'updater_rc={updater.returncode!r} worker_rc={rc!r} marker={marker_seen} '
                      f'second_present={second is not None} second_rc={second.poll() if second is not None else None!r} '
                      f'target={diagnostics(target,before,stage)!r} staged={diagnostics(new,before,stage)!r} '
                      f'channel={observed_channel(root)!r}',flush=True)
            if second is None:
                V(rc==0 and outcome=='committed','unmapped promotion not completed')
                G['state'](root,new_label,new_channel)
                V(G['object_id'](target)==stage[0] and target.read_bytes()==stage[1],
                  'unmapped promotion installed a wrong object')
            else:
                V(second.poll() is None,'other mapped process vanished')
                V(rc==EXIT_REFUSED and outcome in ('refused:5','refused:32'),'mapped-session refusal not observed')
                G['state'](root,old_label,old_channel)
                V((G['object_id'](target),target.read_bytes())==before,'held destination changed after refusal')
                V((G['object_id'](new),new.read_bytes())==stage,'staged object changed after refusal')
                print('Observed FileRenameInfo',outcome,flush=True)
        finally:
            if p.poll() is None: p.kill(); p.wait(timeout=15)
    # No stale exclusive lock prevents a deliberate new retry.
    close_all(take_lock(root))

def main():
    with tempfile.TemporaryDirectory(prefix='oms220-windows-worker-') as tmp:
        base=Path(tmp)
        print('Volume:',G['local_ntfs'](base),'Windows:',sys.getwindowsversion(),'Architecture: native AMD64',flush=True)
        a=G['compile_binary'](base,'A'); b=G['compile_binary'](base,'B')
        sole=G['scenario'](base,'sole')
        G['prep'](sole,G['stage'](sole,b),'nightly')
        attempt(sole,'A','stable','B','nightly','first')
        print('PASS sole updater waits and commits after original mapped PE exits',flush=True)
        second=G['scenario'](base,'second','B')
        G['prep'](second,second/'oms.exe','nightly')
        G['prep'](second,G['stage'](second,a),'stable')
        blocker_ready=second/'other-ready'
        with process([str(second/'oms.exe'),str(blocker_ready)],stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE,text=True) as blocker:
            G['wait_until_ready'](blocker_ready,blocker)
            attempt(second,'B','nightly','A','stable','first',second=blocker)
            print('PASS other running session refuses without changing executable, stage or channel',flush=True)
            release_program(blocker,'B')
        attempt(second,'B','nightly','A','stable','retry')
        print('PASS explicit same-stage retry commits only after remaining session exits',flush=True)
        print('Primitive/handoff witness only; not production CLI, crash durability, or alternate filesystems.',flush=True)

if __name__=='__main__':
    if sys.platform!='win32' or C.sizeof(C.c_void_p)!=8:
        raise SystemExit('UNSUPPORTED: native 64-bit Windows on local NTFS required (not a pass)')
    if sys.flags.optimize:
        raise SystemExit('UNSUPPORTED: no -O, -OO, or PYTHONOPTIMIZE; required fixture assertions would be disabled')
    setup()
    if len(sys.argv)==1: main()
    elif len(sys.argv)==7 and sys.argv[1]=='--worker':
        raise SystemExit(work(Path.cwd(),int(sys.argv[2]),int(sys.argv[3]),*sys.argv[4:]))
    else: raise SystemExit('No user-provided paths/overrides accepted.')
