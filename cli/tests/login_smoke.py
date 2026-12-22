"""Clean-home OMS login through a local HTTPS stand-in. No real account or browser."""
import base64
import errno
import fcntl
import hashlib
import http.server
import json
import os
from pathlib import Path
import pty
import select
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
from types import SimpleNamespace
import time
import urllib.parse
import urllib.request

from inline_grid import SynchronizedRows
from login_picker import terminal, visible
from provider_presets import ModelAPI, QuietHandler, ephemeral_tls
from provider_switch import Endpoint

AUTH = "auth.openai.com"
API = "api.openai.com"
DRAFT = "draft-kept-during-login"


def b64(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in {AUTH + ":443", API + ":443", "opencode.ai:443"}:
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        with self.server.tls.wrap_socket(self.connection, server_side=True) as sock:
            if self.path == "opencode.ai:443":
                GoAPI(sock, self.client_address, self.server.go)
            else:
                OpenAI(sock, self.client_address, self.server)


class GoAPI(ModelAPI):
    def do_GET(self):
        if self.server.release_catalog is None:
            return super().do_GET()
        if service := self.fixture(2):
            self.server.catalog_requested.set()
            if not self.server.release_catalog.wait(timeout=60):
                return self.send_error(504)
            models = [dict(service[4][0], id="other-chat"), *service[4]]
            self.body(json.dumps({"data": models}).encode(), "application/json")


class OpenAI(QuietHandler):
    def reply(self, body, mime="application/json"):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        host = self.headers.get("Host", "").removesuffix(":443")
        if (host, self.path) == (AUTH, "/.well-known/jwks.json"):
            return self.reply({"keys": [self.server.jwk]})
        if (host, self.path) == (API, "/v1/models") and self.authorized():
            ready = getattr(self.server, "effort_recovery_ready", None)
            if ready is not None and not ready.is_set():
                status = self.server.effort_recovery_status
                if status in (401, 403, 503) and getattr(self.server, "compact_catalog_failure", False):
                    # Allow the blocked-submission checks to distinguish a newly
                    # appended warning from an old one within the same viewport.
                    reason = self.responses[status][0]
                    body = f"<p>{reason} (OMS fixture).</p>".encode()
                    self.send_response(status)
                    self.send_header("Connection", "close")
                    self.send_header("Content-Type", self.error_content_type)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    self.close_connection = True
                    return
                return self.send_error(status)
            models = []
            for slug in self.server.slugs:
                model = {"slug": slug, "visibility": "list", "display_name": "Fixture Subscription " + slug,
                         "default_reasoning_level": "medium"}
                levels = getattr(self.server, "levels_by_slug", {}).get(slug, self.server.efforts)
                if levels is not None:
                    model["supported_reasoning_levels"] = levels
                models.append(model)
            return self.reply({"models": models})
        self.send_error(404)

    def authorized(self):
        auth = self.headers.get("Authorization")
        if renewal := getattr(self.server, "renewal", None):
            renewal.events.append((self.path, auth))
            return auth == "Bearer fixture-renewed"
        return auth == "Bearer fixture-access"

    def renew(self, form):
        renewal = self.server.renewal
        if (form.get("client_id") != ["fixture"]
                or form.get("refresh_token") != ["fixture-unused"]
                or form.get("resource") != ["https://" + API + "/v1"]):
            return self.send_error(400)
        outcome = renewal.outcome
        renewal.events.append(("renewal", outcome))
        if outcome == "disconnect":
            # Simulate an interrupted local transport before the stand-in
            # consumes the refresh grant or sends response headers.
            self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            self.close_connection = True
            return
        if outcome in (401, 403):
            return self.send_error(outcome)
        if outcome == "invalid-grant":
            data = b'{"error":"invalid_grant"}'
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if outcome == "malformed":
            return self.reply({"unexpected": "fixture"})
        assert outcome == 200
        return self.reply({"token_type": "Bearer", "expires_in": 3600,
                           "access_token": "fixture-renewed", "refresh_token": "fixture-next"})

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        host = self.headers.get("Host", "").removesuffix(":443")
        if (host, self.path) == (AUTH, "/api/accounts/oauth/token"):
            form = urllib.parse.parse_qs(body.decode())
            if form.get("grant_type") == ["refresh_token"]:
                return self.renew(form) if getattr(self.server, "renewal", None) else self.send_error(400)
            if (form["code"] != ["fixture-grant"]
                    or form["client_id"] != ["fixture-registered"]
                    or b64(hashlib.sha256(form["code_verifier"][0].encode()).digest()) != self.server.challenge):
                return self.send_error(400)
            claims = {"iss": "https://" + AUTH, "aud": "fixture-registered",
                      "exp": int(time.time()) + 120, "sub": "fixture-subject",
                      "nonce": self.server.nonce}
            header = {"alg": "RS256", "kid": "fixture"}
            signing = ".".join(b64(json.dumps(obj).encode()) for obj in (header, claims))
            sig = subprocess.check_output(
                ["openssl", "dgst", "-sha256", "-sign", self.server.signing_key],
                input=signing.encode(),
            )
            return self.reply({"token_type": "Bearer", "expires_in": 3600,
                               "access_token": "fixture-access", "refresh_token": "fixture-refresh",
                               "scope": "chatgpt.tokens.use.direct", "id_token": signing + "." + b64(sig)})
        if (host, self.path) == (API, "/v1/responses") and self.authorized():
            self.server.session_ids.append(self.headers.get("x-session-id"))
            self.server.posts.append(json.loads(body))
            events = [{"type": "response.output_text.delta", "delta": "mock-answer"},
                      {"type": "response.completed", "response": {"usage": {"input_tokens": 1}}}]
            return self.reply("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(),
                              "text/event-stream")
        self.send_error(404)


def setup(root, fixture):
    root.mkdir()
    work = root / "work"
    work.mkdir()
    capture = root / "authorize"
    # Intercept browser launch, keep its redirect and nonce out of test output.
    opener = root / "xdg-open"
    opener.write_text('#!/bin/sh\nprintf "%s\\n" "$1" > "$OMS_TEST_BROWSER"\n')
    opener.chmod(0o700)
    env = {"PATH": str(root) + ":" + os.defpath, "HOME": str(root),
           "SAKANA_HOME": str(root / "cfg"), "SAKANA_THEME": "dark", "TERM": "xterm-256color",
           "OMS_TEST_BROWSER": str(capture), "SSL_CERT_FILE": str(root.parent / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{fixture.server_port}"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    return work, capture, env


def browser_opened(capture):
    deadline = time.monotonic() + 15
    while not capture.exists() or not capture.read_text().endswith("\n"):
        assert time.monotonic() < deadline, "browser did not launch"
        time.sleep(.05)


def callback(capture, fixture, denied=False):
    params = urllib.parse.parse_qs(urllib.parse.urlsplit(capture.read_text()).query)
    fixture.challenge, fixture.nonce = params["code_challenge"][0], params["nonce"][0]
    result = {"error": "access_denied"} if denied else {
        "code": "fixture-grant", "client_id": "fixture-registered",
    }
    url = params["redirect_uri"][0] + "?" + urllib.parse.urlencode({"state": params["state"][0], **result})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=5) as r:
        assert r.status == 200


def exercise(binary, root, fixture, gateway=None):
    work, capture, env = setup(root, fixture)
    if gateway:
        config = root / "cfg"
        config.mkdir()
        (config / "providers.json").write_text(json.dumps({"providers": [gateway.config()]}))
        env["LOCAL_KEY"] = gateway.key

    def launch(args, child_env):
        pid, master = pty.fork()
        if not pid:
            os.chdir(work)
            os.execve(binary, [binary, *args], child_env)
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 135, 0, 0))
        return pid, master

    def await_screen(master, screen, predicate, label):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if predicate():
                return
            if select.select([master], [], [], .08)[0]:
                try:
                    screen.extend(os.read(master, 65536))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
        raise AssertionError("Timed out waiting for " + label)

    def enter(master, text):
        os.write(master, b"\x1b[200~" + text.encode() + b"\x1b[201~")
        time.sleep(.25)
        os.write(master, b"\r")

    def stop(pid, master):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        os.close(master)

    pid, master = launch([], env)
    screen = bytearray()

    def wait(predicate, label):
        await_screen(master, screen, predicate, label)

    try:
        state = root / "cfg" / "state.json"
        if gateway:
            wait(lambda: b"Ask OMS" in screen, "fresh configured API-provider prompt")
            wait(lambda: any(event[0] == "/models" and event[1] for event in gateway.events),
                 "authenticated API-provider catalog")
            enter(master, "/model local/vendor/shared")
            wait(state.is_file, "saved gateway default")
            enter(master, "/login")
        else:
            wait(lambda: b"Use /login" in screen, "signed-out prompt")
            os.write(master, b"\x1b[200~" + DRAFT.encode() + b"\x1b[201~")
            wait(lambda: DRAFT.encode() in screen, "draft before login")
            os.write(master, b"\x0c")
        def subscription():
            wait(lambda: visible(screen, "Sign in to OMS"), "method picker")
            os.write(master, b"\r")
            wait(lambda: visible(screen, "Subscription provider"), "subscription provider picker")
            os.write(master, b"\r")
        before = state.read_bytes() if state.exists() else None
        subscription()
        wait(lambda: capture.is_file() and capture.stat().st_size > 0, "browser attempt")
        first_url = capture.read_text()
        os.write(master, b"\x1b")
        wait(lambda: b"Sign-in cancelled" in screen, "cancellation")
        assert not fixture.posts
        assert (state.read_bytes() if state.exists() else None) == before
        if gateway:
            # A declined browser grant must not displace the working gateway.
            os.write(master, b"\x0c")
            screen.clear()
            subscription()
            wait(lambda: capture.read_text().endswith("\n") and capture.read_text() != first_url,
                 "fresh authorization attempt")
            first_url = capture.read_text()
            callback(capture, fixture, denied=True)
            wait(lambda: visible(screen, "authorization denied or cancelled"), "failed sign-in")
            assert state.read_bytes() == before
            os.write(master, b"\x1b[200~" + DRAFT.encode() + b"\x1b[201~")
            wait(lambda: DRAFT.encode() in screen, "unsent API-session draft")
        os.write(master, b"\x0c")
        screen.clear()
        subscription()
        wait(lambda: capture.read_text().endswith("\n") and capture.read_text() != first_url,
             "second browser attempt")
        callback(capture, fixture)
        wait(lambda: b"Signed in to ChatGPT" in screen, "browser approval")
        assert not fixture.posts, "login submitted the pending draft"
        # Leave the signed-in process alive; a fresh process must not depend
        # on its in-memory registry or be mistaken for a history resume.
        selected = state.read_bytes()
        if gateway:
            # Each override applies only to that new process. No inference,
            # account switch, or preference write is needed to inspect routing.
            for args, override in [
                    ([], {"SAKANA_PROVIDER": "local"}),
                    ([], {"SAKANA_MODEL": "local/vendor/shared"}),
                    (["--model", "local/vendor/shared"], {"SAKANA_MODEL": "chatgpt/fixture-model"})]:
                result = subprocess.run([binary, *args, "doctor"], cwd=work,
                                        env=dict(env, **override), capture_output=True, check=True)
                assert gateway.config()["base_url"].encode() in result.stdout
                assert state.read_bytes() == selected
        first_signed_url = capture.read_text().strip()
        pid2, fd2 = launch([], env)
        screen2 = bytearray()
        try:
            await_screen(fd2, screen2, lambda: visible(screen2, "fixture-model")
                         or visible(screen2, "Use /login")
                         or (gateway and visible(screen2, "vendor/shared")), "new terminal provider")
            assert visible(screen2, "fixture-model"), "new bare OMS did not restore ChatGPT"
            enter(fd2, "second terminal only")
            await_screen(fd2, screen2, lambda: b"mock-answer" in screen2, "independent ChatGPT reply")
            second = fixture.posts.pop()
            fixture.session_ids.pop()
            assert second["model"] == "fixture-model" and DRAFT not in json.dumps(second["input"])
            assert capture.read_text().strip() == first_signed_url, "restart reopened the browser"
        finally:
            stop(pid2, fd2)
        os.write(master, b"\r")
        wait(lambda: b"mock-answer" in screen, "manually submitted draft")
        assert len(fixture.posts) == 1
        assert DRAFT in json.dumps(fixture.posts[0]["input"])
        assert fixture.posts[0]["model"] == "fixture-model"
        assert fixture.posts[0]["reasoning"]["effort"] == "medium"
        if gateway:
            assert not any(event[0] == "/responses" for event in gateway.events)
            return
        enter(master, "/effort high")
        wait(lambda: b"effort high" in screen, "effort change")
        enter(master, "before-resume")
        wait(lambda: len(fixture.posts) == 2, "high reasoning request")
        assert fixture.posts[-1]["reasoning"]["effort"] == "high"
        original_id = fixture.session_ids[-1]
        assert original_id
    finally:
        stop(pid, master)

    def resume(expected, flags=(), warning=False):
        # Every new process has an initially empty in-memory effort catalog.
        # A cached models.json has IDs, not the supported effort levels.
        rid, terminal = launch([*flags, "resume", "--last"], dict(env, SAKANA_PROVIDER="chatgpt"))
        output = bytearray()
        count = len(fixture.posts)
        try:
            await_screen(terminal, output, lambda: b"Resumed" in output, "replayed session")
            if warning:
                await_screen(terminal, output, lambda: b"using its default" in output, "effort warning")
            enter(terminal, "after-resume")
            await_screen(terminal, output, lambda: len(fixture.posts) > count, "resumed inference")
            actual = fixture.posts[-1]["reasoning"]["effort"]
            assert actual == expected, f"resumed effort: expected {expected}, got {actual}"
            assert fixture.session_ids[-1] == original_id
            assert "before-resume" in json.dumps(fixture.posts[-1]["input"])
        finally:
            stop(rid, terminal)

    resume("high")
    fixture.efforts = ["low", "medium"]
    resume("medium", warning=True)
    resume("low", ["--effort", "low"])
    resume("medium", ["--model", "fixture-model", "--effort", "retired"], warning=True)

    # Keep a saved preference through missing metadata, but never send it unverified.
    levels, fixture.efforts = fixture.efforts, None
    account = dict(env, SAKANA_PROVIDER="chatgpt")
    with terminal(binary, account, work, "resume", "--last") as (send, see, _, submit, _):
        see("unverified preference medium retained")
        submit("before discovery")
        see("state=done:app=")
        assert "reasoning" not in fixture.posts[-1]
        fixture.efforts = levels
        submit("/effort")
        see("Reasoning effort for fixture-model")
        send(b"\x1b[B\r")
        see("effort low")
        submit("after discovery")
        see("state=done:app=")
        assert fixture.posts[-1]["reasoning"] == {"effort": "low"}
        assert fixture.session_ids[-1] == original_id


