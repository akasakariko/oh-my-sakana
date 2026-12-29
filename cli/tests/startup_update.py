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
import hashlib
import http.server
import json
import os
import pty
import select
from pathlib import Path
import shutil
import socketserver
import ssl
import struct
import subprocess
import tempfile
import termios
import threading
import time

from inline_grid import InlineGrid
from login_picker import visible
from provider_presets import ephemeral_tls, QuietHandler
from pty_cleanup import close_pty_child

HOSTS = ("api.github.com", "github.com")
LATEST = "/repos/akasakariko/oh-my-sakana/releases/latest"
NIGHTLY_PAGE = "/repos/akasakariko/oh-my-sakana/releases?per_page=20&page=1"


def checkpoint(label):
    print(f"startup update PTY: {label}", flush=True)


def remaining(deadline, limit, stage):
    left = deadline - time.monotonic()
    if left <= 0:
        raise TimeoutError(f"startup update PTY fixture ran out of time: {stage}")
    return min(limit, left)


class UpdatePty:
    """Bounded local CLI PTY. All observed output belongs to this one case."""

    def __init__(self, master, label, deadline, columns):
        self.master = master
        self.label = label
        self.deadline = deadline
        self.stream = bytearray()
        self.sent_at = 0
        self.columns = columns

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

    def see(self, label, *, timeout=12, matches=None, at_caret=False):
        def ready():
            new = self.stream[self.sent_at:]
            if at_caret:
                # Fullscreen redraws changed cells, so after typing "!" the
                # wire may contain only the new cell, not the whole draft.
                # Require the complete new draft on the actual editor row.
                if not new:
                    return False
                grid = InlineGrid(36, self.columns)
                grid.feed(self.stream)
                return (grid.cursor_visible
                        and grid.lines()[grid.r].rstrip() == f"› {label}"
                        and grid.c == 2 + len(label))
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
        yield UpdatePty(master, label, deadline, columns)
    finally:
        checkpoint(f"{label}: begin teardown")
        close_pty_child(pid, master)
        checkpoint(f"{label}: child reaped")


