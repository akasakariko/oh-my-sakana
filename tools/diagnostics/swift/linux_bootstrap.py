"""Build-only, offline x86-64 SourceKit bootstrap confinement."""
from contextlib import contextmanager
import fcntl
import os
import platform
import selectors
import signal
import struct
import subprocess
import sys
import time


PREFIX = "/opt/oms/diagnostics/swift/1"
VROOT = "/__oms_c_lsp_buffers"
PROOF = b"Swift bootstrap: sockets denied, isolated read-only file view, private cache writable."
# Fixed sample emits one proof and at most three diagnostics; bound both streams during I/O.
OUTPUT_LIMIT = 64 * 1024
TIME_LIMIT = 60

# Linux x86-64 syscall ABI. Match the production diagnostic filter's denial
# set (core/src/sandbox/linux/diagnostics/seccomp.rs), not a generic shell policy.
# Reject a non-x86-64 audit architecture, x32 tags and its legacy reserved table.
DENIED_SYSCALLS = {
    "socket": 41, "socketpair": 53,
    "io_uring_setup": 425, "io_uring_enter": 426, "io_uring_register": 427,
    "ptrace": 101, "keyctl": 250, "request_key": 249, "add_key": 248,
    "setns": 308, "unshare": 272, "mount": 165, "bpf": 321,
}


def filter_bytes():
    if (sys.platform != "linux" or platform.machine() != "x86_64"
            or struct.calcsize("P") != 8 or sys.byteorder != "little"):
        raise ValueError("Swift bootstrap requires the Linux x86-64 syscall ABI")
    # struct sock_filter: u16 code, u8 jt, u8 jf, u32 k. Read only the
    # seccomp_data arch and syscall number. Action KILL_PROCESS for a
    # different ABI; EPERM on the exact production-denied syscalls.
    instructions = [
        (0x20, 0, 0, 4),            # BPF_LD | BPF_W | BPF_ABS: arch
        (0x15, 1, 0, 0xc000003e),   # BPF_JMP | BPF_JEQ | BPF_K: AUDIT_ARCH_X86_64
        (0x06, 0, 0, 0x80000000),   # SECCOMP_RET_KILL_PROCESS
        (0x20, 0, 0, 0),            # nr
        (0x45, 2, 0, 0x40000000),   # JSET: __X32_SYSCALL_BIT -> KILL
        (0x35, 0, 2, 512),          # JGE: below reserved range -> native
        (0x25, 1, 0, 547),          # JGT: above reserved range -> native
        (0x06, 0, 0, 0x80000000),
    ]
    for nr in DENIED_SYSCALLS.values():
        instructions.extend(((0x15, 0, 1, nr), (0x06, 0, 0, 0x00050001)))  # ERRNO|EPERM
    instructions.append((0x06, 0, 0, 0x7fff0000))  # SECCOMP_RET_ALLOW
    return b"".join(struct.pack("<HBBI", *entry) for entry in instructions)


