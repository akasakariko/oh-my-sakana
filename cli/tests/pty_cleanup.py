"""Cleanup for test-owned pseudo-terminals."""
import os
import signal
import time

REAP_TIMEOUT = 5.0
REAP_POLL_INTERVAL = 0.02


def close_pty_child(pid, master):
    """Close the master before killing and reaping its direct forkpty child."""
    if pid <= 0:
        raise ValueError("expected the positive PID of a PTY child")
    # Do not wait with the PTY master still open. That sequence hung after
    # SIGKILL on the macOS runner (#118). Still clean up the child if close fails.
    try:
        os.close(master)
    finally:
        _kill_and_reap(pid)


def _kill_and_reap(pid):
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass  # A child that already exited still needs to be reaped.

    deadline = time.monotonic() + REAP_TIMEOUT
    while True:
        reaped, _ = os.waitpid(pid, os.WNOHANG)
        if reaped == pid:
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"PTY child {pid} was not reaped within {REAP_TIMEOUT:g}s")
        time.sleep(min(remaining, REAP_POLL_INTERVAL))
