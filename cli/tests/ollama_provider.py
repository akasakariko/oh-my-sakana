"""Run OMS against synthetic loopback Ollama endpoints, never a real model."""
import contextlib
import http.server
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

from login_picker import terminal, visible

MODEL = "owner/model:q4"
NO_TOOLS = "owner/text-only:q4"
EMBEDDING = "owner/embed:q4"
CLOUD = "owner/inference-cloud:q4-cloud"
REMOTE = "owner/remote-alias:q4"
SHOW_REMOTE = "owner/workbench:q4"
FILE_CONTENT = "local fixture payload"
PROMPT = "Read local-note.txt."
ANSWER = "Ollama fixture answered."
OTHER_MODEL = "startup-fixture"
SEED_PROMPT = "Create the non-Ollama resume fixture."
CAPABILITIES = {
    MODEL: ["completion", "tools"],
    NO_TOOLS: ["completion"],
    EMBEDDING: ["embedding"],
    SHOW_REMOTE: ["completion", "tools"],
}


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def response(self, status, body, mime="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def json_response(self, body, status=200):
        self.response(status, json.dumps(body).encode())

    def do_GET(self):
        self.server.requests.append(("GET", self.path, self.headers.get("Authorization")))
        if self.path == "/v1/models" and self.server.other:
            return self.json_response({"data": []})
        if self.path != "/api/tags" or self.headers.get("Authorization") or self.server.other:
            self.server.errors.append(f"unexpected GET {self.path}")
            return self.json_response({"error": "unexpected GET"}, 400)
        models = [] if self.server.discovery_only else [*CAPABILITIES, CLOUD]
        if self.server.discovery_alias:
            models.append(self.server.discovery_alias)
        rows = [{"name": name, "model": name, "size": 1234} for name in models]
        if not self.server.discovery_only:
            rows.append({"name": REMOTE, "model": REMOTE, "size": 1234,
                         "remote_model": "another/model:latest", "remote_host": "https://example.invalid"})
        self.json_response({"models": rows})

    def do_CONNECT(self):
        self.server.errors.append(f"unexpected connection to {self.path}")
        self.json_response({"error": "nonlocal connection forbidden"}, 403)

    def do_POST(self):
        self.server.requests.append(("POST", self.path, self.headers.get("Authorization")))
        try:
            if self.server.other and self.server.seed_resume_fixture:
                assert self.path == "/v1/responses"
                assert self.headers.get("Authorization") == "Bearer unrelated-fixture-canary"
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                assert payload["model"] == OTHER_MODEL and SEED_PROMPT in json.dumps(payload["input"])
                events = [
                    {"type": "response.output_text.delta", "delta": "Synthetic resume fixture."},
                    {"type": "response.completed", "response": {}},
                ]
                wire = "".join("data: " + json.dumps(event) + "\n\n" for event in events)
                return self.response(200, wire.encode(), "text/event-stream")
            assert not self.server.other and self.headers.get("Authorization") is None
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/api/show":
                wire_model = payload["model"]
                model = wire_model.removesuffix(":local")
                self.server.shows.append(model)
                assert wire_model == model + ":local", wire_model
                capabilities = (CAPABILITIES[MODEL] if model == self.server.discovery_alias
                                else CAPABILITIES[model])
                assert not payload.get("verbose")
                details = {"capabilities": capabilities}
                # No cloud-looking name or metadata in /api/tags can reveal
                # this alias; only /api/show can establish that it is remote.
                if model == SHOW_REMOTE:
                    details["remote_host"] = "https://example.invalid"
                return self.json_response(details)
            assert self.path == "/v1/responses", self.path
            self.server.posts.append(payload)
            self.stream_response(payload)
        except (AssertionError, ValueError, KeyError, TypeError) as error:
            detail = f"request failed schema check at line {error.__traceback__.tb_lineno}: {error}"
            self.server.errors.append(detail)
            self.json_response({"error": detail}, 400)

    def stream_response(self, payload):
        assert payload["model"] == MODEL + ":local" and payload["stream"] is True
        assert not {"previous_response_id", "reasoning", "tool_choice"} & payload.keys()
        assert not payload.get("store")
        tools = payload["tools"]
        assert any(tool["name"] == "read_file" for tool in tools)
        assert all(tool.get("type") == "function" for tool in tools)
        items = payload["input"]
        assert isinstance(items, list) and any(i.get("role") == "system" for i in items)
        user = [i for i in items if i.get("role") == "user"]
        assert user and PROMPT in json.dumps(user)
        arguments = '{"path":"local-note.txt"}'
        call = {"type": "function_call", "id": "fc_local", "status": "completed",
                "call_id": "call_local", "name": "read_file", "arguments": arguments}
        completed = {"id": "resp_local", "status": "completed", "output": [],
                     "usage": {"input_tokens": 20, "output_tokens": 7, "total_tokens": 27}}
        results = [i for i in items if i.get("type") == "function_call_output"]
        if not results:
            assert not any(i.get("type") == "function_call" for i in items)
            completed["output"] = [call]
            events = [
                ("response.output_item.added", {"output_index": 0,
                                                "item": dict(call, arguments="", status="in_progress")}),
                ("response.function_call_arguments.delta", {"item_id": "fc_local", "output_index": 0,
                                                            "delta": arguments}),
                ("response.function_call_arguments.done", {"item_id": "fc_local", "output_index": 0,
                                                           "arguments": arguments}),
                ("response.output_item.done", {"output_index": 0, "item": call}),
            ]
        else:
            result, = results
            history, = [i for i in items if i.get("type") == "function_call"]
            assert all(history.get(key) == call[key] for key in ("type", "name", "call_id"))
            assert json.loads(history["arguments"]) == {"path": "local-note.txt"}
            assert result["call_id"] == call["call_id"] and FILE_CONTENT in result["output"]
            text = {"type": "output_text", "text": ANSWER, "annotations": [], "logprobs": []}
            message = {"id": "msg_local", "type": "message", "role": "assistant",
                       "status": "completed", "content": [text]}
            completed["output"] = [message]
            events = [
                ("response.output_item.added", {"output_index": 0,
                                                "item": dict(message, status="in_progress", content=[])}),
                ("response.content_part.added", {"item_id": "msg_local", "output_index": 0,
                                                 "content_index": 0, "part": dict(text, text="")}),
                ("response.output_text.delta", {"item_id": "msg_local", "output_index": 0,
                                                "content_index": 0, "delta": ANSWER}),
                ("response.output_text.done", {"item_id": "msg_local", "output_index": 0,
                                               "content_index": 0, "text": ANSWER}),
                ("response.content_part.done", {"item_id": "msg_local", "output_index": 0,
                                                "content_index": 0, "part": text}),
                ("response.output_item.done", {"output_index": 0, "item": message}),
            ]
        events.append(("response.completed", {"response": completed}))
        wire = "".join(f"event: {kind}\ndata: {json.dumps(dict(data, type=kind, sequence_number=i))}\n\n"
                       for i, (kind, data) in enumerate(events, 1))
        self.response(200, wire.encode(), "text/event-stream")


@contextlib.contextmanager
def serve(*, other=False):
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.other = other
        server.seed_resume_fixture = False
        server.discovery_alias = None
        server.discovery_only = False
        server.requests, server.errors, server.shows, server.posts = [], [], [], []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def headless(binary, env, work, *args):
    return subprocess.run([binary, *args, "--json", "-p", PROMPT],
                          cwd=work, env=env, capture_output=True, timeout=60)


def choose_local(send, see, submit):
    submit("/login")
    see("Local Ollama", timeout=25)
    for _ in range(2):
        send(b"\x1b[B")
        time.sleep(.1)
    send(b"\r")


def startup_discovery(binary, env, work, server, other):
    # /model made Ollama the saved default. Use a fresh session explicitly
    # bound to Sakana, not the default, and wait for its own discovery and UI.
    sakana_model = "sakana/" + OTHER_MODEL

    def check_other_startup(*args, resumed=False):
        starts = (len(server.requests), len(other.requests))
        with terminal(binary, env, work, *args) as (_, see, _, submit, _):
            if resumed:
                see("Resumed", timeout=25)
            see("other provider catalog", timeout=25, matches=lambda _:
                any(r[:2] == ("GET", "/v1/models") for r in other.requests[starts[1]:]))
            submit("/status")
            see(OTHER_MODEL, timeout=25)
        assert not server.requests[starts[0]:], (args, server.requests[starts[0]:])
        assert all(method == "GET" for method, _, _ in other.requests[starts[1]:])

    check_other_startup("--model", sakana_model)

    # Seed an indexed session using exactly one synthetic response, outside
    # the no-inference checks. No real credentials or providers are contacted.
    other.seed_resume_fixture = True
    try:
        isolated = dict(env, SAKANA_PROVIDER="sakana")
        seed = subprocess.run([binary, "--model", sakana_model, "--json", "-p", SEED_PROMPT],
                              cwd=work, env=isolated, capture_output=True, timeout=60)
        assert seed.returncode == 0, (seed.stdout, seed.stderr, other.errors)
    finally:
        other.seed_resume_fixture = False
    session, = [event["thread_id"] for line in seed.stdout.splitlines()
                if (event := json.loads(line))["type"] == "thread.started"]
    check_other_startup("resume", session, resumed=True)

    # Conversely the CLI flag must opt into metadata discovery even when the
    # generic provider is the global default for this launch.
    start = len(server.requests)
    with terminal(binary, isolated, work, "--model", "ollama/" + MODEL) as (_, see, _, submit, _):
        see("Ollama catalog", timeout=25, matches=lambda _:
            any(r[:2] == ("GET", "/api/tags") for r in server.requests[start:]))
        submit("/status")
        see(MODEL, timeout=25)
    assert not server.posts, server.posts
    assert not server.errors and not other.errors, (server.errors, other.errors)


def resumed_ollama_picker(binary, env, work, cfg, server, session):
    # Force a non-Ollama global default. The replay must discover the
    # transcript's actual host, and /model must refresh that same catalog.
    generic_env = dict(env, SAKANA_PROVIDER="sakana")
    initial, updated = "owner/resume-initial:q4", "owner/resume-refreshed:q4"
    since = len(server.requests)
    catalog = cfg / "models.json"
    server.discovery_alias = initial
    try:
        with terminal(binary, generic_env, work, "resume", session) as (send, see, _, submit, _):
            see("Resumed", timeout=25)
            # The new alias can't exist in the old cache. Observing the
            # replacement proves startup metadata finished before /model.
            see("resumed Ollama catalog", timeout=25, matches=lambda _:
                catalog.is_file() and initial in catalog.read_text())
            assert any(r[:2] == ("GET", "/api/tags") for r in server.requests[since:])
            submit("/status")
            see(MODEL, timeout=25)
            send(b"\x1b")
            see("Ask OMS", timeout=25)
            before_picker = len(server.requests)
            server.discovery_alias = updated
            submit("/model")
            see(updated, timeout=25)
            assert any(r[:2] == ("GET", "/api/tags") for r in server.requests[before_picker:])
        assert {initial, updated} <= set(server.shows) and not server.posts, (
            server.shows, server.posts)
    finally:
        server.discovery_alias = None


def recover_empty_ollama(binary, env, work, cfg, server, session):
    installed = "owner/new-install:q4"
    db = (cfg / "sessions.db").as_uri() + "?mode=ro"
    activation = cfg / "enabled-providers" / "ollama"
    old_host = activation.read_bytes()

    def binding():
        with contextlib.closing(sqlite3.connect(db, uri=True)) as conn:
            row = conn.execute("SELECT provider, turns FROM sessions WHERE id = ?", (session,)).fetchone()
        return row

    before = binding()
    assert before and before[0].startswith("builtin/ollama@"), before
    server.discovery_only = True
    observed = len(server.requests)
    try:
        with terminal(binary, env, work, "resume", session) as (send, see, paste, submit, _):
            see("Resumed", timeout=25)
            see("no longer available", timeout=25)
            assert any(r[:2] == ("GET", "/api/tags") for r in server.requests[observed:])
            submit("Do not send this while the recorded model is unavailable.")
            see("no longer available", timeout=25)
            assert not server.posts and binding() == before, (server.posts, binding())
            send(b"\x15")  # discard the blocked draft before opening the picker
            before_picker = len(server.requests)
            server.discovery_alias = installed
            submit("/model")
            see(installed, timeout=25)
            assert any(r[:2] == ("GET", "/api/tags") for r in server.requests[before_picker:])
            assert installed in server.shows and not server.posts, (server.shows, server.posts)
            paste(installed)
            see("filter: " + installed, timeout=25)
            send(b"\r")
            state = cfg / "state.json"

            def selected(_):
                prefs = json.loads(state.read_text())
                return (prefs.get("provider"), prefs.get("model")) == ("builtin/ollama", installed)

            see("explicitly selected new Ollama model", timeout=25, matches=selected)
            submit("/status")
            see(installed, timeout=25)
        assert not server.posts and binding() == before and activation.read_bytes() == old_host, (
            server.posts, binding(), activation.read_bytes())
    finally:
        server.discovery_alias = None
        server.discovery_only = False


def exercise(binary, root, server, other, baseline):
    home, work, cfg = root / "home", root / "work", root / "config"
    home.mkdir()
    work.mkdir()
    (work / "local-note.txt").write_text(FILE_CONTENT)
    host = f"http://127.0.0.1:{server.server_port}"
    unrelated = f"http://127.0.0.1:{other.server_port}"
    env = {"HOME": str(home), "SAKANA_HOME": str(cfg), "PATH": os.defpath,
           "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "SAKANA_BASE_URL": unrelated + "/v1", "SAKANA_API_KEY": "unrelated-fixture-canary",
           "OLLAMA_API_KEY": "local-must-not-send-even-an-ollama-key",
           "HTTP_PROXY": unrelated, "HTTPS_PROXY": unrelated, "NO_PROXY": "127.0.0.1"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    # Without explicit registration, never reinterpret this as a generic model
    # slug and send the user's prompt or its bearer key to a different endpoint.
    cold = headless(binary, env, work, "--model", "ollama/" + MODEL)
    failed_safe = cold.returncode != 0 and b"ollama" in (cold.stdout + cold.stderr).lower()
    if baseline:
        assert ("POST", "/v1/responses", "Bearer unrelated-fixture-canary") in other.requests
        assert not server.requests, server.requests
        return
    assert failed_safe and not other.requests and not server.requests, (
        cold.stderr, cold.stdout, other.requests, server.requests)

    with terminal(binary, env, work) as (send, see, paste, submit, stream):
        see("composer", matches=lambda out: visible(out, "Use /login") or visible(out, "Ask OMS"))
        choose_local(send, see, submit)
        # The next screen explicitly offers the default, but we confirm a
        # custom loopback host. Typing it is not authorization to connect.
        see("127.0.0.1:11434")
        paste(host)
        assert not server.requests
        send(b"\r")
        see("Ollama connected", timeout=25)
        assert any(path == "/api/tags" for _, path, _ in server.requests)
        assert not server.posts and not (cfg / "credentials.json").exists()

        submit("/model")
        see(MODEL)
        assert all(not visible(stream, item) for item in (NO_TOOLS, EMBEDDING, CLOUD, REMOTE, SHOW_REMOTE))
        paste(MODEL)
        see("filter: " + MODEL)
        send(b"\r")
        state = cfg / "state.json"
        def saved(_):
            if not state.is_file():
                return False
            prefs = json.loads(state.read_text())
            return (prefs.get("provider"), prefs.get("model")) == ("builtin/ollama", MODEL)
        see("persisted Ollama model", timeout=20, matches=saved)
        assert not server.posts

    # The activation remembers the host across processes, with no environment
    # selection and no persisted credential. Both startup forms honor it.
    for args in ((), ("--model", "ollama/" + MODEL)):
        result = headless(binary, env, work, *args)
        assert result.returncode == 0, (result.stdout, result.stderr, server.errors)
        assert len(server.posts) == 2 and ANSWER.encode() in result.stdout, result.stdout
        events = [json.loads(line) for line in result.stdout.splitlines()]
        sid, = [event["thread_id"] for event in events if event["type"] == "thread.started"]
        done, = [event for event in events if event["type"] == "turn.completed"]
        assert (done["usage"]["input_tokens"], done["usage"]["output_tokens"]) == (40, 14)
        server.posts.clear()

    resumed_ollama_picker(binary, env, work, cfg, server, sid)

    for slug in (NO_TOOLS, EMBEDDING, CLOUD, REMOTE, SHOW_REMOTE, "owner/not-installed"):
        result = headless(binary, env, work, "--model", "ollama/" + slug)
        details = (result.stdout + result.stderr).lower()
        assert result.returncode != 0 and b"ollama" in details and not server.posts, (
            slug, result.stdout, result.stderr, server.posts)
        if slug == NO_TOOLS:
            assert b"tool" in details, details
    # A second explicitly selected local host may offer the identical tag.
    # Existing transcripts must still require their recorded transport.
    with serve() as replacement:
        new_host = f"http://127.0.0.1:{replacement.server_port}"
        with terminal(binary, env, work) as (send, see, paste, submit, _):
            see(MODEL, timeout=25)
            choose_local(send, see, submit)
            see(host, timeout=25)
            paste(new_host)
            assert not replacement.requests
            send(b"\r")
            see("saved for the next launch", timeout=25)
            assert not replacement.posts
        blocked = subprocess.run(
            [binary, "--json", "exec", "--resume", sid, "Do not send the old transcript."],
            env=env, cwd=work, timeout=60, capture_output=True)
        assert blocked.returncode != 0 and b"unavailable provider" in blocked.stdout + blocked.stderr, (
            blocked.stdout, blocked.stderr)
        assert not replacement.posts and not server.posts, (replacement.posts, server.posts)
        fresh = headless(binary, env, work)
        assert fresh.returncode == 0 and len(replacement.posts) == 2 and not server.posts, (
            fresh.stdout, fresh.stderr, server.posts, replacement.errors)
        assert not replacement.errors, replacement.errors

        assert not any(method == "POST" for method, _, _ in other.requests), other.requests
        replacement.posts.clear()
        startup_discovery(binary, env, work, replacement, other)
        new_session, = [event["thread_id"] for line in fresh.stdout.splitlines()
                        if (event := json.loads(line))["type"] == "thread.started"]
        recover_empty_ollama(binary, env, work, cfg, replacement, new_session)

    assert not server.errors and not other.errors, (server.errors, other.errors)
    assert all(auth is None for _, _, auth in server.requests), server.requests
    assert {MODEL, SHOW_REMOTE} <= set(server.shows) and not {CLOUD, REMOTE} & set(server.shows)
    assert not (cfg / "credentials.json").exists() and not (cfg / "providers.json").exists()


if __name__ == "__main__":
    baseline = "--baseline" in sys.argv[2:]
    with tempfile.TemporaryDirectory() as temp, serve() as server, serve(other=True) as other:
        exercise(os.path.abspath(sys.argv[1]), Path(temp), server, other, baseline)
    print("PASS: " + ("baseline forwarded an unregistered Ollama model to the unrelated fixture" if baseline else
          "Ollama keyless loopback login, host persistence, local capability checks and streamed tool replay"))