def active_registration(binary, root, fixture):
    work, capture, env = setup(root, fixture)
    # The file backend persists API keys only in this isolated HOME's default
    # credential directory, not an arbitrary SAKANA_HOME.
    cfg = root / ".sakana"
    env["SAKANA_HOME"] = str(cfg)
    state = cfg / "state.json"
    go = fixture.go

    with terminal(binary, env, work) as (send, see, paste, submit, _):
        see("Use /login")
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("API key provider")
        send(b"\x1b[B" * 2)
        time.sleep(.1)
        send(b"\r")
        see("API key (hidden)")
        paste(go.keys["opencode.ai"])
        send(b"\r")
        see("Use /model to select a model")
        submit("/model opencode-go/kimi-k3")
        see("Model")
        submit("before registration")
        see("answer-opencode-go")
        see("state=done:app=")
        before = state.read_bytes()
        sid = go.posts[-1][3]
        assert sid and len(go.posts) == 1

        # Exercise both command paths and a cancelled/failed browser grant.
        submit("/login")
        see("Sign in to OMS")
        send(b"\r")
        see("Subscription provider")
        send(b"\r")
        browser_opened(capture)
        send(b"\x1b")
        see("Sign-in cancelled")
        for denied in (True, False):
            count = len(go.posts)
            capture.unlink(missing_ok=True)
            submit("/login chatgpt")
            browser_opened(capture)
            callback(capture, fixture, denied)
            see("authorization denied or cancelled" if denied else "Current model unchanged")
            assert state.read_bytes() == before and not fixture.posts and len(go.posts) == count
            if denied:
                submit("after declined login")
                see("state=done:app=")
                assert len(go.posts) == count + 1 and go.posts[-1][3] == sid

        submit("/model")
        see("chatgpt/fixture-model")
        send(b"\x1b")
        time.sleep(.2)
        submit("still on Go")
        see("answer-opencode-go")
        see("state=done:app=")
        assert len(go.posts) == 3 and not fixture.posts and go.posts[-1][3] == sid
        same_provider = json.dumps(go.posts[-1][1]["input"])
        assert "before registration" in same_provider and "only-for-go" in same_provider

        with terminal(binary, env, work) as (key, ready, _, ask, _):
            ready("kimi-k3")
            ask("/model")
            ready("chatgpt/fixture-model")
            key(b"\x1b")
            time.sleep(.2)
            ask("fresh process on Go")
            ready("answer-opencode-go")
            assert go.posts[-1][3] != sid and not fixture.posts
            assert state.read_bytes() == before

        submit("/model chatgpt/fixture-model")
        see("Model")
        assert not fixture.posts
        submit("explicitly switched")
        see("mock-answer")
        assert len(fixture.posts) == 1 and fixture.session_ids == [sid]
        inputs = json.dumps(fixture.posts[0]["input"])
        assert "still on Go" in inputs and "explicitly switched" in inputs
        assert "opaque-go" not in inputs and "only-for-go" not in inputs
        assert json.loads(state.read_text())["provider"] == "builtin/chatgpt"
        see("state=done:app=")
        capture.unlink()
        submit("/login chatgpt")
        see("Signed in to ChatGPT")
        assert not capture.exists() and len(fixture.posts) == 1
        submit("after saved ChatGPT login")
        deadline = time.monotonic() + 15
        while len(fixture.posts) == 1:
            assert time.monotonic() < deadline, "no new request after reusing ChatGPT login"
            time.sleep(.05)
        assert fixture.session_ids == [sid, sid]
        assert "explicitly switched" in json.dumps(fixture.posts[-1]["input"])


