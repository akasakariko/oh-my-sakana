#!/usr/bin/env python3
"""One-shot synthetic capability gate. NOT an OMS verifier or a deployment.

No outside connection is attempted. All host canaries are created here.
Missing capabilities are hard failures, never skips.
"""
import errno
import fcntl
import hashlib
import json
import os
import pathlib
import pty
import re
import resource
import select
import selectors
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import time

BWRAP = "/usr/bin/bwrap"
PY = "/usr/bin/python3"
CAP = 16 * 1024 * 1024
RUST = r'''
use std::{fs,io::{self,Read,Write,BufRead,IsTerminal},net::{TcpStream,SocketAddr,Ipv4Addr},os::{linux::net::SocketAddrExt,unix::net::{UnixStream,SocketAddr as UnixAddr}},process::Command,time::Duration};
unsafe extern "C" { fn setsid()->i32; fn syscall(number:isize,...)->isize; }
fn ns(n:&str)->String {fs::read_link(format!("/proc/self/ns/{n}")).unwrap().to_string_lossy().into_owned()}
fn main() {
    let a:Vec<String>=std::env::args().collect();
    if a[1]=="sleeper" {
        assert!(unsafe {setsid()} > 0);
        println!("SLEEPER_SEPARATE_SESSION"); io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(120)); return;
    }
    eprintln!("SYNTH_CLIENT_STAGE entered");
    assert!(io::stdin().is_terminal() && io::stdout().is_terminal());
    assert!(fs::OpenOptions::new().read(true).write(true).open("/dev/tty").is_ok());
    assert!(fs::OpenOptions::new().write(true).open("/app").is_err());
    let status=fs::read_to_string("/proc/self/status").unwrap();
    for key in ["CapEff:","CapPrm:","CapInh:","CapAmb:"] {
        assert_eq!(u64::from_str_radix(status.lines().find_map(|l|l.strip_prefix(key)).unwrap().trim(),16).unwrap(),0);
    }
    let mnt=fs::read_to_string("/proc/self/mountinfo").unwrap();
    for path in ["/","/dev","/proc","/dev/console"] {
        assert!(mnt.lines().any(|l|{let f:Vec<_>=l.split_whitespace().collect(); f[4]==path && f[5].split(',').any(|x|x=="ro")}));
    }
    // bubblewrap creates this PTY alias when stdout is a terminal. A separate
    // readonly/nodev remount must deny alias writes; actual stdio stays a PTY.
    assert!(mnt.lines().any(|l|{let f:Vec<_>=l.split_whitespace().collect(); f[4]=="/dev/console" && f[5].split(',').any(|x|x=="nodev")}));
    assert!(fs::OpenOptions::new().write(true).open("/dev/console").is_err());
    for line in mnt.lines() {
        let f:Vec<_>=line.split_whitespace().collect(); if !f[5].split(',').any(|x|x=="rw") {continue;}
        let path=f[4]; let kind=f[f.iter().position(|&s|s=="-").unwrap()+1];
        use std::os::unix::fs::FileTypeExt;
        assert!((["/home","/tmp","/limit"].contains(&path)&&kind=="tmpfs") ||
          (path=="/dev/pts" && kind=="devpts") || (["/dev/null","/dev/zero","/dev/full","/dev/random","/dev/urandom","/dev/tty"].contains(&path) && fs::metadata(path).unwrap().file_type().is_char_device()));
    }
    for path in ["/should-not-exist","/dev/should-not-exist","/proc/should-not-exist","/secret/should-not-exist"] {assert!(fs::File::create(path).is_err());}
    let ids:Vec<u32>=status.lines().find_map(|l|l.strip_prefix("Uid:")).unwrap().split_whitespace().map(|x|x.parse().unwrap()).collect();
    assert!(ids.len()==4 && ids[0]!=0 && ids.iter().all(|u|*u==ids[0]));
    assert_eq!(ns("pid"),fs::read_link("/proc/1/ns/pid").unwrap().to_string_lossy());
    eprintln!("SYNTH_CLIENT_STAGE mounts-ok");
    if a[1]=="cancel" {
        let mut c=Command::new("/app").arg("sleeper").spawn().unwrap();
        println!("CANCEL_CHILD"); io::stdout().flush().unwrap();
        let _=c.wait(); panic!("cancellation was not delivered");
    }
    assert_eq!(a.len(),7);
    assert!(fs::read("/secret/sentinel").is_err());
    assert!(fs::read(&a[6]).is_err());
    assert!(fs::read("/gate.py").is_err());
    // An invalid command has no meaningful keyring access even if filtering
    // fails. The gate demands its distinct errno from the synthetic filter.
    assert_eq!(unsafe { syscall(250, -1i32, 0isize, 0isize, 0isize, 0isize) },-1);
    assert_eq!(io::Error::last_os_error().raw_os_error(),Some(13));
    let addr=SocketAddr::from((Ipv4Addr::LOCALHOST,a[4].parse::<u16>().unwrap()));
    assert!(TcpStream::connect_timeout(&addr,Duration::from_millis(700)).is_err());
    let abstract_addr=UnixAddr::from_abstract_name(a[5].as_bytes()).unwrap();
    assert!(UnixStream::connect_addr(&abstract_addr).is_err());
    let ifs=fs::read_to_string("/proc/net/dev").unwrap();
    let mut names=ifs.lines().skip(2).filter_map(|l|l.split_once(':').map(|(n,_)|n.trim()));
    assert_eq!(names.next(),Some("lo")); assert_eq!(names.next(),None);
    let routes=fs::read_to_string("/proc/net/route").unwrap();
    assert!(!routes.lines().skip(1).any(|l|l.split_whitespace().nth(1)==Some("00000000")));
    let mut f=fs::File::create("/limit/data").unwrap();
    let mut exhausted=false;
    for _ in 0..128 {
        match f.write_all(&[42;65536]) {
            Ok(())=>{}, Err(e)=>{assert_eq!(e.raw_os_error(),Some(28)); exhausted=true; break;}
        }
    }
    assert!(exhausted,"bounded tmpfs failed to enforce its byte cap");
    eprintln!("SYNTH_CLIENT_STAGE waiting-input");
    let mut line=String::new(); io::stdin().lock().read_line(&mut line).unwrap();
    let nonce=line.trim();
    assert_eq!(nonce,a[2]);
    eprintln!("SYNTH_CLIENT_STAGE connecting");
    let mut s=TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST,a[3].parse::<u16>().unwrap())),Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut ch=[0u8;16]; s.read_exact(&mut ch).unwrap();
    s.write_all(&ch).unwrap(); s.write_all(nonce.as_bytes()).unwrap();
    println!("RESULT {} {} {} {}",ns("net"),ns("pid"),ns("mnt"),nonce); 
}
'''

