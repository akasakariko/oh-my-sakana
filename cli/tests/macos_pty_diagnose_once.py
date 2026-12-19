"""Temporary #118 runner diagnostic. Do not merge this file or its workflow step."""
import os
import re
import selectors
import signal
import subprocess
import sys
import time

# Report just our progress markers and Python frames. Fixture stdout, exception
# messages, terminal payloads and response contents never reach the job log.
MARKER = re.compile(rb"\[pty-diagnostics \d+\.\d+\] [a-z.-]+(?: pid=(\d+))?")
FRAME = re.compile(rb'(?:Current thread|Thread) 0x[0-9a-f]+ \(most recent call first\):|  File "[^"]+", line \d+ in [\w<>.]+')
BRANCH_ENV = {
    "PATH": os.defpath,
    "OMS_PTY_DIAGNOSTICS": "1",
    "PYTHONDONTWRITEBYTECODE": "1",
}


def child_state(pid, parent):
    output = subprocess.run(
        ["/bin/ps", "-p", str(pid), "-o", "ppid=,stat="],
        capture_output=True,
        timeout=2,
        check=False,
    ).stdout.split()
    if len(output) == 2 and output[0] == str(parent).encode():
        state = output[1].decode("ascii", errors="replace")
        if re.fullmatch(r"[A-Za-z+<>]+", state):
            print(f"child pid={pid} state={state}", flush=True)


def diagnose(script, binary):
    print(f"=== {script} ===", flush=True)
    # Keep the original workflow's alarm and entrypoint. The supervisor samples
    # that same Python parent; it never reruns either exercise.
    launched = time.monotonic()
    proc = subprocess.Popen(
        ["/usr/bin/perl", "-e", "alarm shift; exec @ARGV", "240", sys.executable,
         "-u", f"cli/tests/{script}.py", binary],
        env=BRANCH_ENV, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    snapshots = iter((60, 120, 180))
    sample_at = launched + next(snapshots)
    ready, child, pending = False, None, b""
    with proc.stderr, selectors.DefaultSelector() as selector:
        selector.register(proc.stderr, selectors.EVENT_READ)
        while selector.get_map():
            now = time.monotonic()
            if now >= sample_at:
                if ready and proc.poll() is None:
                    print(f"stack sample at +{int(now - launched)}s (test pid={proc.pid})", flush=True)
                    proc.send_signal(signal.SIGUSR1)
                    if child is not None:
                        try:
                            child_state(child, proc.pid)
                        except (OSError, subprocess.TimeoutExpired):
                            pass
                sample_at = launched + next(snapshots, float("inf"))
            if not selector.select(0.25):
                continue
            data = os.read(proc.stderr.fileno(), 8192)
            if not data:
                selector.unregister(proc.stderr)
                continue
            pending += data
            lines = pending.split(b"\n")
            pending = lines.pop()
            for line in lines:
                match = MARKER.fullmatch(line)
                if match:
                    print(line.decode("ascii"), flush=True)
                    if b"] ready " in line:
                        ready = int(match.group(1)) == proc.pid
                    elif match.group(1):
                        child = int(match.group(1))
                elif FRAME.fullmatch(line):
                    print(line.decode("utf-8", errors="replace"), flush=True)
    status = proc.wait()
    if status < 0:
        status = 128 - status
    print(f"{script}: exit={status} elapsed={time.monotonic() - launched:.1f}s", flush=True)
    return status


if __name__ == "__main__":
    # Evaluate both independently even when the first one reaches SIGALRM.
    provider = diagnose("provider_switch", sys.argv[1])
    progress = diagnose("turn_progress", sys.argv[1])
    raise SystemExit(int(bool(provider or progress)))
