"""Build the Linux x86_64 pack from a previously verified Swift release; no installation."""
from pathlib import Path
import hashlib
import os
import platform
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from contextlib import contextmanager

HERE=Path(__file__).resolve().parent
sys.path.insert(0,str(HERE.parent))
from archive_input import LARGE_ARCHIVE_LIMIT, verified_snapshot
from ci_build_env import build_env,selected_go
from linux_bootstrap import PREFIX, PROOF, run_confined
ARCHIVE_PREFIX="swift-6.2.2-RELEASE-ubuntu22.04/"
ARCHIVE_SHA="b3cafe1ca87ba0bf253639aec53052b545c9fcccd810da8cf15ac9ad62561f7e"
SOURCEKIT_HEADER="usr/include/SourceKit/sourcekitd.h"

def expected_files():
    return (HERE/"linux-x86_64.files").read_text().splitlines()

def extract(archive, resource_dir, include_dir):
    if platform.system()!="Linux" or platform.machine()!="x86_64":
        raise ValueError("no verified Swift pack for this target")
    pins=dict(line.split("  ",1)[::-1] for line in (HERE/"linux-x86_64.sha256").read_text().splitlines())
    if set(pins)!=(set(expected_files())-{"SwiftShims.pcm"})|{SOURCEKIT_HEADER}:
        raise ValueError("inconsistent swift manifests")
    got=set()
    with verified_snapshot(archive,ARCHIVE_SHA,LARGE_ARCHIVE_LIMIT,error="wrong Swift release") as raw, \
            tarfile.open(fileobj=raw,mode="r|gz") as tf:
        for item in tf:
            if not item.name.startswith(ARCHIVE_PREFIX):continue
            rel=item.name[len(ARCHIVE_PREFIX):]
            if rel not in pins:continue
            if not item.isfile() or rel in got or not 0<item.size<240*1024*1024:raise ValueError(rel)
            got.add(rel)
            dst=include_dir/"sourcekitd/sourcekitd.h" if rel==SOURCEKIT_HEADER else resource_dir/rel
            dst.parent.mkdir(parents=True,exist_ok=True)
            with tf.extractfile(item) as src, dst.open("xb") as target:shutil.copyfileobj(src,target)
            with dst.open("rb") as f:
                if hashlib.file_digest(f,"sha256").hexdigest()!=pins[rel]:raise ValueError("wrong file "+rel)
    if got!=set(pins):raise ValueError("incomplete signed Swift distribution")

MAX_CACHE_ENTRIES, MAX_CACHE_DEPTH, MAX_PCM = 256, 8, 2*1024*1024
# Cleanup is a distinct safe streaming pass, with more room to remove an
# output rejected by the smaller acceptance bound. If even this limit is
# exceeded, abort staging and leave only the already-private scratch tree.
MAX_CLEANUP_ENTRIES, MAX_CLEANUP_DEPTH = 8192, 64
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
# Intentionally independent of tempfile's default directory, TMPDIR, the
# hosted runner temp, and the caller's recursively-cleaned build directory.
CACHE_PARENT = Path("/tmp")


def identity(info):
    return info.st_dev,info.st_ino


def stamp(info):
    return (info.st_dev,info.st_ino,info.st_mode,info.st_uid,info.st_gid,
            info.st_nlink,info.st_size,info.st_ctime_ns)