def need(x, msg):
    if not x:
        raise RuntimeError(msg)

def small(path, n=65536):
    with open(path, "rb") as f:
        v=f.read(n+1)
    need(len(v)<=n,"oversized metadata")
    return v

def sha(b): return hashlib.sha256(b).hexdigest()

def ordinary_launcher():
    for directory in ("/","/usr","/usr/bin"):
        m=os.lstat(directory)
        need(stat.S_ISDIR(m.st_mode) and m.st_uid==0 and m.st_mode&0o022==0,"untrusted launcher parent")
    m=os.lstat(BWRAP)
    need(stat.S_ISREG(m.st_mode) and m.st_uid==0 and m.st_mode&0o6022==0 and m.st_mode&0o111!=0,
         "launcher must be a root-owned non-setid, non-other-writable regular executable")
    try: caps=os.getxattr(BWRAP,"security.capability",follow_symlinks=False)
    except OSError as e:
        need(e.errno in (errno.ENODATA,errno.ENOTSUP),"cannot establish absent file capabilities")
    else: need(not caps,"launcher has file capabilities")

def ns(which, pid="self"):
    return os.readlink(f"/proc/{pid}/ns/{which}")

def secure_proc(write_dirs, nested_supervisor=False):
    st=small("/proc/self/status").decode()
    for key in ("CapEff","CapPrm","CapInh","CapAmb"):
        need(int(next(l.split(":")[1] for l in st.splitlines() if l.startswith(key+":")),16)==0,"unexpected capabilities")
    need(os.getuid()==os.geteuid()!=0,"not ordinary UID")
    need(os.getgid()==os.getegid(),"unexpected GID")
    rows=[l.split() for l in small("/proc/self/mountinfo",256*1024).decode().splitlines()]
    for path in ("/","/dev") if nested_supervisor else ("/","/dev","/proc"):
        need(any(r[4]==path and "ro" in r[5].split(",") for r in rows),"root/device/proc mount not readonly")
    # Only the trusted outer oracle needs private procfs writable briefly
    # to write nested user namespace UID maps. Candidate has its OWN PID/proc
    # namespace, remounted readonly; no host procfs is ever bound.
    need(os.getpid()==1 and ns("pid")==ns("pid",1),"not private PID1 procfs")
    chars={"/dev/null","/dev/zero","/dev/full","/dev/random","/dev/urandom","/dev/tty"}
    for r in rows:
        path=r[4];fstype=r[r.index("-")+1]
        if "rw" not in r[5].split(","): continue
        need((path in write_dirs and fstype=="tmpfs") or
             (path=="/dev/pts" and fstype=="devpts") or
             (nested_supervisor and path=="/proc" and fstype=="proc") or
             (path in chars and stat.S_ISCHR(os.stat(path).st_mode)),
             "unexpected writable mount: "+path)
    for path,size in write_dirs.items():
        v=os.statvfs(path)
        need(v.f_blocks*v.f_frsize<=size,"tmpfs size is not enforced: "+path)
    # RLIMIT_NPROC is per real UID, shared, not a reserved isolated quota.
    for name,value in ((resource.RLIMIT_CORE,0),(resource.RLIMIT_FSIZE,CAP),
                       (resource.RLIMIT_NOFILE,256),(resource.RLIMIT_NPROC,512),
                       (resource.RLIMIT_AS,4*1024**3),(resource.RLIMIT_CPU,90)):
        old,hard=resource.getrlimit(name)
        if hard!=resource.RLIM_INFINITY: value=min(value,hard)
        if old!=resource.RLIM_INFINITY: value=min(value,old)
        resource.setrlimit(name,(value,value))

