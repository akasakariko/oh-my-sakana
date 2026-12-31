"""One-shot macos-26 hosted-runner component gate, never an installation tool.

Builds exactly the normal CIndex image and one static challenge-only image.
Only stock utilities receive narrowly fixed root operations. No project,
language pack, release, raw OS logs, keys, entitlements, custom shared code,
or network lookup. Copy only an already-held data fork, not file metadata.
"""
from contextlib import ExitStack
import hashlib
import importlib.util
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
# Existing public-parent helpers for Darwin's descriptor-bound ACLs, xattrs,
# filesystem ownership and checked root directory metadata. No package
# provider, installer, artifact download or legacy compiler is invoked.
import ci_native_macos as meta

ROOT = Path("/opt/oms")
STAGE = ROOT / ".ci-single-image-stage"
FINAL = ROOT / "libexec"
NAMES = ("oms-sealed-lsp", "oms-ci-static-handshake")
MODE = 0o555
ENV = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL": "C"}
BRANCH = "refs/heads/ci/oms248-native-product-three"
MAX_SIZE = 128 * 1024**2


def require(value):
    if not value:
        raise RuntimeError("fixed CI state unavailable")


def check_host():
    meta.check_host()
    required = {"GITHUB_REPOSITORY": "akasakariko/oh-my-sakana",
                "GITHUB_REF": BRANCH, "GITHUB_EVENT_NAME": "push"}
    require(all(os.environ.get(k) == v for k, v in required.items()))
    require(os.getuid() == os.geteuid() != 0 and os.getgid() == os.getegid() != 0)


def run_root(argv, *, stdin=subprocess.DEVNULL, capture=False):
    # All commands/paths are supplied by the fixed functions below, never
    # command-line input. No shell, interpreter, script, source path or code
    # runs as root. Only mktemp's bounded return name is ever consumed.
    return subprocess.run(["/usr/bin/sudo", "-n", *argv], cwd="/", env=ENV,
                          stdin=stdin, stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL, timeout=25, check=True)


