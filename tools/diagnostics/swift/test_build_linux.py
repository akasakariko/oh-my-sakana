"""Swift bootstrap plan/filter regression tests; not a native Swift PCM gate."""
import errno
import fcntl
import io
import os
from pathlib import Path
import platform
import re
import signal
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout, contextmanager
from unittest.mock import patch

import build_linux as builder
import linux_bootstrap as confined
import prepare_jvm_dotnet_swift_ci as jvm_entry
import ci_build_env as hosted_entry
import ci_native_lsp as native_entry


LINUX_X64 = sys.platform == "linux" and platform.machine() == "x86_64"
HERE = Path(__file__).resolve().parent


def interpret(data, arch, nr):
    """Evaluate only this finite classic BPF instruction grammar."""
    rows = list(struct.iter_unpack("<HBBI", data))
    at = acc = 0
    for _ in rows:
        code, jt, jf, k = rows[at]
        if code == 0x20:
            acc = {0: nr, 4: arch}[k]
        elif code == 0x15:
            at += jt if acc == k else jf
        elif code == 0x25:
            at += jt if acc > k else jf
        elif code == 0x35:
            at += jt if acc >= k else jf
        elif code == 0x45:
            at += jt if acc & k else jf
        elif code == 0x06:
            return k
        else:
            raise AssertionError("unexpected BPF operation")
        at += 1
    raise AssertionError("filter did not terminate")


@contextmanager
def fixture_cache_parent(path):
    # Dedicated test-only substitution, never a product argument or env
    # override. The production parent gate is separately verified below.
    def verify(fd):
        held,leaf=os.fstat(fd),path.lstat()
        if (builder.identity(held)!=builder.identity(leaf)
                or held.st_uid!=os.geteuid() or stat.S_IMODE(held.st_mode)!=0o700
                or held.st_mode!=leaf.st_mode or held.st_uid!=leaf.st_uid
                or path.resolve(strict=True)!=path):
            raise RuntimeError("test-only private cache parent changed")
    with patch.object(builder,"CACHE_PARENT",path), \
            patch.object(builder,"open_cache_parent",side_effect=lambda: os.open(path,builder.DIR_FLAGS)), \
            patch.object(builder,"check_cache_parent",side_effect=verify):
        yield