def filter_fd():
    # Narrow synthetic denial filter, not a production Rust checker policy.
    # Audit architecture/ABI, reject ambient keyrings, cross-process
    # observation and changing namespaces/mounts after bwrap establishes them.
    ins=[(0x20,0,0,4),(0x15,1,0,0xc000003e),(0x06,0,0,0x80000000),
         (0x20,0,0,0),(0x35,0,1,0x40000000),(0x06,0,0,0x80000000)]
    for nr in (101,155,165,166,248,249,250,272,298,304,308,310,311,312,
               321,323,428,429,430,431,432,433,438,442):
        ins.extend([(0x15,0,1,nr),(0x06,0,0,0x0005000d)])
    ins.append((0x06,0,0,0x7fff0000))
    raw=b"".join(struct.pack("<HBBI",*i) for i in ins)
    fd=os.memfd_create("oms-synthetic-filter",os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
    try:
        need(os.write(fd,raw)==len(raw),"short filter write")
        # Linux UAPI values (Python builds may omit their symbolic names).
        seals=0x0001|0x0002|0x0004|0x0008
        fcntl.fcntl(fd,1033,seals)
        need(fcntl.fcntl(fd,1034)==seals,"filter not actually sealed")
        os.lseek(fd,0,os.SEEK_SET)
        return fd
    except BaseException:
        os.close(fd);raise

def base_args(net, nested=False):
    a=[BWRAP,"--unshare-user","--unshare-pid","--unshare-ipc","--unshare-uts",
       "--as-pid-1","--new-session","--die-with-parent","--cap-drop","ALL",
       "--clearenv","--setenv","PATH","/usr/bin","--setenv","HOME","/home",
       "--setenv","TMPDIR","/tmp","--setenv","LANG","C","--proc","/proc",
       "--size","16777216","--tmpfs","/home","--size","67108864","--tmpfs","/tmp"]
    if net: a+=["--unshare-net"]
    # Only a trusted outer supervisor needs the ability to start its inner
    # sandbox. The final guest and the compiler cannot create user namespaces.
    if nested: a+=["--disable-userns"]
    return a

def usr(a, full):
    # System runtime/toolchain only; never mount host root, /etc, /home,
    # /run, user config/cache, original checkout or host device tree.
    a+=["--ro-bind", "/usr" if full else "/usr/lib", "/usr" if full else "/usr/lib"]
    if not full and os.path.isdir("/usr/lib64"):
        a+=["--ro-bind","/usr/lib64","/usr/lib64"]
    for p in ("/bin","/sbin","/lib","/lib64"):
        if not full and p in ("/bin","/sbin"): continue
        if os.path.islink(p):
            target=os.readlink(p)
            resolved=os.path.realpath(p)
            need(resolved.startswith("/usr/"), "unqualified system alias")
            a+=["--symlink",target,p]
        elif os.path.isdir(p):
            # Reject non-usrmerged host rather than expose an unreviewed mount.
            raise RuntimeError("requires ordinary usrmerged standard runner")
    return a

def extract(path):
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK|os.O_CLOEXEC)
    try:
        st=os.fstat(fd)
        need(stat.S_ISREG(st.st_mode) and st.st_nlink==1 and 64<=st.st_size<=CAP,
             "not one bounded regular artifact")
        with os.fdopen(os.dup(fd),"rb") as f:
            b=f.read(CAP+1)
        now=os.fstat(fd)
        need(len(b)==st.st_size and (now.st_dev,now.st_ino,now.st_size,now.st_mtime_ns,now.st_ctime_ns)==
             (st.st_dev,st.st_ino,st.st_size,st.st_mtime_ns,st.st_ctime_ns),"artifact changed")
        need(b[:4]==b"\x7fELF","not ELF")
        return b
    finally: os.close(fd)

