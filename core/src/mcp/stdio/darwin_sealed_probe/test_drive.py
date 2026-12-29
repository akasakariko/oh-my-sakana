"""Portable synthetic controller tests; not native Seatbelt evidence."""
import importlib.util
from io import BytesIO
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest

DRIVE = Path(__file__).resolve().with_name("drive.py")

# The mock independently times out in case the controller under test has a
# cleanup regression. It never opens a real project, system data or socket.
ORPHAN = """
import os, signal
signal.alarm(7)
r, w = os.pipe()
child = os.fork()
if not child:
    os.close(r)
    signal.alarm(7)
    fd = os.open(FIFO, os.O_WRONLY)
    os.write(fd, b'W')
    os.write(w, b'1')
    os.close(w)
    os.close(0)
    os.close(1)
    while True:
        signal.pause()
os.close(w)
assert os.read(r, 1) == b'1'
os.close(r)
if EARLY:
    os._exit(24)
# For cancellation the launcher ALSO holds the FIFO. Reader EOF proves both
# writers have stopped, rather than relying on stale PID or zombie checks.
fd = os.open(FIFO, os.O_WRONLY)
os.write(fd, b'L')
while True:
    signal.pause()
"""


def script(directory, source):
    path = directory / "fixture"
    path.write_text("#!" + sys.executable + "\n" + source)
    path.chmod(0o700)
    return path


class DriverTests(unittest.TestCase):
    def run_held_group(self, early, cancel_signal=None):
        with tempfile.TemporaryDirectory() as name:
            directory = Path(name)
            fifo = directory / "lifetime"
            os.mkfifo(fifo, 0o600)
            reader = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
            path = script(directory, f"FIFO={str(fifo)!r}\nEARLY={early!r}\n" + ORPHAN)
            proc = subprocess.Popen([sys.executable, "-I", str(DRIVE), str(path), "seal-only"],
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            try:
                # Wait for the actual orphan/launcher writers to exist.
                expected = b"W" if early else b"WL"
                observed = b""
                deadline = time.monotonic() + 3
                while observed != expected and time.monotonic() < deadline:
                    if select.select([reader], [], [], 0.05)[0]:
                        observed += os.read(reader, 16)
                self.assertEqual(observed, expected)
                if cancel_signal:
                    proc.send_signal(cancel_signal)
                out, _ = proc.communicate(timeout=3)
                self.assertEqual(proc.returncode, 1)
                if cancel_signal:
                    self.assertIn(b":cancelled", out)
                # The mock's seven-second alarm cannot explain an EOF this
                # early. EOF means every still-running writer was terminated.
                self.assertTrue(select.select([reader], [], [], 0.5)[0])
                self.assertEqual(os.read(reader, 16), b"")
                self.assertLess(time.monotonic(), deadline + 1)
            finally:
                os.close(reader)
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.communicate(timeout=4)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.communicate(timeout=2)

    def test_parent_dies_while_worker_lives(self):
        self.run_held_group(True)

    def test_sigterm_cleans_entire_group(self):
        self.run_held_group(False, signal.SIGTERM)

    def test_sigint_cleans_entire_group(self):
        self.run_held_group(False, signal.SIGINT)

    def test_sighup_cleans_entire_group(self):
        self.run_held_group(False, signal.SIGHUP)

    def test_invalid_readiness_never_writes_source(self):
        spec = importlib.util.spec_from_file_location("fixture_driver", DRIVE)
        driver = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(driver)
        for order in (b"RSF", b"SSF", b"FFR", b"S", b"R", b"F", b""):
            with self.subTest(order=order):
                # Deterministically observe writes, rather than race a mock
                # worker reading from stdin before group termination.
                r, w = os.pipe()
                os.write(w, order)
                os.close(w)
                with os.fdopen(r, "rb", buffering=0) as stdout:
                    proc = type("FakeProcess", (), {})()
                    proc.stdin, proc.stdout = BytesIO(), stdout
                    with self.assertRaises(ValueError):
                        driver.exercise(proc, "compiler", lambda: None, lambda _: None)
                    self.assertEqual(proc.stdin.getvalue(), b"")

    def test_late_fence_and_done_are_mandatory(self):
        with tempfile.TemporaryDirectory() as name:
            directory = Path(name)
            for order in ("FSR", "SFR", "SRF"):
                with self.subTest(order=order):
                    code = ("import os, select, signal\nsignal.alarm(7)\n"
                            f"os.write(1, {order[:2].encode()!r})\n"
                            "assert not select.select([0], [], [], 0.1)[0]\n"
                            f"os.write(1, {order[2:].encode()!r})\n"
                            "assert os.read(0, 1) == b'Q'\nos.write(1, b'AD')\n"
                            "os.close(1)\nwhile True: signal.pause()\n")
                    path = script(directory, code)
                    result = subprocess.run([sys.executable, "-I", str(DRIVE), str(path), "seal-only"],
                                            capture_output=True, timeout=4)
                    self.assertEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, b"bootstrap-confirmed\n")
            for order in ("RSF", "SSF", "FFR", "S", "R", "F", ""):
                with self.subTest(order=order):
                    path = script(directory, "import os\n" + f"os.write(1, {order.encode()!r})\n")
                    result = subprocess.run([sys.executable, "-I", str(DRIVE), str(path), "seal-only"],
                                            capture_output=True, timeout=4)
                    self.assertEqual(result.returncode, 1)
            # A positive handshake and reply alone must not fake successful
            # worker termination: the independent D receipt is required.
            path = script(directory, "import os\nos.write(1,b'FSR')\nos.read(0,1)\nos.write(1,b'A')\n")
            result = subprocess.run([sys.executable, "-I", str(DRIVE), str(path), "seal-only"],
                                    capture_output=True, timeout=4)
            self.assertEqual(result.returncode, 1)


if __name__ == "__main__":
    unittest.main()
