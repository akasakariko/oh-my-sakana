#!/usr/bin/python3
"""One-shot launcher *diagnostic*, not product CI, login or a security-policy workaround."""
import contextlib, errno, fcntl, hashlib, importlib.util, json, os, pathlib, pty
import re, selectors, socket, stat, subprocess, sys, tempfile, termios, time

V3_BLOB = "58abd3d53f42fd066c7a3c897ff02741a4da2487"
VERSION = b"bubblewrap 0.11.1\n"
VERSION_PTY = b"bubblewrap 0.11.1\r\n"
MAX = 8192
# Bounded output vocabulary from upstream v0.11.1; unmatched errors remain unknown.
ERR = {"Operation not permitted":"EPERM", "Permission denied":"EACCES",
       "No such file or directory":"ENOENT", "Invalid argument":"EINVAL",
       "Read-only file system":"EROFS", "No space left on device":"ENOSPC",
       "Not a directory":"ENOTDIR",
       "Inappropriate ioctl for device":"ENOTTY", "Device or resource busy":"EBUSY",
       "Function not implemented":"ENOSYS","Operation not supported":"EOPNOTSUPP",
       "Too many levels of symbolic links":"ELOOP", "Exec format error":"ENOEXEC",
       "Too many users":"EUSERS","Cannot allocate memory":"ENOMEM",
       "Limit exceeded (ENOSPC). (Hint: Check that /proc/sys/fs/mount-max is sufficient, typically 100000)":"ENOSPC"}
# Exact hashes of the three upstream v0.11.1 static clone-failure strings.
# Do not copy any distro-specific remediation hints into the diagnostic or its output.
CLONE = {'716c237b1f36f9417bbd713e6c5ea11083b317483c681d472a744b17e871fae8': 'EPERM', '8e7f14b657bb34134b2f12e833c790d4cba6f32dc941021d08d270403f998b75': 'EINVAL', 'c14526d6b803022b543643081db73a9eb6a06406c32f5a619d22d632f3cd3c18': 'ENOSPC'}
EXACT = {"Creating new namespace failed":"CLONE_NAMESPACE","setting up uid map":"UID_MAP",
 "setting up gid map":"GID_MAP", "error writing to setgroups":"SETGROUPS",
 "capset failed":"CAPSET","capget failed":"CAPGET","Failed to make / slave":"ROOT_PROPAGATION",
 "Failed to mount tmpfs":"ROOT_TMPFS","setting up newroot bind":"NEWROOT_BIND",
 "Creating newroot failed":"NEWROOT_CREATE","Creating oldroot failed":"OLDROOT_CREATE",
 "pivot_root":"PIVOT_FIRST","pivot_root(/newroot)":"PIVOT_FINAL",
 "Failed to make old root rprivate":"OLDROOT_PRIVATE","unmount old root":"OLDROOT_UNMOUNT",
 "umount old root":"OLDROOT_UNMOUNT","cannot open /proc/sys/user/max_user_namespaces":"LIMIT_OPEN",
 "sysctl user.max_user_namespaces = 1":"LIMIT_WRITE","unshare user ns":"FINAL_USERNS",
 "prctl(PR_SET_SECCOMP)":"SECCOMP","prctl(PR_SET_NO_NEW_PRIVS) failed":"NO_NEW_PRIVS",
 "execvp /app":"EXEC_APP","Can't open /proc":"OPEN_PROC","Can't create privsep socket":"HELPER_SOCKET",
 "Can't fork unprivileged helper":"HELPER_FORK", "Can't open /proc/self/mountinfo":"MOUNTINFO"}