def build(linker):
    secure_proc({"/home":16777216,"/tmp":67108864,"/out":134217728})
    need(socket.if_nameindex()==[(1,"lo")],"build network is not isolated loopback")
    # One immutable toy source, compiled by the runner's preinstalled compiler.
    need(linker.startswith("/usr/bin/") and pathlib.Path(linker).is_file() and not pathlib.Path(linker).is_symlink(),"invalid installed linker pin")
    subprocess.run(["/toolchain/bin/rustc","--edition=2024","--sysroot","/toolchain",
                    "-C","opt-level=0","-C","debuginfo=0","-C","linker="+linker,
                    "/source.rs","-o","/out/app"],check=True,timeout=90,
                   stdout=sys.stderr)
    b=extract("/out/app")
    for path,create in (("/out/link",os.symlink),("/out/hard",os.link)):
        create("/out/app",path)
        try: extract(path)
        except (OSError,RuntimeError): pass
        else: raise RuntimeError("bad artifact link accepted")
        os.unlink(path)
        need(extract("/out/app")==b,"valid unlinked ELF control failed")
    need(extract("/out/app")==b,"artifact content changed after controls")
    sys.stdout.buffer.write(b);sys.stdout.buffer.flush()

def read_until(fd, mark, duration, cap=32768):
    end=time.monotonic()+duration
    data=b""
    while mark not in data:
        t=end-time.monotonic(); need(t>0,"PTY or control deadline")
        ready,_,_=select.select([fd],[],[],t)
        need(ready,"PTY or control timeout")
        chunk=os.read(fd,4096)
        need(chunk,"premature EOF")
        data+=chunk;need(len(data)<=cap,"bounded output overflow")
    return data

def premature_client(reason, child, observed):
    # Never print guest/PTY contents (including the echoed input). These fixed
    # diagnostic labels are untrusted hints, never challenge/proof material.
    stage = "none"
    panic = "none"
    launcher_record = False
    known = {b"SYNTH_CLIENT_STAGE " + x.encode(): x for x in
             ("entered", "mounts-ok", "waiting-input", "connecting")}
    for line in bytes(observed).splitlines():
        if line in known:
            stage = known[line]
        m = re.fullmatch(rb"thread 'main'(?: \([0-9]{1,9}\))? panicked at /source\.rs:([0-9]{1,3}):([0-9]{1,3}):", line)
        if m:
            panic = "%d:%d" % (int(m[1]), int(m[2]))
        if line.startswith(b"bwrap: "):
            launcher_record = True
    status = child.poll()
    return RuntimeError(f"synthetic client {reason} before socket acceptance; "
                        f"wrapper_status={status if status is not None else 'running'}; "
                        f"guest_reported_stage={stage}; guest_reported_panic_location={panic}; "
                        f"guest_reported_launcher_record={int(launcher_record)}")