def sole_provider_registration(binary, root, fixture):
    work, capture, env = setup(root, fixture)
    cfg = root / "cfg"
    cfg.mkdir()
    # With one provider at launch, the live model reference is unqualified.
    (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "opencode-go"}]}))
    go = fixture.go
    env["OPENCODE_API_KEY"] = go.keys["opencode.ai"]
    fixture.slugs = ["kimi-k3"]  # The other provider offers the same wire slug.
    with terminal(binary, env, work, "--model", "kimi-k3") as (send, see, _, submit, _):
        see("Ask OMS")
        before = len(go.posts)
        submit("before registering another provider")
        see("state=done:app=")
        assert len(go.posts) == before + 1
        sid = go.posts[-1][3]
        assert sid
        submit("/login chatgpt")
        browser_opened(capture)
        callback(capture, fixture)
        see("Current model unchanged")
        assert not fixture.posts and not (cfg / "state.json").exists()

        submit("/model")
        see("chatgpt/kimi-k3")
        see("opencode-go/kimi-k3")
        send(b"\r")
        # The live Go row is selected despite the identical ChatGPT slug.
        # Go advertises one verified level, which needs no second picker.
        see("effort max (only available level)")
        state = json.loads((cfg / "state.json").read_text())
        assert (state["provider"], state["reasoningEffort"]) == ("builtin/opencode-go", "max")

        submit("/model")
        see("Fixture Subscription kimi-k3")
        send(b"SUBSCRIPTION")
        see("filter: SUBSCRIPTION")
        send(b"\r")
        see("Reasoning effort for chatgpt/kimi-k3")
        send(b"\x1b")
        time.sleep(.2)
        submit("after confirming current model")
        see("state=done:app=")
        assert not fixture.posts and len(go.posts) == before + 2
        assert go.posts[-1][3] == sid and go.posts[-1][1]["model"] == "kimi-k3"
        assert go.posts[-1][1]["reasoning"] == {"effort": "max"}
        assert "only-for-go" in json.dumps(go.posts[-1][1]["input"])


