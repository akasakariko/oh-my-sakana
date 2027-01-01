#!/usr/bin/env python3
"""Install fixture packages on a NEW, disposable GitHub-hosted Linux VM only.

There is deliberately no runtime installer, local-machine toggle, optional peer,
tool override or sudo invocation of repository code. Fetch/build as the runner;
the sole root program used below is distro /usr/bin/install. It reads bytes
from an already-open unprivileged fd, not a path picked by a release archive.
"""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import stat
import subprocess
import sys
import tempfile

from provision_crps_fixture import plan
import prepare_rust_web_go_ci as rwg

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
PREFIX = Path("/opt/oms/diagnostics")
MARKER = "rust-analyzer/2026-12-21/standalone/lib.rs"
CRPS = {
    "mago": "mago/1.74.0/mago", "shuck": "shuck/0.2.13/shuck",
    "oms-ruby-prism": "ruby-prism/1.4.0/oms-ruby-prism",
}
RWG = {"ty/1.5.0/bin/ty", "rust-analyzer/2026-12-21/bin/rust-analyzer",
       "typescript/7.1.2/lib/tsc", "oms-go-diagnostics/1/bin/oms-go-diagnostics"}
JVM = {"java/1/oms-javac", "kotlin/1/oms-k2", "csharp/1/oms-roslyn", "swift/1/oms-sourcekit"}
EXECUTABLES = set(CRPS.values()) | RWG | JVM
JDK_RESOURCES = [
    "peer.jar", "gson.jar", "jdk/lib/modules", "jdk/lib/jrt-fs.jar",
    "jdk/conf/security/java.security", "jdk/lib/server/libjvm.so", "jdk/lib/libjava.so",
    "jdk/lib/libjimage.so", "jdk/lib/libverify.so", "jdk/lib/libnio.so",
    "jdk/lib/libnet.so", "jdk/lib/libzip.so",
]
KOTLIN_RESOURCES = ["kotlin-compiler.jar", "kotlin-stdlib.jar",
                    "kotlinx-coroutines-core-jvm.jar", "annotations-13.0.jar"]


def check_host():
    if not (os.getenv("GITHUB_ACTIONS") == "true" and os.getenv("CI") == "true"
            and os.getenv("OMS_CI_RUNNER_ENVIRONMENT") == "github-hosted"
            and os.getenv("RUNNER_OS") == "Linux" and os.getenv("RUNNER_ARCH") == "X64"
            and sys.platform == "linux" and platform.machine() == "x86_64" and os.geteuid() != 0):
        raise RuntimeError("only run this installer unprivileged on a disposable GitHub-hosted Linux X64 runner")


def check_relative(name):
    p = PurePosixPath(name)
    if (not p.parts or p.is_absolute() or str(p) != name or len(p.parts) > 16
            or len(name) > 400 or any(x in (".", "..") or
                not re.fullmatch(r"[a-zA-Z0-9_+][a-zA-Z0-9._+-]{0,140}", x) for x in p.parts)):
        raise ValueError(f"invalid package member: {name!r}")
    return name


def expected_rwg():
    # Reuse the exact TS declarations the product admits; do not install a
    # node_modules tree, arbitrary adjacent files or a full compiler toolchain.
    ts_source = (REPO / "core/src/lsp/adapters/rust_web_go.rs").read_text()
    ts = re.findall(r'^\s*ts_lib!\("(lib(?:[.][a-z0-9-]+)*\.d\.ts)"\),$', ts_source, re.M)
    if len(ts) != 116 or ts != sorted(set(ts)):
        raise ValueError("expected the pinned TS 7.1.2 declaration-file inventory")
    return RWG | {MARKER, "typescript/7.1.2/NOTICE.txt"} | {f"typescript/7.1.2/lib/{s}" for s in ts}


def expected_jvm():
    # This list is produced/reviewed with the pinned official SourceKit package,
    # not discovered by walking the download or the host. The peer is separate.
    swift_files = (HERE / "swift/linux-x86_64.files").read_text().splitlines()
    swift = [check_relative(s) for s in swift_files if s and not s.startswith("#")]
    if not 1 <= len(swift) <= 250 or len(swift) != len(set(swift)) or "oms-sourcekit" in swift:
        raise ValueError("invalid fixed Linux SourceKit runtime manifest")
    return (JVM | {f"{lang}/1/{s}" for lang in ("java", "kotlin") for s in JDK_RESOURCES}
            | {f"kotlin/1/{s}" for s in KOTLIN_RESOURCES} | {f"swift/1/{s}" for s in swift})


def expected_families():
    return {"crps": set(CRPS.values()), "rwg": expected_rwg(), "jvm": expected_jvm()}


