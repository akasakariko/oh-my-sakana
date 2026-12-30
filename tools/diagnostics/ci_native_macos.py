#!/usr/bin/env python3
"""Prepare real default-discovered diagnostic packages in a new disposable hosted macOS arm64 VM.
The test process is unprivileged. Only fixed stock mkdir/dd/chmod/mv commands run
as root, and dd gets only data from the validated descriptor on stdin. The fresh
root-owned staging tree is not discoverable by OMS until every object is verified.
This is not an OMS installation path, local-machine setup script, or system permission repair.
"""
from contextlib import ExitStack
from dataclasses import dataclass
from functools import lru_cache
import ctypes
import json
import os
from pathlib import Path
import platform
import stat
import struct
import subprocess
import sys
import tempfile

import ci_native_lsp as common
import prepare_rust_web_go_ci as rwg
from provision_crps_fixture import plan
from ci_build_env import build_env

HERE=Path(__file__).resolve().parent
PREFIX=Path("/opt/oms/diagnostics")
LIB_INPROC="usr/lib/sourcekitdInProc.framework/Versions/A/sourcekitdInProc"
STAGING=PREFIX.parent/".diagnostics-ci-staging"
SUDO=("/usr/bin/sudo","-n")
SYSTEM_ENV={"PATH":"/usr/bin:/bin:/usr/sbin:/sbin","LC_ALL":"C"}
UF_HIDDEN=0x00008000  # Apple XNU sys/stat.h: presentation-only BSD flag


def check_host():
    flags={"GITHUB_ACTIONS":"true","CI":"true","OMS_CI_RUNNER_ENVIRONMENT":"github-hosted",
           "RUNNER_OS":"macOS","RUNNER_ARCH":"ARM64"}
    if (any(os.environ.get(k)!=v for k,v in flags.items()) or sys.platform!="darwin"
            or platform.machine()!="arm64" or os.geteuid()==0):
        raise RuntimeError("requires an unprivileged disposable GitHub-hosted Apple Silicon macOS VM")


def expected_families():
    lines=(HERE/"swift/macos-arm64.files").read_text().splitlines()
    if len(lines)!=47 or lines!=sorted(set(lines)) or LIB_INPROC not in lines or "SwiftShims.pcm" not in lines:
        raise ValueError("incorrect fixed arm64 InProc Swift inventory")
    jdk={str(n).removesuffix(".so")+".dylib" if n.endswith(".so") else n for n in common.JDK_RESOURCES}
    jvm= (common.JVM | {f"{l}/1/{n}" for l in ("java","kotlin") for n in jdk}
          | {"kotlin/1/"+n for n in common.KOTLIN_RESOURCES}
          | {"swift/1/"+common.check_relative(n) for n in lines})
    families={"crps":set(common.CRPS.values()),"rwg":common.expected_rwg(),"jvm":jvm}
    if len(jvm)!=79 or len(families["rwg"])!=122 or len(families["crps"])!=3:
        raise ValueError("unexpected fixed macOS package cardinality")
    return families


def download(url, dest, env):
    # The official digests are rechecked by the receiving packager. No
    # curl configuration, cookies, proxy credentials or ambient PATH.
    subprocess.run(["/usr/bin/curl","--disable","--fail","--silent","--show-error","--location",
                    "--proto","=https","--proto-redir","=https","--retry","2","--connect-timeout","20",
                    "--max-time","300","--max-filesize",str(160*1024*1024),"--output",dest,url],
                   check=True,env=env)


def stage_rwg(work,env):
    incoming=work/"rwg-archives";incoming.mkdir(mode=0o700)
    for name in rwg.PEERS:
        record=json.loads((HERE/name/"artifacts.json").read_text())["darwin-arm64"]
        # Reuse the RWG fetcher's existing official HTTPS-host/redirect
        # allowlist, but in the explicitly clean build process.
        subprocess.run([sys.executable,"-B","-c",
                        "from pathlib import Path; import sys; from prepare_rust_web_go_ci import fetch; "
                        "fetch(sys.argv[1],Path(sys.argv[2]))",
                        record["url"],str(incoming/(name+".pkg"))],cwd=HERE,env=env,check=True)
    subprocess.run([sys.executable,"-B",HERE/"prepare_rust_web_go_ci.py","--stage",work/"rwg",
                    "--input-dir",incoming],check=True,env=env)
    digest=json.loads((HERE/"go/artifacts.json").read_text())["darwin-arm64"]["sha256"]
    return rwg.unpack_sdk(incoming/"go.pkg",digest,work/"locked-go-sdk")