P = r"(/[a-zA-Z0-9_.+/-]{0,180})"
BIND_ERR = r'(?:Unable to mount source on destination|realpath\(destination\)|Unable to remount destination "[^"\r\n]{1,180}" with correct flags|Unable to apply mount flags: remount "[^"\r\n]{1,180}"|open\("[^"\r\n]{1,180}", O_PATH\)|readlink\(/proc/self/fd/N\) for "[^"\r\n]{1,180}")'
PATTERNS = [
 (r"Can't remount readonly on "+P+": "+BIND_ERR, "REMOUNT_RO"),
 (r"Can't bind mount /[a-zA-Z0-9_.+/-]{0,180} on "+P+": "+BIND_ERR,"BIND"),
 (r"Can't mount proc on "+P,"PROC_MOUNT"),(r"Can't mount tmpfs on "+P,"TMPFS_MOUNT"),
 (r"Can't mount devpts on "+P,"DEVPTS_MOUNT"),(r"Can't mkdir parents for "+P,"MAKE_PARENTS"),
 (r"Can't mkdir "+P,"MKDIR"),(r"Can't create file(?: at)? "+P,"CREATE_FILE"),
 (r"creating "+P,"CREATE_PATH"),(r"Can't (?:get type of source|find source path|access) "+P,"SOURCE"),
 (r"Can't (?:make symlink at|create symlink) "+P,"SYMLINK"),
 (r"open /proc/(?:self|[0-9]{1,12})(?:/ns)? failed","OPEN_PROC_DIR"),
 (r"Dropping capability [0-9]{1,3} from bounds","DROP_CAP")]
PATHS={"/":"ROOT","/app":"APP","/approved/app":"APP","/usr/lib":"LIB","/usr/lib64":"LIB64",
 "/proc":"PROC","/dev":"DEV","/dev/console":"CONSOLE","/dev/pts":"PTS","/dev/ptmx":"PTMX",
 "/dev/shm":"SHM","/tmp":"TMP","/limit":"LIMIT","/home":"HOME"}
for node in ("null","zero","full","random","urandom","tty"):
    PATHS["/dev/"+node]="DEVNODE"
OPS=set(EXACT.values())|{p[1] for p in PATTERNS}|{"EXEC_OK","APP_EXIT","SIGNALLED","UNCLASSIFIED"}
ERRNOS=set(ERR.values())|{"NONE"}
TARGETS=set(PATHS.values())|{"OTHER","NONE"}
# v0.11.1 ordinary (non-setid) inner launcher: early checks and the initial
# clone precede the JSON child record. The monitor emits its complete record
# before releasing child_wait_fd; the child then installs maps, mounts and execs.
# The same cap/open-proc helper messages can originate on either side.
EARLY={"CLONE_NAMESPACE","OPEN_PROC","NO_NEW_PRIVS"}
SHARED={"CAPSET","CAPGET","DROP_CAP","OPEN_PROC_DIR"}
GENERIC={"EXEC_OK","APP_EXIT","SIGNALLED","UNCLASSIFIED"}
HAS_TARGET={name for pattern,name in PATTERNS if re.compile(pattern).groups}


class Invalid(Exception):
    pass

def need(ok):
    if not ok: raise Invalid()

def frozen(path):
    b=path.read_bytes()
    need(hashlib.sha1(b"blob "+str(len(b)).encode()+b"\0"+b).hexdigest()==V3_BLOB)
    spec=importlib.util.spec_from_file_location("frozen_v3",str(path))
    mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
    return mod

def target(path):
    for root in ("/newroot","/oldroot"):
        if path==root or path.startswith(root+"/"):
            path=path[len(root):] or "/";break
    return PATHS.get(path,"OTHER")

def classify(raw):
    other=("UNCLASSIFIED","NONE","NONE")
    if not raw or len(raw)>MAX:return other
    # Capture is a private PTY. Allow a single complete printable launcher line and nothing else.
    m=re.fullmatch(rb"bwrap: ([\x20-\x7e]{1,1024})\r?\n",raw)
    if not m:return other
    line=m[1].decode("ascii")
    cl=CLONE.get(hashlib.sha256(m[1]).hexdigest())
    if cl:return ("CLONE_NAMESPACE",cl,"NONE")
    for desc,eno in ERR.items():
        if not line.endswith(": "+desc):continue
        msg=line[:-(2+len(desc))]
        if msg in EXACT:return (EXACT[msg],eno,"NONE")
        for pat,op in PATTERNS:
            p=re.fullmatch(pat,msg)
            if p:return (op,eno,target(p[1]) if p.groups() else "NONE")
    return other

def status(raw):
    need(len(raw)<=MAX and (not raw or raw.endswith(b"\n")))
    child=False;rc=None
    docs=raw.splitlines();need(len(docs)<=4)
    for line in docs:
        def unique(pairs):
            d={}
            for k,val in pairs:
                need(k not in d);d[k]=val
            return d
        row=json.loads(line,object_pairs_hook=unique)
        need(type(row) is dict)
        if "child-pid" in row:
            v=row["child-pid"];need(not child and rc is None and type(v) is int and v>1)
            child=True
        if "exit-code" in row:
            v=row["exit-code"];need(child and rc is None and "child-pid" not in row and type(v) is int and 0<=v<=255)
            rc=v
    return child,rc