def accept_client(fixture, master, child, duration=10):
    # Observe the *real* listening socket, PTY and wrapper together. No marker
    # on the PTY can make this return a socket or approve a receipt. The old
    # blocking accept hid all earlier child errors behind a ten-second timeout.
    deadline = time.monotonic() + duration
    observed = bytearray()
    fixture.setblocking(False)
    while True:
        left = deadline - time.monotonic()
        if left <= 0:
            raise premature_client("deadline", child, observed)
        ready, _, _ = select.select([fixture, master], [], [], min(left, 0.1))
        if master in ready:
            try:
                part = os.read(master, 4096)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                part = b""
            if not part:
                raise premature_client("terminal-closed", child, observed)
            if len(observed) + len(part) > 32768:
                raise premature_client("diagnostic-limit", child, observed)
            observed.extend(part)
        if fixture in ready:
            try:
                return fixture.accept()[0]
            except BlockingIOError:
                pass
        if child.poll() is not None:
            raise premature_client("exited", child, observed)

def oracle(mode, hostnet, hostport, abstract, hostfile, artifact):
    secure_proc({"/home":16777216,"/tmp":67108864,"/secret":1048576},nested_supervisor=True)
    need(ns("net")!=hostnet and socket.if_nameindex()==[(1,"lo")],"oracle net namespace not isolated")
    need(sha(extract("/approved/app"))==artifact,"artifact identity mismatch")
    need(not os.path.exists(hostfile),"host sentinel visible in oracle")
    pathlib.Path("/secret/sentinel").write_bytes(os.urandom(32))
    nonce=os.urandom(12).hex()
    for _ in range(8):
        fixture=socket.socket(socket.AF_INET,socket.SOCK_STREAM)
        fixture.bind(("127.0.0.1",0))
        port=fixture.getsockname()[1]
        if port!=int(hostport): break
        fixture.close()
    else: raise RuntimeError("unable to separate synthetic TCP canaries")
    fixture.listen(1)
    args=usr(base_args(False,True),False)
    # Explicit new controlling terminal for the inner sandbox, without
    # inheriting the oracle's controlling terminal or exposing host PTYs.
    args.remove("--new-session")
    args+=["--dev","/dev","--remount-ro","/dev/console","--ro-bind","/approved/app","/app","--size","1048576","--tmpfs","/limit","--remount-ro","/proc","--remount-ro","/dev","--remount-ro","/","--chdir","/"]
    args+=["/app",mode,nonce,str(port),hostport,abstract,hostfile]
    master,slave=pty.openpty()
    sec=filter_fd()
    args=args[:1]+["--seccomp",str(sec)]+args[1:]
    try:
        def controlling():
            os.setsid();fcntl.ioctl(0,termios.TIOCSCTTY,0)
        proc=subprocess.Popen(args,stdin=slave,stdout=slave,stderr=slave,env={},close_fds=True,pass_fds=(sec,),preexec_fn=controlling)
        os.close(slave);slave=-1
        if mode=="cancel":
            seen=read_until(master,b"SLEEPER_SEPARATE_SESSION",10)
            if b"CANCEL_CHILD" not in seen: seen+=read_until(master,b"CANCEL_CHILD",5)
            need(b"CANCEL_CHILD" in seen and b"SLEEPER_SEPARATE_SESSION" in seen,"candidate child absent")
            print("CANCEL_READY",flush=True)
            proc.wait(timeout=90)
            raise RuntimeError("cancel test exited without parent kill")
        os.write(master,(nonce+"\n").encode())
        with accept_client(fixture,master,proc) as s:
            s.settimeout(4)
            challenge=os.urandom(16)
            s.sendall(challenge)
            expected=challenge+nonce.encode(); data=b""
            while len(data)<len(expected):
                b=s.recv(len(expected)-len(data))
                need(b,"short synthetic proof");data+=b
            need(data==expected,"independent socket oracle failed")
        data=read_until(master,b"RESULT ",10)
        # Wait for complete line if the result was split across PTY reads.
        data+=read_until(master,b"\n",4) if b"\n" not in data.split(b"RESULT ",1)[1] else b""
        line=data.split(b"RESULT ",1)[1].splitlines()[0].decode().split()
        need(len(line)==4 and line[0]==ns("net") and line[1]!=ns("pid") and line[2]!=ns("mnt") and line[3]==nonce,
             "not the same isolated network and separate PID/mount domains")
        need(proc.wait(timeout=10)==0,"candidate failed")
        print("PTY_ORACLE_PASS",flush=True)
    finally:
        os.close(sec)
        os.close(master)
        if slave>=0: os.close(slave)
        fixture.close()
        # Outer PID1 exit destroys the nested namespace; host must verify joins.

