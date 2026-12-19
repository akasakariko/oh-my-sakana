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
import signal
import struct
import sys
import tempfile
import termios
import threading
import time

from provider_presets import Loopback, SERVICES, ephemeral_tls


def visible(stream, label):
    # Ratatui skips blank cells with cursor-position sequences. Compare the
    # visible words, not the particular ANSI instructions used between them.
    plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", stream)
    return b"".join(label.encode().split()) in b"".join(plain.split())


def see_notice_expire(see, notice):
    # The same terminal row must first show the notice and then be erased and
    # replaced without any more input. Match complete row writes, even when
    # both writes arrived in the same PTY read.
    row_update = re.compile(
        rb"\x1b\[(\d+);1H\x1b\[2K(.*?)(?=\x1b\[\d+;\d+H|\x1b\[\?2026l)", re.S)

    def expired(output):
        notice_row = None
        for row, content in row_update.findall(output):
            if visible(content, notice):
                notice_row = row
            elif row == notice_row:
                return True
        return False

    see(f"expiry of {notice!r} without new input", timeout=8, matches=expired)


@contextlib.contextmanager
def terminal(binary, env, work, *args, columns=155):
    pid, fd = pty.fork()
    if not pid:
        os.chdir(work)
        os.execve(binary, [binary, *args], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 36, columns, 0, 0))
    stream = bytearray()
    mark = 0

    def send(data):
        nonlocal mark
        mark = len(stream)
        os.write(fd, data)

    def see(text, *, timeout=180, matches=None):
        deadline = time.monotonic() + timeout

        def ready():
            output = stream[mark:]
            return visible(output, text) if matches is None else matches(output)

        while not ready():
            if time.monotonic() > deadline:
                raise AssertionError("Missing terminal result: " + text + f" ({len(stream)} bytes received)")
            if select.select([fd], [], [], .1)[0]:
                stream.extend(os.read(fd, 65536))

    def paste(text):
        send(b"\x1b[200~" + text.encode() + b"\x1b[201~")
        time.sleep(.22)

    def submit(text):
        paste(text)
        send(b"\r")

    try:
        yield send, see, paste, submit, stream
    finally:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        os.close(fd)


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
                else:
                    exercise(binary, root, fixture, baseline)
                    if not baseline:
                        fixture.targets.clear()
                        env_restart(binary, root, fixture)
            finally:
                fixture.shutdown()
    if "--env-baseline" in sys.argv[2:]:
        print("PASS: reproduced missing environment-provider activation on restart")
    elif baseline:
        print("PASS: baseline opens ChatGPT directly")
    else:
        print("PASS: API login, explicit switching, live key pinning, stored and environment-only resume")
