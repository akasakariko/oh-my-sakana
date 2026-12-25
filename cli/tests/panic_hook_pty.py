"""Verify the real terminal guards/hook in bounded, disposable child PTYs."""
import fcntl
import os
import pathlib
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time

TEST = "tui::terminal::tests::panic_hook_respects_terminal_ownership"
ALT_LEAVE = b"\x1b[?1049l"


def exercise(exe, case, temp):
    master, slave = pty.openpty()
    proc = None
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        before = termios.tcgetattr(slave)
        assert before[3] & termios.ICANON and before[3] & termios.ECHO
        (pathlib.Path(temp) / "private-pty-fixture").touch(exist_ok=False)
        proc = subprocess.Popen(
            [exe, "--exact", TEST, "--nocapture"],
            stdin=slave, stdout=slave, stderr=slave, start_new_session=True, cwd=temp,
            env={"PATH": os.defpath, "HOME": temp, "SAKANA_HOME": temp,
                 "TERM": "xterm-256color", "OMS_PRIVATE_PANIC_PTY_CASE": case},
        )
        output = bytearray()
        end = time.monotonic() + 15
        checked = False
        while time.monotonic() < end:
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 8192))
                assert len(output) < 65536, "unexpected terminal output flood"
            elif proc.poll() is not None:
                break
            if case == "worker" and not checked and b"AFTER_WORKER\n" in output.replace(b"\r\n", b"\n"):
                # Snapshot while the UI still holds RawGuard and waits for us.
                assert not termios.tcgetattr(slave)[3] & (termios.ECHO | termios.ICANON), "worker panic restored cooked mode"
                assert b"SYNTHETIC_WORKER_PANIC" not in output, "worker panic leaked to the terminal"
                assert b"AFTER_WORKER_STDERR" not in output, "worker stole stderr from the log"
                live = output.split(b"BEFORE_WORKER", 1)[1]
                assert all(seq not in live for seq in (ALT_LEAVE, b"\x1b[?1006l", b"\x1b[?1000l", b"\x1b[?2004l", b"\x1b[<1u"))
                os.write(master, b"x")
                checked = True
        else:
            raise AssertionError(f"{case}: child timeout")

        assert termios.tcgetattr(slave) == before, f"{case}: did not restore original terminal mode"
        log = (pathlib.Path(temp) / "cli-log.txt").read_bytes()
        assert b"\x1b[?1049h" in output and ALT_LEAVE in output
        if case == "worker":
            assert checked and proc.returncode == 0, output
            assert b"SYNTHETIC_WORKER_PANIC" in log and b"AFTER_WORKER_STDERR" in log
        else:
            assert proc.returncode == 101, output
            assert output.index(ALT_LEAVE) < output.index(b"SYNTHETIC_OWNER_PANIC"), output
            assert b"SYNTHETIC_OWNER_PANIC" in log
    finally:
        if proc is not None:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=3)
        os.close(master)
        os.close(slave)


if __name__ == "__main__":
    for scenario in ("owner", "picker", "worker"):
        with tempfile.TemporaryDirectory() as home:
            exercise(sys.argv[1], scenario, home)
