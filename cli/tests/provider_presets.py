"""Exercise actual pinned provider destinations without remote calls or credentials.

Linux/macOS: python3 cli/tests/provider_presets.py /path/to/oms
Requires Python and openssl. The loopback fixture only speaks canned HTTPS for
the known provider hosts. It does not forward connections or modify the system CA.
"""
from contextlib import contextmanager
import errno
import http.server
import json
import os
from pathlib import Path
import secrets
import select
import signal
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

from inline_grid import SynchronizedRows

# host: config ID, key variable, catalog path, inference path, canned catalog
SERVICES = {
    "api.openai.com": ("openai", "OPENAI_API_KEY", "/v1/models", "/v1/responses",
        [{"id": "gpt-5"}]),
    "api.deepseek.com": ("deepseek", "DEEPSEEK_API_KEY", "/models", "/responses",
        [{"id": "deepseek-flash"}, {"id": "deepseek-v4-pro"}]),
    "opencode.ai": ("opencode-go", "OPENCODE_API_KEY", "/inference/go/v1/models",
        "/inference/go/openai/v1/responses",
        [{"id": "kimi-k3", "type": "chat", "limit": {"context": 64000},
          "capabilities": {"tools": {"supported": True}, "reasoning": {"supported": True, "effort": ["max"]}}},
         {"id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash 1214", "type": "chat",
          "capabilities": {"tools": {"supported": True}, "reasoning": {"supported": True, "effort": ["low", "high", "max"]}}},
         {"id": "mimo-v2.6-flash", "type": "chat",
          "capabilities": {"tools": {"supported": True}, "reasoning": {"supported": True}}},
         {"id": "not-a-chat-model", "type": "embedding"}]),
    "ai-gateway.vercel.sh": ("vercel-token-pass", "AI_GATEWAY_API_KEY", "/v1/models", "/v1/responses",
        [{"id": "zai/glm-5.3"}, {"id": "moonshotai/kimi-k3.1-pro"}, {"id": "zai/glm-5.3-fast"}]),
    "api.commandcode.ai": ("commandcode-goat", "CMD_API_KEY", "/provider/v1/models",
        "/provider/v1/responses",
        [{"id": "deepseek/deepseek-v4-flash", "supported_endpoints": ["/responses"]},
         {"id": "messages-only", "supported_endpoints": ["/messages"]}]),
}


class QuietHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass


class Loopback(QuietHandler):
    def do_CONNECT(self):
        if self.path not in {host + ":443" for host in getattr(self.server, "hosts", SERVICES)}:
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        with self.server.tls.wrap_socket(self.connection, server_side=True) as sock:
            getattr(self.server, "model_api", ModelAPI)(sock, self.client_address, self.server)