def stale_effort_registration(binary, root, fixture):
    work, capture, env = setup(root, fixture)
    cfg = root / "cfg"
    cfg.mkdir()
    (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "opencode-go"}]}))
    (cfg / "models.json").write_text(json.dumps({"providers": [{"id": "builtin/opencode-go",
        "models": [{"id": "kimi-k3", "reasoning_efforts": ["low"]}]}]}))
    go = fixture.go
    env["OPENCODE_API_KEY"] = go.keys["opencode.ai"]
    go.go_catalog_failure = 403
    try:
        with terminal(binary, env, work, "--model", "kimi-k3", "--effort", "max") as (send, see, paste, submit, _):
            see("catalog unavailable")
            submit("before qualifying the model")
            see("state=done:app=")
            before = len(go.posts)
            sid = go.posts[-1][3]
            assert "reasoning" not in go.posts[-1][1]
            submit("/login chatgpt")
            browser_opened(capture)
            callback(capture, fixture)
            see("Current model unchanged")
            submit("/model opencode-go/kimi-k3")
            see("unverified preference max retained")
            path = cfg / "state.json"
            assert json.loads(path.read_text())["reasoningEffort"] == "max"
            submit("/model")
            see("opencode-go/kimi-k3")
            paste("OPENCODE-GO/KIMI")
            see("filter: OPENCODE-GO/KIMI")
            send(b"\r")
            see("unverified preference max retained")
            assert json.loads(path.read_text())["reasoningEffort"] == "max"
            submit("after confirming the equivalent model")
            see("state=done:app=")
            assert not fixture.posts and len(go.posts) == before + 1 and go.posts[-1][3] == sid
            assert "reasoning" not in go.posts[-1][1]
    finally:
        go.go_catalog_failure = None


