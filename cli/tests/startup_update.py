"""Launch a release-stamped OMS in real PTYs against a metadata-only HTTPS fixture.

OMS_RELEASE_TAG=v1.0.0 cargo build --manifest-path cli/Cargo.toml --locked
python3 cli/tests/startup_update.py cli/target/debug/oms

The proxy only serves two pinned GitHub hosts on loopback; it never forwards
requests or serves executable bytes. Use a second source binary as --source
to also verify its offline startup. No changes to the system CA or user HOME.
"""
import argparse
import contextlib
import fcntl
import http.server
import json
import os
import pty
import re
import select
from pathlib import Path
import shutil
import ssl
import struct
import subprocess
import tempfile
import termios
import threading
import time

from login_picker import visible
from provider_presets import ephemeral_tls, QuietHandler
from pty_cleanup import close_pty_child

HOSTS = ("api.github.com", "github.com")
LATEST = "/repos/akasakariko/oh-my-sakana/releases/latest"


def checkpoint(label):
    print(f"startup update PTY: {label}", flush=True)


def remaining(deadline, limit, stage):
    left = deadline - time.monotonic()
    if left <= 0:
        raise TimeoutError(f"startup update PTY fixture ran out of time: {stage}")
    return min(limit, left)


class UpdatePty:
    """Bounded local CLI PTY. All observed output belongs to this one case."""

    def __init__(self, master, label, deadline):
        self.master = master
        self.label = label
        self.deadline = deadline
        self.stream = bytearray()
        self.sent_at = 0

    def send(self, data):
        remaining(self.deadline, 1, f"{self.label}: send input")
        self.sent_at = len(self.stream)
        assert os.write(self.master, data) == len(data)

    def paste(self, value):
        self.send(b"\x1b[200~" + value.encode() + b"\x1b[201~")
        time.sleep(.22)

    def submit(self, value):
        self.paste(value)
        self.send(b"\r")

    def wait(self, ready, label, *, timeout=12):
        deadline = min(self.deadline, time.monotonic() + timeout)
        while not ready():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AssertionError(f"{self.label}: timed out waiting for {label} ({len(self.stream)} bytes)")
            if not select.select([self.master], [], [], min(.08, remaining))[0]:
                continue
            try:
                data = os.read(self.master, 65536)
            except BlockingIOError:
                continue
            if not data:
                raise AssertionError(f"{self.label}: PTY closed while waiting for {label}")
            self.stream.extend(data)

    def see(self, label, *, timeout=12, matches=None):
        def ready():
            new = self.stream[self.sent_at:]
            return visible(new, label) if matches is None else matches(new)
        self.wait(ready, label, timeout=timeout)


@contextlib.contextmanager
def update_pty(binary, args, env, cwd, label, columns, deadline):
    remaining(deadline, 1, label)
    checkpoint(f"{label}: launch")
    pid, master = pty.fork()
    if not pid:
        try:
            os.chdir(cwd)
            os.execve(binary, [binary, *args], env)
        finally:
            os._exit(127)
    try:
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 36, columns, 0, 0))
        os.set_blocking(master, False)
        yield UpdatePty(master, label, deadline)
    finally:
        checkpoint(f"{label}: begin teardown")
        close_pty_child(pid, master)
        checkpoint(f"{label}: child reaped")


class PickerGrid:
    """Project OMS's synchronized, absolute row writes into the current PTY grid.

    A height reduction can discard alternate-buffer rows; enlarging the
    terminal is not a repaint. Unlike a grep of stdout, a discarded version
    label cannot count as visible until OMS sends that row again. This only
    interprets the absolute whole-row writes used by OMS, not arbitrary ANSI.
    """
    BEGIN = b"\x1b[?2026h"
    END = b"\x1b[?2026l"
    ROW = re.compile(rb"\x1b\[(\d+);1H\x1b\[2K(.*?)(?=\x1b\[\d+;1H\x1b\[2K|$)", re.S)

    def __init__(self, height):
        self.rows = [b""] * height
        self.offset = 0

    def resize(self, height):
        self.rows = (self.rows + [b""] * height)[:height]

    def read(self, stream):
        while (start := stream.find(self.BEGIN, self.offset)) >= 0:
            end = stream.find(self.END, start + len(self.BEGIN))
            if end < 0:
                return
            for match in self.ROW.finditer(stream, start + len(self.BEGIN), end):
                row = int(match[1]) - 1
                if 0 <= row < len(self.rows):
                    self.rows[row] = match[2]
            self.offset = end + len(self.END)

    def has(self, label):
        return any(visible(row, label) for row in self.rows)