@contextmanager
def sealed_filter():
    data = filter_bytes()
    fd = os.memfd_create("oms-swift-bootstrap-filter", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
    with os.fdopen(fd, "w+b", buffering=0) as held:
        if held.write(data) != len(data):
            raise RuntimeError("short Swift bootstrap filter write")
        add, get = getattr(fcntl, "F_ADD_SEALS", 1033), getattr(fcntl, "F_GET_SEALS", 1034)
        seals = 0xf  # SEAL | SHRINK | GROW | WRITE
        fcntl.fcntl(held, add, seals)
        if fcntl.fcntl(held, get) & seals != seals:
            raise RuntimeError("Swift bootstrap seccomp filter could not be sealed")
        held.seek(0)
        yield held.fileno()


def command(files, cache, seccomp_fd):
    # Use the distribution-profiled bubblewrap directly, as for runtime
    # diagnostics. A separate util-linux unshare lacks this profile on recent
    # Ubuntu. Bubblewrap may bring up its isolated loopback device; the
    # mandatory seccomp policy prevents the compiler from opening any socket.
    cmd = ["/usr/bin/bwrap", "--unshare-user", "--unshare-net", "--unshare-ipc",
           "--unshare-pid", "--unshare-uts", "--disable-userns", "--die-with-parent",
           "--cap-drop", "ALL", "--clearenv", "--setenv", "HOME", VROOT,
           "--setenv", "XDG_CACHE_HOME", VROOT]
    for path, src in sorted(files.items()):
        cmd += ["--ro-bind", src, path]
    cmd += ["--bind", str(cache), PREFIX + "/build-cache", "--dir", VROOT,
            "--chdir", VROOT, "--remount-ro", "/", "--seccomp", str(seccomp_fd),
            "--", "/oms-pack-bootstrap"]
    return cmd


def capture(argv, env, fd, *, timeout=TIME_LIMIT, limit=OUTPUT_LIMIT):
    """Drain both child pipes under one finite byte budget and one deadline."""
    deadline = time.monotonic() + timeout

    def remaining():
        left = deadline - time.monotonic()
        if left <= 0:
            raise RuntimeError("confined Swift bootstrap timed out")
        return left

    # Separate process group for cleanup if a child retains either pipe.
    # bwrap also owns a private PID namespace and --die-with-parent. The
    # sealed setup descriptor and standard pipes are the only inherited fds.
    child = subprocess.Popen(argv, env=env, pass_fds=(fd,), close_fds=True,
                             start_new_session=True, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    output = (bytearray(), bytearray())
    used = 0
    reaped = False
    try:
        with selectors.DefaultSelector() as ready:
            for index, pipe in enumerate((child.stdout, child.stderr)):
                os.set_blocking(pipe.fileno(), False)
                ready.register(pipe, selectors.EVENT_READ, index)
            while ready.get_map():
                for key, _ in ready.select(remaining()):
                    remaining()
                    try:
                        # Read at most one byte past the remaining budget,
                        # even when both producers write simultaneously.
                        chunk = os.read(key.fd, min(8192, limit - used + 1))
                    except BlockingIOError:
                        continue
                    if not chunk:
                        ready.unregister(key.fileobj)
                        continue
                    used += len(chunk)
                    if used > limit:
                        raise RuntimeError("confined Swift bootstrap output limit exceeded")
                    output[key.data].extend(chunk)
        try:
            status = child.wait(timeout=remaining())
        except subprocess.TimeoutExpired:
            raise RuntimeError("confined Swift bootstrap timed out") from None
        reaped = True
        remaining()
        return subprocess.CompletedProcess(argv,status,bytes(output[0]),bytes(output[1]))
    finally:
        try:
            if not reaped and child.returncode is None:
                # The group leader has not been reaped; its owned PID cannot
                # have been recycled. Kill its entire group before waiting.
                try:
                    os.killpg(child.pid,signal.SIGKILL)
                except ProcessLookupError:
                    pass
                except OSError:
                    child.kill()
                    raise RuntimeError("confined Swift bootstrap group could not be terminated") from None
        finally:
            try:
                child.stdout.close()
                child.stderr.close()
            finally:
                if not reaped:
                    try:
                        child.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        raise RuntimeError("confined Swift bootstrap could not be reaped") from None


def failure_reason(stderr):
    # No arbitrary native output, stage paths or raw exception dumps.
    for marker, reason in (
        (b"Failed to create NETLINK_ROUTE socket", "namespace-netlink"),
        (b"uid_map", "namespace-uid-map"),
        (b"Swift bootstrap confinement proof failed.", "confinement-proof"),
        (b"Unable to initialize the fixed in-process SourceKit", "sourcekit-initialize"),
        (b"The signed Swift standard library produced ", "stdlib-diagnostics"),
        (b"SourceKit could not verify its fixed standard-library inputs.", "stdlib-unverified"),
        (b"bwrap:", "namespace-launch"),
    ):
        if marker in stderr:
            return reason
    return "bootstrap-failure"


def run_confined(files, cache, env):
    with sealed_filter() as fd:
        # No unconfined retry, alternate launcher or relaxed profile.
        try:
            result = capture(command(files, cache, fd), env, fd)
        except OSError:
            raise RuntimeError("confined Swift bootstrap launcher or pipe I/O unavailable") from None
        # The compiled helper writes exactly one LF-terminated stdout line;
        # native diagnostic messages belong on stderr. Do not accept quoted,
        # duplicated, unterminated or mixed proof output.
        proof = result.stdout==PROOF+b"\n" and PROOF not in result.stderr
        phase = failure_reason(result.stderr)
        if result.returncode != 0:
            raise RuntimeError(f"confined Swift bootstrap failed (status={result.returncode}, "
                               f"phase={phase}, "
                               f"proof-record={'present' if proof else 'absent'})")
        if not proof or phase!="bootstrap-failure":
            raise RuntimeError("missing unique Swift bootstrap confinement proof")