def await_ready(fd):
    data=b"";end=time.monotonic()+8
    while time.monotonic()<end:
        r,_,_=select.select([fd],[],[],max(0,end-time.monotonic()))
        if not r: break
        part=os.read(fd,2048)
        if not part: break
        data+=part;need(len(data)<=4096,"oversized bwrap info")
        try: return json.loads(data)
        except json.JSONDecodeError: continue
    raise RuntimeError("bwrap failed to establish namespace before deadline")

def witness(pid):
    # Only examine the exact launcher-reported PID and its descendant tree.
    f=os.pidfd_open(pid)
    try:
        ns1=ns("pid",pid)
        info=small(f"/proc/self/fdinfo/{f}").decode()
        need(f"Pid:\t{pid}\n" in info,"pidfd doesn't name reported child")
        need(ns("pid",pid)==ns1,"namespace identity changed")
        return f
    except BaseException: os.close(f);raise

def exited(fd, seconds):
    p=select.poll();p.register(fd,select.POLLIN)
    return bool(p.poll(max(0,int(seconds*1000))))

def released(fd, seconds):
    # A readable pidfd alone is also true for a zombie. Require the kernel
    # to report no remaining process identity on this same open pidfd.
    end=time.monotonic()+seconds
    while time.monotonic()<end:
        info=small(f"/proc/self/fdinfo/{fd}").decode()
        if "Pid:\t-1\n" in info: return True
        time.sleep(0.02)
    return False

def descendants(pid,limit=32):
    # Names are from the known sandbox process subtree, never an ambient scan.
    found=[];queue=[pid];seen={pid}
    while queue:
        cur=queue.pop()
        try: kids=small(f"/proc/{cur}/task/{cur}/children",4096).split()
        except FileNotFoundError as e:
            raise RuntimeError("kernel child enumeration unavailable or changed; cannot prove complete cancellation") from e
        for b in kids:
            n=int(b)
            if n not in seen:
                seen.add(n);need(len(seen)<=limit,"too many live synthetic descendants")
                found.append(n);queue.append(n)
    return found

def wait_final_identity(pid, pfd, child, pinned, seconds=5):
    # --dev in ordinary bwrap initially maps root INSIDE the setup userns to
    # our non-root host identity for devpts. Only the final, distinct userns
    # may be admitted. The child remains blocked and its pidfd stays open.
    expected=([os.getuid(),os.getuid(),1],[os.getgid(),os.getgid(),1])
    need(os.getuid()!=0,"host root cannot be admitted")
    # bwrap v0.11.1 deliberately omits user-namespace from --info-fd.
    # If the transient namespace is sampled, retain it only as a rejection.
    setup=([0,os.getuid(),1],[0,os.getgid(),1]); observed_setup=None
    end=time.monotonic()+seconds; previous=None; last="pending"
    while time.monotonic()<end:
        need(not exited(pfd,0) and child.poll() is None,"launcher/init retired before final identity")
        before=ns("user",pid)
        maps=tuple([int(x) for x in small(f"/proc/{pid}/{k}",4096).split()]
                   for k in ("uid_map","gid_map"))
        after=ns("user",pid)
        need(all(ns(k,pid)==target for k,target in pinned.items()),"pinned sandbox namespaces changed")
        need(not exited(pfd,0) and child.poll() is None,"launcher/init retired during identity check")
        if before==after and maps==setup: observed_setup=after
        final=(before==after and after!=observed_setup and after!=ns("user") and maps==expected)
        if final and after==previous:
            return
        previous=after if final else None
        last=("checking-final" if final else "transition" if before!=after else
              "setup" if after==observed_setup else "nonmatching")
        time.sleep(0.01)
    raise RuntimeError("no stable exact ordinary UID/GID mapping before deadline (state="+last+")")

def require_work_grant():
    # bwrap's --block-fd waits for input, but EOF also finishes that wait.
    # The trusted entry point will do no work unless the parent affirmatively
    # grants on this separate private stdin pipe. EOF alone is not consent.
    need(sys.stdin.buffer.read(2)==b"A","no explicit parent work grant")