@unittest.skipUnless(LINUX_X64, "fixed Linux x86-64 build proof")
class OfflineBootstrap(unittest.TestCase):
    def test_matches_production_denial_and_native_uapi(self):
        source = (HERE.parents[2] / "core/src/sandbox/linux/diagnostics/seccomp.rs").read_text()
        names = re.findall(r"libc::SYS_(\w+)", source.split("let denied = [",1)[1].split("];",1)[0])
        self.assertEqual(set(names), set(confined.DENIED_SYSCALLS))
        macros = subprocess.check_output(
            ["/usr/bin/cc","-dM","-E","-include","sys/syscall.h","-"],input=b"").decode()
        native = dict(re.findall(r"(?m)^#define __NR_(\w+) (\d+)$",macros))
        for name, nr in confined.DENIED_SYSCALLS.items():
            self.assertEqual(int(native[name]), nr)
        data = confined.filter_bytes()
        for nr in range(512):
            expected = 0x00050000 | errno.EPERM if nr in confined.DENIED_SYSCALLS.values() else 0x7fff0000
            self.assertEqual(interpret(data,0xc000003e,nr),expected)
        for arch in (0, 0x40000003, 0xc00000b7):
            self.assertEqual(interpret(data,arch,0),0x80000000)
        for nr in range(512,548):
            self.assertEqual(interpret(data,0xc000003e,nr),0x80000000)
        self.assertEqual(interpret(data,0xc000003e,548),0x7fff0000)
        for nr in (0,39,511,512,547,548,0x3fffffff):
            self.assertEqual(interpret(data,0xc000003e,0x40000000|nr),0x80000000)
        with patch.object(platform,"machine",return_value="aarch64"), self.assertRaises(ValueError):
            confined.filter_bytes()

    def test_sealed_filter_and_exact_vendor_namespace_plan(self):
        files = {"/oms-pack-bootstrap":"/scratch/probe", "/fixed/lib.so":"/scratch/lib.so"}
        cache = Path("/scratch/cache")
        env = {"PATH":"/usr/bin:/bin","HOME":"/scratch/home"}
        def check(argv, passed_env, fd):
            self.assertEqual(os.pread(fd,4096,0),confined.filter_bytes())
            self.assertEqual(os.lseek(fd,0,os.SEEK_CUR),0)
            self.assertEqual(fcntl.fcntl(fd,getattr(fcntl,"F_GET_SEALS",1034)) & 0xf,0xf)
            with self.assertRaises(OSError):
                os.write(fd,b"x")
            self.assertEqual(argv,["/usr/bin/bwrap","--unshare-user","--unshare-net",
                "--unshare-ipc","--unshare-pid","--unshare-uts","--disable-userns",
                "--die-with-parent","--cap-drop","ALL","--clearenv",
                "--setenv","HOME",confined.VROOT,"--setenv","XDG_CACHE_HOME",confined.VROOT,
                "--ro-bind","/scratch/lib.so","/fixed/lib.so",
                "--ro-bind","/scratch/probe","/oms-pack-bootstrap",
                "--bind","/scratch/cache",confined.PREFIX+"/build-cache",
                "--dir",confined.VROOT,"--chdir",confined.VROOT,"--remount-ro","/",
                "--seccomp",str(fd),"--","/oms-pack-bootstrap"])
            self.assertIs(passed_env,env)
            return subprocess.CompletedProcess(argv,0,confined.PROOF+b"\n",b"ordinary private compiler warning")
        with patch.object(confined,"capture",side_effect=check) as launched, redirect_stdout(io.StringIO()) as log:
            confined.run_confined(files,cache,env)
            launched.assert_called_once()
            self.assertEqual(log.getvalue(),"")
        p=confined.PROOF
        for stdout,stderr in ((b"",b""),(p,b""),(p+b"\r\n",b""),
                (b"prefix:"+p+b"\n",b""),(p+b"\n"+p+b"\n",b""),
                (p+b"\n",p+b"\n"),(p+b"\n"+p+b"\r\n",b""),
                (p+b"\n"+b"quoted "+p,b""),(p+b"\nextra stdout\n",b""),
                (p+b"\n",b"Swift bootstrap confinement proof failed.")):
            with patch.object(confined,"capture",return_value=subprocess.CompletedProcess([],0,stdout,stderr)):
                with self.assertRaisesRegex(RuntimeError,"missing unique"):
                    confined.run_confined(files,cache,env)
        with patch.object(confined,"capture",return_value=subprocess.CompletedProcess(
                [],1,b"",b"bwrap: namespace unavailable private-marker")) as launched:
            with self.assertRaisesRegex(RuntimeError,"status=1, phase=namespace-launch, proof-record=absent") as failed:
                confined.run_confined(files,cache,env)
            self.assertNotIn("private-marker",str(failed.exception))
            launched.assert_called_once()
        with patch.object(confined,"capture",side_effect=RuntimeError("confined Swift bootstrap timed out")) as launched:
            with self.assertRaisesRegex(RuntimeError,"timed out"):
                confined.run_confined(files,cache,env)
            launched.assert_called_once()
        with patch.object(os,"memfd_create",side_effect=OSError("no sealed filter")), \
                patch.object(confined,"capture") as launched, self.assertRaises(OSError):
            confined.run_confined(files,cache,env)
        launched.assert_not_called()

    def test_real_child_streams_share_budget_and_owned_cleanup(self):
        genuine_popen=subprocess.Popen
        children=[]
        def started(argv, **kw):
            self.assertEqual(kw["close_fds"],True)
            self.assertEqual(kw["start_new_session"],True)
            self.assertEqual((kw["stdin"],kw["stdout"],kw["stderr"]),
                             (subprocess.DEVNULL,subprocess.PIPE,subprocess.PIPE))
            self.assertEqual(kw["pass_fds"],(filter_fd,))
            child=genuine_popen(argv,**kw)
            children.append(child)
            return child
        def run(source,timeout=2,limit=confined.OUTPUT_LIMIT):
            return confined.capture([sys.executable,"-I","-B","-c",source],
                                    {"PATH":"/usr/bin:/bin"},filter_fd,
                                    timeout=timeout,limit=limit)
        with confined.sealed_filter() as filter_fd, patch.object(subprocess,"Popen",side_effect=started):
            result=run("import os; os.write(2,b'e'*32768); os.write(1,b'o'*32768)")
            self.assertEqual((result.returncode,result.stdout,result.stderr),
                             (0,b"o"*32768,b"e"*32768))
            for code in (
                "import os,time; os.write(1,b'x'*65537); time.sleep(20)",
                "import os,time; os.write(2,b'x'*65537); time.sleep(20)",
                "import os,time; os.write(1,b'x'*32768); os.write(2,b'x'*32769); time.sleep(20)",
            ):
                with self.assertRaisesRegex(RuntimeError,"output limit exceeded"):
                    run(code)
                self.assertEqual(children[-1].returncode,-signal.SIGKILL)
            start=time.monotonic()
            with self.assertRaisesRegex(RuntimeError,"timed out"):
                run("import os,time\nwhile True:\n os.write(1,b'x'); time.sleep(.03)",timeout=.3)
            self.assertLess(time.monotonic()-start,6.5)
            self.assertEqual(children[-1].returncode,-signal.SIGKILL)
            with self.assertRaisesRegex(RuntimeError,"timed out"):
                run("import os,time; os.close(1); os.close(2); time.sleep(20)",timeout=.3)
            self.assertEqual(children[-1].returncode,-signal.SIGKILL)
            # A leader exits with a descendant retaining both pipes.
            with patch.object(os,"killpg",wraps=os.killpg) as killed:
                with self.assertRaisesRegex(RuntimeError,"timed out"):
                    run("import os,time\nif os.fork()==0:\n time.sleep(20)\nelse: os._exit(0)",timeout=1)
                killed.assert_called_once_with(children[-1].pid,signal.SIGKILL)
            self.assertEqual(children[-1].returncode,0)
            for child in children:
                self.assertIsNotNone(child.returncode)
                self.assertTrue(child.stdout.closed and child.stderr.closed)
                with self.assertRaises(ChildProcessError):
                    os.waitpid(child.pid,os.WNOHANG)

    def test_kernel_denies_socket_creation_without_connecting(self):
        # Tighten only this disposable, harmless child. The real builder
        # separately proves the same socket checks + filesystem/cache inside
        # its actual bwrap namespace before invoking SourceKit.
        source = r'''
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <stdio.h>
#include "linux_offline_probe.h"
int main(int argc, char **argv) {
    (void)argv;
    if (argc > 2) return 5;
    int canary = argc == 2;
    struct sock_filter insns[64];
    size_t n = fread(insns, sizeof(*insns), 64, stdin);
    if (ferror(stdin) || !feof(stdin) || n == 0 || n >= 64) return 1;
    (void)&oms_bootstrap_file_view;
    /* The unconnected local socket is created and immediately closed only
       to prove the filter caused a transition, never to communicate. */
    int local = socket(AF_UNIX, SOCK_STREAM, 0);
    if (local >= 0) close(local);
    else if (errno != EPERM && errno != EACCES) return 5;
    if (syscall(SYS_getppid) < 0) return 5;
    struct sock_fprog prog = { .len = (unsigned short)n, .filter = insns };
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog)) return 2;
    if (!oms_bootstrap_socket_denied()) return 3;
    errno = 0;
    long parent = syscall(SYS_getppid);
    if (canary) {
        if (parent != -1 || errno != EPERM) return 6;
        puts("native kernel: separate test-only getppid canary was newly denied");
    } else if (parent < 0) return 6;
    if (local >= 0) {
        puts("native kernel: previously available unconnected socket denied after filter");
    } else {
        puts("native kernel: all sockets denied after filter; baseline socket already restricted");
    }
    return 0;
}
'''
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp)/"offline-check"
            subprocess.run(["/usr/bin/cc","-std=gnu11","-O2","-Wall","-Werror",
                            "-I"+str(HERE),"-x","c","-","-o",exe],
                           input=source.encode(),check=True,timeout=30)
            completed = subprocess.run([exe],input=confined.filter_bytes(),
                                       capture_output=True,check=True,timeout=10)
            print(completed.stdout.decode().strip(),flush=True)
            # A host may already deny socket creation. In a distinct test
            # child only, append one harmless syscall denial before ALLOW to
            # prove the kernel actually executes classic BPF. Never change
            # the production bootstrap filter or accept a socket success.
            data = confined.filter_bytes()
            canary = data[:-8] + struct.pack("<HBBI",0x15,0,1,110) + \
                struct.pack("<HBBI",0x06,0,0,0x00050001) + data[-8:]
            self.assertEqual(interpret(data,0xc000003e,110),0x7fff0000)
            self.assertEqual(interpret(canary,0xc000003e,110),0x00050001)
            result = subprocess.run([exe,"canary"],input=canary,
                                    capture_output=True,check=True,timeout=10)
            self.assertIn(b"test-only getppid canary was newly denied",result.stdout)
            print(result.stdout.decode().strip(),flush=True)

    def test_pcm_requires_success_and_bounded_ordinary_output(self):
        # Test output admission and no fallback, not SourceKit semantics.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            independent=root/"independent"; independent.mkdir(mode=0o700)
            for mode in ("failed-child","missing","duplicate","symlink","hardlink","oversize",
                         "extra-symlink","directory-pcm","entry-limit","depth-limit","regular"):
                with self.subTest(mode=mode):
                    stage, tools = root/(mode+"-stage"),root/(mode+"-tools")
                    stage.mkdir();tools.mkdir()
                    outside = root/(mode+"-outside")
                    outside.write_bytes(b"ordinary fixture")
                    def produced(files,cache,env):
                        target=cache/"SwiftShims-example.pcm"
                        self.assertEqual({confined.PREFIX+"/usr/lib/sample.so","/oms-pack-bootstrap",
                                          "/lib64/ld-linux-x86-64.so.2"},set(files))
                        if mode=="failed-child":
                            target.write_bytes(b"not verified")
                            raise subprocess.CalledProcessError(1,"confined diagnostic builder")
                        elif mode=="duplicate":
                            target.write_bytes(b"first")
                            (cache/"SwiftShims-other.pcm").write_bytes(b"second")
                        elif mode=="symlink":target.symlink_to(outside)
                        elif mode=="hardlink":os.link(outside,target)
                        elif mode=="oversize":
                            with target.open("xb") as f:f.truncate(2*1024*1024+1)
                        elif mode=="extra-symlink":
                            target.write_bytes(b"fixture")
                            (cache/"other").symlink_to(outside)
                        elif mode=="directory-pcm":target.mkdir()
                        elif mode=="entry-limit":
                            for i in range(builder.MAX_CACHE_ENTRIES+1):
                                (cache/f"irrelevant-{i}").touch()
                            target.write_bytes(b"fixture")
                        elif mode=="depth-limit":
                            over=cache
                            for i in range(builder.MAX_CACHE_DEPTH+1):
                                over=over/"nested";over.mkdir()
                            (over/target.name).write_bytes(b"fixture")
                        elif mode=="regular":
                            nested=cache/"hash";nested.mkdir()
                            (nested/target.name).write_bytes(b"fixture only")
                    with fixture_cache_parent(independent), \
                            patch.object(builder,"expected_files",return_value=["SwiftShims.pcm","usr/lib/sample.so"]), \
                            patch.object(subprocess,"run"),patch.object(subprocess,"check_output",return_value=""), \
                            patch.object(builder,"run_confined",side_effect=produced) as run, redirect_stdout(io.StringIO()) as log:
                        if mode=="regular":
                            builder.prepare_shims(stage,tools,root,{})
                            self.assertEqual((stage/"SwiftShims.pcm").read_bytes(),b"fixture only")
                            self.assertTrue(stat.S_ISREG((stage/"SwiftShims.pcm").lstat().st_mode))
                            self.assertEqual(log.getvalue().count(confined.PROOF.decode()),1)
                        else:
                            with self.assertRaises((ValueError,subprocess.CalledProcessError)):
                                builder.prepare_shims(stage,tools,root,{})
                            self.assertFalse((stage/"SwiftShims.pcm").exists())
                            self.assertNotIn(confined.PROOF.decode(),log.getvalue())
                        run.assert_called_once()
                        self.assertEqual(list(independent.iterdir()),[])
                        self.assertFalse(list(stage.glob(".oms-shims-*")))
                        self.assertEqual(outside.read_bytes(),b"ordinary fixture")


    def test_atomic_publication_refuses_overwrite_and_rolls_back_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            stage=Path(tmp)
            target=stage/"SwiftShims.pcm"
            target.write_bytes(b"existing fixture")
            with self.assertRaises(FileExistsError):
                builder.publish_pcm(stage,b"new bytes")
            self.assertEqual(target.read_bytes(),b"existing fixture")
            self.assertEqual(list(stage.iterdir()),[target])
            target.unlink()
            with patch.object(os,"fsync",side_effect=OSError("private error")), self.assertRaises(OSError):
                builder.publish_pcm(stage,b"new bytes")
            self.assertEqual(list(stage.iterdir()),[])
            with patch("builtins.print",side_effect=BrokenPipeError()), self.assertRaises(BrokenPipeError):
                builder.publish_pcm(stage,b"new bytes")
            self.assertEqual(list(stage.iterdir()),[])
            original=Path.unlink
            calls=[]
            def fail_second(path,*args,**kw):
                if path.name.startswith(".oms-shims-"):
                    calls.append(path)
                    if len(calls)>1:
                        raise PermissionError("redundant unlink would fail")
                return original(path,*args,**kw)
            with patch.object(Path,"unlink",fail_second), redirect_stdout(io.StringIO()) as log:
                builder.publish_pcm(stage,b"complete again")
            self.assertEqual(len(calls),1)
            self.assertEqual(target.read_bytes(),b"complete again")
            self.assertEqual(log.getvalue().count(confined.PROOF.decode()),1)
            target.unlink()
            calls.clear()
            def fail_first(path,*args,**kw):
                if path.name.startswith(".oms-shims-"):
                    calls.append(path)
                    if len(calls)==1:
                        raise PermissionError("first unlink failed")
                return original(path,*args,**kw)
            with patch.object(Path,"unlink",fail_first), redirect_stdout(io.StringIO()) as log, \
                    self.assertRaises(PermissionError):
                builder.publish_pcm(stage,b"must roll back")
            self.assertEqual(list(stage.iterdir()),[])
            self.assertNotIn(confined.PROOF.decode(),log.getvalue())

    def test_cache_cleanup_is_separate_finite_and_never_follows_links(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve()
            independent=root/"independent"; independent.mkdir(mode=0o700)
            outside=root/"outside"; outside.mkdir()
            marker=outside/"keep"; marker.write_bytes(b"outside")
            with fixture_cache_parent(independent), self.assertRaises(ValueError):
                with builder.private_cache() as (cache,held,verify):
                    (cache/"SwiftShims-good.pcm").write_bytes(b"fixture")
                    (cache/"foreign").symlink_to(outside,target_is_directory=True)
                    builder.read_pcm(held)
            self.assertFalse(cache.exists())
            self.assertFalse(cache.parent.exists())
            self.assertEqual(marker.read_bytes(),b"outside")
            for bound in ("MAX_CLEANUP_ENTRIES","MAX_CLEANUP_DEPTH"):
                with self.subTest(bound=bound), fixture_cache_parent(independent), patch.object(builder,bound,0):
                    with self.assertRaisesRegex(RuntimeError,"cleanup .* limit exceeded"):
                        with builder.private_cache() as (cache,held,verify):
                            nested=cache/"dir"; nested.mkdir()
                            (nested/"SwiftShims-good.pcm").write_bytes(b"fixture")
                            self.assertEqual(builder.read_pcm(held),b"fixture")
                    # Explicit failure leaves only this owned private scratch,
                    # and no installed/staged PCM. No unsafe cleanup fallback.
                    self.assertTrue(cache.is_dir())
                    self.assertEqual(stat.S_IMODE(cache.lstat().st_mode),0o700)
                    self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)
                    self.assertEqual(marker.read_bytes(),b"outside")
            with fixture_cache_parent(independent), \
                    patch.object(builder,"MAX_CLEANUP_ENTRIES",0), self.assertRaises(RuntimeError):
                with builder.private_cache() as (cache,held,verify):
                    (cache/"SwiftShims-good.pcm").write_bytes(b"fixture")
                    os.fchmod(held,0o777)
                    self.assertEqual(stat.S_IMODE(cache.lstat().st_mode),0o777)
                    self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)
                    with self.assertRaises(RuntimeError):verify()
                    builder.read_pcm(held)
            self.assertEqual(stat.S_IMODE(cache.lstat().st_mode),0o700)
            self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)

    def test_cleanup_failure_cannot_publish_pcm(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            stage,tools=root/"stage",root/"tools";stage.mkdir();tools.mkdir()
            independent=root/"independent"; independent.mkdir(mode=0o700)
            def produced(_files,cache,_env):
                (cache/"SwiftShims-good.pcm").write_bytes(b"fixture")
            with fixture_cache_parent(independent), \
                    patch.object(builder,"expected_files",return_value=["SwiftShims.pcm"]), \
                    patch.object(subprocess,"run"),patch.object(subprocess,"check_output",return_value=""), \
                    patch.object(builder,"run_confined",side_effect=produced), \
                    patch.object(builder,"MAX_CLEANUP_ENTRIES",0), redirect_stdout(io.StringIO()) as log:
                with self.assertRaisesRegex(RuntimeError,"cleanup entry limit"):
                    builder.prepare_shims(stage,tools,root,{})
            self.assertEqual(list(stage.iterdir()),[])
            self.assertNotIn(confined.PROOF.decode(),log.getvalue())

    def test_fixed_parent_ignores_build_tmp_and_refuses_unsafe_parent(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve()
            outer=root/"outer"; outer.mkdir(mode=0o700)
            separate=root/"separate"; separate.mkdir(mode=0o700)
            alias=root/"alias"; alias.symlink_to(separate,target_is_directory=True)
            with patch.dict(os.environ,{"TMPDIR":str(outer),"RUNNER_TEMP":str(outer)},clear=True), \
                    fixture_cache_parent(separate):
                with builder.private_cache() as (cache,held,verify):
                    self.assertEqual(cache.parent.parent,separate)
                    self.assertEqual(cache.name,"module-output")
                    self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)
                    verify()
                    self.assertEqual(stat.S_IMODE(os.fstat(held).st_mode),0o700)
                    self.assertFalse(cache.is_relative_to(outer))
                self.assertFalse(cache.exists())
                self.assertFalse(cache.parent.exists())
            # Verify fixed physical parent metadata and nofollow descriptor
            # guard using actual owned fixtures with synthetic root metadata.
            self.assertEqual(builder.CACHE_PARENT,Path("/tmp"))
            from types import SimpleNamespace
            physical = separate.lstat()
            root_meta = SimpleNamespace(st_mode=stat.S_IFDIR|0o755,st_uid=0,st_gid=0)
            def metadata(mode=0o1777,uid=0,gid=0):
                return SimpleNamespace(st_dev=physical.st_dev,st_ino=physical.st_ino,
                    st_mode=stat.S_IFDIR|mode,st_uid=uid,st_gid=gid)
            real_lstat=Path.lstat
            for mode,uid,gid,allowed in ((0o1777,0,0,True),(0o777,0,0,False),
                    (0o755,os.geteuid(),0,False),(0o1777,os.geteuid(),0,False),
                    (0o1777,0,1000,False)):
                info=metadata(mode,uid,gid)
                def leaf(path):
                    if path==Path("/"):return root_meta
                    if path==separate:return info
                    return real_lstat(path)
                with patch.object(builder,"CACHE_PARENT",separate), \
                        patch.object(Path,"lstat",leaf), patch.object(os,"fstat",return_value=info):
                    if allowed:
                        fd=builder.open_cache_parent();os.close(fd)
                    else:
                        with self.assertRaises(RuntimeError):builder.open_cache_parent()
            with patch.object(builder,"CACHE_PARENT",alias), \
                    patch.object(Path,"lstat",lambda path: root_meta if path==Path("/") else real_lstat(path)), \
                    self.assertRaises(OSError):
                builder.open_cache_parent()

    def test_verified_parent_metadata_changes_reject_before_publish(self):
        # Substitute only metadata in a truly private local fixture. Use
        # the real production fixed-parent verifier and the actual builder
        # call order; no chmod/chown of a real host parent or vendor launch.
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve()
            for when, field, value in (
                    ("pre","tmp_mode",0o777),
                    ("post","tmp_mode",0o777), ("post","tmp_uid",1001),
                    ("post","tmp_gid",1001), ("post","root_mode",0o777),
                    ("post","root_uid",1001), ("post","root_gid",1001),
                    ("post","leaf_mode",0o777), ("post","leaf_inode",123456789),
                    ("cleanup","tmp_mode",0o777)):
                with self.subTest(when=when,field=field):
                    case=root/(when+"-"+field);case.mkdir()
                    stage,tools,separate=case/"stage",case/"tools",case/"separate"
                    stage.mkdir();tools.mkdir();separate.mkdir(mode=0o700)
                    parent_info=separate.lstat()
                    real_lstat,real_fstat=Path.lstat,os.fstat
                    state={"tmp_mode":0o1777,"tmp_uid":0,"tmp_gid":0,
                           "root_mode":0o755,"root_uid":0,"root_gid":0}
                    parent_identity=builder.identity(parent_info)
                    def metadata(leaf=False):
                        return SimpleNamespace(st_dev=parent_info.st_dev,
                            st_ino=state.get("leaf_inode",parent_info.st_ino) if leaf else parent_info.st_ino,
                            st_uid=state["tmp_uid"],st_gid=state["tmp_gid"],
                            st_mode=stat.S_IFDIR|(state.get("leaf_mode",state["tmp_mode"]) if leaf else state["tmp_mode"]))
                    def named(path):
                        if path==Path("/"):
                            return SimpleNamespace(st_mode=stat.S_IFDIR|state["root_mode"],
                                                   st_uid=state["root_uid"],st_gid=state["root_gid"])
                        if path==separate:return metadata(leaf=True)
                        return real_lstat(path)
                    def held(fd):
                        info=real_fstat(fd)
                        return metadata() if builder.identity(info)==parent_identity else info
                    original_open,original_cleanup=builder.open_cache_parent,builder.clear_cache
                    def opened():
                        fd=original_open()
                        if when=="pre":state[field]=value
                        return fd
                    def produced(_files,cache,_env):
                        (cache/"SwiftShims-good.pcm").write_bytes(b"complete fixture")
                        if when=="post":state[field]=value
                    def cleanup(fd):
                        original_cleanup(fd)
                        if when=="cleanup":state[field]=value
                    with patch.object(builder,"CACHE_PARENT",separate), \
                            patch.object(Path,"lstat",named),patch.object(os,"fstat",held), \
                            patch.object(builder,"open_cache_parent",side_effect=opened), \
                            patch.object(builder,"clear_cache",side_effect=cleanup), \
                            patch.object(builder,"expected_files",return_value=["SwiftShims.pcm"]), \
                            patch.object(subprocess,"run"),patch.object(subprocess,"check_output",return_value=""), \
                            patch.object(builder,"run_confined",side_effect=produced) as launch, \
                            patch.object(builder,"read_pcm",wraps=builder.read_pcm) as read, \
                            redirect_stdout(io.StringIO()) as log:
                        with self.assertRaisesRegex(RuntimeError,"Swift scratch"):
                            builder.prepare_shims(stage,tools,root,{})
                    self.assertEqual(list(stage.iterdir()),[])
                    self.assertEqual(list(separate.iterdir()),[])
                    self.assertNotIn(confined.PROOF.decode(),log.getvalue())
                    if when=="pre":launch.assert_not_called()
                    else:launch.assert_called_once()
                    if when=="cleanup":read.assert_called_once()
                    else:read.assert_not_called()


    def test_actual_nested_entry_cleanup_cannot_reach_refused_cache(self):
        """Run the three real Python caller contexts, not the vendor compiler or installer."""
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp).resolve()
            for outcome in ("accept","reject","widened"):
                reject=outcome!="accept"
                with self.subTest(outcome=outcome):
                    case=root/outcome
                    case.mkdir()
                    runner=case/"runner"; runner.mkdir(mode=0o700)
                    independent=case/"independent"; independent.mkdir(mode=0o700)
                    go=case/"go/bin/go"; go.parent.mkdir(parents=True); go.touch()
                    host={"PATH":"/usr/bin:/bin","CI":"true","GITHUB_ACTIONS":"true",
                          "OMS_CI_RUNNER_ENVIRONMENT":"github-hosted","RUNNER_OS":"Linux",
                          "RUNNER_ARCH":"X64","RUNNER_TEMP":str(runner)}
                    caches=[]
                    deleted=[]
                    real_rmtree=shutil.rmtree
                    def observe(path,*args,**kw):
                        gone=Path(path).resolve()
                        deleted.append(gone)
                        for residual in caches:
                            self.assertFalse(residual.is_relative_to(gone))
                        return real_rmtree(path,*args,**kw)
                    def produced(files,cache,_env):
                        caches.append(cache)
                        self.assertEqual(cache.parent.parent,independent)
                        self.assertEqual(cache.name,"module-output")
                        self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)
                        self.assertFalse(cache.is_relative_to(runner))
                        # Actual bootstrap plan exposes only the inner cache
                        # inode. No readonly resource is in the guard either.
                        cmd=confined.command(files,cache,7)
                        self.assertEqual(cmd.count("--bind"),1)
                        self.assertEqual(cmd[cmd.index("--bind")+1],str(cache))
                        self.assertNotIn(str(cache.parent),cmd)
                        self.assertTrue(all(not Path(src).is_relative_to(cache.parent)
                                            for src in files.values()))
                        (cache/"SwiftShims-good.pcm").write_bytes(b"complete mock fixture")
                        if outcome=="widened":
                            cache.chmod(0o777)
                            self.assertEqual(stat.S_IMODE(cache.lstat().st_mode),0o777)
                            # Even with an insecure inner mode, no other
                            # host user can traverse its unexposed guard.
                            self.assertEqual(stat.S_IMODE(cache.parent.lstat().st_mode),0o700)
                            self.assertEqual(cache.parent.lstat().st_uid,os.geteuid())
                    def dispatch(argv,**kw):
                        # Model the two original Python child boundaries using their
                        # exact sanitized environments and real main() functions.
                        if argv[0]==sys.executable and Path(argv[2]).name in (
                                "ci_native_lsp.py","prepare_jvm_dotnet_swift_ci.py"):
                            native=Path(argv[2]).name=="ci_native_lsp.py"
                            entry=native_entry.main if native else jvm_entry.main
                            args=list(argv[2:]) if native else [*argv[2:],"swift"]
                            with patch.dict(os.environ,kw["env"],clear=True), \
                                    patch.object(tempfile,"tempdir",kw["env"]["TMPDIR"]), \
                                    patch.object(sys,"argv",args):
                                entry()
                            return subprocess.CompletedProcess(argv,0)
                        # C/Go build operations are deliberately pure fixtures here.
                        self.assertIn(str(argv[0]),("/usr/bin/cc",str(go)))
                        return subprocess.CompletedProcess(argv,0)
                    def inventory(work,_families):
                        # Actual stage output exists before the native outer cleanup.
                        pcm=Path(work)/"jvm/opt/oms/diagnostics/swift/1/SwiftShims.pcm"
                        self.assertEqual(pcm.read_bytes(),b"complete mock fixture")
                        return {"SwiftShims.pcm":pcm}
                    with patch.dict(os.environ,host,clear=True), \
                            patch.object(sys,"argv",["ci_build_env.py","--hosted","--",
                                                     str(HERE.parent/"ci_native_lsp.py")]), \
                            fixture_cache_parent(independent), \
                            patch.object(builder,"MAX_CLEANUP_ENTRIES",0 if reject else 8192), \
                            patch.object(shutil,"rmtree",side_effect=observe), \
                            patch.object(native_entry,"fresh_prefix"), \
                            patch.object(native_entry,"stage_rwg",return_value=go), \
                            patch.object(native_entry,"stage_crps"), \
                            patch.object(native_entry,"inventory",side_effect=inventory) as inv, \
                            patch.object(native_entry,"deploy") as deploy, \
                            patch.object(jvm_entry,"artifact",return_value=case/"fixed-archive"), \
                            patch.object(builder,"extract"), \
                            patch.object(builder,"expected_files",return_value=["SwiftShims.pcm"]), \
                            patch.object(builder,"run_confined",side_effect=produced), \
                            patch.object(subprocess,"run",side_effect=dispatch), \
                            patch.object(subprocess,"check_output",return_value=""), \
                            redirect_stdout(io.StringIO()) as log:
                        if reject:
                            with self.assertRaisesRegex(RuntimeError,"cleanup entry limit"):
                                hosted_entry.main()
                            inv.assert_not_called(); deploy.assert_not_called()
                            self.assertNotIn(confined.PROOF.decode(),log.getvalue())
                        else:
                            hosted_entry.main()
                            inv.assert_called_once(); deploy.assert_called_once()
                            self.assertEqual(log.getvalue().count(confined.PROOF.decode()),1)
                    self.assertEqual(len(caches),1)
                    self.assertGreaterEqual(len(deleted),3)
                    self.assertEqual(list(runner.iterdir()),[])
                    self.assertEqual(caches[0].exists(),reject)
                    if reject:
                        self.assertEqual(stat.S_IMODE(caches[0].lstat().st_mode),0o700)
                        self.assertEqual(stat.S_IMODE(caches[0].parent.lstat().st_mode),0o700)
                    else:
                        self.assertFalse(caches[0].parent.exists())


if __name__ == "__main__":
    unittest.main()
