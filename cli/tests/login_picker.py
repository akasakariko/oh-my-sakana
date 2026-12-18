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


@contextlib.contextmanager
def terminal(binary, env, work, *args):
    pid, fd = pty.fork()
    if not pid:
        os.chdir(work)
        os.execve(binary, [binary, *args], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 155, 0, 0))
    stream = bytearray()
    mark = 0

    def send(data):
        nonlocal mark
        mark = len(stream)
        os.write(fd, data)

    def see(text):
        deadline = time.monotonic() + 180
        while not visible(stream[mark:], text):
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
            for label in ("OpenAI API", "DeepSeek", "OpenCode Go", "Command Code GOAT"):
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
        for i, (host, (provider, _, _, _, catalog)) in enumerate(SERVICES.items(), 1):
            count = len(server.posts)
            submit("/login")
            see("Sign in to OMS")
            choose_api(i)
            see("API key (hidden)")
            paste(server.keys[host])
            send(b"\r")
            see("Use /model to select a model.")
            assert len(server.posts) == count, "login submitted a turn"
            model = catalog[0]["id"]
            submit("/model " + provider + "/" + model)
            see("Model")
            submit("fixture turn " + provider)
            see("answer-" + provider)
            assert server.posts[-1][0] == provider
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
        submit("same live account")
        see("answer-commandcode-goat")
        assert server.posts[-1][0] == "commandcode-goat"
        vault.write_text(original)

    # The saved provider remains routable after restarting with no env keys.
    with terminal(binary, env, work, "resume", "--last") as (_, see, _, submit, _):
        see("Resumed")
        submit("after restart")
        see("answer-commandcode-goat")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as fixture:
            fixture.keys = {host: secrets.token_hex(16) for host in SERVICES}
            fixture.posts = []
            fixture.tls = ephemeral_tls(root)
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                baseline = "--baseline" in sys.argv[2:]
                exercise(os.path.abspath(sys.argv[1]), root, fixture, baseline)
            finally:
                fixture.shutdown()
    print("PASS: baseline opens ChatGPT directly" if baseline else
          "PASS: API login, cancellation, no key echoes, explicit switching, three providers and restart")