def supervise(args, phase, extra_fds=()):
    gate_r,gate_w=os.pipe();info_r,info_w=os.pipe()
    child=None;pfd=None;others=[];admitted=False
    try:
        # Put arguments on a fixed bwrap command, not a shell.
        args=args[:1]+["--block-fd",str(gate_r),"--info-fd",str(info_w)]+args[1:]
        child=subprocess.Popen(args,stdin=subprocess.PIPE,stdout=subprocess.PIPE,
                               stderr=None,pass_fds=(gate_r,info_w,*extra_fds),env={},close_fds=True)
        os.close(gate_r);gate_r=-1;os.close(info_w);info_w=-1
        info=await_ready(info_r);pid=info["child-pid"]
        need(type(pid) is int and pid>1,"invalid reported PID")
        pfd=witness(pid)
        status=small(f"/proc/{pid}/status").decode()
        ppid=int(next(l.split()[1] for l in status.splitlines() if l.startswith("PPid:")))
        nspid=[int(x) for x in next(l.split()[1:] for l in status.splitlines() if l.startswith("NSpid:"))]
        need(ppid==child.pid and nspid==[pid,1],"sandbox PID is not the wrapper\x27s direct child/init")
        pinned={kind:ns(kind,pid) for kind in ("pid","mnt","ipc","uts","net")}
        for kind,link in pinned.items():
            need(info.get(kind+"-namespace")==int(link.rsplit("[",1)[1][:-1]),"bwrap namespace identity mismatch")
        need(ns("pid",pid)!=ns("pid") and ns("net",pid)!=ns("net"),"not exact isolated PID1/network")
        wait_final_identity(pid,pfd,child,pinned)
        need(not exited(pfd,0) and child.poll() is None,"namespace init already retired")
        admitted=True
        os.write(gate_w,b"x");os.close(gate_w);gate_w=-1
        need(child.stdin.write(b"A")==1,"short explicit work grant")
        child.stdin.close()
        if phase=="cancel":
            read_until(child.stdout.fileno(),b"CANCEL_READY",20)
            ds=descendants(pid)
            need(len(ds)>=3,"nested processes not observed")
            others=[witness(n) for n in ds]
            signal.pidfd_send_signal(pfd,signal.SIGKILL)
            need(exited(pfd,5),"pinned outer PID1 not reaped on cancel")
            need(child.wait(timeout=5)!=0 and released(pfd,5),"cancelled launcher/init not fully joined")
            need(all(exited(f,5) and released(f,5) for f in others),"descendant survived or remained unreaped")
            return b"PIDFD_REAP_PASS"
        cap=CAP if phase=="build" else 4096
        end=time.monotonic()+(110 if phase=="build" else 30)
        data=b""
        while True:
            t=end-time.monotonic();need(t>0,"phase timeout")
            ready,_,_=select.select([child.stdout],[],[],t)
            need(ready,"phase stdout timed out")
            b=os.read(child.stdout.fileno(),65536)
            if not b: break
            data+=b;need(len(data)<=cap,"phase output exceeded bound")
        need(child.wait(timeout=5)==0 and exited(pfd,5) and released(pfd,5),"phase did not join successfully")
        return data
    finally:
        # Close the independent work-grant pipe first: EOF never authorizes
        # the fixed work entry point. Never signal an unauthenticated PID.
        if child is not None and child.stdin is not None and not child.stdin.closed:
            child.stdin.close()
        if child is not None and child.poll() is None:
            if admitted:
                need(pfd is not None,"admitted without pinned init")
                try: signal.pidfd_send_signal(pfd,signal.SIGKILL)
                except ProcessLookupError: pass
            else:
                # A pinned pidfd can still be an unauthenticated report.
                # Never signal it. Stop only our own launcher before closing
                # the unreleased gate. No positive cleanup claim is made.
                child.kill()
            child.wait(timeout=5)
            if admitted: need(exited(pfd,5) and released(pfd,5),"failed phase init not reaped")
        for f in others: os.close(f)
        if pfd is not None: os.close(pfd)
        for f in (gate_r,gate_w,info_r,info_w):
            if f>=0: os.close(f)