def result(name, raw, stream, rc):
    child,app=status(stream)
    need(type(rc) is int and -64<=rc<=255)
    if app is not None:
        need(rc==app)
        if app==0:
            need(raw==VERSION_PTY);op,err,dst="EXEC_OK","NONE","NONE"
        else:op,err,dst="APP_EXIT","NONE","NONE"
    elif rc==1:op,err,dst=classify(raw)
    elif rc<0 or 128<rc<=192:op,err,dst="SIGNALLED","NONE","NONE"
    else:op,err,dst="UNCLASSIFIED","NONE","NONE"
    return checked_row(name,[name,int(child),app,rc,op,err,dst])

def inputs(v,full):
    # Exact options from frozen v3's oracle through --chdir /; only the command differs.
    a=v.usr(v.base_args(False,True),False);a.remove("--new-session")
    if not full:
        for sz,p in (("16777216","/home"),("67108864","/tmp")):
            i=a.index(p,a.index("--proc"))
            need(a[i-3:i+1]==["--size",sz,"--tmpfs",p]);del a[i-3:i+1]
    if full:a+=["--dev","/dev","--remount-ro","/dev/console"]
    a+=["--ro-bind","/approved/app","/app"]
    if full:a+=["--size","1048576","--tmpfs","/limit"]
    a+=["--remount-ro","/proc"]
    if full:a+=["--remount-ro","/dev"]
    a+=["--remount-ro","/","--chdir","/","/app","--version"]
    return a

def collect(master,stats,proc):
    data={master:bytearray(),stats:bytearray()}
    with selectors.DefaultSelector() as sel:
        for f in data:sel.register(f,selectors.EVENT_READ)
        end=time.monotonic()+5.0
        while sel.get_map():
            left=end-time.monotonic();need(left>0)
            events=sel.select(left);need(events)
            for key,_ in events:
                f=key.fd
                try:b=os.read(f,2048)
                except OSError as e:
                    if f!=master or e.errno!=errno.EIO:raise
                    b=b""
                if not b:sel.unregister(f);continue
                data[f].extend(b);need(len(data[f])<=MAX)
        left=end-time.monotonic();need(left>0)
        rc=proc.wait(timeout=left)
    return bytes(data[master]),bytes(data[stats]),rc

def controlling():
    os.setsid();fcntl.ioctl(0,termios.TIOCSCTTY,0)

def run_arm(v,full):
    with contextlib.ExitStack() as st,contextlib.ExitStack() as child_side:
        master,slave=pty.openpty();st.callback(os.close,master);child_side.callback(os.close,slave)
        # write-end/slave must close in parent before EOF; always close once including on Popen failure.
        rd,wr=os.pipe();st.callback(os.close,rd);child_side.callback(os.close,wr)
        sec=v.filter_fd();st.callback(os.close,sec)
        a=inputs(v,full);a[1:1]=["--seccomp",str(sec),"--json-status-fd",str(wr)]
        p=subprocess.Popen(a,stdin=slave,stdout=slave,stderr=slave,env={},
                           close_fds=True,pass_fds=(sec,wr),preexec_fn=controlling)
        child_side.close()
        try:
            r=result("FULL" if full else "MIN",*collect(master,rd,p))
        finally:
            if p.poll() is None:p.kill();p.wait(timeout=2)
        # Never start a second arm over live/orphaned children. Our supervisor is private PID1.
        need(not v.small("/proc/1/task/1/children",4096).strip())
        return r

def oracle(host,digest):
    v=frozen(pathlib.Path("/gate.py"));v.require_work_grant()
    v.secure_proc({"/home":16777216,"/tmp":67108864,"/secret":1048576},nested_supervisor=True)
    need(v.ns("net")!=host and socket.if_nameindex()==[(1,"lo")])
    need(hashlib.sha256(v.extract("/approved/app")).hexdigest()==digest)
    with socket.socket() as loop:
        loop.bind(("127.0.0.1",0));loop.listen(1)
        rows=[run_arm(v,False),run_arm(v,True)]
    print(json.dumps(rows,separators=(",",":")),flush=True)

