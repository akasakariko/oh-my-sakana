"""Unprivileged Apple Silicon staging of the signed swift.org release, not an installer.
No Apple SDK, Xcode bundle, project, XPC service or vendor install script goes into the pack.
"""
from __future__ import annotations

import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.request

HERE = Path(__file__).resolve().parent
sys.path.insert(0,str(HERE.parent))
from ci_build_env import build_env, selected_go
PREFIX = "/opt/oms/diagnostics/swift/1"
URL = "https://download.swift.org/swift-6.2.2-release/xcode/swift-6.2.2-RELEASE/swift-6.2.2-RELEASE-osx.pkg"
SIZE = 1_726_473_915
CATALOG_SIZE = 4507
CATALOG_SHA256 = "e8f2534cb046bfe9867b7fa47675f4182ee4f2633af5c4548876ef0590427b8d"
# The exact signed XAR catalog above records these coordinates and publisher content checksum.
PAYLOAD_OFFSET, PAYLOAD_SIZE = 338_131, 1_726_133_888
PAYLOAD_SHA1 = "c598228f5eaa7897a9951510bdc2b925e468140e"
SIGNER = "Developer ID Installer: Swift Open Source (V9AUD2URP3)"
FRAMEWORK = "usr/lib/sourcekitdInProc.framework/Versions/A/sourcekitdInProc"
HEADER = "usr/lib/sourcekitdInProc.framework/Versions/A/Headers/sourcekitd.h"


def checked_package(cache,env):
    pkg = cache / URL.rsplit("/", 1)[1]
    if not pkg.exists():
        # Unique to this invocation; never remove a concurrent/retry download in a shared build cache.
        with tempfile.NamedTemporaryFile(prefix=pkg.name+".",dir=cache,delete=False) as f:
            part=Path(f.name)
        try:
            with urllib.request.urlopen(URL, timeout=180) as src, part.open("wb") as out:
                n = 0
                while chunk := src.read(1024*1024):
                    n += len(chunk)
                    if n > SIZE:
                        raise ValueError("oversize Swift package")
                    out.write(chunk)
                if n != SIZE:
                    raise ValueError("incomplete Swift package")
            part.replace(pkg)
        finally:
            part.unlink(missing_ok=True)
    if pkg.is_symlink() or not pkg.is_file() or pkg.stat().st_size != SIZE:
        raise ValueError("wrong package length or type")
    # Use Apple's normal trust evaluation. No installer, scripts, sudo or keychain changes.
    signature = subprocess.run(["/usr/sbin/pkgutil", "--check-signature", pkg], check=True,
                               capture_output=True, text=True, env=env)
    if not re.search(r"(?m)^\s*1\.\s+" + re.escape(SIGNER) + r"\s*$", signature.stdout):
        raise ValueError("not signed by the Swift Open Source installer identity")
    with pkg.open("rb") as raw:
        if hashlib.sha256(raw.read(CATALOG_SIZE)).hexdigest() != CATALOG_SHA256:
            raise ValueError("not the pinned signed Swift 6.2.2 XAR catalog")
        raw.seek(PAYLOAD_OFFSET)
        sha = hashlib.sha1()  # XAR publisher field, in addition to native signature & pinned SHA-256 catalog
        left = PAYLOAD_SIZE
        while left:
            b = raw.read(min(left, 1 << 20))
            if not b:
                raise ValueError("truncated Swift payload")
            sha.update(b)
            left -= len(b)
        if sha.hexdigest() != PAYLOAD_SHA1:
            raise ValueError("Swift payload disagrees with its signed catalog")
    return pkg


def expected_files():
    names = (HERE/"macos-arm64.files").read_text().splitlines()
    if len(names) != 47 or len(set(names)) != len(names) or any(
        Path(n).is_absolute() or ".." in Path(n).parts or not n for n in names
    ):
        raise ValueError("invalid Apple Silicon runtime manifest")
    return names


