"""CI only: no source until both live descriptor fence and sealed readiness."""
import os
import select
import signal
import subprocess
import sys
import time

CASES = (
    (b"C", b"#include <stdlib.h>\nint demo(void) { return oms_probe_c_unresolved; }\n", b"1", "c-error"),
    (b"C", b"#include <stdlib.h>\nint demo(void) { return EXIT_SUCCESS; }\n", b"0", "c-clear"),
    (b"P", b"#include <stddef.h>\ntemplate<class T> T id(T t) {return t;}\nsize_t n=id(oms_probe_cpp_unresolved);\n", b"1", "cpp-error"),
    (b"P", b"#include <stddef.h>\ntemplate<class T> T id(T t) {return t;}\nsize_t n=id(1);\n", b"0", "cpp-clear"),
)
FAILURES = {
    11: "legacy-policy-unavailable", 12: "preload-fd-boundary",
    13: "denied-read-control", 14: "admitted-read-control", 15: "exec-denial-control",
    17: "pinned-dso-or-abi-unavailable", 18: "postload-fd-boundary",
    21: "descriptor-fixture", 22: "spawn", 23: "sentinel-not-closed",
    24: "child-signaled", 25: "unexpected-fixture-invocation",
}


def terminate_owned_group(proc):
    # No earlier proc.poll(), wait(), communicate(), or context manager may
    # reap this direct session leader, even if it died unexpectedly. SIGCHLD
    # is SIG_DFL, this single-thread controller is its only reaper. Thus pid
    # remains an owned PGID (possibly a zombie) until AFTER killpg.
    group_stopped = True
    status = None
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass  # no remaining group members
    except OSError:
        group_stopped = False
    finally:
        for stream in (proc.stdin, proc.stdout):
            try:
                stream.close()
            except OSError:
                group_stopped = False
    # No subsequent signal will target this numeric pid after it is reaped.
    try:
        status = proc.wait(timeout=3)
    except (subprocess.TimeoutExpired, OSError):
        group_stopped = False
    return group_stopped, status


def exercise(proc, mode, check_cancel, set_stage):
    deadline = time.monotonic() + 25

    def byte():
        while True:
            check_cancel()
            remain = deadline - time.monotonic()
            if remain <= 0:
                raise TimeoutError
            if select.select([proc.stdout], [], [], min(0.1, remain))[0]:
                check_cancel()
                return os.read(proc.stdout.fileno(), 1)

    # The inherited-FD writer in the launcher may report F before or after
    # the worker's S,R. Require all three while the worker can still answer.
    fence = sealed = ready = False
    for _ in range(3):
        b = byte()
        if b == b"F" and not fence:
            fence = True
        elif b == b"S" and not sealed:
            sealed = True
            set_stage("mapping-compiler" if mode == "compiler" else "readiness")
        elif b == b"R" and sealed and not ready:
            ready = True
            set_stage("live-fd-fence")
        else:
            raise ValueError
    if not (fence and sealed and ready):
        raise ValueError
    if mode == "compiler":
        for lane, src, expected, stage in CASES:
            set_stage(stage)
            request = lane + len(src).to_bytes(2, "big") + src
            check_cancel()
            if proc.stdin.write(request) != len(request) or byte() != expected:
                raise ValueError
    else:
        set_stage("live-challenge")
        check_cancel()
        if proc.stdin.write(b"Q") != 1 or byte() != b"A":
            raise ValueError
    proc.stdin.close()
    set_stage("cleanup")
    # The trusted launcher emitted D iff its sealed child exited zero and was
    # reaped, and intentionally remains alive awaiting whole-group shutdown.
    if byte() != b"D" or byte() != b"":
        raise ValueError


def main(path, mode):
    if mode not in {"compiler", "seal-only"}:
        return 1
    cancelled = False
    stage = "sealing"

    def cancel(_signum, _frame):
        # Never raise during Popen or final cleanup: it would lose ownership
        # between fork/exec and assigning the process handle. Use bounded
        # read polling instead; cleanup runs even after repeated signals.
        nonlocal cancelled
        cancelled = True

    def check_cancel():
        if cancelled:
            raise InterruptedError

    def set_stage(value):
        nonlocal stage
        stage = value

    old = {sig: signal.signal(sig, cancel)
           for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    old[signal.SIGCHLD] = signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    proc = None
    success = False
    group_stopped, status = True, None
    try:
        check_cancel()
        proc = subprocess.Popen([path], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, cwd="/", env={}, bufsize=0,
                                start_new_session=True, close_fds=True)
        exercise(proc, mode, check_cancel, set_stage)
        success = True
    except (ValueError, OSError, subprocess.TimeoutExpired, TimeoutError):
        pass
    finally:
        try:
            if proc is not None:
                group_stopped, status = terminate_owned_group(proc)
        finally:
            for sig, handler in old.items():
                signal.signal(sig, handler)

    if not group_stopped:
        print(stage + ":group-cleanup-failed")
    elif cancelled:
        print(stage + ":cancelled")
    elif success and status == -signal.SIGKILL:
        print("compiler-confirmed" if mode == "compiler" else "bootstrap-confirmed")
        return 0
    else:
        # Only constants. No source, diagnostics, path, OS logs or stderr.
        print(stage + ":" + FAILURES.get(status, "missing-or-invalid-confirmation"))
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1], sys.argv[2]))