def delayed_catalog_registration(binary, root, fixture):
    work, capture, env = setup(root, fixture)
    cfg = root / "cfg"
    go = fixture.go
    env["SAKANA_PROVIDER"] = "opencode-go"
    env["OPENCODE_API_KEY"] = go.keys["opencode.ai"]
    go.catalog_requested = threading.Event()
    go.release_catalog = threading.Event()
    try:
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("Ask OMS")
            assert go.catalog_requested.wait(15)
            before = len(go.posts)
            submit("before delayed catalog")
            see("state=done:app=")
            assert len(go.posts) == before + 1
            assert go.posts[-1][1]["model"] == "kimi-k3"
            sid = go.posts[-1][3]

            submit("/login chatgpt")
            browser_opened(capture)
            callback(capture, fixture)
            see("Current model unchanged")
            go.release_catalog.set()
            deadline = time.monotonic() + 15
            catalog = cfg / "models.json"
            while "other-chat" not in catalog.read_text():
                assert time.monotonic() < deadline, "Go catalog did not arrive"
                time.sleep(.05)
            # Opening and cancelling the picker confirms the catalog reached the
            # UI. Nothing is selected; the next prompt must keep the live model.
            submit("/model")
            see("opencode-go/other-chat")
            send(b"\x1b")
            time.sleep(.2)
            submit("after delayed catalog")
            see("state=done:app=")
            assert len(go.posts) == before + 2 and go.posts[-1][3] == sid
            assert go.posts[-1][1]["model"] == "kimi-k3"
            assert not fixture.posts and not (cfg / "state.json").exists()
    finally:
        go.release_catalog.set()


EFFORT_RECOVERY = {
    "direct": (["low", "high"], "high", "/effort high", 503),
    "singleton": (["high"], "high", "/effort", 503),
    "default": ([], None, "/effort", 503),
    "missing-levels": (None, "high", "/effort high", 503),
    "resumed-models": (["low", "high"], "high", "/effort high", 503),
    "resumed-withdrawn": (["low", "high"], "high", "/effort high", 503),
    "resumed-denied": (["low", "high"], "high", "/effort high", 403),
    "resumed-unbound": (["low", "high"], "high", "/effort high", 503),
    "resumed-unknown-model": (["low", "high"], "high", "/effort high", 503),
    "resumed-other-account": (["low", "high"], "high", "/effort high", 503),
    "resumed-empty-catalog": (["low", "high"], "high", "/effort high", 503),
    "retry-denied": (["low", "high"], "high", "/effort high", 503),
    "sign-in-401": (["low", "high"], "high", "/effort high", 401),
    "sign-in-403": (["low", "high"], "high", "/effort high", 403),
    **{case: (["low", "high"], "high", "/effort high", 503) for case in (
        "renewal-disconnect", "renewal-401", "renewal-403", "renewal-invalid-grant",
        "renewal-malformed", "renewal-expired", "renewal-retry-403",
    )},
}


def see_provider_rejection(see, stream, count, draft=None):
    frames = SynchronizedRows(stream, 36, 155)

    def rejected(out):
        for row in frames.changed_after(len(stream) - len(out)):
            grid = frames.grid
            rows = grid.lines()
            if not row.startswith("· Provider unavailable:") or rows.count(row) != count:
                continue
            editor = f"› {draft}"
            if draft is None or (grid.cursor_visible and rows[grid.r] == editor and grid.c == len(editor)):
                return True
        return False

    see(f"provider rejection {count} displayed" + (" with the exact unsent draft" if draft else ""),
        matches=rejected)