class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in [host + ":443" for host in HOSTS]:
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        # Starting a draft cancels discovery, including during its TLS handshake.
        try:
            sock = self.server.tls.wrap_socket(self.connection, server_side=True)
        except (ssl.SSLEOFError, ConnectionResetError):
            return
        with sock:
            Metadata(sock, self.client_address, self.server)


class Metadata(QuietHandler):
    def do_GET(self):
        host = self.headers["Host"].removesuffix(":443")
        self.server.requests.append((host, self.path))
        if host != HOSTS[0] or self.path != LATEST:
            return self.send_error(503)  # checksum fails, never serve an archive
        version = self.server.version
        held = self.server.wait
        if held is not None and not held.wait(6):
            return self.send_error(503)
        if not version:
            return self.send_error(503)
        body = json.dumps({"tag_name": "v" + version, "draft": False, "prerelease": False}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with contextlib.suppress(ConnectionError):
            self.wfile.write(body)
            self.wfile.flush()


def exercise(binary, source, root, server, deadline):
    binary = os.path.abspath(binary)
    def command_timeout(label):
        return remaining(deadline, 10, label)

    version = subprocess.check_output([binary, "--version"], text=True,
                                      timeout=command_timeout("--version")).split()[1]
    # A private copy named oms: even an unexpected installer cannot touch the
    # input binary. Only the installed patch/version comes from the program.
    exe = root / "oms"
    shutil.copyfile(binary, exe)
    exe.chmod(0o700)
    newer = str(int(version.split(".")[0]) + 1) + ".0.0"
    next_version = newer[:-1] + "1"
    server.version = newer
    server.wait = None
    server.requests = []
    home = root / "home"
    home.mkdir()
    work = [root / "workspace-a", root / "workspace-b"]
    for path in work:
        path.mkdir()
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(home / ".sakana"),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
           "SSL_CERT_FILE": str(root / "ca.pem")}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    skip = home / ".sakana" / "skipped-release"

    @contextlib.contextmanager
    def launch(label, *args, idx=0, program=exe, columns=155):
        with update_pty(str(program), args, env, work[idx], label, columns, deadline) as pty:
            yield pty.send, pty.see, pty.paste, pty.submit, pty.stream

    @contextlib.contextmanager
    def geometry(label):
        with update_pty(str(exe), [], env, work[0], label, 132, deadline) as pty:
            yield pty.stream, pty.wait, pty.submit, pty.master

    def offer(see):
        see(f"OMS update: {version} → {server.version}", timeout=8)
        for label in ("Update now", "Skip for now", "Skip this version"):
            see(label, timeout=2)

    def quiet(see, stream, duration=3.2):
        deadline = time.monotonic() + duration
        see("quiet startup", timeout=duration+3, matches=lambda _: time.monotonic() >= deadline)
        assert not visible(stream, "Skip this version")

    for key, label in [(b"\r", "skip for now with Enter"), (b"\x1b", "skip with Escape")]:
        with launch(label) as (send, see, paste, _, _stream):
            offer(see)
            send(key)
            paste("still editing")
            see("still editing")
            assert not skip.exists()
    with launch("remember skipped version") as (send, see, _, _submit, _stream):
        offer(see)
        send(b"\x1b[B")
        time.sleep(.08)
        send(b"\r")
        skipped_by = min(deadline, time.monotonic() + 3)
        while not skip.exists() and time.monotonic() < skipped_by:
            time.sleep(.02)
        assert skip.read_text().strip() == newer
    count = len(server.requests)
    with launch("same version from a different workspace", idx=1) as (_, see, _, _submit, stream):
        see("Use /login")
        quiet(see, stream)
        assert server.requests[count:] == [(HOSTS[0], LATEST)]
    checkpoint("manual check and install ignore the remembered skip")
    check = subprocess.run([exe, "update", "--check"], env=env, cwd=work[1],
                           capture_output=True, check=True, timeout=command_timeout("manual update check"))
    assert f"Run `oms update` to install {newer}".encode() in check.stdout
    assert all(req == (HOSTS[0], LATEST) for req in server.requests)
    manual = subprocess.run([exe, "update"], env=env, cwd=work[1], capture_output=True, timeout=command_timeout("manual update"))
    assert manual.returncode != 0 and server.requests[-1][1].endswith(".sha256")
    server.requests.clear()
    server.version = next_version
    with launch("new version, failed asset request, continue editing", idx=1) as (send, see, paste, _, _stream):
        offer(see)
        send(b"\x1b[A")
        time.sleep(.08)
        send(b"\r")
        see("Update failed:", timeout=8)
        see("Continuing with OMS " + version)
        paste("working after failure")
        see("working after failure")
        assert server.requests[-1][1].endswith(".sha256")
    # If another release wins the race, explicit consent does not transfer to it.
    server.requests.clear()
    with launch("confirm only the displayed version") as (send, see, _, _submit, _stream):
        offer(see)
        server.version = next_version[:-1] + "2"
        send(b"\x1b[A")
        time.sleep(.08)
        send(b"\r")
        see("Latest release changed")
        assert server.requests == [(HOSTS[0], LATEST)] * 2

    for result in (version, None):
        server.version = result
        count = len(server.requests)
        with launch("up to date" if result else "offline metadata") as (_, see, _, _submit, stream):
            see("Use /login")
            quiet(see, stream)
            assert server.requests[count:] == [(HOSTS[0], LATEST)]
    server.version = newer[:-1] + "3"
    server.wait = threading.Event()
    count = len(server.requests)
    with launch("late answer leaves draft alone") as (send, see, paste, _, stream):
        see("Use /login")
        see("loopback check started", timeout=3, matches=lambda _: len(server.requests) > count)
        paste("my unsent draft")
        see("my unsent draft")
        server.wait.set()
        quiet(see, stream)
        send(b"!")
        see("my unsent draft!")
    server.wait = None
    count = len(server.requests)
    with launch("narrow terminal", columns=20) as (send, see, _, _, stream):
        see("narrow check started", timeout=15, matches=lambda _: len(server.requests) > count)
        quiet(see, stream)
        assert server.requests[count:] == [(HOSTS[0], LATEST)]
        send(b"draft")
        see("draft")
        assert not visible(stream, "Update now")
    count = len(server.requests)
    with geometry("shrink an active update choice") as (screen, wait, _, master):
        wait(lambda: visible(screen, "Skip this version"), "full-sized update picker")
        os.write(master, b"\x1b[A")
        time.sleep(.15)
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 6, 20, 0, 0))
        os.write(master, b"\r")
        time.sleep(.25)
        os.write(master, b"ok")
        wait(lambda: visible(screen, "ok"), "editing after shrinking an actionable picker")
        assert server.requests[count:] == [(HOSTS[0], LATEST)]
    def resized(master, rows, columns):
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))

    @contextlib.contextmanager
    def hold_resize(master):
        stop = threading.Event()
        started = threading.Event()
        completed = [0]

        def burst():
            index = 0
            while not stop.is_set():
                resized(master, 33 + index % 2, 124 + index % 2)
                index += 1
                completed[0] = index
                if index == 6:
                    started.set()
                stop.wait(.02)

        worker = threading.Thread(target=burst, daemon=True)
        worker.start()
        try:
            assert started.wait(remaining(deadline, 2, "start resize burst")), "resize burst failed to start"
            yield completed
        finally:
            stop.set()
            worker.join(2)
            assert not worker.is_alive(), "resize fixture thread did not stop"

    # Positive control: both sizes fit, the real resize settles, and the
    # still-pending response can present a normal picker after that repaint.
    server.wait = threading.Event()
    count = len(server.requests)
    with geometry("metadata after settling resize") as (screen, wait, _, master):
        wait(lambda: (visible(screen, "Use /login") and len(server.requests) > count),
             "interactive screen and blocked metadata")
        before = len(screen)
        resized(master, 33, 124)
        wait(lambda: b"\x1b[?2026l" in screen[before:], "resize settled and repainted")
        assert not visible(screen, "Skip this version")
        server.wait.set()
        wait(lambda: visible(screen, "Skip this version"), "normal offer after resize")
        os.write(master, b"\x1b")
        time.sleep(.1)
        os.write(master, b"resize-control")
        wait(lambda: visible(screen, "resize-control"), "Escape preserves editing after resize")
        assert server.requests[count:] == [(HOSTS[0], LATEST)]

    # A terminal's resize notifications may be coalesced. The Rust runtime
    # tests hold the actual repaint gate deterministically. This native PTY
    # instead orders real keys before metadata with a visible draft, not a
    # guess that the Python resize thread continuously holds the app's timer.
    server.wait = threading.Event()
    count = len(server.requests)
    with geometry("resized terminal accepts input before held metadata") as (screen, wait, _, master):
        wait(lambda: (visible(screen, "Use /login") and len(server.requests) > count),
             "first frame with metadata blocked")
        group = b"\x1b[A\r\x1b[200~draft-after-resize\x1b[201~"
        before = len(screen)
        with hold_resize(master) as completed:
            written = os.write(master, group)
        try:
            wait(lambda: visible(screen, "draft-after-resize"), "draft reached composer before metadata")
        except AssertionError:
            # Temporary diagnostic: log fixed synthetic marker counts, never raw
            # terminal output. A post-failure probe cannot rescue this case.
            def snapshot(phase, start):
                data = screen[start:]
                win = fcntl.ioctl(master, termios.TIOCGWINSZ, bytes(8))
                rows, cols, _, _ = struct.unpack("HHHH", win)
                frames = (data.count(PickerGrid.BEGIN), data.count(PickerGrid.END))
                marks = {m: visible(data, m) for m in
                         ("draft-", "after-resize", "draft-after-resize", "oms-diag-probe", "Skip this version")}
                checkpoint(f"resize draft diagnostic {phase}: input={written}/{len(group)} "
                           f"resizes={completed[0]} size={rows}x{cols} bytes={len(data)} "
                           f"frames={frames} released={server.wait.is_set()} markers={marks}")

            try:
                snapshot("before probe", before)
                offset = len(screen)
                probe = b"\x1b[200~oms-diag-probe\x1b[201~"
                count_written = os.write(master, probe)
                checkpoint(f"resize draft diagnostic probe input={count_written}/{len(probe)}")
                try:
                    wait(lambda: visible(screen[offset:], "oms-diag-probe"), "post-failure probe", timeout=.6)
                except AssertionError:
                    pass
                snapshot("after probe", offset)
            except Exception as diag_error:
                checkpoint(f"resize draft diagnostic unavailable: {type(diag_error).__name__}")
            raise
        server.wait.set()
        read_through = time.monotonic() + 3.2
        wait(lambda: time.monotonic() >= read_through, "read after the held metadata was released")
        assert not visible(screen, "Skip this version"), "delayed offer took the visible draft"
        assert server.requests[count:] == [(HOSTS[0], LATEST)], "unpainted offer confirmed"
    server.wait = None

    # Look only at the fresh viewport after a real resize and confirm only
    # once the exact release and selected action are shown. Rust tests above
    # the PTY layer exercise Enter queued against a stale paint.
    count = len(server.requests)
    with geometry("fresh version and selection before confirming a resized offer") as (screen, wait, _, master):
        wait(lambda: visible(screen, "Skip this version"), "offer before resize")
        os.write(master, b"\x1b[A")
        wait(lambda: visible(screen, "><> Update now"), "Update now selection repainted")
        grid = PickerGrid(33)
        grid.offset = len(screen)
        resized(master, 33, 124)
        title = f"OMS update: {version} → {server.version}"

        def selection_visible():
            grid.read(screen)
            return all(grid.has(label) for label in
                       (title, "><> Update now", "Skip for now", "Skip this version"))

        wait(selection_visible, "current version and selection in the resized viewport")
        assert server.requests[count:] == [(HOSTS[0], LATEST)]
        os.write(master, b"\r")
        wait(lambda: visible(screen, "Continuing with OMS"), "safe visible confirmation")
        assert server.requests[count + 1] == (HOSTS[0], LATEST)
        assert server.requests[count + 2][1].endswith(".sha256")

    # A round trip can end with the same rows/columns and logical selection
    # while the physical alternate buffer has lost them. Verify what's on the
    # current grid: an earlier stdout copy of the title cannot authorize Enter.
    count = len(server.requests)
    with geometry("same-size round trips preserve the complete grid") as (screen, wait, _, master):
        grid = PickerGrid(36)
        title = f"OMS update: {version} → {server.version}"

        def selected_on_grid():
            grid.read(screen)
            labels = (title, "><> Update now", "Skip for now", "Skip this version")
            return all(grid.has(label) for label in labels)

        wait(lambda: visible(screen, "Skip this version"), "first update frame")
        os.write(master, b"\x1b[A")
        wait(selected_on_grid, "original current grid has title and Update now selection")
        for _ in range(2):
            grid.resize(12)
            resized(master, 12, 132)
            assert not grid.has(title), "fixture did not clip the update title"
            time.sleep(.025)
            grid.resize(36)
            resized(master, 36, 132)
            settle = time.monotonic() + .3
            wait(lambda: time.monotonic() >= settle, "same-size round trip settled")
            assert server.requests[count:] == [(HOSTS[0], LATEST)], "clipped frame confirmed"
            assert selected_on_grid(), "same-size resize did not restore the whole current offer"
        os.write(master, b"\r")
        wait(lambda: visible(screen, "Continuing with OMS"), "fully repainted confirmation")
        assert server.requests[count + 1] == (HOSTS[0], LATEST)
        assert server.requests[count + 2][1].endswith(".sha256")

    for args, program in [(("--deny-network",), exe), (("--json",), exe)] + (
            [((), os.path.abspath(source))] if source else []):
        count = len(server.requests)
        with launch("interactive exclusion: " + (" ".join(args) or "source build"), *args, program=program) as (_, see, _, _submit, stream):
            see("Use /login")
            quiet(see, stream)
        assert len(server.requests) == count
    checkpoint("noninteractive command exclusions")
    for args in (["install"], ["--version"], ["-p", "fixture", "--json"], []):
        count = len(server.requests)
        proc = subprocess.run([exe, *args], env=env, cwd=work[1], stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              timeout=command_timeout(f"noninteractive {args}"))
        assert b"Skip this version" not in proc.stdout + proc.stderr and len(server.requests) == count
    assert skip.read_text().strip() == newer


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--source")
    options = parser.parse_args()
    # Finish the assertions before the installer's 180s watchdog. Leave room
    # for the fixture-owned PTY child reap and server/temporary-dir teardown.
    deadline = time.monotonic() + 155
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            checkpoint("prepare loopback TLS")
            server.tls = ephemeral_tls(root, HOSTS)
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                exercise(options.binary, options.source, root, server, deadline)
            finally:
                checkpoint("stop metadata fixture")
                server.shutdown()
    print("Interactive update prompt, restart/skip, pinning and fail-quiet checks passed.")