def directory(path, *, system):
    meta = path.lstat()
    if not stat.S_ISDIR(meta.st_mode) or (system and (meta.st_uid != 0 or meta.st_mode & 0o022)):
        raise RuntimeError(f"unsafe {'system' if system else 'staging'} directory: {path}")
    return meta


def fresh_prefix():
    # Never change the ownership, permissions or contents of an existing package.
    # In particular this must NOT make an untrusted /opt pass product discovery.
    for ancestor in (Path("/"), Path("/opt")):
        directory(ancestor, system=True)
    if os.path.lexists(PREFIX.parent):
        directory(PREFIX.parent, system=True)
    if os.path.lexists(PREFIX):
        raise RuntimeError(f"refusing to overlay an existing install at {PREFIX}")


def stage_crps(work, go, env):
    archives = work / "incoming"
    archives.mkdir(mode=0o700)
    items = plan("linux-x86_64")
    for item in items.values():
        subprocess.run(["/usr/bin/curl", "--disable", "--fail", "--silent", "--show-error", "--location",
                        "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
                        "--connect-timeout", "20", "--max-time", "300", "--max-filesize", str(160*1024*1024),
                        "--output", str(archives / item["filename"]), item["url"]], check=True,env=env)
    flat = work / "verified-native"
    # The verified Go archive is shared with the other lanes; do not use a
    # PATH compiler or hand a packager this job's inherited environment.
    subprocess.run([sys.executable,"-B",str(HERE/"provision_crps_fixture.py"),"stage",
                    "linux-x86_64","--archives",str(archives),"--out",str(flat),"--go",str(go)],check=True,env=env)
    base = work / "crps/opt/oms/diagnostics"
    for source, relative in CRPS.items():
        dest = base / relative
        dest.parent.mkdir(parents=True)
        (flat/source).rename(dest)


def inventory(work, families):
    outputs = {}
    total = 0
    for family, wanted in families.items():
        root = work / family / "opt/oms/diagnostics"
        for parent in [work / family, work / family / "opt", root.parent, root]:
            directory(parent, system=False)
        directories = {str(p) for s in wanted for p in PurePosixPath(s).parents}
        seen = set()
        for base, subdirs, files in os.walk(root, followlinks=False):
            for name in subdirs:
                path = Path(base) / name
                rel = check_relative(path.relative_to(root).as_posix())
                if rel not in directories:
                    raise ValueError(f"unexpected staged directory {rel}")
                directory(path, system=False)  # os.walk must not silently ignore links
            for name in files:
                path = Path(base) / name
                rel = check_relative(path.relative_to(root).as_posix())
                if rel not in wanted or rel in outputs:
                    raise ValueError(f"unexpected staged file {rel}")
                info = path.lstat()
                if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                        or info.st_mode & 0o7000 or info.st_size > 1024**3
                        or (info.st_size == 0) != (rel == MARKER)):
                    raise ValueError(f"invalid staged file {rel}")
                total += info.st_size
                if total > 4 * 1024**3:
                    raise ValueError("oversize staged runtime")
                outputs[rel] = path
                seen.add(rel)
        if seen != wanted:
            raise ValueError(f"{family}: missing staged files: {sorted(wanted - seen)}")
    return outputs


def _exact_chunks(stream, expected_size):
    # Callers pass an unbuffered handle: even the overflow test performs at
    # most one byte of physical I/O, rather than triggering a buffered refill.
    if type(expected_size) is not int or not 0 <= expected_size <= 1024**3:
        raise ValueError("invalid held package size")
    remaining = expected_size
    while remaining:
        requested = min(remaining, 1024**2)
        chunk = stream.read(requested)
        if not chunk or len(chunk) > requested:
            raise ValueError("staged package length changed")
        remaining -= len(chunk)
        yield chunk
    if stream.read(1) != b"":
        raise ValueError("staged package grew")


def digest(stream, expected_size):
    h = hashlib.sha256()
    for block in _exact_chunks(stream, expected_size):
        h.update(block)
    return h.digest()