def read_pcm(root_fd):
    """Scan only a bounded, owned cache with descriptor-relative nofollow opens."""
    seen = 0
    data = None
    uid = os.geteuid()
    root = os.fstat(root_fd)
    if root.st_uid!=uid or stat.S_IMODE(root.st_mode)!=0o700:
        raise ValueError("unexpected Swift module cache ownership or mode")

    def visit(fd,depth):
        nonlocal seen,data
        os.lseek(fd,0,os.SEEK_SET)
        with os.scandir(fd) as entries:
            for entry in entries:
                seen += 1
                if seen > MAX_CACHE_ENTRIES:
                    raise ValueError("Swift module cache entry limit exceeded")
                info = entry.stat(follow_symlinks=False)
                candidate = entry.name.startswith("SwiftShims-") and entry.name.endswith(".pcm")
                if info.st_uid != uid or info.st_dev != root.st_dev:
                    raise ValueError("unexpected Swift module cache entry")
                if stat.S_ISDIR(info.st_mode) and not candidate:
                    if depth >= MAX_CACHE_DEPTH:
                        raise ValueError("Swift module cache depth limit exceeded")
                    nested = os.open(entry.name,DIR_FLAGS,dir_fd=fd)
                    try:
                        if stamp(os.fstat(nested))!=stamp(info):
                            raise ValueError("Swift module cache directory changed")
                        visit(nested,depth+1)
                        if stamp(os.fstat(nested))!=stamp(info):
                            raise ValueError("Swift module cache directory changed")
                    finally:
                        os.close(nested)
                    continue
                if not stat.S_ISREG(info.st_mode) or info.st_nlink!=1:
                    raise ValueError("unexpected Swift module cache entry")
                if not candidate:
                    continue
                if data is not None or not 0<info.st_size<=MAX_PCM:
                    raise ValueError("did not produce one bounded SwiftShims module")
                with os.fdopen(os.open(entry.name,FILE_FLAGS,dir_fd=fd),"rb") as source:
                    if stamp(os.fstat(source.fileno()))!=stamp(info):
                        raise ValueError("SwiftShims module changed")
                    data=source.read(info.st_size+1)
                    if len(data)!=info.st_size or stamp(os.fstat(source.fileno()))!=stamp(info):
                        raise ValueError("SwiftShims module changed")
    visit(root_fd,0)
    if stamp(os.fstat(root_fd))!=stamp(root):
        raise ValueError("Swift module cache root changed")
    if data is None:
        raise ValueError("did not produce one bounded SwiftShims module")
    return data


def clear_cache(root_fd):
    """Remove only names below the held cache, never list or follow links."""
    seen=0
    uid=os.geteuid()
    root=os.fstat(root_fd)
    if root.st_uid!=uid:
        raise RuntimeError("private Swift cache cleanup refused foreign root")
    # A rejected compiler could have changed the mode of its sole writable
    # directory. If cleanup itself must refuse, leave only the original
    # owner-private inode, never a newly shared directory in system scratch.
    if stat.S_IMODE(root.st_mode)!=0o700:
        os.fchmod(root_fd,0o700)
        now=os.fstat(root_fd)
        if identity(now)!=identity(root) or now.st_uid!=uid or stat.S_IMODE(now.st_mode)!=0o700:
            raise RuntimeError("private Swift cache could not be secured for cleanup")
    def visit(fd,depth):
        nonlocal seen
        os.lseek(fd,0,os.SEEK_SET)
        with os.scandir(fd) as entries:
            for entry in entries:
                seen += 1
                if seen > MAX_CLEANUP_ENTRIES:
                    raise RuntimeError("private Swift cache cleanup entry limit exceeded")
                info=entry.stat(follow_symlinks=False)
                if info.st_dev!=root.st_dev or info.st_uid!=uid:
                    raise RuntimeError("private Swift cache cleanup refused a foreign entry")
                if stat.S_ISDIR(info.st_mode):
                    if depth>=MAX_CLEANUP_DEPTH:
                        raise RuntimeError("private Swift cache cleanup depth limit exceeded")
                    nested=os.open(entry.name,DIR_FLAGS,dir_fd=fd)
                    try:
                        held=os.fstat(nested)
                        if identity(held)!=identity(info) or held.st_uid!=uid:
                            raise RuntimeError("private Swift cache cleanup identity changed")
                        visit(nested,depth+1)
                        if identity(os.stat(entry.name,dir_fd=fd,follow_symlinks=False))!=identity(info):
                            raise RuntimeError("private Swift cache cleanup identity changed")
                        os.rmdir(entry.name,dir_fd=fd)
                    finally:
                        os.close(nested)
                else:
                    # Unlink only this name, even for a refused symlink or
                    # hardlink. Never read its contents or follow its target.
                    os.unlink(entry.name,dir_fd=fd)
    visit(root_fd,0)


def check_scratch_root():
    root=Path("/").lstat()
    if not stat.S_ISDIR(root.st_mode) or root.st_uid!=0 or root.st_gid!=0 or root.st_mode&0o022:
        raise RuntimeError("unexpected Swift scratch root")