def resumed_effort(binary, env, work, fixture, case):
    # Give the real CLI a known recorded account, wire model, and session.
    fixture.slugs = ["fixture-model", "fixture-other"]
    fixture.levels_by_slug = {"fixture-other": ["medium", "max"]}
    fixture.effort_recovery_ready.set()
    before = len(fixture.posts)
    with terminal(binary, env, work) as (_, see, _, submit, _):
        see("Ask OMS")
        submit("seed-exact-destination")
        see("state=done:app=")
        assert len(fixture.posts) == before + 1
        assert fixture.posts[-1]["model"] == "fixture-model"
        assert fixture.posts[-1]["reasoning"] == {"effort": "high"}
        original = fixture.session_ids[-1]
        assert original
    fixture.effort_recovery_ready.clear()
    fixture.compact_catalog_failure = case in ("resumed-models", "resumed-withdrawn", "resumed-empty-catalog")
    if case in ("resumed-unbound", "resumed-unknown-model"):
        # Model an older/incomplete local session index, not a live account.
        with sqlite3.connect(Path(env["SAKANA_HOME"]) / "sessions.db") as db:
            if case == "resumed-unbound":
                db.execute("UPDATE sessions SET provider = NULL WHERE id = ?", (original,))
            else:
                db.execute("UPDATE sessions SET model = '' WHERE id = ?", (original,))
    if case == "resumed-other-account":
        env = dict(env, SAKANA_CHATGPT_ACCOUNT="another-fixture-account")
    with terminal(binary, env, work, "resume", "--last") as (send, see, _, submit, stream):
        if case == "resumed-unbound":
            see("no recorded provider")
            fixture.effort_recovery_ready.set()
            submit("/effort high")
            see("no recorded provider")
            submit("no-destination")
            see("no recorded provider")
            assert len(fixture.posts) == before + 1
            return
        if case == "resumed-other-account":
            see("different credentials")
            assert len(fixture.posts) == before + 1
            return
        if case in ("resumed-denied", "resumed-unknown-model"):
            see("cannot resume with the saved destination")
            assert len(fixture.posts) == before + 1
            return
        see("Provider unavailable:")
        blocked_draft = "never-send-before-catalog"
        submit(blocked_draft)
        see_provider_rejection(see, stream, 2, blocked_draft)
        assert len(fixture.posts) == before + 1
        send(b"\x15")  # A blocked submission deliberately retains the draft.
        # An attempted refresh during the outage does not bind a real client.
        submit("/effort high")
        see("Could not load reasoning levels for")
        assert len(fixture.posts) == before + 1
        if case in ("resumed-withdrawn", "resumed-empty-catalog"):
            fixture.slugs = ["fixture-other"] if case == "resumed-withdrawn" else []
            rejection = "is no longer available" if fixture.slugs else "Could not confirm"
            fixture.effort_recovery_ready.set()
            submit("/effort high")
            see(rejection)
            submit("never-send-to-substitute")
            see(rejection)
            assert len(fixture.posts) == before + 1
            return
        fixture.effort_recovery_ready.set()
        submit("/effort high")
        see("Reasoning effort is already high")
        submit("after-exact-restore")
        see("state=done:app=")
        assert len(fixture.posts) == before + 2 and fixture.session_ids[-1] == original
        request = fixture.posts[-1]
        assert request["model"] == "fixture-model" and request["reasoning"] == {"effort": "high"}
        inputs = json.dumps(request["input"])
        assert "after-exact-restore" in inputs and "seed-exact-destination" in inputs
        assert "never-send-before-catalog" not in inputs
        # A different model on the same account has disjoint advertised levels.
        # Neither the saved level nor the first model's catalog may leak across.
        submit("/model fixture-other")
        see("Model →")
        submit("/effort high")
        see("doesn't take reasoning effort high")
        submit("other-default")
        see("state=done:app=")
        assert fixture.posts[-1]["model"] == "fixture-other"
        assert fixture.posts[-1]["reasoning"] == {"effort": "medium"}
        submit("/effort max")
        see("effort max")
        submit("other-explicit")
        see("state=done:app=")
        assert len(fixture.posts) == before + 4 and fixture.session_ids[-2:] == [original, original]
        assert fixture.posts[-1]["model"] == "fixture-other"
        assert fixture.posts[-1]["reasoning"] == {"effort": "max"}


def missing_levels_after_recovery(see, submit, fixture, state, before):
    submit("/effort high")
    see("Cannot verify reasoning effort high")
    assert len(fixture.posts) == before
    submit("model-confirmed-without-levels")
    see("state=done:app=")
    request = fixture.posts[-1]
    assert len(fixture.posts) == before + 1
    assert request["model"] == "fixture-model" and "reasoning" not in request
    assert json.loads(state.read_text())["reasoningEffort"] == "high"
    original = fixture.session_ids[-1]
    fixture.efforts = ["low", "high"]
    submit("/effort high")
    see("Reasoning effort is already high")
    submit("levels-now-confirmed")
    see("state=done:app=")
    assert len(fixture.posts) == before + 2 and fixture.session_ids[-1] == original
    assert fixture.posts[-1]["model"] == "fixture-model" and fixture.posts[-1]["reasoning"] == {"effort": "high"}