def main():
    need(os.getuid()==os.geteuid()!=0,"root is not accepted")
    need(os.path.isfile(BWRAP) and os.path.isfile(PY),"runner lacks built-in bwrap/Python")
    ordinary_launcher()
    # Necessary for the cancellation evidence below; do not scan unrelated
    # processes or silently replace full observation with a partial receipt.
    need(os.path.isfile(f"/proc/self/task/{os.getpid()}/children"),"kernel child enumeration unavailable")
    subprocess.run([BWRAP,"--version"],check=True,timeout=5,stdin=subprocess.DEVNULL)
    # No network download or toolchain installation: fail closed if absent.
    root=(pathlib.Path.home()/".rustup/toolchains/stable-x86_64-unknown-linux-gnu").resolve(strict=True)
    real=(root/"bin/rustc").resolve(strict=True)
    need(real.parent.parent==root and real.name=="rustc" and (root/"lib").is_dir(),"bad installed Rust sysroot")
    need(root==pathlib.Path.home()/".rustup/toolchains/stable-x86_64-unknown-linux-gnu","unexpected sysroot redirection")
    print("PREINSTALLED_RUSTC_SHA256",sha(real.read_bytes()),flush=True)
    linker=pathlib.Path("/usr/bin/gcc").resolve(strict=True)
    need(linker.parent==pathlib.Path("/usr/bin") and linker.is_file(),"unqualified installed GNU linker driver")
    print("PREINSTALLED_LINKER_SHA256",sha(linker.read_bytes()),flush=True)
    with tempfile.TemporaryDirectory(prefix="oms199-synthetic-gate-") as folder:
        path=pathlib.Path(folder)
        source=path/"source.rs";source.write_text(RUST)
        hostfile=path/"host-canary";hostfile.write_bytes(b"synthetic sentinel")
        need(hostfile.read_bytes()==b"synthetic sentinel","host file positive control")
        with socket.socket(socket.AF_INET,socket.SOCK_STREAM) as host, socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as ipc:
            host.bind(("127.0.0.1",0));host.listen(2)
            abstract="oms199-"+os.urandom(12).hex()
            ipc.bind("\0"+abstract);ipc.listen(2)
            with socket.create_connection(host.getsockname(),timeout=2) as first:
                with host.accept()[0]: pass
            with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as client:
                client.connect("\0"+abstract)
                with ipc.accept()[0]: pass
            script=str(pathlib.Path(__file__).resolve(strict=True))
            a=usr(base_args(True,True),True)
            a+=["--dev","/dev","--ro-bind",str(root),"/toolchain","--ro-bind",str(source),"/source.rs",
                "--ro-bind",script,"/gate.py","--size","134217728","--tmpfs","/out",
                "--remount-ro","/proc","--remount-ro","/dev","--remount-ro","/","--chdir","/",PY,"-I","-B","/gate.py","build",str(linker)]
            sec=filter_fd()
            try:
                a=a[:1]+["--seccomp",str(sec)]+a[1:]
                b=supervise(a,"build",(sec,))
            finally: os.close(sec)
            need(64<=len(b)<=CAP and b[:4]==b"\x7fELF","no joined ELF")
            # Parent seals this on its own private file; the candidate receives
            # only a new read-only bind, not the writable build directory.
            artifact=path/"app";artifact.write_bytes(b);artifact.chmod(0o500)
            digest=sha(b);need(sha(extract(artifact))==digest,"handoff digest mismatch")
            print("SYNTHETIC_BUILD_HANDOFF_PASS",len(b),digest,flush=True)
            for mode in ("positive","cancel"):
                a=usr(base_args(True,False),True)
                a+=["--dev","/dev","--size","1048576","--tmpfs","/secret",
                    "--ro-bind",script,"/gate.py","--ro-bind",str(artifact),"/approved/app",
                    "--remount-ro","/dev","--remount-ro","/","--chdir","/",PY,"-I","-B","/gate.py","oracle",mode,ns("net"),
                    str(host.getsockname()[1]),abstract,str(hostfile),digest]
                report=supervise(a,mode)
                need(report.strip()==(b"PTY_ORACLE_PASS" if mode=="positive" else b"PIDFD_REAP_PASS"),"unexpected gate result")
                print(report.decode().strip(),flush=True)
                need(not select.select([host,ipc],[],[],0)[0],"host canary received guest connection")
        print("CAPABILITY_GATE_PASS (synthetic only; no product acceptance)",flush=True)

if __name__=="__main__":
    if len(sys.argv)==3 and sys.argv[1]=="build":
        require_work_grant();build(sys.argv[2])
    elif len(sys.argv)==8 and sys.argv[1]=="oracle":
        require_work_grant();oracle(*sys.argv[2:])
    elif len(sys.argv)==1: main()
    else: raise RuntimeError("unexpected gate arguments")
