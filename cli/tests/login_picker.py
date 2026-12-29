"""Real /login → provider → hidden key → /model. Local synthetic HTTPS only."""
import contextlib
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import secrets
import select
import struct
import sys
import tempfile
import termios
import threading
import time
import unicodedata

from provider_presets import Loopback, SERVICES, ephemeral_tls
from pty_cleanup import close_pty_child


def visible(stream, label):
    # Ratatui skips blank cells with cursor-position sequences. Compare the
    # visible words, not the particular ANSI instructions used between them.
    plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", stream)
    return b"".join(label.encode().split()) in b"".join(plain.split())


class _AltGrid:
    """Minimal VT screen tracker for ratatui cell-diff frames on AltScreen."""

    _TOKEN = re.compile(
        rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[([0-?]*)([ -/]*)([@-~])|\x1b[@-Z\\^_]"
    )

    def __init__(self):
        self.active = False
        self.rows = {}
        self.r = 1
        self.c = 1
        self.touched = set()
        self._pending = bytearray()

    def clone(self):
        copy = _AltGrid()
        copy.active = self.active
        copy.rows = {r: dict(cols) for r, cols in self.rows.items()}
        copy.r = self.r
        copy.c = self.c
        copy._pending = bytearray(self._pending)
        return copy

    def feed(self, data):
        buf = self._pending + data
        self._pending.clear()
        pos = 0
        n = len(buf)
        while pos < n:
            esc = buf.find(b"\x1b", pos)
            if esc < 0:
                self._write_text(buf[pos:])
                break
            if esc > pos:
                self._write_text(buf[pos:esc])
            m = self._TOKEN.match(buf, esc)
            if not m:
                # Incomplete escape sequence at end of read chunk: keep for next feed.
                limit = 65536 if buf[esc:esc + 2] == b"\x1b]" else 64
                if n - esc < limit:
                    self._pending.extend(buf[esc:])
                    break
                pos = esc + 1
                continue
            seq = m.group(0)
            if seq == b"\x1b[?1049h":
                self.active = True
                self.rows.clear()
                self.r = self.c = 1
            elif seq == b"\x1b[?1049l":
                self.active = False
                self.rows.clear()
            elif self.active and m.group(3):
                params = m.group(1)
                final = m.group(3)
                if final in (b"H", b"f"):
                    parts = params.split(b";") if params else []
                    self.r = int(parts[0]) if parts and parts[0].isdigit() else 1
                    self.c = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 1
                elif final == b"J" and params in (b"2", b"3"):
                    self.rows.clear()
                elif final == b"K":
                    row = self.rows.setdefault(self.r, {})
                    if params == b"2":
                        row.clear()
                    elif params in (b"", b"0"):
                        for col in [col for col in row if col >= self.c]:
                            del row[col]
                    self.touched.add(self.r)
            pos = m.end()

    def _write_text(self, chunk):
        if not self.active:
            return
        # Hold back an incomplete trailing UTF-8 multibyte sequence.
        end = len(chunk)
        for back in range(1, min(4, end) + 1):
            b = chunk[end - back]
            if b < 0x80:
                break
            if b >= 0xC0:
                expected = 2 if b < 0xE0 else (3 if b < 0xF0 else 4)
                if back < expected:
                    self._pending.extend(chunk[end - back:])
                    chunk = chunk[:end - back]
                break
        text = chunk.decode("utf-8", errors="ignore")
        for ch in text:
            if ch == "\r":
                self.c = 1
            elif ch == "\n":
                self.r += 1
            elif ch >= " ":
                row = self.rows.setdefault(self.r, {})
                row[self.c] = ch
                self.touched.add(self.r)
                w = 2 if unicodedata.east_asian_width(ch) in ("F", "W") else 1
                if w == 2:
                    row[self.c + 1] = ""
                self.c += w

    def row_bytes(self, r):
        row = self.rows.get(r)
        if not row:
            return b""
        max_c = max(row)
        return "".join(row.get(col, " ") for col in range(1, max_c + 1)).encode()

    def visible_touched(self, label):
        if not self.active:
            return False
        return any(visible(self.row_bytes(r), label) for r in self.touched)


def see_notice_expire(see, notice):
    # A synchronized frame must first paint the notice on a row, and a later
    # synchronized frame must update that same row without the notice, with no
    # further input. Replays ratatui cell-diff frames against the alt-screen
    # state from when the triggering key was sent.
    frame_re = re.compile(rb"\x1b\[\?2026h(.*?)\x1b\[\?2026l", re.S)

    def expired(output):
        grid = see._mark_grid()
        notice_row = None
        pos = 0
        for m in frame_re.finditer(output):
            if m.start() > pos:
                grid.feed(output[pos:m.start()])
            grid.touched.clear()
            grid.feed(m.group(1))
            pos = m.end()
            if notice_row is None:
                for row in grid.touched:
                    if visible(grid.row_bytes(row), notice):
                        notice_row = row
                        break
            elif notice_row in grid.touched and not visible(grid.row_bytes(notice_row), notice):
                return True
        return False

    see(f"expiry of {notice!r} without new input", timeout=8, matches=expired)


@contextlib.contextmanager
def terminal(binary, env, work, *args, columns=155, before_launch=b""):
    pid, fd = pty.fork()
    if not pid:
        os.chdir(work)
        if before_launch:
            os.write(1, before_launch)
        os.execve(binary, [binary, *args], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 36, columns, 0, 0))
    stream = bytearray()
    mark = 0
    grid = _AltGrid()
    mark_grid = grid.clone()
    # Continuously drain the PTY master into a side queue so small kernel PTY
    # buffers (1 KiB on macOS) cannot stall the child during sleeps/polls, while
    # keeping `stream` mutations strictly on the caller thread.
    wake_r, wake_w = os.pipe()
    inbox = []
    eof = False
    cond = threading.Condition()

    def reader():
        nonlocal eof
        try:
            while True:
                try:
                    ready, _, _ = select.select([fd, wake_r], [], [])
                except OSError:
                    break
                if wake_r in ready:
                    break
                if fd in ready:
                    try:
                        chunk = os.read(fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    with cond:
                        inbox.append(chunk)
                        cond.notify_all()
        finally:
            with cond:
                eof = True
                cond.notify_all()

    thread = threading.Thread(target=reader, daemon=True)
    thread.start()

    def drain():
        with cond:
            chunks = inbox[:]
            inbox.clear()
        for chunk in chunks:
            stream.extend(chunk)
            grid.feed(chunk)

    def send(data):
        nonlocal mark, mark_grid
        drain()
        mark = len(stream)
        mark_grid = grid.clone()
        grid.touched.clear()
        os.write(fd, data)

    def see(text, *, timeout=180, matches=None):
        deadline = time.monotonic() + timeout

        def ready():
            drain()
            output = stream[mark:]
            if matches is not None:
                return matches(output)
            return visible(output, text) or grid.visible_touched(text)

        while not ready():
            left = deadline - time.monotonic()
            if left <= 0:
                raise AssertionError("Missing terminal result: " + text + f" ({len(stream)} bytes received)")
            with cond:
                if not inbox:
                    if eof:
                        raise AssertionError(
                            "Child exited before terminal result: " + text + f" ({len(stream)} bytes received)"
                        )
                    cond.wait(min(left, .1))

    see._mark_grid = lambda: mark_grid.clone()

    def paste(text):
        send(b"\x1b[200~" + text.encode() + b"\x1b[201~")
        time.sleep(.22)

    def submit(text):
        paste(text)
        send(b"\r")

    try:
        yield send, see, paste, submit, stream
    finally:
        try:
            try:
                os.write(wake_w, b"x")
            except OSError:
                pass
            thread.join(timeout=1)
            for pipe_fd in (wake_r, wake_w):
                try:
                    os.close(pipe_fd)
                except OSError:
                    pass
        finally:
            close_pty_child(pid, fd)


def exercise(binary, root, server, baseline):
    home = root / "home"
    work = root / "work"
    cfg = home / ".sakana"
    work.mkdir()
    home.mkdir()
    (work / "note.txt").write_text("fixture-result")
    browser = root / "xdg-open"
    browser.write_text('#!/bin/sh\ntouch "$HOME/browser-opened"\n')
    browser.chmod(0o700)
    env = {"PATH": str(root) + ":" + os.defpath, "HOME": str(home), "SAKANA_HOME": str(cfg),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark", "SSL_CERT_FILE": str(root / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    with terminal(binary, env, work) as (send, see, paste, submit, stream):
        see("Use /login")
        submit("/login")
        if baseline:
            deadline = time.monotonic() + 20
            while not (home / "browser-opened").exists():
                assert time.monotonic() < deadline, "baseline did not open ChatGPT directly"
                time.sleep(.05)
            assert b"API key provider" not in stream and b"Sign in to OMS" not in stream
            return
        see("Sign in to OMS")
        assert not (home / "browser-opened").exists()
        send(b"\x1b")
        see("Sign-in cancelled")
        paste("unsent-draft")
        see("unsent-draft")
        send(b"\x0c")
        see("Sign in to OMS")

        def choose_api(index):
            send(b"\x1b[B")
            time.sleep(.08)
            send(b"\r")
            see("API key provider")
            for label in ("OpenAI API", "DeepSeek", "OpenCode Go", "Vercel Token Pass", "Command Code GOAT"):
                see(label)
            for _ in range(index):
                send(b"\x1b[B")
                time.sleep(.08)
            send(b"\r")

        choose_api(1)
        see("API key (hidden)")
        send(b"\r")
        see("No saved key available")
        assert not server.posts
        rejected = "cancelled-" + secrets.token_hex(14)
        paste(rejected)
        send(b"\x1b")
        see("Sign-in cancelled")
        assert b"unsent-draft" in stream and not server.posts
        assert not (cfg / "credentials.json").exists()
        send(b"\x7f" * len("unsent-draft"))
        time.sleep(.3)
        for i, (host, (provider, _, _, _, catalog)) in enumerate(SERVICES.items()):
            count = len(server.posts)
            state = cfg / "state.json"
            before = state.read_bytes() if state.exists() else None
            submit("/login")
            see("Sign in to OMS")
            choose_api(i)
            see("API key (hidden)")
            if provider == "vercel-token-pass":
                see("Restrict to Token Pass only")
                see("paid AI Gateway credits")
            paste(server.keys[host])
            send(b"\r")
            see("Use /model to select a model.")
            assert len(server.posts) == count, "login submitted a turn"
            assert (state.read_bytes() if state.exists() else None) == before, "registration selected a default"
            model = catalog[0]["id"]
            if provider == "vercel-token-pass":
                catalog_state = json.loads((cfg / "models.json").read_text())["providers"]
                entries = next(p["models"] for p in catalog_state if p["id"] == "builtin/vercel-token-pass")
                assert {entry["id"] for entry in entries} == {"zai/glm-5.3", "moonshotai/kimi-k3.1-pro"}
                submit("/model")
                see("moonshotai/kimi-k3.1-pro")
                send(model.encode())
                time.sleep(.1)
                send(b"\r")
            else:
                submit("/model " + provider + "/" + model)
            see("Model")
            submit("fixture turn " + provider)
            see("answer-" + provider)
            see("state=done:app=sakana-code")
            assert server.posts[-1][0] == provider
            with terminal(binary, env, work) as (_, ready, _, ask, _):
                ready(model)
                ask("fresh process " + provider)
                ready("answer-" + provider)
                assert server.posts[-1][0] == provider
                assert "fixture turn" not in json.dumps(server.posts[-1][1]["input"])
                if provider in ("opencode-go", "openai"):
                    # Verify authenticated replies, not just a retained footer.
                    # /clear must preserve the selected provider, but not history.
                    ids = {server.posts[-1][2]}
                    previous = "fresh process " + provider
                    for turn in range(2):
                        ready("state=done:app=sakana-code")
                        ask("/clear")
                        ready("Ask OMS")
                        marker = f"after clear {provider} {turn}"
                        ask(marker)
                        ready("answer-" + provider)
                        target, request, sid, *_ = server.posts[-1]
                        body = json.dumps(request["input"])
                        assert target == provider and request["model"] == model
                        assert marker in body and previous not in body and sid and sid not in ids
                        previous = marker
                        ids.add(sid)
            if provider == "vercel-token-pass":
                count = len(server.posts)
                server.pass_error = (429, "rate_limit_exceeded", "Your Vercel Token Pass 5-hour limit is used up.")
                try:
                    submit("blocked fixture turn")
                    see("Vercel Token Pass 5-hour limit reached. Retry in 137 seconds.")
                finally:
                    server.pass_error = None
                assert [post[0] for post in server.posts[count:]] == [provider]
            if i == 1:
                submit("/login")
                see("Sign in to OMS")
                choose_api(i)
                see("fresh OMS session")
        assert not (home / "browser-opened").exists()
        vault = cfg / "credentials.json"
        assert vault.stat().st_mode & 0o777 == 0o600
        for key in server.keys.values():
            assert key in vault.read_text()
            assert not visible(stream, key)
        assert rejected not in vault.read_text() and rejected.encode() not in stream
        for path in cfg.rglob("*"):
            if path.is_file() and path != vault:
                body = path.read_bytes()
                assert not any(k.encode() in body for k in [rejected, *server.keys.values()])
        assert "unsent-draft" not in json.dumps(server.posts)
        assert not (cfg / "providers.json").exists()

        # Another OMS process rotates a key. Rebuilding *this* live client for
        # a permission-mode change must not move its existing history to it.
        original = vault.read_text()
        last_key = server.keys["api.commandcode.ai"]
        vault.write_text(original.replace(last_key, secrets.token_hex(16)))
        send(b"\x1b[Z")
        see("Permission mode")
        count = len(server.posts)
        submit("same live account")
        # A repaint can contain the previous answer. Require a newly
        # authenticated request carrying this specific post-rotation prompt.
        deadline = time.monotonic() + 15
        while len(server.posts) == count:
            assert time.monotonic() < deadline, "no authenticated request after credential rotation"
            time.sleep(.05)
        assert server.posts[-1][0] == "commandcode-goat"
        assert "same live account" in json.dumps(server.posts[-1][1]["input"])
        see("answer-commandcode-goat")
        vault.write_text(original)

    # The saved provider remains routable after restarting with no env keys.
    with terminal(binary, env, work, "resume", "--last") as (_, see, _, submit, _):
        see("Resumed")
        submit("after restart")
        see("answer-commandcode-goat")


def marker_errors(binary, root, fixture):
    """Exercise both sides of the key-save boundary with real /login processes."""
    home, work = root / "marker-home", root / "marker-work"
    cfg = home / ".sakana"
    home.mkdir()
    work.mkdir()
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(cfg),
           "TERM": "xterm-256color", "SSL_CERT_FILE": str(root / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{fixture.server_port}"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    host = "api.openai.com"
    original, replacement = fixture.keys[host], secrets.token_hex(16)

    def login(send, see, submit, secret=None):
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.08)
        send(b"\r")
        see("API key provider")
        send(b"\r")  # OpenAI
        see("API key (hidden)")
        if secret is None:
            see("leave blank to keep saved key")
            send(b"\r")
        else:
            submit(secret)

    with terminal(binary, env, work) as (send, see, _, submit, _):
        see("Use /login")
        login(send, see, submit, original)
        see("Use /model to select a model.")
        marker = cfg / "enabled-providers" / "openai"
        marker.unlink()
        marker.mkdir()  # A directory is not a writable activation marker.
        vault = cfg / "credentials.json"
        before = vault.read_bytes()
        login(send, see, submit, replacement)
        see("remember selected provider")
        assert vault.read_bytes() == before
        print("PASS: blocked activation rejected before replacing the saved key")
        marker.rmdir()
        mode = marker.parent.stat().st_mode
        marker.parent.chmod(0o500)
        try:
            if os.access(marker.parent, os.W_OK):
                print("SKIP: post-save marker denial requires a non-privileged Unix user")
                return
            login(send, see, submit, replacement)
            see("API key saved, but provider setup did not finish")
            assert replacement in vault.read_text() and original not in vault.read_text()
        finally:
            marker.parent.chmod(mode & 0o777)
        # An error must not swap the account pinned by the existing process.
        submit("/model openai/gpt-5")
        see("Model")
        submit("original account after setup failure")
        see("answer-openai")
        see("state=done:app=sakana-code")
    fixture.keys[host] = replacement
    try:
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("initial chat frame", matches=lambda output: b"\x1b[?2026l" in output)
            login(send, see, submit)
            see("Saved key selected")
            submit("/model openai/gpt-5")
            see("Model")
            submit("new process uses the saved account")
            see("answer-openai")
            see("state=done:app=sakana-code")
            print("PASS: partial save reported, current account unchanged, fresh process recovered")
    finally:
        fixture.keys[host] = original


def env_restart(binary, root, fixture, expect_missing=False):
    # Non-default config location: no OS store or reusable file credential.
    # One preset is explicitly activated; another key is merely present.
    home, work, cfg = root / "env-home", root / "env-work", root / "env-config"
    home.mkdir()
    work.mkdir()
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(cfg),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark", "SSL_CERT_FILE": str(root / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{fixture.server_port}",
           "DEEPSEEK_API_KEY": fixture.keys["api.deepseek.com"],
           "OPENCODE_API_KEY": fixture.keys["opencode.ai"]}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    with terminal(binary, env, work) as (send, see, _, submit, _):
        see("Use /login")
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("API key provider")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("Use the configured environment key")
        send(b"\r")
        see("Use /model to select a model.")
        submit("/model deepseek/deepseek-v4-pro")
        see("Model")
        submit("env-only before restart")
        see("answer-deepseek")
    with terminal(binary, env, work, "resume", "--last") as (_, see, _, submit, _):
        if expect_missing:
            see("unavailable provider or different credentials")
            return
        see("Resumed")
        count = len(fixture.posts)
        submit("env-only after restart")
        deadline = time.monotonic() + 15
        while len(fixture.posts) == count:
            assert time.monotonic() < deadline, "restored environment provider did not receive the new turn"
            time.sleep(.05)
        assert "env-only after restart" in json.dumps(fixture.posts[-1][1]["input"])
        see("answer-deepseek")
    assert not (cfg / "credentials.json").exists()
    assert (cfg / "enabled-providers" / "deepseek").read_bytes() == b""
    assert not (cfg / "enabled-providers" / "opencode-go").exists()
    assert not any(h == "opencode.ai:443" for h in fixture.targets)
    for path in cfg.rglob("*"):
        if path.is_file():
            assert env["DEEPSEEK_API_KEY"].encode() not in path.read_bytes()
    without_key = dict(env)
    del without_key["DEEPSEEK_API_KEY"]
    with terminal(binary, without_key, work) as (_, see, _, _, _):
        see("Use /login")
    with terminal(binary, without_key, work, "resume", "--last") as (_, see, _, _, _):
        see("unavailable provider or different credentials")


class ObservedLoopback(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), ObservedLoopback) as fixture:
            fixture.keys = {host: secrets.token_hex(16) for host in SERVICES}
            fixture.posts = []
            fixture.targets = []
            fixture.tls = ephemeral_tls(root)
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                baseline = "--baseline" in sys.argv[2:]
                binary = os.path.abspath(sys.argv[1])
                if "--env-baseline" in sys.argv[2:]:
                    env_restart(binary, root, fixture, expect_missing=True)
                elif "--marker-errors" in sys.argv[2:]:
                    marker_errors(binary, root, fixture)
                else:
                    exercise(binary, root, fixture, baseline)
                    if not baseline:
                        marker_errors(binary, root, fixture)
                        fixture.targets.clear()
                        env_restart(binary, root, fixture)
            finally:
                fixture.shutdown()
    if "--env-baseline" in sys.argv[2:]:
        print("PASS: reproduced missing environment-provider activation on restart")
    elif "--marker-errors" in sys.argv[2:]:
        pass  # marker_errors reports each executed case.
    elif baseline:
        print("PASS: baseline opens ChatGPT directly")
    else:
        print("PASS: API login, explicit switching, live key pinning, stored and environment-only resume")