def stage_crps(work,go,env):
    items=plan("macos-aarch64")
    incoming=work/"incoming";incoming.mkdir(mode=0o700)
    for item in items.values():
        download(item["url"],incoming/item["filename"],env)
    flat=work/"verified-native"
    subprocess.run([sys.executable,"-B",HERE/"provision_crps_fixture.py","stage","macos-aarch64",
                    "--archives",incoming,"--out",flat,"--go",go],check=True,env=env)
    for source,rel in common.CRPS.items():
        dst=work/"crps/opt/oms/diagnostics"/rel;dst.parent.mkdir(parents=True);(flat/source).rename(dst)


# Apple XNU sys/{mount,attr,stat,unistd,xattr}.h, 64-bit arm64 ABI. Keep this
# descriptor-bound check in step with core/src/pathutils/checked_access/macos.rs.
class DarwinStatFS(ctypes.Structure):
    _fields_=[("block_size",ctypes.c_uint32),("io_size",ctypes.c_int32),
              ("counts",ctypes.c_uint64*5),("fsid",ctypes.c_int32*2),
              ("owner",ctypes.c_uint32),("type",ctypes.c_uint32),("flags",ctypes.c_uint32),
              ("subtype",ctypes.c_uint32),("name",ctypes.c_char*16),
              ("mount",ctypes.c_char*1024),("source",ctypes.c_char*1024),
              ("reserved",ctypes.c_uint32*8)]


class AttrList(ctypes.Structure):
    _fields_=[("bitmapcount",ctypes.c_uint16),("reserved",ctypes.c_uint16),
              ("commonattr",ctypes.c_uint32),("volattr",ctypes.c_uint32),
              ("dirattr",ctypes.c_uint32),("fileattr",ctypes.c_uint32),
              ("forkattr",ctypes.c_uint32)]


@lru_cache(maxsize=1)
def darwin_lib():
    if sys.platform!="darwin" or platform.machine()!="arm64":
        raise RuntimeError("native Apple Silicon metadata checks cannot be emulated")
    if ctypes.sizeof(DarwinStatFS)!=2168 or DarwinStatFS.flags.offset!=64 or ctypes.sizeof(AttrList)!=24:
        raise RuntimeError("unexpected Darwin metadata ABI")
    lib=ctypes.CDLL("/usr/lib/libSystem.B.dylib",use_errno=True)
    lib.fstatfs.argtypes=(ctypes.c_int,ctypes.POINTER(DarwinStatFS))
    lib.fstatfs.restype=ctypes.c_int
    lib.fpathconf.argtypes=(ctypes.c_int,ctypes.c_int)
    lib.fpathconf.restype=ctypes.c_long
    lib.fgetattrlist.argtypes=(ctypes.c_int,ctypes.POINTER(AttrList),ctypes.c_void_p,ctypes.c_size_t,ctypes.c_ulong)
    lib.fgetattrlist.restype=ctypes.c_int
    lib.flistxattr.argtypes=(ctypes.c_int,ctypes.c_void_p,ctypes.c_size_t,ctypes.c_int)
    lib.flistxattr.restype=ctypes.c_ssize_t
    return lib


def decode_metadata(raw,st,listed):
    # getattrlist attributes use four-byte alignment. Only the empty ACL
    # reference is examined; no ACL data, xattr names or contents are read.
    head=struct.Struct("=IIIIiI")
    length,owner,group,flags,offset,acl_size=head.unpack_from(raw)
    if (owner,group,flags)!=(st.st_uid,st.st_gid,st.st_flags):
        raise RuntimeError("inconsistent descriptor-bound ownership or flags")
    if acl_size:
        return True,True,flags
    if length!=len(raw) or offset!=len(raw)-16:
        raise RuntimeError("incomplete ACL or extended metadata evidence")
    resource=struct.unpack_from("=q",raw,head.size)[0] if stat.S_ISREG(st.st_mode) else 0
    extended=struct.unpack_from("=Q",raw,len(raw)-8)[0]
    # EF_NO_XATTRS provides positive evidence that even hidden attrs are
    # absent; a zero-length visible-name list alone does not.
    return False,bool(listed or resource or not (extended&0x2)),flags