def resume_near_renewal(binary, env, work, fixture, case):
    # Seed a valid saved conversation; only the access token is near expiry.
    fixture.effort_recovery_ready.set()
    with terminal(binary, env, work) as (_, see, _, submit, _):
        see("Ask OMS")
        submit("seed-before-renewal")
        see("state=done:app=")
        original = fixture.session_ids[-1]
    before = len(fixture.posts)
    vault = Path(env["SAKANA_HOME"]) / "credentials.json"
    key = "system/chatgpt-account-recovery"

    def saved_tokens():
        return json.loads(json.loads(vault.read_text())["credentials"][key])["tokens"]

    content = json.loads(vault.read_text())
    session = json.loads(content["credentials"][key])
    session["tokens"]["expires_at"] = int(time.time()) + 5
    if case == "renewal-expired":
        session["tokens"]["refresh_expires_at"] = int(time.time()) - 1
    old = session["tokens"]
    content["credentials"][key] = json.dumps(session)
    vault.write_text(json.dumps(content))

    outcome = {
        "renewal-401": 401, "renewal-403": 403, "renewal-invalid-grant": "invalid-grant",
        "renewal-malformed": "malformed",
    }.get(case, "disconnect")
    renewal = fixture.renewal = SimpleNamespace(outcome=outcome, events=[])
    try:
        with terminal(binary, env, work, "resume", "--last") as (send, see, _, submit, _):
            if case == "renewal-expired" or outcome != "disconnect":
                see("cannot resume with the saved destination")
                assert len(fixture.posts) == before
                assert renewal.events == ([] if case == "renewal-expired" else [("renewal", outcome)])
                assert saved_tokens() == (None if outcome == "invalid-grant" else old)
                return

            see("Provider unavailable:")
            submit("blocked-until-renewal")
            see("Provider unavailable:")
            send(b"\x15")
            submit("/effort high")
            see("Could not load reasoning levels for")
            assert len(renewal.events) >= 2 and set(renewal.events) == {("renewal", "disconnect")}
            assert len(fixture.posts) == before and saved_tokens() == old

            if case == "renewal-retry-403":
                renewal.outcome = 403
                submit("/effort high")
                see("Could not confirm")
                assert ("renewal", 403) in renewal.events
                prior = renewal.events[:]
                renewal.outcome = 200
                submit("/effort high")
                see("Could not confirm")
                submit("blocked-after-denial")
                see("Could not confirm")
                assert renewal.events == prior and len(fixture.posts) == before
                assert saved_tokens() == old
                return

            renewal.outcome = 200
            submit("/effort high")
            see("Reasoning effort is already high")
            assert saved_tokens()["refresh_token"] == "fixture-next"
            assert len(fixture.posts) == before
            submit("after-lawful-renewal")
            see("state=done:app=")
            assert len(fixture.posts) == before + 1 and fixture.session_ids[-1] == original
            request = fixture.posts[-1]
            assert request["model"] == "fixture-model" and request["reasoning"] == {"effort": "high"}
            inputs = json.dumps(request["input"])
            assert "seed-before-renewal" in inputs and "after-lawful-renewal" in inputs
            assert "blocked-until-renewal" not in inputs
            assert renewal.events.count(("renewal", 200)) == 1
            rotation = renewal.events.index(("renewal", 200))
            assert all(event == ("renewal", "disconnect") for event in renewal.events[:rotation])
            assert ("/v1/models", "Bearer fixture-renewed") in renewal.events[rotation + 1:]
            assert renewal.events[-1] == ("/v1/responses", "Bearer fixture-renewed")
    finally:
        fixture.renewal = None