def loader():
    spec = importlib.util.spec_from_file_location("sealed_ci_builder", HERE / "darwin-sealed/build.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def products(work):
    b = loader()
    cc, sdk = b.toolchain()
    ar = b.root_tool(cc.parent / "ar")
    require(ar.parent == cc.parent)
    obj, archive = work / "handshake.o", work / "handshake.a"
    b.run([cc, "--no-default-config", "-isysroot", sdk, "-arch", "arm64", "-std=c11",
           "-fno-modules", "-Wall", "-Wextra", "-Werror", "-O2", "-fvisibility=hidden",
           "-c", HERE / "darwin-sealed/static_probe_entry.c", "-o", obj], cwd=work)
    b.run([ar, "rcs", archive, obj], cwd=work)
    # Exact ordinary single-image builder, with its same Mach-O,
    # no-premain-initializer, hardened-signature and entitlement checks.
    b.build("arm64", work / "cindex")
    b.build("arm64", work / "static", "probe-static", archive)
    return {NAMES[0]: work / "cindex/oms-sealed-lsp",
            NAMES[1]: work / "static/oms-sealed-peer"}


def held_regular(path, stack, owner, mode):
    before = path.lstat()
    require(stat.S_ISREG(before.st_mode) and before.st_nlink == 1 and
            before.st_uid == owner and stat.S_IMODE(before.st_mode) == mode and
            0 < before.st_size <= MAX_SIZE)
    if owner == 0:
        require(before.st_gid == 0 and not os.access(path, os.W_OK))
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    stream = stack.enter_context(os.fdopen(fd, "rb", buffering=0))
    st = os.fstat(fd)
    require(meta.stamp(st) == meta.stamp(before))
    meta.require_clean_metadata(fd, "component file")
    digest = hashlib.sha256()
    remain = st.st_size
    while remain:
        data = stream.read(min(remain, 65536))
        require(bool(data))
        digest.update(data)
        remain -= len(data)
    require(not stream.read(1) and meta.stamp(st) == meta.stamp(os.fstat(fd))
            and meta.stamp(st) == meta.stamp(path.lstat()))
    stream.seek(0)
    return stream, meta.stamp(st), digest.digest()


def prefix_clear():
    for ancestor in (Path("/"), Path("/opt")):
        meta.system_directory(ancestor)
    # Refuse the entire operation even if /opt/oms exists and is empty.
    # Never use, change, repair or clean an existing OMS installation.
    require(not os.path.lexists(ROOT))


def newdir(path):
    require(path in (ROOT, STAGE, STAGE / "diagnostics", STAGE / "diagnostics/1"))
    require(not os.path.lexists(path))
    run_root(("/bin/mkdir", "-m", "0755", path))
    return meta.system_directory(path, new=True)


def owned_temp(parent, raw):
    require(parent == STAGE / "diagnostics/1" and len(raw) <= 256 and raw.endswith(b"\n"))
    p = Path(raw[:-1].decode("ascii", "strict"))
    require(p.parent == parent and re.fullmatch(r"\.oms-bytes\.[A-Za-z0-9]{10}", p.name))
    return p


def same_node(left, right):
    return (left.st_dev, left.st_ino) == (right.st_dev, right.st_ino)


def copy_new(dst, source):
    require(dst.parent == STAGE / "diagnostics/1" and dst.name in NAMES and not os.path.lexists(dst))
    stream, identity, digest = source
    fd = stream.fileno()
    require(stream.tell() == 0 and meta.stamp(os.fstat(fd)) == identity)
    meta.require_clean_metadata(fd, "source component")
    # Stock mktemp performs the exclusive create. BSD dd then receives
    # *only* data on stdin and writes that same, freshly owned empty inode
    # inside a new root-only-writable directory. No GNU-only dd flags.
    temp = owned_temp(dst.parent, run_root(("/usr/bin/mktemp", dst.parent / ".oms-bytes.XXXXXXXXXX"),
                                           capture=True).stdout)
    created = temp.lstat()
    require(stat.S_ISREG(created.st_mode) and created.st_uid == created.st_gid == 0
            and created.st_nlink == 1 and created.st_size == 0 and stat.S_IMODE(created.st_mode) == 0o600)
    size = os.fstat(fd).st_size
    run_root(("/bin/dd", "bs=65536", "iflag=fullblock", f"count={(size+65535)//65536}",
              "of=" + str(temp)), stdin=stream)
    written = temp.lstat()
    require(same_node(created, written) and written.st_size == size and written.st_nlink == 1 and
            written.st_uid == written.st_gid == 0 and stat.S_IMODE(written.st_mode) == 0o600 and
            meta.stamp(os.fstat(fd)) == identity)
    run_root(("/bin/chmod", "0555", temp))
    with ExitStack() as proof:
        _, _, before = held_regular(temp, proof, 0, MODE)
        require(before == digest and same_node(temp.lstat(), created) and not os.path.lexists(dst))
        run_root(("/bin/mv", "-n", temp, dst))
        require(not os.path.lexists(temp) and same_node(dst.lstat(), created))
    with ExitStack() as proof:
        _, _, after = held_regular(dst, proof, 0, MODE)
        require(after == digest)


def verify_tree(base, held):
    require(base in (STAGE, FINAL))
    for d, children in ((base, {"diagnostics"}), (base / "diagnostics", {"1"}),
                        (base / "diagnostics/1", set(NAMES))):
        meta.system_directory(d, new=True)
        require({p.name for p in d.iterdir()} == children)
    with ExitStack() as proof:
        for name in NAMES:
            _, _, digest = held_regular(base / "diagnostics/1" / name, proof, 0, MODE)
            require(digest == held[name][2])


def provision():
    check_host()
    prefix_clear()
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"], prefix="oms-product-") as name:
        work = Path(name).resolve(strict=True)
        sources = products(work)
        require(tuple(sources) == NAMES)
        with ExitStack() as stack:
            held = {key: held_regular(path, stack, os.geteuid(), MODE) for key, path in sources.items()}
            # All unprivileged builds and source checks must finish first.
            check_host()
            prefix_clear()
            newdir(ROOT)
            staged = newdir(STAGE)
            newdir(STAGE / "diagnostics")
            newdir(STAGE / "diagnostics/1")
            for key in NAMES:
                copy_new(STAGE / "diagnostics/1" / key, held[key])
            verify_tree(STAGE, held)
            require(not os.path.lexists(FINAL) and same_node(staged, STAGE.lstat()))
            run_root(("/bin/mv", "-n", STAGE, FINAL))
            require(not os.path.lexists(STAGE) and same_node(staged, FINAL.lstat()))
            verify_tree(FINAL, held)


if __name__ == "__main__":
    try:
        require(len(sys.argv) == 1)
        provision()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
        print("component-build-or-root-verification:fail")
        sys.exit(1)
    print("component-build-and-root-readback:pass")