class ModelAPI(QuietHandler):
    def fixture(self, want):
        host = self.headers.get("Host", "").removesuffix(":443")
        service = SERVICES.get(host)
        if not service or self.path != service[want]:
            self.send_error(404)
            return None
        expected = None if service[0] in ("commandcode-goat", "vercel-token-pass") and want == 2 else "Bearer " + self.server.keys[host]
        if self.headers.get("Authorization") != expected:
            self.send_error(401)
            return None
        return service

    def body(self, data, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if service := self.fixture(2):
            if service[0] == "opencode-go":
                simulated = getattr(self.server, "go_catalog_failure", None)
                observer = getattr(self.server, "singleton_catalog_observer", None)
                status = simulated if isinstance(simulated, int) else 200
                if observer is not None:
                    observer[0].append(status)
                if isinstance(simulated, int):
                    result = self.send_error(simulated)
                elif simulated == "ids":
                    result = self.body(json.dumps({"data": [{"id": m["id"]} for m in service[4]]}).encode(),
                                       "application/json")
                else:
                    self.body(json.dumps({"data": service[4]}).encode(), "application/json")
                    result = None
                if observer is not None:
                    observer[1].append(status)
                return result
            self.body(json.dumps({"data": service[4]}).encode(), "application/json")

    def do_POST(self):
        service = self.fixture(3)
        if not service:
            return
        id_ = service[0]
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        sid = self.headers.get("x-session-id")
        go_sid = self.headers.get("x-opencode-session")
        self.server.posts.append((id_, payload, sid, go_sid, self.headers.get("User-Agent", "")))
        # Exercise an entire local-tool round trip before the first final response.
        if id_ == "vercel-token-pass" and getattr(self.server, "pass_error", None):
            status, error_type, message = self.server.pass_error
            data = json.dumps({"error": {"type": error_type, "message": message}}).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            if status == 429:
                self.send_header("Retry-After", "137")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if (id_ in ("deepseek", "vercel-token-pass") and payload["model"] in ("deepseek-flash", "zai/glm-5.3")
                and not any(i.get("call_id") == "call_fixture" for i in payload["input"])):
            items = [
                {"type": "reasoning", "id": "rs_fixture", "summary": [], "content":
                 [{"type": "reasoning_text", "text": "fixture-only"}]},
                {"type": "function_call", "id": "fc_fixture", "call_id": "call_fixture",
                 "name": "read_file", "arguments": '{"path":"note.txt"}'},
            ]
            events = [{"type": "response.output_item.done", "output_index": n, "item": i}
                      for n, i in enumerate(items)]
        else:
            # Other suites import this fixture and rely on the provider marker.
            tag_model = id_ == "opencode-go" and getattr(self.server, "tag_go_model", False)
            label = payload["model"] if tag_model else id_
            text = "answer-" + label if payload.get("tools") else '{"kind":"none"}'
            events = [{"type": "response.output_text.delta", "delta": text},
                      {"type": "response.output_item.done", "output_index": 0, "item":
                       {"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]}}]
        if id_ == "opencode-go":
            events.append({"type": "response.output_item.done", "output_index": 1, "item": {
                "type": "reasoning", "id": "opaque-go", "encrypted_content": "only-for-go"}})
        events.append({"type": "response.completed", "response": {"usage":
                      {"input_tokens": 30, "output_tokens": 7, "total_tokens": 37}}})
        wire = "".join("event: " + e["type"] + "\ndata: " + json.dumps(e) + "\n\n" for e in events)
        self.body(wire.encode(), "text/event-stream")


def ephemeral_tls(root, hosts=SERVICES):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=Temporary OMS test CA", "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=OMS test",
            "-keyout", "leaf.key", "-out", "leaf.csr")
    (root / "leaf.ext").write_text("basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"
                                   "subjectAltName=" + ",".join("DNS:" + h for h in hosts))
    openssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "leaf.ext", "-out", "leaf.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "leaf.pem", root / "leaf.key")
    return context


@contextmanager
def tui(binary, args, env, work, fixture):
    import fcntl
    import pty
    import termios

    pid, master = pty.fork()
    if not pid:
        os.chdir(work)
        os.execve(binary, [binary, *args], env)
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 132, 0, 0))
    screen = bytearray()
    def wait(predicate, label):
        deadline = time.monotonic() + 65
        while time.monotonic() < deadline:
            if predicate():
                return
            if select.select([master], [], [], .08)[0]:
                try:
                    screen.extend(os.read(master, 65536))
                except OSError as e:
                    if e.errno != errno.EIO:
                        raise
                    break
        # Don't print request bodies or process environment on failure.
        raise AssertionError(f"Timed out: {label}; received inference from {[p[0] for p in fixture.posts]}")
    def enter(line):
        os.write(master, b"\x1b[200~" + line.encode() + b"\x1b[201~")
        time.sleep(.3)
        os.write(master, b"\r")
    try:
        yield screen, wait, enter, master
    finally:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        os.close(master)


def report_singleton_catalog_timeout(screen, observer, cfg, session_id, slug, fixture, start, use_picker):
    # Run only after the original wait has failed. Nothing reads the live
    # terminal here. Only fixed synthetic booleans and counts may be printed.
    import sqlite3

    expected = "· opencode-go catalog unavailable; using the provider default and retaining the requested effort"
    view = dict(frame_replayed=False, warning_painted=False, warning_still_visible=False,
                composer_on_cursor_row=False, provider_block_painted=False)
    if len(screen) <= 262144:
        frames = SynchronizedRows(screen, 36, 132)
        for row in frames.changed_after(0):
            view["warning_painted"] |= row == expected
            view["provider_block_painted"] |= "Provider unavailable:" in row
        if frames.offset:
            rows = frames.grid.lines()
            view["frame_replayed"] = True
            view["warning_still_visible"] = expected in rows
            view["composer_on_cursor_row"] = "Ask OMS" in rows[frames.grid.r]
    row = None
    readable = False
    try:
        db = sqlite3.connect((cfg / "sessions.db").as_uri() + "?mode=ro", uri=True, timeout=0)
        try:
            row = db.execute("select model, reasoning_effort from sessions where id=?",
                             (session_id,)).fetchone()
            readable = True
        finally:
            db.close()
    except sqlite3.Error:
        pass
    # Both counters refer only to Go requests served while this startup probe
    # was armed, not the host, credentials, or the contents of a request.
    began, completed = (list(entries) for entries in observer)
    report = dict(
        picker_case=use_picker, go_catalog_started=len(began), go_catalog_completed=len(completed),
        go_403_started=began.count(403), go_403_completed=completed.count(403),
        inference_since_launch=len(fixture.posts) - start,
        raw_warning_present=b"catalog unavailable" in screen,
        saved_session_readable=readable, saved_row_present=row is not None,
        saved_model_matches=row is not None and row[0] == slug,
        saved_effort_max=row is not None and row[1] == "max",
        **view,
    )
    print("singleton-catalog-diagnostic: " + json.dumps(report, sort_keys=True), file=sys.stderr)


def exercise(binary, root, fixture):
    fixture.tag_go_model = True
    cfg = root / "config"
    work = root / "project"
    cfg.mkdir()
    work.mkdir()
    (work / "note.txt").write_text("fixture-result")
    (cfg / "providers.json").write_text(json.dumps(
        {"providers": [{"builtin": s[0]} for s in SERVICES.values()]}))
    env = {"PATH": os.defpath, "HOME": str(root), "SAKANA_HOME": str(cfg),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "SSL_CERT_FILE": str(root / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{fixture.server_port}",
           **{s[1]: fixture.keys[h] for h, s in SERVICES.items()}}
    def switch(model):
        enter("/model " + model)
        path = cfg / "state.json"
        wait(lambda: path.is_file() and json.loads(path.read_text()).get("provider") == "builtin/" + model.split("/")[0],
             "switch to " + model)
        time.sleep(.3)
    def pick(query, slug, effort, arrows=b""):
        enter("/model")
        time.sleep(.25)
        os.write(master, query.encode() + b"\r")
        if arrows:
            time.sleep(.25)
            os.write(master, arrows + b"\r")
        path = cfg / "state.json"
        def saved():
            state = json.loads(path.read_text()) if path.is_file() else {}
            return (state.get("provider"), state.get("model"), state.get("reasoningEffort")) == (
                "builtin/opencode-go", slug, effort)
        wait(saved, "filter selection " + slug)
        time.sleep(.25)
    with tui(binary, ["--model", "deepseek/deepseek-flash"], env, work, fixture) as (screen, wait, enter, master):
        wait(lambda: b"Ask OMS" in screen, "first paint")
        enter("first fixture turn")
        wait(lambda: b"answer-deepseek" in screen, "DeepSeek tool round trip")
        # Display-name-only match; the native provider's "high" is retained as
        # the selection, so Down chooses the gateway's final level, "max".
        pick("1214", "deepseek-v4.1-flash", "max", b"\x1b[B")
        saved_go_state = (cfg / "state.json").read_bytes()
        enter("adjustable fixture turn")
        wait(lambda: b"answer-deepseek-v4.1-flash" in screen, "adjustable Go model")
        # A single advertised level and no advertised levels both skip step 2.
        pick("GO/kiMi", "kimi-k3", "max")
        enter("second fixture turn")
        wait(lambda: b"answer-kimi-k3" in screen, "OpenCode Go")
        before_learn = len(fixture.posts)
        submitted_at = len(screen)
        enter("/learn fixture rule")
        notice = "No new reusable lesson found. Nothing was saved."
        frames = SynchronizedRows(screen, 36, 132)
        wait(lambda: notice in frames.changed_after(submitted_at), "OpenCode Go auxiliary request")
        learned, = fixture.posts[before_learn:]
        assert learned[0] == "opencode-go" and learned[1]["model"] == "kimi-k3"
        assert learned[1]["stream"] and not learned[1].get("tools")
        pick("MiMo", "mimo-v2.6-flash", None)
        enter("provider-default fixture turn")
        wait(lambda: b"answer-mimo-v2.6-flash" in screen, "no effort on Go request")
        switch("commandcode-goat/deepseek/deepseek-v4-flash")
        enter("third fixture turn")
        wait(lambda: b"answer-commandcode-goat" in screen, "Command Code GOAT")
    version = subprocess.check_output([binary, "--version"], env=env, text=True).split()[1]
    posts = fixture.posts
    assert [p[1]["model"] for p in posts] == [
        "deepseek-flash", "deepseek-flash", "deepseek-v4.1-flash", "kimi-k3", "kimi-k3",
        "mimo-v2.6-flash", "deepseek/deepseek-v4-flash"]
    assert posts[2][1]["reasoning"] == {"effort": "max"}
    assert posts[3][1]["reasoning"] == {"effort": "max"}
    assert "reasoning" not in posts[5][1]
    assert len({p[2] for p in posts}) == 1 and posts[0][2], "session ID changed"
    for provider, payload, sid, go_sid, user_agent in posts:
        if payload.get("tools"):  # the agent's turns, not /learn's auxiliary call
            prompt = next(i["content"] for i in payload["input"] if i.get("role") in ("system", "developer"))
            assert "You are Oh My Sakana (OMS), a coding agent" in prompt
            active = next(line for line in prompt.splitlines() if line.startswith("Active model: "))
            model = active.removeprefix("Active model: ").removesuffix(".").split(" (reasoning effort: ", 1)[0]
            assert model == payload["model"], (model, payload["model"])
        assert go_sid == (sid if provider == "opencode-go" else None)
        product = "oh-my-sakana" if provider == "opencode-go" else "oms-cli"
        assert user_agent == f"{product}/{version}", (provider, user_agent)
    assert all(t["type"] != "web_search" for p in posts for t in p[1].get("tools", []))
    inputs = posts[1][1]["input"]
    assert any(i.get("type") == "reasoning" and i["id"] == "rs_fixture" for i in inputs)
    assert any(i.get("type") == "function_call_output" and i["call_id"] == "call_fixture"
               and "fixture-result" in i["output"] for i in inputs)
    assert all("first fixture turn" in json.dumps(p[1]["input"]) for p in posts if p[1].get("tools"))
    def headless(model):
        return subprocess.run([binary, "--model", model, "-p", "fixture"], timeout=65,
                              env=env, cwd=work, capture_output=True)
    count = len(posts)
    rejected = headless("commandcode-goat/messages-only")
    assert rejected.returncode != 0 and len(posts) == count, "Messages-only model reached inference"
    assert headless("deepseek/deepseek-v4-pro").returncode == 0
    assert any(t["type"] == "web_search" for t in posts[-1][1]["tools"])
    assert posts[-1][4] == f"oms-cli-headless/{version}", posts[-1][4]
    token_pass = "vercel-token-pass/zai/glm-5.3"
    begin = len(posts)
    assert headless(token_pass).returncode == 0
    assert len(posts) == begin + 2, "expected one Vercel tool call and one follow-up"
    assert all(p[0] == "vercel-token-pass" and p[1]["model"] == "zai/glm-5.3" and p[1]["stream"]
               for p in posts[begin:])
    assert any(i.get("type") == "function_call_output" and i["call_id"] == "call_fixture"
               and "fixture-result" in i["output"] for i in posts[-1][1]["input"])
    begin = len(posts)
    assert headless(token_pass + "-fast").returncode != 0 and len(posts) == begin
    for status, kind, message, advice in [
        (429, "rate_limit_exceeded", "Your Vercel Token Pass 5-hour limit is used up.", b"137 seconds"),
        (403, "no_providers_available",
         "All candidates rejected: Your Vercel Token Pass credits are used up until your next billing cycle. See team billing.",
         b"monthly allowance exhausted"),
    ]:
        begin = len(posts)
        fixture.pass_error = (status, kind, message)
        try:
            failed = headless(token_pass)
        finally:
            fixture.pass_error = None
        assert failed.returncode != 0 and advice in failed.stderr + failed.stdout
        assert [p[0] for p in posts[begin:]] == ["vercel-token-pass"], "retried a fixed allowance"
    # A new OMS process should keep the exact provider/effort, even when
    # upgrading a cache that predates effort metadata. Only our HTTPS fixture
    # can receive catalog or inference requests in either run.
    other_provider_state = (cfg / "state.json").read_bytes()
    (cfg / "state.json").write_bytes(saved_go_state)
    for legacy in (False, True):
        if legacy:
            cache = json.loads((cfg / "models.json").read_text())
            for provider in cache["providers"]:
                for entry in provider["models"]:
                    entry.pop("reasoning_efforts", None)
            (cfg / "models.json").write_text(json.dumps(cache))
        restarted = subprocess.run([binary, "-p", "restart fixture"], timeout=65, env=env, cwd=work, capture_output=True)
        assert restarted.returncode == 0
        _, _, sid, go_sid, user_agent = posts[-1]
        assert sid and sid == go_sid and user_agent == f"oh-my-sakana/{version}"
        assert posts[-1][1]["model"] == "deepseek-v4.1-flash" and posts[-1][1]["reasoning"] == {"effort": "max"}
    # Existing client, fresh discovery: a revoked effort must not survive
    # just because the model ID itself is still listed.
    slug = "deepseek-v4.1-flash"
    model_ref = "opencode-go/" + slug
    old_session = posts[-1][2]
    go_models = SERVICES["opencode.ai"][4]
    reasoning = next(model for model in go_models if model["id"] == slug)["capabilities"]["reasoning"]
    original_levels = reasoning["effort"]
    try:
        reasoning["effort"] = ["low", "high"]
        with tui(binary, ["--model", model_ref, "--effort", "max"], env, work, fixture) as (screen, wait, enter, _):
            wait(lambda: b"no longer advertises" in screen, "live effort reconciliation")
            enter("after catalog refresh")
            wait(lambda: b"answer-deepseek-v4.1-flash" in screen, "refreshed model")
            assert posts[-1][1]["model"] == slug and "reasoning" not in posts[-1][1]
    finally:
        reasoning["effort"] = original_levels

    # The stored conversation (not the unrelated startup provider) owns max.
    (cfg / "state.json").write_bytes(other_provider_state)
    (cfg / "models.json").unlink()
    start = len(posts)
    with tui(binary, ["resume", old_session], env, work, fixture) as (screen, wait, enter, _):
        wait(lambda: b"Ask OMS" in screen, "cold resume")
        enter("check restored session effort")
        wait(lambda: len(posts) > start, "resumed Go request")
        assert posts[-1][2] == old_session
        assert posts[-1][1]["model"] == slug and posts[-1][1]["reasoning"] == {"effort": "max"}

    # A failed metadata GET is not a failed inference endpoint. Keep this
    # session's preference, but never send an unverified level during outage.
    for failure in (503, 403, "ids"):
        (cfg / "models.json").unlink(missing_ok=True)
        fixture.go_catalog_failure = failure
        try:
            start = len(posts)
            with tui(binary, ["resume", old_session], env, work, fixture) as (screen, wait, enter, _):
                reason = b"catalog unavailable" if isinstance(failure, int) else b"catalog does not describe"
                wait(lambda: reason in screen, "nonfatal catalog outage/partial response")
                enter("/effort")
                wait(lambda: b"preference max retained" in screen, "inspection keeps the pending level")
                enter("use the available inference endpoint during outage")
                wait(lambda: len(posts) > start, "outage-safe request")
                assert posts[-1][2] == old_session and "reasoning" not in posts[-1][1]
        finally:
            fixture.go_catalog_failure = None

    # Re-selecting the *model* is not an explicit choice of the single
    # level in an old cache. Neither input path may overwrite the pending max.
    def cache_models(home, rows):
        (home / "models.json").write_text(json.dumps({"providers": [
            {"id": "builtin/opencode-go", "models": [{"id": id_, "reasoning_efforts": levels}
                                                         for id_, levels in rows]}
        ]}))
    for use_picker in (False, True):
        (cfg / "state.json").write_bytes(other_provider_state)
        cache_models(cfg, [(slug, ["low"])])
        fixture.go_catalog_failure = 403
        observer = ([], [])
        fixture.singleton_catalog_observer = observer
        try:
            start = len(posts)
            with tui(binary, ["resume", old_session], env, work, fixture) as (screen, wait, enter, master):
                try:
                    wait(lambda: b"catalog unavailable" in screen, "singleton cache plus outage")
                except AssertionError:
                    try:
                        report_singleton_catalog_timeout(
                            screen, observer, cfg, old_session, slug, fixture, start, use_picker)
                    except Exception:
                        print("singleton-catalog-diagnostic unavailable", file=sys.stderr)
                    raise
                finally:
                    fixture.singleton_catalog_observer = None
                if use_picker:
                    enter("/model")
                    time.sleep(.25)
                    os.write(master, model_ref.upper().encode() + b"\r")
                else:
                    enter("/model " + model_ref)
                state = cfg / "state.json"
                wait(lambda: json.loads(state.read_text()).get("provider") == "builtin/opencode-go",
                     "model reselected during outage")
                assert json.loads(state.read_text())["reasoningEffort"] == "max", "model pick overwrote pending preference"
                enter("reselected model without choosing a level")
                wait(lambda: len(posts) > start, "reselected model request")
                assert posts[-1][2] == old_session and "reasoning" not in posts[-1][1]
        finally:
            fixture.singleton_catalog_observer = None
            fixture.go_catalog_failure = None
        start = len(posts)
        with tui(binary, ["resume", old_session], env, work, fixture) as (screen, wait, enter, _):
            wait(lambda: b"Ask OMS" in screen, "reopen after model re-selection")
            enter("verify pending effort survives in the conversation")
            wait(lambda: len(posts) > start, "reopened request")
            assert posts[-1][2] == old_session and posts[-1][1].get("reasoning") == {"effort": "max"}

    # A stale negative must not erase a choice newly supported by the live
    # gateway, either on session resume or for an explicit headless flag.
    cache_models(cfg, [(slug, ["low", "high"])])
    start = len(posts)
    with tui(binary, ["resume", old_session], env, work, fixture) as (screen, wait, enter, _):
        wait(lambda: b"Ask OMS" in screen, "restored after outage")
        enter("confirm the saved effort after recovery")
        wait(lambda: len(posts) > start, "recovered request")
        assert posts[-1][2] == old_session and posts[-1][1]["reasoning"] == {"effort": "max"}
    cache_models(cfg, [(slug, ["low", "high"])])
    explicit = subprocess.run([binary, "--model", model_ref, "--effort", "max", "-p", "explicit after update"],
                              timeout=65, env=env, cwd=work, capture_output=True)
    assert explicit.returncode == 0 and posts[-1][1]["reasoning"] == {"effort": "max"}

    # An empty catalog from a sole Go provider must not invent a Sakana row.
    solo = root / "only-go"
    solo.mkdir()
    (solo / "providers.json").write_text(json.dumps({"providers": [{"builtin": "opencode-go"}]}))
    original_models = go_models[:]
    try:
        # No --model and no state: the first listed row wins, even if the
        # preset's own default also advertises the requested level.
        go_models.sort(key=lambda row: row["id"] != slug)
        solo_env = dict(env, SAKANA_HOME=str(solo))
        for interactive in (False, True):
            cache_models(solo, [(slug, ["low", "high"]), ("kimi-k3", ["max"])])
            start = len(posts)
            if interactive:
                with tui(binary, ["--effort", "max"], solo_env, work, fixture) as (screen, wait, enter, _):
                    wait(lambda: b"Ask OMS" in screen, "anonymous catalog selection")
                    enter("interactive implicit model")
                    wait(lambda: len(posts) > start, "anonymous interactive request")
            else:
                run = subprocess.run([binary, "--effort", "max", "-p", "headless implicit model"],
                                     timeout=65, env=solo_env, cwd=work, capture_output=True)
                assert run.returncode == 0 and len(posts) > start
            assert posts[-1][1]["model"] == slug and posts[-1][1].get("reasoning") == {"effort": "max"}
        # A stale choice may be explicitly requested: inspecting or choosing
        # the model alone is different from deliberately choosing the level.
        cache_models(solo, [(slug, ["low"])])
        fixture.go_catalog_failure = 403
        try:
            start = len(posts)
            with tui(binary, ["--model", slug, "--effort", "max"], solo_env, work, fixture) as (screen, wait, enter, _):
                wait(lambda: b"catalog unavailable" in screen, "keep pending level until explicitly changed")
                enter("/effort LOW")
                state = solo / "state.json"
                wait(lambda: state.is_file() and json.loads(state.read_text()).get("reasoningEffort") == "low",
                     "explicit cached level accepted")
                enter("apply my explicit new preference")
                wait(lambda: len(posts) > start, "explicit choice on wire")
                assert posts[-1][1].get("reasoning") == {"effort": "low"}
        finally:
            fixture.go_catalog_failure = None
        (solo / "models.json").unlink(missing_ok=True)
        (solo / "state.json").unlink(missing_ok=True)
        go_models.clear()
        with tui(binary, ["--model", "kimi-k3"], dict(env, SAKANA_HOME=str(solo)), work, fixture) as (screen, wait, enter, master):
            wait(lambda: b"Ask OMS" in screen, "solo provider")
            enter("/model")
            time.sleep(.25)
            os.write(master, b"OPENCODE-GO/FUGU-ULTRA\r")
            wait(lambda: b"No matching models" in screen, "no phantom fallback")
            assert not (solo / "state.json").exists()
    finally:
        go_models[:] = original_models
    for path in cfg.rglob("*"):
        if path.is_file():
            data = path.read_bytes()
            assert all(key.encode() not in data for key in fixture.keys.values())
    assert all(key.encode() not in screen for key in fixture.keys.values())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as fixture:
            fixture.keys = {host: secrets.token_hex(12) for host in SERVICES}
            fixture.posts = []
            fixture.tls = ephemeral_tls(root)
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, fixture)
            finally:
                fixture.shutdown()
    print("PASS: named provider TUI switching, exact HTTPS paths, isolated keys, tool replay, "
          "session affinity, capabilities/refresh/resume, filter and unsupported-model rejection")