def native_metadata(fd):
    lib=darwin_lib();st=os.fstat(fd);volume=DarwinStatFS()
    if lib.fstatfs(fd,ctypes.byref(volume))!=0:
        raise OSError(ctypes.get_errno(),"indeterminate filesystem ownership")
    if (not (volume.flags&0x1000) or volume.flags&0x200000  # MNT_LOCAL, MNT_IGNORE_OWNERSHIP
            or lib.fpathconf(fd,13)!=1 or lib.fpathconf(fd,14)!=0):
        raise RuntimeError("cannot prove local filesystem ownership and ACL enforcement")
    listed=lib.flistxattr(fd,None,0,0x20)  # XATTR_SHOWCOMPRESSION
    if listed<0:
        raise OSError(ctypes.get_errno(),"indeterminate native extended attributes")
    # Require all attribute bits, not an opportunistic returned-attrs mask.
    # XNU represents absent ACLs by an empty attrreference on supported
    # volumes. A populated value, missing record, or any syscall error fails
    # closed; ENOENT from acl_get_fd_np is not positive absence evidence.
    file_bits=0x1000 if stat.S_ISREG(st.st_mode) else 0  # ATTR_FILE_RSRCLENGTH
    request=AttrList(5,0,0x008000|0x010000|0x040000|0x400000,0,0,file_bits,0x200)
    size=40 if file_bits else 32
    raw=ctypes.create_string_buffer(size)
    # FSOPT_REPORT_FULLSIZE | FSOPT_ATTR_CMN_EXTENDED
    if lib.fgetattrlist(fd,ctypes.byref(request),raw,size,0x24)!=0:
        raise OSError(ctypes.get_errno(),"indeterminate native ACL or file flags")
    return decode_metadata(raw.raw,st,listed)


def require_clean_metadata(fd,rel,*,existing_ancestor=False):
    before=stamp(os.fstat(fd))
    acl,xattrs,flags=native_metadata(fd)
    if before!=stamp(os.fstat(fd)):
        raise RuntimeError("metadata changed during verification: "+str(rel))
    # The pre-existing sealed OS root can have Apple platform flags/xattrs.
    # The literal pre-existing /opt may carry the historical presentation-only
    # UF_HIDDEN flag. Never extend this exception to another ancestor, the
    # staging tree, a new directory, or any file; no ACL or xattr exemption
    # for /opt and no modification of its flags or permissions.
    sealed_root=existing_ancestor and rel==Path("/")
    allowed_flags=UF_HIDDEN if existing_ancestor and rel==Path("/opt") else 0
    if acl or (not sealed_root and (xattrs or (flags&~allowed_flags))):
        raise RuntimeError("unexpected ACL, extended attributes or flags: "+str(rel))


def stamp(st):
    return (st.st_dev,st.st_ino,st.st_mode,st.st_uid,st.st_gid,st.st_nlink,st.st_size,st.st_ctime_ns,getattr(st,"st_flags",None),st.st_mtime_ns)


def verify_source(st,rel):
    mode=stat.S_IMODE(st.st_mode)
    if (not stat.S_ISREG(st.st_mode) or st.st_nlink!=1 or st.st_uid!=os.geteuid() or mode & 0o7022
            or bool(mode&0o111)!=(rel in common.EXECUTABLES) or not 0<=st.st_size<=1024**3
            or (st.st_size==0)!=(rel==common.MARKER)):
        raise ValueError("wrong ownership, mode, type, link count or size in staging: "+rel)


def check_source_dir(fd):
    st=os.fstat(fd)
    if not stat.S_ISDIR(st.st_mode) or st.st_uid!=os.geteuid() or stat.S_IMODE(st.st_mode)&0o7022:
        raise RuntimeError("staging requires privately controlled ordinary directories")
    require_clean_metadata(fd,"source directory")


@dataclass
class Held:
    stream: object
    ident: tuple
    checksum: bytes