def extract_members(stream, targets):
    """Read the specific release's odc (070707) stream. Never materialize any other member or link."""
    found = set()
    expanded = 0
    for _ in range(70_000):
        h = stream.read(76)
        if len(h) != 76 or h[:6] != b"070707" or any(ch not in b"01234567" for ch in h[6:]):
            raise ValueError("invalid signed Swift cpio header")
        mode = int(h[18:24], 8)
        nlen, size = int(h[59:65], 8), int(h[65:], 8)
        if not 0 < nlen <= 4096 or size > 2**31 or expanded + size > 15*1024**3:
            raise ValueError("unbounded Swift cpio member")
        name = stream.read(nlen)
        if len(name) != nlen or not name.endswith(b"\0") or b"\0" in name[:-1]:
            raise ValueError("malformed Swift member name")
        if name == b"TRAILER!!!\0":
            if size != 0 or found != set(targets):
                raise ValueError("missing signed Swift members: " + repr(sorted(set(targets)-found)))
            return
        rel = name[:-1].decode("utf-8").removeprefix("./")
        out = None
        try:
            if rel in targets:
                if rel in found or not stat.S_ISREG(mode) or not 0 < size < 540*1024**2:
                    raise ValueError("wrong type, duplicate or oversize Swift member: "+rel)
                found.add(rel)
                dest = targets[rel]
                dest.parent.mkdir(parents=True,exist_ok=True)
                out = dest.open("xb")
            expanded += size
            left = size
            while left:
                chunk = stream.read(min(left, 1 << 20))
                if not chunk:
                    raise ValueError("truncated Swift member")
                if out is not None:
                    out.write(chunk)
                left -= len(chunk)
        finally:
            if out is not None:
                out.close()
    raise ValueError("oversize cpio catalog")


def extract(pkg, stage, inc):
    files = {n:stage/n for n in expected_files() if n != "SwiftShims.pcm"}
    files[HEADER] = inc/"sourcekitd/sourcekitd.h"
    with pkg.open("rb") as raw:
        raw.seek(PAYLOAD_OFFSET)
        with gzip.GzipFile(fileobj=raw) as contents:
            extract_members(contents, files)


def check_native_images(stage,env):
    # Packaging-time inspection only. This also avoids accidentally loading a different compiler from
    # Xcode, Homebrew or the user's software when preparing the synthetic module outside OMS.
    images={n for n in expected_files() if n.endswith(".dylib") or n == FRAMEWORK}
    vendors={Path(n).name for n in images}
    shared_swift={"libswiftCore","libswift_Concurrency","libswift_StringProcessing","libswift_RegexParser",
                  "libswiftDispatch","libswiftDarwin","libswiftCoreFoundation","libswiftFoundation",
                  "libswiftObjectiveC","libswiftos","libswiftsimd","libswiftSynchronization","libswiftXPC",
                  "libswiftCxx","libswiftDistributed","libswiftObservation","libswiftSystem",
                  "libswift_Builtin_float","libswift_ConcurrencyShims"}
    for n in expected_files():
        if n != FRAMEWORK and not n.endswith(".dylib"):
            continue
        obj=stage/n
        subprocess.run(["/usr/bin/lipo","-verify_arch","arm64",obj],env=env,check=True)
        deps=subprocess.check_output(["/usr/bin/otool","-arch","arm64","-L",obj],env=env,text=True)
        linked=re.findall(r"^\s+(.+?) \(compatibility version",deps,re.M)
        if not linked:
            raise ValueError("could not verify Mach-O dependencies for "+n)
        for dep in linked:
            if dep.startswith(("/usr/lib/","/System/Library/")) and ".." not in Path(dep).parts:
                continue  # platform dyld shared-cache names do not create extra file grants
            leaf=Path(dep).name
            if dep.startswith("@loader_path/"):
                resolved=os.path.normpath(str(Path(n).parent / dep.removeprefix("@loader_path/")))
                if resolved in images:continue
            if dep == "@rpath/"+FRAMEWORK.removeprefix("usr/lib/"):
                continue
            if dep == "@rpath/"+leaf and (
                    leaf in vendors or (leaf.endswith(".dylib") and leaf[:-6] in shared_swift)):
                continue
            raise ValueError(f"unexpected Mach-O dependency in {n}: {dep}")


