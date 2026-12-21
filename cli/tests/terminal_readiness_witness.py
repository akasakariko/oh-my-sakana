"""Controlled macOS/Linux real PTY witness. Only test event codes/counts leave it."""
import argparse
import collections
import fcntl
import os
from pathlib import Path
import pty
import select
import signal
import struct
import sys
import termios
import time

PAYLOAD = b"\x1b[A\r\x1b[200~draft-after-resize\x1b[201~"
SOURCES = {
    "resize-first": ("resize", "tty"),
    "tty-first": ("tty", "resize"),
    "resize-only": ("resize",),
    "tty-only": ("tty",),
}
INITIAL, CHANGED = (80, 24), (93, 28)


def remaining(end):
    left = end - time.monotonic()
    if left <= 0:
        raise TimeoutError("PTY witness deadline reached")
    return left


def row(fd, end):
    line = bytearray()
    while not line.endswith(b"\n"):
        if not select.select([fd], [], [], remaining(end))[0]:
            raise TimeoutError("witness did not report")
        chunk = os.read(fd, 1)
        if not chunk:
            raise RuntimeError("witness exited before report")
        line.extend(chunk)
        if len(line) > 128:
            raise RuntimeError("invalid oversized witness report")
    return line.decode("ascii").split()


def size(master, geometry):
    cols, rows = geometry
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def one(binary, scenario, suite_end):
    end = min(suite_end, time.monotonic() + 5)
    cmd_r, cmd_w = os.pipe()
    rep_r, rep_w = os.pipe()
    pid, master = pty.fork()
    if pid == 0:
        try:
            os.close(cmd_w)
            os.close(rep_r)
            for fd in (cmd_r, rep_w):
                os.set_inheritable(fd, True)
            os.execve(binary, [binary, "--ignored", "--exact", "native::readiness_worker", "--nocapture"],
                      {"PATH": os.defpath, "TERM": "xterm-256color", "OMS_SYNTHETIC_PTY_WITNESS": "1",
                       "OMS_WITNESS_COMMAND_FD": str(cmd_r), "OMS_WITNESS_REPORT_FD": str(rep_w)})
        finally:
            os._exit(126)
    os.close(cmd_r)
    os.close(rep_w)
    reaped = False
    try:
        size(master, INITIAL)
        assert os.write(cmd_w, b"I") == 1
        ready = row(rep_r, end)
        if ready[:4] != ["READY", "80", "24", "0"]:
            raise RuntimeError(f"initial terminal did not pass ready guard: {ready}")
        resize, tty_input = False, False
        setups = []
        for source in SOURCES[scenario]:
            if source == "resize":
                size(master, CHANGED)
                resize = True
            else:
                assert os.write(master, PAYLOAD) == len(PAYLOAD)
                tty_input = True
            assert os.write(cmd_w, b"C") == 1
            checked = row(rep_r, end)
            expected = CHANGED if resize else INITIAL
            if checked[:4] != ["CHECK", *map(str, expected), str(int(tty_input))]:
                raise RuntimeError(f"input or resize not actually present at barrier: {checked}")
            setups.append(int(checked[4]))
        # No writes to the PTY after this point. The GO byte uses a distinct IPC pipe.
        assert os.write(cmd_w, b"G") == 1
        after = row(rep_r, end)
        result = row(rep_r, end)
        if after[:3] != ["AFTER", *map(str, CHANGED if resize else INITIAL)]:
            raise RuntimeError(f"final geometry snapshot missing: {after}")
        if len(result) != 3 or result[0] != "RESULT" or result[2] != "1":
            raise RuntimeError(f"worker failed to restore terminal: {result}")
        if result[1] != "-" and any(kind not in "RUEPX" for kind in result[1]):
            raise RuntimeError("unexpected witness event report")
        while True:
            got, status = os.waitpid(pid, os.WNOHANG)
            if got == pid:
                reaped = True
                if not os.WIFEXITED(status) or os.WEXITSTATUS(status):
                    raise RuntimeError("worker exited unsuccessfully")
                break
            # Only bounded child reaping uses a short wait. Neither input order
            # nor the readiness assertion relies on timing sleeps.
            time.sleep(min(.005, remaining(end)))
        events = "" if result[1] == "-" else result[1]
        observed = (events, int(after[4]), tuple(setups))
        appropriate = (events.count("R") == int(resize) and
                       events.replace("R", "") == ("UEP" if tty_input else ""))
        return observed, appropriate
    finally:
        if not reaped:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
        for fd in (cmd_w, rep_r, master):
            os.close(fd)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--trials", type=int, default=2, choices=range(1, 9))
    args = parser.parse_args()
    deadline = time.monotonic() + 45
    all_ok = True
    rows = collections.defaultdict(collections.Counter)
    for trial in range(args.trials):
        cases = list(SOURCES)
        turn = trial % len(cases)
        for scenario in cases[turn:] + cases[:turn]:
            try:
                observed, okay = one(str(args.binary.resolve()), scenario, deadline)
            except (AssertionError, OSError, RuntimeError, ValueError) as error:
                print(f"SETUP FAIL: {scenario}: {type(error).__name__}", flush=True)
                return 2
            all_ok &= okay
            rows[scenario][(okay, *observed)] += 1
    print("result = (all expected events, actual event codes, pending bytes at end, barrier byte counts)")
    for scenario in SOURCES:
        print(f"{scenario}: {dict(rows[scenario])}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