def recover_blocked_effort(binary, root, fixture, case):
    levels, saved, command, status = EFFORT_RECOVERY[case]
    work, _, env = setup(root, fixture)
    cfg = Path(env["SAKANA_HOME"])
    cfg.mkdir()
    env.update(SAKANA_PROVIDER="chatgpt", SAKANA_CHATGPT_ACCOUNT="recovery")
    (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "chatgpt"}]}))
    now = int(time.time())
    session = {"client_id": "fixture", "subject": "fixture", "tokens": {
        "access_token": "fixture-access", "refresh_token": "fixture-unused",
        "expires_at": now + 3600, "refresh_expires_at": now + 86400,
        "scope": "chatgpt.tokens.use.direct",
    }}
    (cfg / "credentials.json").write_text(json.dumps({"version": 1, "credentials": {
        "system/chatgpt-account-recovery": json.dumps(session),
    }}))
    state = cfg / "state-chatgpt-recovery.json"
    state.write_text(json.dumps({"model": "fixture-model", "reasoningEffort": saved}))
    fixture.slugs, fixture.efforts = ["fixture-model"], levels
    fixture.effort_recovery_status = status
    fixture.effort_recovery_ready = threading.Event()
    fixture.compact_catalog_failure = case in ("sign-in-401", "sign-in-403")
    before = len(fixture.posts)
    try:
        if case.startswith("resumed-"):
            resumed_effort(binary, env, work, fixture, case)
            return
        if case.startswith("renewal-"):
            resume_near_renewal(binary, env, work, fixture, case)
            return
        with terminal(binary, env, work) as (_, see, _, submit, stream):
            see("Provider unavailable:")
            if status in (401, 403):
                # Even if the endpoint later responds, login failures must
                # still require provider/model selection or a new sign-in.
                fixture.effort_recovery_ready.set()
                submit(command)
                see_provider_rejection(see, stream, 2)
                assert len(fixture.posts) == before
                blocked_draft = f"sign-in-still-required-{status}"
                submit(blocked_draft)
                see_provider_rejection(see, stream, 3, blocked_draft)
                assert len(fixture.posts) == before
                return

            # The initial synchronous discovery and any background fetches
            # are both rejected until we deliberately allow fresh data.
            submit(command)
            see(f"{case}: unavailable catalog did not bind a client", matches=lambda out:
                visible(out, "Could not load reasoning levels for") or visible(out, "Provider unavailable:"))
            assert len(fixture.posts) == before
            if case == "retry-denied":
                fixture.effort_recovery_status = 401
                submit(command)
                see("ChatGPT authorization is required")
                fixture.effort_recovery_ready.set()
                submit(command)
                see("ChatGPT authorization is required")
                submit("still-denied")
                see("ChatGPT authorization is required")
                assert len(fixture.posts) == before
                return
            fixture.effort_recovery_ready.set()
            if case == "missing-levels":
                missing_levels_after_recovery(see, submit, fixture, state, before)
                return
            def see_success(label, notice):
                frames = SynchronizedRows(stream, 36, 155)
                see(label, matches=lambda out: any(
                    notice in row for row in frames.changed_after(len(stream) - len(out))
                ))

            # The startup warning stays in history after successful recovery.
            # Fullscreen paints it again on modal exit and new submissions,
            # so waiting for that old warning races the actual new reply.
            submit(command)
            outcome = {
                "direct": "Reasoning effort is already high",
                "singleton": "only available level",
                "default": "no adjustable level advertised",
            }[case]
            see_success(f"{case}: effort command completed", outcome)
            submit(f"prompt-after-effort-recovery-{case}")
            see_success(f"{case}: prompt reached the model", "mock-answer")
            assert len(fixture.posts) == before + 1, f"{case}: session remained blocked after /effort"
            request = fixture.posts[-1]
            assert request["model"] == "fixture-model"
            assert request.get("reasoning") == ({"effort": saved} if saved else None)
            assert f"prompt-after-effort-recovery-{case}" in json.dumps(request["input"])
            assert json.loads(state.read_text()).get("reasoningEffort") == saved

            if case == "direct":
                submit(command)
                see("Reasoning effort is already high")
                assert len(fixture.posts) == before + 1
    finally:
        fixture.effort_recovery_ready = None
        fixture.compact_catalog_failure = False
        fixture.levels_by_slug = {}


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as fixture:
            fixture.tls = ephemeral_tls(root, [AUTH, API, "opencode.ai"])
            fixture.go = SimpleNamespace(keys={"opencode.ai": "go-fixture-key"}, posts=[], release_catalog=None)
            fixture.signing_key = root / "leaf.key"
            modulus = subprocess.check_output(
                ["openssl", "rsa", "-in", fixture.signing_key, "-modulus", "-noout"],
                text=True).strip().split("=")[1]
            fixture.jwk = {"kty": "RSA", "alg": "RS256", "kid": "fixture",
                           "n": b64(bytes.fromhex(modulus)), "e": "AQAB"}
            fixture.posts = []
            fixture.session_ids = []
            fixture.efforts = ["low", "medium", "high"]
            fixture.slugs = ["fixture-model"]
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                binary = os.path.abspath(sys.argv[1])
                cases = sys.argv[2:]
                if not cases:
                    exercise(binary, root / "signed-out", fixture)
                    fixture.posts.clear()
                    fixture.session_ids.clear()
                    with Endpoint("local", 16000, "low") as gateway:
                        exercise(binary, root / "api-default", fixture, gateway)
                    fixture.posts.clear()
                    fixture.session_ids.clear()
                    active_registration(binary, root / "active-go", fixture)
                    fixture.posts.clear()
                    fixture.session_ids.clear()
                    sole_provider_registration(binary, root / "sole-provider", fixture)
                    fixture.posts.clear()
                    fixture.session_ids.clear()
                    stale_effort_registration(binary, root / "stale-effort", fixture)
                    fixture.posts.clear()
                    fixture.session_ids.clear()
                    delayed_catalog_registration(binary, root / "delayed-catalog", fixture)
                for case in cases or EFFORT_RECOVERY:
                    recover_blocked_effort(binary, root / f"effort-recovery-{case}", fixture, case)
            finally:
                fixture.shutdown()
    if cases:
        print("PASS: blocked effort recovery:", ", ".join(cases))
    else:
        print("PASS: signed-out and API-default login, draft safety, cold-catalog effort resume, active Go registration, model preselection, delayed catalog discovery, and blocked effort recovery")