def capture(work,families,stack):
    listed=common.inventory(work,families)
    rootfd=os.open(work,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
    try:
        check_source_dir(rootfd);result={};total=0
        for family,wanted in families.items():
            for rel in sorted(wanted):
                # Never follow an ancestor symlink between the inventory scan and open. At most one
                # temporary directory FD is retained in addition to the final regular FD per member.
                path=listed[rel]
                actual=path.relative_to(work).parts
                expected=(family,"opt","oms","diagnostics",*Path(common.check_relative(rel)).parts)
                if actual!=expected:raise RuntimeError("inventory path mismatch: "+rel)
                parent=os.dup(rootfd)
                try:
                    for piece in actual[:-1]:
                        nextfd=os.open(piece,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW,dir_fd=parent)
                        os.close(parent);parent=nextfd;check_source_dir(parent)
                    before=os.stat(actual[-1],dir_fd=parent,follow_symlinks=False)
                    verify_source(before,rel)
                    fd=os.open(actual[-1],os.O_RDONLY|os.O_NONBLOCK|os.O_NOFOLLOW,dir_fd=parent)
                    stream=stack.enter_context(os.fdopen(fd,"rb",buffering=0))
                    now=os.fstat(fd);verify_source(now,rel)
                    require_clean_metadata(fd,rel)
                    if stamp(now)!=stamp(before):raise ValueError("staging changed while opening: "+rel)
                    total+=now.st_size
                    if total>4*1024**3:raise ValueError("oversize macOS runtime")
                    digest=common.digest(stream,now.st_size);stream.seek(0)
                    if stamp(os.fstat(fd))!=stamp(now):raise ValueError("staging changed while hashing: "+rel)
                    result[rel]=Held(stream,stamp(now),digest)
                finally:os.close(parent)
        return result
    finally:os.close(rootfd)


def mode_for(rel):
    return 0o555 if rel in common.EXECUTABLES else 0o444


def system_directory(path,*,new=False):
    before=path.lstat()
    if (not stat.S_ISDIR(before.st_mode) or before.st_uid!=0 or before.st_gid!=0
            or stat.S_IMODE(before.st_mode)&0o7022 or os.access(path,os.W_OK)):
        raise RuntimeError("unsafe root-controlled ancestor: "+str(path))
    fd=os.open(path,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
    try:
        current=os.fstat(fd)
        if stamp(current)!=stamp(before) or (new and stat.S_IMODE(current.st_mode)!=0o755):
            raise RuntimeError("unexpected root directory metadata: "+str(path))
        require_clean_metadata(fd,path,existing_ancestor=not new)
        if stamp(os.fstat(fd))!=stamp(current):
            raise RuntimeError("root directory metadata changed: "+str(path))
        return current
    finally:os.close(fd)


def fresh_prefix():
    # No repairs to system ancestors, nor reuse of an old staging tree.
    for path in (Path("/"),Path("/opt")):
        system_directory(path)
    if os.path.lexists(PREFIX.parent):
        system_directory(PREFIX.parent)
    if os.path.lexists(PREFIX) or os.path.lexists(STAGING):
        raise RuntimeError("refusing to overwrite an installed diagnostic runtime or old stage")


def system_run(command,*,stdin=subprocess.DEVNULL):
    subprocess.run([*SUDO,*command],cwd="/",env=SYSTEM_ENV,stdin=stdin,check=True)


def new_directory(path):
    if os.path.lexists(path):
        raise RuntimeError("unexpected existing directory: "+str(path))
    # mkdir without -p must create a genuinely new directory. Parents are
    # already root-controlled and checked for ACLs. No source metadata.
    system_run(("/bin/mkdir","-m","0755",path))
    return system_directory(path,new=True)


def copy_data_command(path,size):
    # BSD dd's count=0 creates an empty data fork. Full-block input also
    # handles a sudo policy which pumps stdin through a short-read pipe.
    return ("/bin/dd","bs=1048576","iflag=fullblock","count="+str((size+1048575)//1048576),
            "of="+str(path))


def verify_installed(path,rel,h):
    mode=mode_for(rel)
    before=path.lstat()
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
    with os.fdopen(fd,"rb",buffering=0) as installed:
        back=os.fstat(fd)
        if (stamp(back)!=stamp(before) or not stat.S_ISREG(back.st_mode)
                or back.st_uid!=0 or back.st_gid!=0 or back.st_nlink!=1
                or stat.S_IMODE(back.st_mode)!=mode or back.st_size!=h.ident[6]
                or os.access(path,os.W_OK)):
            raise RuntimeError("installed file type, size or permissions differ: "+rel)
        require_clean_metadata(fd,path)
        if common.digest(installed,back.st_size)!=h.checksum or stamp(os.fstat(fd))!=stamp(back):
            raise RuntimeError("installed bytes or metadata differ: "+rel)


def verify_tree(root,held):
    dirs={str(p) for rel in held for p in Path(rel).parents}
    seen_dirs=set();seen=set()
    for base,subdirs,files in os.walk(root,followlinks=False):
        base=Path(base)
        system_directory(base,new=True)
        seen_dirs.add(str(base.relative_to(root)))
        for child in subdirs:
            name=str((base/child).relative_to(root))
            if name not in dirs:
                raise RuntimeError("unexpected installed directory: "+name)
            system_directory(base/child,new=True)
        for child in files:
            path=base/child;rel=str(path.relative_to(root))
            if rel not in held:
                raise RuntimeError("unexpected installed file: "+rel)
            verify_installed(path,rel,held[rel]);seen.add(rel)
    if seen!=set(held) or seen_dirs!=dirs:
        raise RuntimeError("missing installed files or directories")


def deploy(held,families):
    check_host();fresh_prefix()
    if set(held)!=set().union(*families.values()):raise ValueError("wrong installed inventory")
    # Recheck every source before the first privileged operation. Metadata
    # cannot cross the copy even if changed subsequently: dd uses the data
    # fork, not BSD install/copyfile's xattrs, ACLs, resource forks or flags.
    for rel,h in held.items():
        if stamp(os.fstat(h.stream.fileno()))!=h.ident or h.stream.tell()!=0:
            raise RuntimeError("changed staged descriptor: "+rel)
        require_clean_metadata(h.stream.fileno(),rel)
    if not os.path.lexists(PREFIX.parent):
        new_directory(PREFIX.parent)
    parent=system_directory(PREFIX.parent)
    initial=new_directory(STAGING)
    if initial.st_dev!=parent.st_dev:
        raise RuntimeError("staging is not on the final destination filesystem")
    created={STAGING}
    for rel,h in sorted(held.items()):
        dst=STAGING/common.check_relative(rel)
        for directory in reversed(dst.parents):
            if directory in STAGING.parents or directory in created:continue
            new_directory(directory);created.add(directory)
        if os.path.lexists(dst):
            raise RuntimeError("refusing to replace system file: "+rel)
        if stamp(os.fstat(h.stream.fileno()))!=h.ident or h.stream.tell()!=0:
            raise RuntimeError("changed staged descriptor: "+rel)
        require_clean_metadata(h.stream.fileno(),rel)
        # Darwin dd opens its output only under a newly created, immutable-to-the-
        # runner directory. It reads stdin itself (no /dev/fd reopen or source
        # path). The byte-only copy cannot preserve privilege-bearing metadata.
        # Bound the copy if the unprivileged source changes length.
        system_run(copy_data_command(dst,h.ident[6]),stdin=h.stream)
        before=dst.lstat()
        if (not stat.S_ISREG(before.st_mode) or before.st_uid!=0 or before.st_gid!=0
                or before.st_nlink!=1 or stat.S_IMODE(before.st_mode)&0o7133
                or before.st_size!=h.ident[6] or os.access(dst,os.W_OK)):
            raise RuntimeError("unsafe data-copy output: "+rel)
        fd=os.open(dst,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
        try:
            if stamp(os.fstat(fd))!=stamp(before):
                raise RuntimeError("new data-copy output changed: "+rel)
            require_clean_metadata(fd,dst)
        finally:os.close(fd)
        system_run(("/bin/chmod",f"{mode_for(rel):04o}",dst))
        verify_installed(dst,rel,h)
        if stamp(os.fstat(h.stream.fileno()))!=h.ident:
            raise RuntimeError("staging changed during install: "+rel)
        require_clean_metadata(h.stream.fileno(),rel)
    # Nothing in the compiler discovery location until every member and every
    # ancestor has been independently verified. A failed test leaves only an
    # undiscoverable tree on the disposable VM. Never overwrite or repair it.
    verify_tree(STAGING,held)
    for path in (Path("/"),Path("/opt"),PREFIX.parent):
        system_directory(path)
    staged=system_directory(STAGING,new=True)
    if (staged.st_dev,staged.st_ino)!=(initial.st_dev,initial.st_ino) or os.path.lexists(PREFIX):
        raise RuntimeError("unexpected final publication target")
    system_run(("/bin/mv","-n",STAGING,PREFIX))
    final=system_directory(PREFIX,new=True)
    if os.path.lexists(STAGING) or (final.st_dev,final.st_ino)!=(staged.st_dev,staged.st_ino):
        raise RuntimeError("runtime was not atomically renamed into a new destination")
    verify_tree(PREFIX,held)
    print(f"macOS arm64: verified and read back {len(held)} new immutable data-only package files",flush=True)


def main():
    check_host();fresh_prefix();families=expected_families()
    with tempfile.TemporaryDirectory(prefix="oms-macos-native-",dir=os.environ["RUNNER_TEMP"]) as t:
        work=Path(t);env=build_env(work/"child-env",hosted=True)
        go=stage_rwg(work,env)
        compiler_env=build_env(work/"compiler-env",hosted=True,go=go)
        stage_crps(work,go,compiler_env)
        subprocess.run([sys.executable,"-B",HERE/"prepare_jvm_dotnet_swift_ci.py","--stage",work/"jvm","--go",go],check=True,env=compiler_env)
        with ExitStack() as stack:
            held=capture(work,families,stack)
            deploy(held,families)

if __name__=="__main__":main()