@contextmanager
def sealed_input(source, expected_size):
    """Only unprivileged, size-limited immutable bytes ever reach GNU install."""
    import fcntl
    if sys.platform != "linux":
        raise RuntimeError("the Linux installer needs a sealed memfd")
    # Linux UAPI linux/fcntl.h. Some CPython builds omit the exported names.
    add = getattr(fcntl, "F_ADD_SEALS", 1033)
    get = getattr(fcntl, "F_GET_SEALS", 1034)
    seals = 0xf  # SEAL | SHRINK | GROW | WRITE
    fd = os.memfd_create("oms-ci-fixed-pack", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
    with os.fdopen(fd, "w+b", buffering=0) as sealed:
        h = hashlib.sha256()
        for block in _exact_chunks(source, expected_size):
            if sealed.write(block) != len(block):
                raise RuntimeError("short sealed package write")
            h.update(block)
        if os.fstat(fd).st_size != expected_size:
            raise RuntimeError("incorrect sealed package size")
        fcntl.fcntl(fd, add, seals)
        if fcntl.fcntl(fd, get) & seals != seals:
            raise RuntimeError("package could not be sealed")
        sealed.seek(0)
        yield sealed, h.digest()


def _stamp(st):
    return (st.st_dev, st.st_ino, st.st_mode, st.st_uid, st.st_gid, st.st_nlink,
            st.st_size, st.st_ctime_ns, st.st_mtime_ns)


def deploy(outputs):
    fresh_prefix()
    install = ["/usr/bin/sudo", "-n", "/usr/bin/install"]
    created = {Path("/"), Path("/opt")}
    admitted_total = 0
    if os.path.lexists(PREFIX.parent):
        directory(PREFIX.parent, system=True)
        created.add(PREFIX.parent)
    for rel, path in sorted(outputs.items()):
        dest = PREFIX / check_relative(rel)
        for parent in reversed(dest.parents):
            if parent not in created:
                if os.path.lexists(parent):
                    raise RuntimeError(f"unexpected existing directory: {parent}")
                subprocess.run([*install, "-d", "-o", "0", "-g", "0", "-m", "0755", "--", str(parent)], check=True)
                directory(parent, system=True)
                created.add(parent)
        if os.path.lexists(dest):
            raise RuntimeError(f"refusing to overwrite {dest}")
        # Never give sudo a runner-controlled source pathname. Confirm the
        # content we read, the content installed and rediscovered permissions.
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb", buffering=0) as source:
            st = os.fstat(fd)
            if (not stat.S_ISREG(st.st_mode) or st.st_nlink != 1 or st.st_size > 1024**3
                    or (st.st_size == 0) != (rel == MARKER)):
                raise RuntimeError(f"staged file changed: {rel}")
            admitted_total += st.st_size
            if admitted_total > 4 * 1024**3:
                raise ValueError("oversize held package set")
            mode = "0555" if rel in EXECUTABLES else "0444"
            with sealed_input(source, st.st_size) as (payload, check):
                if _stamp(os.fstat(fd)) != _stamp(st):
                    raise RuntimeError("held fixture package changed")
                subprocess.run([*install, "-T", "-o", "0", "-g", "0", "-m", mode, "--",
                                "/dev/stdin", str(dest)], stdin=payload, check=True)
        verify = os.open(dest, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(verify, "rb", buffering=0) as back:
            meta = os.fstat(verify)
            if (not stat.S_ISREG(meta.st_mode) or meta.st_uid or meta.st_gid or meta.st_nlink != 1
                    or stat.S_IMODE(meta.st_mode) != int(mode, 8) or meta.st_size != st.st_size):
                raise RuntimeError(f"unexpected installed metadata: {rel}")
            if digest(back, meta.st_size) != check or _stamp(os.fstat(verify)) != _stamp(meta):
                raise RuntimeError(f"installed bytes changed: {rel}")
    print(f"installed and read back {len(outputs)} fixed, root-owned ordinary package files", flush=True)


def stage_rwg(work,env):
    incoming=work/"incoming-rwg"
    incoming.mkdir(mode=0o700)
    pinned={}
    for family in rwg.PEERS:
        pinned[family]=json.loads((HERE/family/"artifacts.json").read_text())["linux-amd64"]
        rwg.fetch(pinned[family]["url"],incoming/(family+".pkg"))
    subprocess.run([sys.executable,"-B",str(HERE/"prepare_rust_web_go_ci.py"),"--stage",str(work/"rwg"),
                    "--input-dir",str(incoming)],check=True,env=env)
    return rwg.unpack_sdk(incoming/"go.pkg",pinned["go"]["sha256"],work/"locked-go-sdk")


def main():
    from ci_build_env import build_env
    check_host()
    fresh_prefix()
    families = expected_families()
    with tempfile.TemporaryDirectory(prefix="oms-native-lsp-", dir=os.environ["RUNNER_TEMP"]) as tmp:
        work = Path(tmp)
        # The top-level CI wrapper also sanitizes this interpreter; every
        # independently spawned preparer receives a fresh explicit mapping.
        go=stage_rwg(work,build_env(work/"rwg-build",hosted=True))
        stage_crps(work,go,build_env(work/"crps-build",hosted=True,go=go))
        subprocess.run([sys.executable,"-B",str(HERE/"prepare_jvm_dotnet_swift_ci.py"),"--stage",
                        str(work/"jvm"),"--go",str(go)],check=True,env=build_env(work/"jvm-build",hosted=True,go=go))
        # Each family's entire manifest must pass before the first privileged operation.
        deploy(inventory(work, families))


if __name__ == "__main__":
    main()