def complete_paint(stream, offset, labels):
    """Whether one synchronized inline frame after `offset` repainted `labels`.

    A terminal resize can discard rows; enlarging the terminal is not a
    repaint. The inline renderer writes the whole live tail as one
    synchronized frame on a size change (see Screen::draw's full repaint).
    Require every label in rows of the same complete frame after `offset`, so
    an earlier stdout copy cannot count as the current offer.
    """
    begin = b"\x1b[?2026h"
    end = b"\x1b[?2026l"
    while (start := stream.find(begin, offset)) >= 0:
        stop = stream.find(end, start + len(begin))
        if stop < 0:
            return False
        rows = stream[start + len(begin):stop].split(b"\r\n")
        if all(any(visible(row, label) for row in rows) for label in labels):
            return True
        offset = stop + len(end)
    return False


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
        if host == HOSTS[0] and self.path == NIGHTLY_PAGE and getattr(
                self.server, "nightly_version", None):
            body = json.dumps([{
                "tag_name": "v" + self.server.nightly_version,
                "draft": False,
                "prerelease": True,
            }]).encode()
        else:
            if host != HOSTS[0] or self.path != LATEST:
                return self.send_error(503)  # checksum fails, never serve an archive
            version = self.server.version
            held = self.server.wait
            if held is not None and not held.wait(6):
                return self.send_error(503)
            if not version:
                return self.send_error(503)
            body = json.dumps({
                "tag_name": "v" + version,
                "draft": False,
                "prerelease": False,
            }).encode()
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
        # These wire assertions describe the complete classic composer paint.
        with update_pty(str(exe), ["--classic"], env, work[0], label, 132, deadline) as pty:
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
        see("my unsent draft", at_caret=True)
        server.wait.set()
        quiet(see, stream)
        send(b"!")
        see("my unsent draft!", at_caret=True)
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

        def burst():
            index = 0
            while not stop.is_set():
                resized(master, 33 + index % 2, 124 + index % 2)
                index += 1
                if index == 6:
                    started.set()
                stop.wait(.02)

        worker = threading.Thread(target=burst, daemon=True)
        worker.start()
        try:
            assert started.wait(remaining(deadline, 2, "start resize burst")), "resize burst failed to start"
            yield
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
        with hold_resize(master):
            os.write(master, b"\x1b[A\r\x1b[200~draft-after-resize\x1b[201~")
        wait(lambda: visible(screen, "draft-after-resize"), "draft reached composer before metadata")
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
        mark = len(screen)
        resized(master, 33, 124)
        title = f"OMS update: {version} → {server.version}"

        def selection_visible():
            return complete_paint(screen, mark, (title, "><> Update now",
                                                 "Skip for now", "Skip this version"))

        wait(selection_visible, "current version and selection in the resized viewport")
        assert server.requests[count:] == [(HOSTS[0], LATEST)]
        os.write(master, b"\r")
        wait(lambda: visible(screen, "Continuing with OMS"), "safe visible confirmation")
        assert server.requests[count + 1] == (HOSTS[0], LATEST)
        assert server.requests[count + 2][1].endswith(".sha256")

    # A round trip can discard rows; restoring the dimensions is not a
    # repaint. Verify a complete synchronized frame after each change: an
    # earlier stdout copy of the title cannot authorize Enter.
    count = len(server.requests)
    with geometry("same-size round trips preserve the complete grid") as (screen, wait, _, master):
        title = f"OMS update: {version} → {server.version}"
        labels = (title, "><> Update now", "Skip for now", "Skip this version")

        wait(lambda: visible(screen, "Skip this version"), "first update frame")
        os.write(master, b"\x1b[A")
        wait(lambda: visible(screen, "><> Update now"), "Update now selection repainted")
        for _ in range(2):
            mark = len(screen)
            resized(master, 12, 132)
            wait(lambda: complete_paint(screen, mark, labels), "complete frame after shrinking")
            mark = len(screen)
            resized(master, 36, 132)
            wait(lambda: complete_paint(screen, mark, labels), "complete frame after restoring")
            settle = time.monotonic() + .3
            wait(lambda: time.monotonic() >= settle, "same-size round trip settled")
            assert server.requests[count:] == [(HOSTS[0], LATEST)], "clipped frame confirmed"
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