def check_cache_parent(parent):
    """Revalidate the same held physical root-controlled sticky parent."""
    check_scratch_root()
    held=os.fstat(parent)
    leaf=CACHE_PARENT.lstat()
    if (identity(held)!=identity(leaf) or not stat.S_ISDIR(leaf.st_mode)
            or (held.st_mode,held.st_uid,held.st_gid)!=(leaf.st_mode,leaf.st_uid,leaf.st_gid)
            or CACHE_PARENT.resolve(strict=True)!=CACHE_PARENT):
        raise RuntimeError("unexpected physical Swift scratch parent")
    # Require the standard root-controlled sticky system directory.
    # There is no user path/permission override in the provisioner.
    if held.st_uid!=0 or held.st_gid!=0 or stat.S_IMODE(held.st_mode)!=0o1777:
        raise RuntimeError("unexpected Swift scratch parent permissions")


def open_cache_parent():
    """Open the fixed physical scratch parent, protected from other users."""
    check_scratch_root()
    parent=os.open(CACHE_PARENT,DIR_FLAGS)
    try:
        check_cache_parent(parent)
        return parent
    except BaseException:
        os.close(parent)
        raise


def check_private_dir(parent,name,held):
    """Verify the exact owned 0700 directory at its original name and fd."""
    info=os.fstat(held)
    leaf=os.stat(name,dir_fd=parent,follow_symlinks=False)
    if (identity(leaf)!=identity(info) or not stat.S_ISDIR(leaf.st_mode)
            or (leaf.st_mode,leaf.st_uid,leaf.st_gid)!=(info.st_mode,info.st_uid,info.st_gid)
            or info.st_uid!=os.geteuid() or stat.S_IMODE(info.st_mode)!=0o700):
        raise RuntimeError("private Swift cache directory identity or permissions changed")
    return info


@contextmanager
def private_cache():
    # Neither the host-private guard nor its untrusted cache is inside any
    # recursively-cleaned SDK/installer/hosted temporary directory. The
    # guard itself is NEVER bound into bwrap: even while the compiler chmods
    # its inner writable cache, other host users cannot traverse the 0700
    # guard. Only the compiler's inner mount is exposed.
    parent=open_cache_parent()
    try:
        name="oms-swift-module-cache-"+secrets.token_hex(16)
        os.mkdir(name,0o700,dir_fd=parent)
        guard_path=CACHE_PARENT/name
        guard=os.open(name,DIR_FLAGS,dir_fd=parent)
        try:
            guard_info=check_private_dir(parent,name,guard)
            leaf="module-output"
            os.mkdir(leaf,0o700,dir_fd=guard)
            cache=guard_path/leaf
            held=os.open(leaf,DIR_FLAGS,dir_fd=guard)
            try:
                info=check_private_dir(guard,leaf,held)
                def verify():
                    check_cache_parent(parent)
                    check_private_dir(parent,name,guard)
                    check_private_dir(guard,leaf,held)
                    if (identity(guard_path.lstat())!=identity(guard_info)
                            or identity(cache.lstat())!=identity(info)):
                        raise RuntimeError("private Swift cache name changed")
                try:
                    verify()
                    yield cache,held,verify
                    # Any unexpected host-side guard alteration is a failure,
                    # even if the compiler's module otherwise passed.
                    check_private_dir(parent,name,guard)
                finally:
                    # On any refusal the host-owned outer guard remains; no
                    # generic recursive cleanup can reach the residual cache.
                    check_private_dir(parent,name,guard)
                    clear_cache(held)
                    check_private_dir(guard,leaf,held)
                    os.rmdir(leaf,dir_fd=guard)
                    check_private_dir(parent,name,guard)
                    os.rmdir(name,dir_fd=parent)
                    # A changed physical/private-host precondition must not
                    # become a successful package after owned cleanup.
                    check_cache_parent(parent)
            finally:
                os.close(held)
        finally:
            os.close(guard)
    finally:
        os.close(parent)


