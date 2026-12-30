#!/usr/bin/env python3
"""Build the fixed normal-install OMS macOS bootstrap or one static peer.

No custom DSO pairing or library-validation exception. First-party compiler
code is part of the same signed executable, not invoked before C main seals.
The normal administrator package owns delivery. No installation, project
input, local PATH/SDKROOT/DYLD setting, sudo, signing credential or update hook.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import plistlib
import stat
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ENV = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL": "C"}
LANES = {"rust-analyzer", "ty", "typescript", "go", "java", "csharp", "kotlin",
         "swift", "mago", "prism", "shuck", "probe-static"}
# Fixed reviewed Apple linker arguments only. Unused dylibs are stripped;
# final pre-main imports must still pass the considerably smaller allowlist.
LINK = ["-liconv","-lc++","-lz","-framework","Security","-framework","CoreFoundation","-framework","CoreServices"]

def root_tool(path):
    actual = path.resolve(strict=True)
    for part in (actual, *actual.parents):
        m = part.lstat()
        if m.st_uid != 0 or stat.S_IMODE(m.st_mode) & 0o022 or os.access(part, os.W_OK):
            raise RuntimeError("untrusted native build tool")
    if not actual.is_file():
        raise RuntimeError("missing native build tool")
    return actual

def toolchain():
    clt = Path("/Library/Developer/CommandLineTools")
    xcode = Path("/Applications/Xcode.app/Contents/Developer")
    choices = (
        (clt/"usr/bin", clt/"SDKs"),
        (xcode/"Toolchains/XcodeDefault.xctoolchain/usr/bin",
         xcode/"Platforms/MacOSX.platform/Developer/SDKs"),
    )
    for bin_dir, sdks in choices:
        if not (bin_dir/"clang").is_file() or not (sdks/"MacOSX.sdk").is_dir():
            continue
        cc = root_tool(bin_dir/"clang")
        sdk = (sdks/"MacOSX.sdk").resolve(strict=True)
        if cc.parent != bin_dir or sdk.parent != sdks or not sdk.name.startswith("MacOSX") or not sdk.name.endswith(".sdk"):
            continue
        for part in (sdk, *sdk.parents):
            m = part.lstat()
            if m.st_uid != 0 or stat.S_IMODE(m.st_mode) & 0o022 or os.access(part, os.W_OK):
                raise RuntimeError("untrusted Apple SDK")
        return cc, sdk
    raise RuntimeError("fixed Apple CLT or Xcode toolchain unavailable")

def run(command, *, cwd, capture=False):
    return subprocess.run(command, cwd=cwd, env=ENV, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                          stderr=subprocess.PIPE if capture else subprocess.DEVNULL,
                          check=True, timeout=180)

def verify_signature(path, *, cwd):
    signer = root_tool(Path("/usr/bin/codesign"))
    run([signer, "--verify", "--strict", path], cwd=cwd)
    info = run([signer, "--display", "--verbose=4", path], cwd=cwd, capture=True).stderr
    if b"runtime" not in info:
        raise RuntimeError("unexpected build signing policy")
    ent = run([signer, "--display", "--entitlements", ":-", path], cwd=cwd, capture=True).stdout
    if ent.strip() and plistlib.loads(ent) != {}:
        raise RuntimeError("unexpected build entitlements")

def build(arch, target, lane=None, archive=None):
    if sys.platform != "darwin" or os.geteuid() == 0:
        raise RuntimeError("requires unprivileged native Apple build environment")
    if arch not in {"arm64", "x86_64"} or (lane is None) != (archive is None) or (lane is not None and lane not in LANES):
        raise RuntimeError("unsupported fixed build mode")
    if archive is not None:
        # Only the packaging pipeline supplies its independently verified
        # static archive. It is an inert link input, not executed by builder.
        if not archive.is_absolute() or archive.resolve(strict=True) != archive:
            raise RuntimeError("invalid static archive path")
        m=archive.lstat()
        if not stat.S_ISREG(m.st_mode) or m.st_nlink!=1 or not 0<m.st_size<=2*1024**3:
            raise RuntimeError("invalid static archive")
    target = target.absolute()
    if os.path.lexists(target) or target.parent.resolve(strict=True) != target.parent:
        raise RuntimeError("destination must be a fresh ordinary directory")
    target.mkdir(mode=0o700)
    cc, sdk = toolchain()
    flags = [cc, "--no-default-config", "-isysroot", sdk, "-arch", arch, "-std=c11",
             "-fno-modules", "-Wall", "-Wextra", "-Werror", "-O2", "-fvisibility=hidden",
             "-Wl,-dead_strip", "-Wl,-dead_strip_dylibs"]
    if archive is None:
        path=target/"oms-sealed-lsp"
        run([*flags, HERE/"bootstrap.c", HERE/"ports.c", HERE/"json.c",
             HERE/"cindex_peer.c", "-o", path], cwd=target)
    else:
        path=target/"oms-sealed-peer"
        run([*flags, f'-DOMS_STATIC_PEER_LANE="{lane}"', HERE/"bootstrap.c", HERE/"ports.c",
             archive, *LINK, "-o", path], cwd=target)
    signer = root_tool(Path("/usr/bin/codesign"))
    # A normal hardened signature on the SINGLE executable image; no
    # external custom image pairing. Actual live validation is checked by OMS.
    run([signer, "--force", "--sign", "-", "--options", "runtime", path], cwd=target)
    spec=importlib.util.spec_from_file_location("oms_macho_audit", HERE/"macho_audit.py")
    audit=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(audit)
    if not audit.audit(path, arch, archive is not None):
        raise RuntimeError("pre-main image audit refused")
    verify_signature(path, cwd=target)
    path.chmod(0o555)
    verify_signature(path, cwd=target)
    meta = path.lstat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or meta.st_uid != os.geteuid() or stat.S_IMODE(meta.st_mode) != 0o555:
        raise RuntimeError("unexpected built file metadata")
    if {p.name for p in target.iterdir()} != {path.name}:
        raise RuntimeError("unexpected built inventory")

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--arch", choices=("arm64", "x86_64"), required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--peer-lane", choices=sorted(LANES))
    parser.add_argument("--archive", type=Path)
    args = parser.parse_args()
    try:
        build(args.arch,args.out,args.peer_lane,args.archive)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError, plistlib.InvalidFileException):
        print("sealed-executable-build:fail", file=sys.stderr)
        return 1
    print("sealed-executable-build:pass")
    return 0

if __name__ == "__main__":
    sys.exit(main())