def exercise_nightly(binary, root, server, deadline):
    binary = os.path.abspath(binary)
    version = subprocess.check_output(
        [binary, "--version"], text=True,
        timeout=remaining(deadline, 10, "Nightly --version")
    ).strip().split()[1]
    base, sep, suffix = version.partition("-nightly.")
    assert sep and suffix.endswith(".1"), version
    server.version = base  # equal core Stable is newer than its prerelease
    server.nightly_version = version[:-1] + "2"
    server.wait = None
    server.requests = []

    # Never update the input binary or the host HOME. The local metadata
    # server refuses all archive/checksum requests, including baseline
    # attempts, so this witness cannot replace even the disposable image.
    exe = root / "oms"
    shutil.copyfile(binary, exe)
    exe.chmod(0o700)
    home = root / "home"
    home.mkdir()
    workspace = root / "workspace"
    workspace.mkdir()
    env = {
        "PATH": os.defpath,
        "HOME": str(home),
        "SAKANA_HOME": str(home / ".sakana"),
        "TERM": "xterm-256color",
        "SAKANA_THEME": "dark",
        "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
        "SSL_CERT_FILE": str(root / "ca.pem"),
    }
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    def file_identity(info):
        return (info.st_dev, info.st_ino, info.st_size)

    def image_snapshot():
        # Keep only identity, size and SHA-256; read at most 1 MiB at
        # a time. No full-size binary retained or ever read at once.
        digest = hashlib.sha256()
        with exe.open("rb") as handle:
            identity = file_identity(os.fstat(handle.fileno()))
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
            assert file_identity(os.fstat(handle.fileno())) == identity
        assert file_identity(exe.stat()) == identity
        return identity, digest.hexdigest()

    old_image = image_snapshot()
    old_home = {p.relative_to(home) for p in home.rglob("*")}
    old_workspace = {p.relative_to(workspace) for p in workspace.rglob("*")}

    def unchanged():
        assert image_snapshot() == old_image

    def unchanged_manual():
        unchanged()
        assert {p.relative_to(home) for p in home.rglob("*")} == old_home
        assert {p.relative_to(workspace) for p in workspace.rglob("*")} == old_workspace

    failures = []

    def observe(label, args):
        start = len(server.requests)
        proc = subprocess.run(
            [exe, *args], env=env, cwd=workspace,
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
            timeout=remaining(deadline, 15, label),
        )
        hits = server.requests[start:]
        print(f"Nightly {label}: exit={proc.returncode} GETs={hits!r} "
              f"stdout={proc.stdout!r} stderr={proc.stderr!r}", flush=True)
        unchanged_manual()
        return proc, hits

    # Record all safe ordinary observations even if old code violates the
    # first expectation. This captures actual baseline advice/requests,
    # never a fabricated red from a different code path.
    proc, hits = observe("plain check", ["update", "--check"])
    if not (proc.returncode == 0 and not hits
            and f"Installed build: OMS {version}" in proc.stdout
            and "Nightly-stamped OMS cannot self-update" in proc.stdout
            and "oms update --check --channel nightly" in proc.stdout
            and "Latest:" not in proc.stdout
            and "Run `oms update` to install" not in proc.stdout):
        failures.append("plain check did not explain unsupported Nightly tracking")

    proc, hits = observe("plain update", ["update"])
    if not (proc.returncode != 0 and not hits
            and "Nightly-stamped OMS cannot self-update" in proc.stderr
            and "Updated " not in proc.stdout):
        failures.append("plain update attempted an unsupported channel replacement")

    proc, hits = observe("explicit stable query", ["update", "--check", "--channel", "stable"])
    if not (proc.returncode == 0 and hits == [(HOSTS[0], LATEST)]
            and f"Installed build: OMS {version}" in proc.stdout
            and "Requested channel:  stable" in proc.stdout
            and f"Latest:    OMS {base}" in proc.stdout
            and "Installed channel: not verified." in proc.stdout
            and "Query only; no channel or installation was changed." in proc.stdout):
        failures.append("explicit Stable metadata query regressed")

    proc, hits = observe("explicit nightly query", ["update", "--check", "--channel", "nightly"])
    if not (proc.returncode == 0 and hits == [(HOSTS[0], NIGHTLY_PAGE)]
            and f"Installed build: OMS {version}" in proc.stdout
            and "Requested channel:  nightly" in proc.stdout
            and f"Latest:    OMS {server.nightly_version}" in proc.stdout
            and "Installed channel: not verified." in proc.stdout
            and "Query only; no channel or installation was changed." in proc.stdout):
        failures.append("explicit Nightly metadata query regressed")

    proc, hits = observe("help", ["update", "--help"])
    normalized_help = " ".join(proc.stdout.split())
    # Clap's derive can remove a doc comment's trailing period; check
    # complete semantic phrases without relying on final punctuation.
    if not (proc.returncode == 0 and not hits
            and "Show update status without installing;" in normalized_help
            and "Nightly-stamped builds require --channel to query metadata" in normalized_help
            and "Inspect latest metadata for this channel without switching, downloading, or installing" in normalized_help):
        failures.append("update help did not qualify Nightly metadata behavior")

    start = len(server.requests)
    with update_pty(str(exe), [], env, workspace, "Nightly startup",
                    155, deadline) as terminal:
        terminal.see("Use /login")
        quiet_until = time.monotonic() + 3.2
        # Exercise the ordinary launch and paint, not a synthetic unit flag.
        # Match the already existing normal quiet observation window.
        terminal.see("Nightly startup settled", timeout=6.2,
                     matches=lambda _: time.monotonic() >= quiet_until)
        offered = (visible(terminal.stream, "Skip this version")
                   or visible(terminal.stream, "Update now"))
        # No input confirming or declining an update is sent.
    hits = server.requests[start:]
    print(f"Nightly startup: offered={offered!r} GETs={hits!r}", flush=True)
    unchanged()
    # Interactive login/session startup can perform its own normal writes;
    # update must not create any skipped-version receipt or change executable.
    assert not (home / ".sakana" / "skipped-release").exists()
    assert not (root / ".oms-updates-v1").exists()
    if offered or hits:
        failures.append("Nightly startup offered or looked up a Stable update")

    # doctor initializes a normal CLI log. Isolate it from the update
    # witnesses and from all caller credentials, config, cache, and temp files.
    lab = root / "doctor-witness"
    dh, dw, dc, dt = [lab / n for n in ("home", "workspace", "cache", "tmp")]
    for directory in (dh, dw, dc, dt):
        directory.mkdir(parents=True)
    original_home_paths = {p.relative_to(home) for p in home.rglob("*")}
    original_workspace_paths = {p.relative_to(workspace) for p in workspace.rglob("*")}
    contacted = threading.Event()

    class Reject(socketserver.BaseRequestHandler):
        def handle(self):
            contacted.set()  # accept and close; no responses or forwarding

    with socketserver.TCPServer(("127.0.0.1", 0), Reject) as deny:
        rejector = threading.Thread(
            target=deny.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )
        rejector.start()
        sink = f"http://127.0.0.1:{deny.server_address[1]}"
        doctor_env = {
            "PATH": os.defpath,
            "HOME": str(dh),
            "SAKANA_HOME": str(dh / ".sakana"),
            "XDG_CACHE_HOME": str(dc),
            "TMPDIR": str(dt),
            "SAKANA_BASE_URL": sink + "/v1",
            "HTTP_PROXY": sink,
            "HTTPS_PROXY": sink,
            "ALL_PROXY": sink,
        }
        try:
            doctor = subprocess.run(
                [exe, "doctor", "--engine", "builtin"],
                env=doctor_env, cwd=dw, stdin=subprocess.DEVNULL,
                capture_output=True, text=True,
                timeout=remaining(deadline, 15, "Nightly doctor"),
            )
        finally:
            deny.shutdown()
            rejector.join()
        pending_connection = bool(select.select([deny.socket], [], [], 0)[0])

    assert doctor.returncode == 0, (doctor.returncode, doctor.stderr)
    assert not contacted.is_set() and not pending_connection, "doctor unexpectedly contacted fixture"
    rows = doctor.stdout.splitlines()
    assert f"  version    {version}" in rows, doctor.stdout
    assert "  engine     builtin" in rows, doctor.stdout
    assert "  api key    unset (no Authorization header)" in rows, doctor.stdout
    install_rows = [row for row in rows if row.startswith("  install    ")]
    old_advice = "  install    OMS GitHub Release (manual updates: oms update)"
    new_advice = (
        "  install    OMS GitHub Release (Nightly-stamped build; "
        "self-update unavailable; metadata only: oms update --check --channel nightly)"
    )
    assert install_rows in ([old_advice], [new_advice]), (
        "unexpected doctor install report", install_rows
    )
    print(f"Nightly doctor: exit={doctor.returncode} install={install_rows!r}", flush=True)
    unchanged()
    assert {p.relative_to(home) for p in home.rglob("*")} == original_home_paths
    assert {p.relative_to(workspace) for p in workspace.rglob("*")} == original_workspace_paths
    assert not any(dw.iterdir()), "doctor unexpectedly wrote to workspace"
    if install_rows == [old_advice]:
        failures.append("Nightly doctor advertises refused manual update: " + old_advice)

    assert not failures, failures


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--source")
    parser.add_argument("--nightly-only", action="store_true")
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
                if options.nightly_only:
                    exercise_nightly(options.binary, root, server, deadline)
                else:
                    exercise(options.binary, options.source, root, server, deadline)
            finally:
                checkpoint("stop metadata fixture")
                server.shutdown()
    print("Interactive update prompt, restart/skip, pinning and fail-quiet checks passed.")
