"""Opt-in diagnostics for the isolated PTY exercise parents.

Set OMS_PTY_DIAGNOSTICS=1. After the ready line, SIGUSR1 to the printed
parent PID dumps Python stacks (not locals) without stopping the test.
Never pass terminal output, HTTP data, or environment values to diagnostic_mark().
"""
import os
import sys
import time

_enabled = False


def start():
    global _enabled
    if os.environ.get("OMS_PTY_DIAGNOSTICS") != "1":
        return
    import faulthandler
    import signal

    faulthandler.register(signal.SIGUSR1, file=sys.stderr, all_threads=True)
    _enabled = True
    diagnostic_mark("ready", pid=os.getpid())


def diagnostic_mark(phase, *, pid=None):
    if _enabled:
        process = "" if pid is None else f" pid={pid}"
        print(f"[pty-diagnostics {time.monotonic():.3f}] {phase}{process}",
              file=sys.stderr, flush=True)