def prepare_shims(stage, work, inc, env):
    # The Clang importer serializes the logical header/module-map paths. A compiler-owned VFS
    # fixes them at the final product location while building as an ordinary user with no /opt write.
    overlay = work/"vendor-files.json"
    vendor = [n for n in expected_files() if n != "SwiftShims.pcm"]
    roots = [{"type":"file","name":PREFIX+"/"+n,"external-contents":str(stage/n)} for n in vendor]
    # The fixed file roots synthesize their parent VFS directories before /opt/oms exists.
    overlay.write_text(json.dumps({"version":0,"case-sensitive":"true","use-external-names":False,
                                    "roots":roots}),encoding="utf-8")
    cache = work/"reference-module-output"; cache.mkdir()
    bootstrap = work/"trusted-SwiftShims-bootstrap"
    def cflag(name, path):
        # A preprocessor string literal supplied as one argv element, never interpreted as shell.
        return "-D"+name+"="+json.dumps(str(path))
    subprocess.run(["/usr/bin/cc","-std=gnu11","-O2","-Wall","-Werror","-DOMS_PROVISION_SWIFT_SHIMS",
                    cflag("OMS_PROVISION_LIBRARY",stage/FRAMEWORK),cflag("OMS_PROVISION_OVERLAY",overlay),
                    cflag("OMS_PROVISION_CACHE",cache),"-I"+str(inc),"-I"+str(HERE),HERE/"bridge.c",
                    "-x","c",HERE/"provision_main.inc","-o",bootstrap],env=env,check=True)
    # Known literal good source only. No project name, home, xcrun, toolchain dispatch, environment
    # flags, child programs or network are needed here. Runtime has neither a build overlay nor a cache.
    subprocess.run([bootstrap],cwd=work,env={"HOME":"/__oms_c_lsp_buffers",
                   "XDG_CACHE_HOME":"/__oms_c_lsp_buffers","PATH":""},check=True,timeout=90)
    pcm = list(cache.rglob("SwiftShims-*.pcm"))
    if len(pcm)!=1 or pcm[0].is_symlink() or not pcm[0].is_file() or not 0 < pcm[0].stat().st_size < 2*1024*1024:
        raise ValueError("missing verified SwiftShims module")
    shutil.copyfile(pcm[0],stage/"SwiftShims.pcm")


def build(stage, work, go, cache):
    if platform.system() != "Darwin" or platform.machine() != "arm64" or os.geteuid() == 0:
        raise ValueError("Swift Apple Silicon staging needs a native, unprivileged macOS arm64 host")
    stage.mkdir(parents=True,exist_ok=False)
    inc=work/"include"
    go=selected_go(go);env=build_env(work/"child-env",go=go)
    extract(checked_package(cache,env),stage,inc)
    check_native_images(stage,env)
    # The peer's only Go dependency is OMS's sibling source tree. The build compiler/SDK are not part of
    # its installed runtime; the Swift references checked at runtime are from the signed Swift OSS package.
    env.update(CGO_ENABLED="1",CGO_CFLAGS="-I"+str(inc))
    subprocess.run([go,"build","-mod=readonly","-trimpath","-buildvcs=false","-o",stage/"oms-sourcekit","."],
                   cwd=HERE,env=env,check=True)
    prepare_shims(stage,work,inc,env)
    actual={str(p.relative_to(stage)) for p in stage.rglob("*") if not p.is_dir()}
    if actual != set(expected_files()) | {"oms-sourcekit"} or any(
        (stage/p).is_symlink() or not (stage/p).is_file() or (stage/p).stat().st_nlink != 1 for p in actual
    ):
        raise ValueError("non-manifest runtime output")