def publish_pcm(stage,data):
    # Nothing is published until capture, complete cache admission and cache
    # cleanup succeeded. Link a fully written private file atomically without
    # replacing any pre-existing name; never leave a partial PCM.
    if not 0<len(data)<=MAX_PCM:
        raise ValueError("did not produce one bounded SwiftShims module")
    target=stage/"SwiftShims.pcm"
    fd,name=tempfile.mkstemp(prefix=".oms-shims-",dir=stage)
    temporary=Path(name)
    linked=False
    temporary_present=True
    try:
        with os.fdopen(fd,"wb") as out:
            written_info=os.fstat(out.fileno())
            if out.write(data)!=len(data):
                raise RuntimeError("short SwiftShims module write")
            out.flush()
            os.fsync(out.fileno())
        os.link(temporary,target,follow_symlinks=False)
        linked=True
        if identity(target.lstat())!=identity(written_info):
            raise ValueError("SwiftShims publication identity changed")
        temporary.unlink()
        temporary_present=False
        installed=target.lstat()
        if identity(installed)!=identity(written_info) or installed.st_nlink!=1 or installed.st_size!=len(data):
            raise ValueError("SwiftShims publication identity or length changed")
        print(f"{PROOF.decode()} Verified one {len(data)}-byte SwiftShims PCM.",flush=True)
    except BaseException:
        if linked:
            try:
                if identity(target.lstat())==identity(written_info):
                    target.unlink()
            except FileNotFoundError:
                pass
        raise
    finally:
        # Once the temporary name has been removed, no extra filesystem
        # operation may fail after the verified success record.
        if temporary_present:
            temporary.unlink(missing_ok=True)


def prepare_shims(stage, tools, inc, env):
    # Fixed trusted input only. Bootstrap is not stored in the shipping pack. SourceKit cannot see a host project.
    probe=tools/"stage-stdlib"
    subprocess.run(["/usr/bin/cc","-std=gnu11","-O2","-Wall","-Werror","-DOMS_PROVISION_SWIFT_SHIMS","-I"+str(inc),
        "-I"+str(HERE),str(HERE/"bridge.c"),"-x","c",str(HERE/"provision_main.inc"),"-x","none","-ldl","-o",probe],env=env,check=True)
    required=expected_files();libs={Path(n).name:n for n in required if ".so" in Path(n).name}
    files={PREFIX+"/"+n:str(stage/n) for n in required if n!="SwiftShims.pcm"};files["/oms-pack-bootstrap"]=str(probe)
    sysdirs=("/usr/lib/x86_64-linux-gnu","/lib/x86_64-linux-gnu","/lib64","/usr/lib64")
    images=[str(probe)]+[str(stage/n) for n in libs.values()];seen=set()
    while images:
        f=images.pop()
        if f in seen:continue
        seen.add(f)
        for name in re.findall(r"\(NEEDED\).*?\[(.*?)\]",subprocess.check_output(["/usr/bin/readelf","-d",f],env=env,text=True)):
            if not re.fullmatch(r"(?:lib|ld-)[a-zA-Z0-9._+-]+\.so(?:\.[.0-9]+)?",name):raise ValueError("nonliteral image "+name)
            if name in libs:continue
            src=next((Path(d)/name for d in sysdirs if (Path(d)/name).is_file()),None)
            if not src:raise ValueError("missing compiler runtime "+name)
            files[str(src)]=str(src.resolve());images.append(str(src.resolve()))
    linker="/lib64/ld-linux-x86-64.so.2";files[linker]=str(Path(linker).resolve(strict=True))
    # The same vendor-profiled namespace launcher and mandatory socket denial
    # as runtime diagnostics. Only the temporary compiler module cache is
    # writable; the bootstrap proves those restrictions before SourceKit runs.
    try:
        with private_cache() as (cache,held,verify):
            run_confined(files,cache,env)
            verify()
            data=read_pcm(held)
        publish_pcm(stage,data)
    except OSError:
        raise RuntimeError("private Swift module cache or publication I/O failed") from None

def build(stage, work, archive, go):
    stage.mkdir(parents=True,exist_ok=False); inc=work/"include"; extract(archive,stage,inc)
    # The local module replacement points at the sibling OMS peer, never an external Go dependency.
    go=selected_go(go);env=build_env(work/"child-env",go=go)
    env.update(CGO_ENABLED="1",CGO_CFLAGS="-I"+str(inc))
    subprocess.run([go,"build","-mod=readonly","-trimpath","-buildvcs=false","-o",stage/"oms-sourcekit","."],
        cwd=HERE,env=env,check=True)
    prepare_shims(stage,work,inc,env)
