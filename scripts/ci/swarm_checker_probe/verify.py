#!/usr/bin/env python3
"""Branch-only Linux/x86-64 synthetic validation. No production credentials or receipts."""
import contextlib
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import select
import signal
import subprocess
import sys
import tempfile
import time

SOURCE = b"selected-synthetic-input\n"
CONCURRENT_EDIT = b"synthetic concurrent edit\n"
IMMUTABLE = fcntl.F_SEAL_SEAL | fcntl.F_SEAL_WRITE | fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK
FIXED = fcntl.F_SEAL_SEAL | fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK
STATUS = {65: "input mismatch", 70: "unprivileged bootstrap unavailable",
          71: "descriptor/seal mismatch", 78: "Landlock ABI >= 3 unavailable",
          79: "Landlock ruleset could not be enforced", 80: "synthetic file denial not observed",
          81: "seccomp filter could not be enforced", 82: "socket denial not observed",
          83: "result channel unavailable", 127: "sealed-image exec failed"}


def require(ok, why):
    if not ok:
        raise RuntimeError(why)


def digest(data):
    return hashlib.sha256(data).hexdigest()


@contextlib.contextmanager
def memfile(name, data, seals):
    fd = os.memfd_create(name, os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
    try:
        require(os.write(fd, data) == len(data), "short write while preparing fixture")
        os.lseek(fd, 0, os.SEEK_SET)
        fcntl.fcntl(fd, fcntl.F_ADD_SEALS, seals)
        require(fcntl.fcntl(fd, fcntl.F_GET_SEALS) & seals == seals, "missing required seal")
        yield fd
    finally:
        os.close(fd)


def expect_permission_denial(operation):
    try:
        operation()
    except OSError as exc:
        if exc.errno == errno.EPERM:
            return
        raise
    raise RuntimeError("write unexpectedly permitted")


def check_storage():
    with memfile("synthetic-source", SOURCE, IMMUTABLE) as selected:
        expect_permission_denial(lambda: os.pwrite(selected, b"!", 0))
        require(os.pread(selected, 64, 0) == SOURCE, "sealed source changed")
    with memfile("synthetic-result", bytes(8), FIXED) as out:
        expect_permission_denial(lambda: os.pwrite(out, b"!", 8))
        expect_permission_denial(lambda: os.ftruncate(out, 0))
        require(os.fstat(out).st_size == 8, "result size bound changed")


def sealed_image_check(exe, expected):
    require(digest(os.pread(exe, len(expected) + 1, 0)) == digest(expected),
            "sealed image is not the selected build")
    # Inspect the sealed image, not a pathname that could refer to different bytes.
    flags = {"pass_fds": (exe,), "env": {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}}
    elf = f"/proc/self/fd/{exe}"
    segments = subprocess.check_output(["readelf", "-lW", elf], **flags)
    deps = subprocess.check_output(["readelf", "-dW", elf], **flags)
    require(b"INTERP" not in segments and b"(NEEDED)" not in deps,
            "fixture must have no runtime interpreter or shared dependencies")


def run_fixed(exe, src, out, work, mode, stop=None):
    parent = os.getpid()
    require(mode in {"compare", "wait"} and stop in {None, "cancel", "deadline"},
            "invalid synthetic case")
    pid = os.fork()
    if pid == 0:
        try:
            os.chdir(work)
            os.dup2(src, 0)
            os.dup2(out, 1)
            # A fresh address space, no environment, no mutable executable path.
            os.execve(exe, ["oms-fixed-checker", mode, str(parent)], {})
        except BaseException:
            os._exit(127)
    joined = False
    pfd = None
    try:
        pfd = os.pidfd_open(pid)
        poll = select.poll()
        poll.register(pfd, select.POLLIN)
        if stop:
            ready_limit = time.monotonic() + 3
            while os.pread(out, 8, 0) != b"READYv1!":
                require(not poll.poll(0), "checker exited before the constrained wait point")
                require(time.monotonic() < ready_limit, "no checker ready acknowledgement")
                time.sleep(0.005)
            if stop == "deadline":
                require(not poll.poll(120), "checker ended before its synthetic deadline")
            signal.pidfd_send_signal(pfd, signal.SIGKILL)
        require(bool(poll.poll(3000)), "checker did not exit within host deadline")
        who, status = os.waitpid(pid, 0)
        joined = True
        require(who == pid, "wrong child reaped")
        return os.waitstatus_to_exitcode(status)
    finally:
        try:
            if not joined:
                # Clean up only our unreaped child. A missing kernel facility still fails the test.
                try:
                    if pfd is not None:
                        signal.pidfd_send_signal(pfd, signal.SIGKILL)
                    else:
                        os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                os.waitpid(pid, 0)
        finally:
            if pfd is not None:
                os.close(pfd)


def validation(binary):
    require(os.geteuid() != 0 and os.getuid() == os.geteuid(), "refuse elevated execution")
    require(platform.system() == "Linux" and platform.machine() == "x86_64",
            "requires native Linux x86-64")
    require(os.execve in os.supports_fd, "sealed-image exec by descriptor is unavailable")
    check_storage()
    print("PASS: source sealing and one-record kernel output limit", flush=True)
    # All disk inputs below are created by this fixture. Never accept a project path.
    # Leave cleanup to the ephemeral runner; don't recursively delete by pathname.
    work = Path(tempfile.mkdtemp(prefix="oms-199-synthetic-"))
    source, withheld = work / "selected-marker", work / "withheld-marker"
    source.write_bytes(SOURCE)
    withheld.write_bytes(b"synthetic withheld marker\n")
    require(withheld.read_bytes() == b"synthetic withheld marker\n", "missing denial control")
    image_bytes = binary.read_bytes()
    with memfile("fixed-synthetic-image", image_bytes, IMMUTABLE) as exe:
        sealed_image_check(exe, image_bytes)
        print("PASS: sealed static checker identity", flush=True)
        with memfile("approved-synthetic-source", source.read_bytes(), IMMUTABLE) as src:
            # The actual on-disk original is deliberately changed AFTER snapshot approval.
            source.write_bytes(CONCURRENT_EDIT)
            with memfile("one-result", bytes(8), FIXED) as out:
                code = run_fixed(exe, src, out, work, "compare")
                require(code == 0, f"checker exit {code}: {STATUS.get(code, 'unexpected exit')}")
                require(os.pread(out, 9, 0) == b"MATCHv1!", "no exact success record")
                require(os.pread(src, 64, 0) == SOURCE and source.read_bytes() == CONCURRENT_EDIT,
                        "source revision changed or original was overwritten")
                evidence = {"kind": "synthetic-branch-probe-only", "joined_exit": code,
                            "checker_sha256": digest(image_bytes), "source_sha256": digest(SOURCE),
                            "result_sha256": digest(os.pread(out, 8, 0))}
        print("PASS: normal execution after both restrictions; original edit preserved", flush=True)
        with memfile("mismatch", b"different synthetic value\n", IMMUTABLE) as src:
            with memfile("one-result", bytes(8), FIXED) as out:
                require(run_fixed(exe, src, out, work, "compare") == 65
                        and os.pread(out, 9, 0) == bytes(8), "failed check produced a result")
        for stop in ["cancel", "deadline"]:
            with memfile("wait-source", SOURCE, IMMUTABLE) as src, memfile("one-result", bytes(8), FIXED) as out:
                require(run_fixed(exe, src, out, work, "wait", stop) == -signal.SIGKILL
                        and os.pread(out, 9, 0) == b"READYv1!", "cancel was not joined/invalidated")
            print(f"PASS: {stop} after constrained start, exact child reaped, no success", flush=True)
        print("PASS: all checks; " + json.dumps(evidence, sort_keys=True))


if __name__ == "__main__":
    if len(sys.argv) == 2 and sys.argv[1] == "--storage-only":
        check_storage()
        print("PASS: storage-only; no checker or platform isolation result")
    elif len(sys.argv) == 2:
        validation(Path(sys.argv[1]))
    else:
        sys.exit("usage: verify.py FIXED-BUILD | --storage-only")