def checked_row(expected,row):
    need(type(row) is list and len(row)==7)
    name,child,app,rc,op,eno,dst=row
    need(name==expected and name in ("MIN","FULL") and type(child) is int and child in (0,1))
    need(type(rc) is int and -64<=rc<=255)
    need(app is None or type(app) is int and 0<=app<=255 and child==1 and rc==app)
    need(type(op) is str and op in OPS and type(eno) is str and eno in ERRNOS and type(dst) is str and dst in TARGETS)
    if op in GENERIC:need(eno==dst=="NONE")
    if op=="EXEC_OK":need(child==1 and app==rc==0)
    elif op=="APP_EXIT":need(child==1 and app is not None and app==rc!=0)
    elif op=="SIGNALLED":need(app is None and (rc<0 or 128<rc<=192))
    elif op=="UNCLASSIFIED":need(app is None and not (rc<0 or 128<rc<=192))
    else:
        need(app is None and rc==1 and eno!="NONE" and ((dst!="NONE")==(op in HAS_TARGET)))
        if op in EARLY:need(child==0)
        elif op not in SHARED:need(child==1)
    return row

def checked_rows(data):
    need(len(data)<=2048)
    rows=json.loads(data)
    need(type(rows) is list and len(rows)==2)
    return [checked_row(n,r) for n,r in zip(("MIN","FULL"),rows)]

def host():
    v=frozen(pathlib.Path(__file__).resolve().with_name("oms199-login-capability-v3.py"))
    need(os.getuid()==os.geteuid()!=0);v.ordinary_launcher()
    # Known installed launcher doubles as the immutable inert ELF. Upstream 0.11.1's
    # --version returns before acquiring privileges or making any namespace request.
    version=subprocess.run([v.BWRAP,"--version"],env={},stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=3,check=True).stdout
    if version!=VERSION:
        print("OMS199_NESTED INCONCLUSIVE VERSION_DIFFERENT");return 1
    with tempfile.TemporaryDirectory(prefix="oms199-launch-") as d:
        art=pathlib.Path(d,"app");b=v.extract(v.BWRAP)
        art.write_bytes(b);art.chmod(0o500);digest=v.sha(b);need(v.sha(v.extract(art))==digest)
        here=pathlib.Path(__file__).resolve(strict=True);orig=here.with_name("oms199-login-capability-v3.py")
        a=v.usr(v.base_args(True,False),True)
        a+=["--dev","/dev","--size","1048576","--tmpfs","/secret",
            "--ro-bind",str(orig),"/gate.py","--ro-bind",str(here),"/diag.py",
            "--ro-bind",str(art),"/approved/app","--remount-ro","/dev","--remount-ro","/",
            "--chdir","/",v.PY,"-I","-B","/diag.py","oracle",v.ns("net"),digest]
        rows=checked_rows(v.supervise(a,"diagnostic"))
    complete=True
    for name,child,app,rc,op,eno,dst in rows:
        print(f"OMS199_NESTED {name} child_record={child} exec_exit={app if app is not None else 'NONE'} wrapper_exit={rc} operation={op} errno={eno} target={dst}")
        complete &= op not in {"UNCLASSIFIED","SIGNALLED","APP_EXIT"}
    print("OMS199_NESTED CAPTURED" if complete else "OMS199_NESTED INCONCLUSIVE")
    print("OMS199_NESTED CURRENT_RUN_ONLY_NO_HISTORICAL_CAUSE_NO_PRODUCT_ACCEPTANCE")
    return 0 if complete else 1

if __name__=="__main__":
    # Raw bwrap/guest stderr/tracebacks (including outer admission failures) never go to CI.
    with open(os.devnull,"wb",buffering=0) as null:os.dup2(null.fileno(),2)
    try:
        if len(sys.argv)==4 and sys.argv[1]=="oracle":oracle(sys.argv[2],sys.argv[3]);code=0
        elif len(sys.argv)==1:code=host()
        else:raise Invalid()
    except Exception:
        if len(sys.argv)==1:print("OMS199_NESTED INCONCLUSIVE ADMISSION_OR_OBSERVATION")
        code=1
    sys.exit(code)
