"""OpenRouter login, search, persistence and stateless streaming, over a synthetic TLS loopback."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

from login_picker import terminal, visible
from provider_presets import Loopback, ModelAPI, ephemeral_tls

HOST = "openrouter.ai"
KEY = "synthetic-openrouter-one"
DEFAULT = "openai/gpt-4o-mini"
CHOSEN = "fixture/coding:free"


def model(slug, name, *, tools=True, endpoint="responses", output="text"):
    return {"id": slug, "name": name, "context_length": 65000,
            "architecture": {"input_modalities": ["text"], "output_modalities": [output]},
            "endpoints": ["/api/v1/" + endpoint],
            "supported_parameters": ["reasoning", "tools"] if tools else ["reasoning"]}


class Router(ModelAPI):
    def do_GET(self):
        key = self.headers.get("Authorization")
        if self.path != "/api/v1/models/user" or key not in ("Bearer " + KEY, "Bearer rotated-test"):
            self.server.errors.append("unexpected catalog endpoint or credential")
            return self.send_error(401)
        self.server.gets += 1
        if self.server.offline:
            return self.send_error(403, "catalog unavailable")
        rows = [model(DEFAULT, "Default"), model("fixture/no-tools", "No tools", tools=False),
                model("fixture/chat-only", "Chat only", endpoint="chat/completions"),
                model("fixture/vector", "Vector only", output="embeddings")]
        if key == "Bearer " + KEY and not self.server.withdrawn:
            choice = model(CHOSEN, "Harbor Coding")
            if self.server.review_cases:
                choice["reasoning"] = {"mandatory": True, "supported_efforts": ["max", "high", "low"],
                                       "default_effort": "max"}
            rows.append(choice)
        self.body(json.dumps({"data": rows}).encode(), "application/json")

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.posts.append(payload.get("model"))
        self.server.efforts.append(payload.get("reasoning", {}).get("effort"))
        calls = [{"type": "function_call", "id": f"fc_{i}", "call_id": f"call_{i}",
                  "name": "read_file", "arguments": json.dumps({"path": f"part{i}.txt"})}
                 for i in range(2)]
        try:
            assert self.path == "/api/v1/responses" and self.headers["Authorization"] == "Bearer " + KEY
            assert payload["model"] in (DEFAULT, CHOSEN) and payload["stream"]
            assert payload["provider"] == {"require_parameters": True}
            assert not {"models", "previous_response_id"} & payload.keys()
            assert not payload.get("store")
            assert all(t["type"] == "function" for t in payload["tools"])
            assert any(t["name"] == "read_file" for t in payload["tools"])
            items = payload["input"]
            results = {i["call_id"]: i["output"] for i in items if i.get("type") == "function_call_output"}
            events = []
            if self.server.review_cases:
                events.append({"type": "response.output_text.delta", "delta": "fixture complete"})
            elif not results:
                for index in (1, 0):
                    events.append({"type": "response.output_item.added", "output_index": index,
                                   "item": dict(calls[index], arguments="")})
                for index in (0, 1):
                    events.append({"type": "response.function_call_arguments.delta", "output_index": index,
                                   "item_id": calls[index]["id"], "delta": calls[index]["arguments"]})
                for index in (1, 0):
                    events.append({"type": "response.output_item.done", "output_index": index, "item": calls[index]})
            else:
                assert [i for i in items if i.get("type") == "function_call"] == calls
                for index in range(2):
                    assert f"harbor-fixture-{index}" in results[f"call_{index}"]
                events.append({"type": "response.output_text.delta", "delta": "fixture complete"})
            events.append({"type": "response.completed", "response": {"usage": {
                "input_tokens": 21, "input_tokens_details": {"cached_tokens": 4},
                "output_tokens": 8, "total_tokens": 29}}})
        except (AssertionError, KeyError, TypeError) as exc:
            self.server.errors.append(f"OpenRouter wire assertion at line {exc.__traceback__.tb_lineno}")
            return self.send_error(400, self.server.errors[-1])
        self.body("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(), "text/event-stream")


def wait_pref(see, cfg, slug, *, effort=None):
    path = cfg / "state.json"
    def saved(_):
        if not path.is_file():
            return False
        prefs = json.loads(path.read_text())
        return ((prefs.get("provider"), prefs.get("model")) == ("builtin/openrouter", slug)
                and (effort is None or prefs.get("reasoningEffort") == effort))
    see("saved " + slug, timeout=20, matches=saved)


def regressions(binary, root, work, env, isolated, run, server):
    env = dict(env, SAKANA_HOME=str(root / "saved-pick"))
    server.offline, server.review_cases = False, True
    server.efforts.clear()
    failures = []
    # A launch flag is not a stale preference. An interactive request must
    # not silently pay for a different effort, including the model default.
    flag_env = dict(isolated, SAKANA_HOME=str(root / "interactive-flag"))
    try:
        for level in ("high", "medium"):
            server.posts.clear()
            server.efforts.clear()
            with terminal(binary, flag_env, work, "--model", "openrouter/" + CHOSEN,
                          "--effort", level) as (_, see, _, submit, stream):
                rejected = "does not advertise reasoning effort " + level
                see("interactive effort decision", timeout=30,
                    matches=lambda f: visible(f, rejected) or visible(f, "Ask OMS"))
                submit("interactive launch effort fixture")
                see("request result or rejection", timeout=30,
                    matches=lambda f: visible(f, rejected) or visible(f, "fixture complete"))
                if level == "high":
                    assert server.efforts == ["high"], server.efforts
                else:
                    assert not server.posts and visible(stream, rejected), (
                        f"explicit interactive {level} sent {server.posts} with efforts {server.efforts}")
    except AssertionError as exc:
        failures.append(f"interactive launch effort: {exc}")
    try:
        saved = run(flag_env, "--model", "openrouter/" + CHOSEN, "--effort", "high")
        assert saved.returncode == 0, saved.stdout[-360:]
        sid, = [event["thread_id"] for line in saved.stdout.splitlines()
                if (event := json.loads(line))["type"] == "thread.started"]
        for level in ("low", "medium"):
            server.posts.clear()
            server.efforts.clear()
            resumed = subprocess.run([binary, "--json", "--effort", level, "exec", "--resume", sid,
                                      "explicit resume effort fixture"], env=flag_env, cwd=work,
                                     timeout=45, capture_output=True)
            if level == "low":
                assert resumed.returncode == 0 and server.efforts == ["low"], (resumed.stdout[-360:], server.efforts)
            else:
                assert resumed.returncode != 0 and not server.posts and b"reasoning effort medium" in (
                    resumed.stdout + resumed.stderr), f"explicit resume {level} sent {server.posts} with efforts {server.efforts}"
    except AssertionError as exc:
        failures.append(f"resumed launch effort: {exc}")
    server.posts.clear()
    server.efforts.clear()
    # All regression checks run on the same executable even if the other fails.
    try:
        effort_env = dict(isolated, SAKANA_HOME=str(root / "effort"))
        effort_run = run(effort_env, "--model", "openrouter/" + CHOSEN, "--effort", "high")
        assert effort_run.returncode == 0 and server.efforts == ["high"], ("headless", server.efforts)
        server.posts.clear()
        for model_id, effort in [(CHOSEN, "medium"), (DEFAULT, "high")]:
            rejected = run(effort_env, "--model", "openrouter/" + model_id, "--effort", effort)
            assert rejected.returncode != 0 and b"effort" in rejected.stdout + rejected.stderr and not server.posts
        # TUI shows only the exact slug's declared levels and persists the choice.
        with terminal(binary, dict(env, SAKANA_PROVIDER="openrouter"), work,
                      "--model", "openrouter/" + CHOSEN) as (send, see, _, submit, _):
            see("Ask OMS")
            catalog = Path(env["SAKANA_HOME"]) / "models.json"
            see("account model discovery", timeout=25,
                matches=lambda _: catalog.is_file() and CHOSEN in catalog.read_text())
            submit("/effort")
            see("Reasoning effort for")
            send(b"\x1b[B")  # the published order is max, high, low
            time.sleep(.1)
            send(b"\r")
            wait_pref(see, Path(env["SAKANA_HOME"]), CHOSEN, effort="high")
            submit("effort fixture")
            see("fixture complete")
            see("state=done:app=sakana-code")
            assert server.efforts[-1] == "high", ("picker", server.efforts)
            submit("/model openrouter/" + DEFAULT)
            wait_pref(see, Path(env["SAKANA_HOME"]), DEFAULT)
            submit("no-effort fixture")
            see("fixture complete")
            see("state=done:app=sakana-code")
            assert server.posts[-1] == DEFAULT and server.efforts[-1] is None
            submit("/model openrouter/" + CHOSEN)
            wait_pref(see, Path(env["SAKANA_HOME"]), CHOSEN)
            submit("default-effort fixture")
            see("fixture complete")
            assert server.posts[-1] == CHOSEN and server.efforts[-1] == "max"
    except AssertionError as exc:
        failures.append(f"published exact effort: {exc}")
    server.posts.clear()
    # Write the selection with the real /model command, then restart without
    # SAKANA_PROVIDER or --model. No seeded preference file or fake picker.
    try:
        with terminal(binary, dict(env, SAKANA_PROVIDER="openrouter"), work) as (_, see, _, submit, _):
            see("composer", timeout=30, matches=lambda f: visible(f, "Ask OMS") or visible(f, CHOSEN))
            submit("/model openrouter/" + CHOSEN)
            wait_pref(see, Path(env["SAKANA_HOME"]), CHOSEN)
        server.withdrawn = True
        n = server.gets
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("Ask OMS")
            deadline = time.monotonic() + 15
            while server.gets == n and time.monotonic() < deadline:
                time.sleep(.05)
            assert server.gets > n, "restart did not discover the new catalog"
            time.sleep(.45)
            submit("do not substitute a different model")
            see("reselection or unexpected answer", timeout=30,
                matches=lambda frame: visible(frame, "fixture complete") or visible(frame, "/model"))
            time.sleep(.15)
            assert not server.posts, f"sent the saved choice's prompt to {server.posts}"
            # A blocked submit may leave the draft in the composer.
            send(b"\x15")
            submit("/model openrouter/" + DEFAULT)
            wait_pref(see, Path(env["SAKANA_HOME"]), DEFAULT)
            submit("explicit replacement")
            see("fixture complete")
            assert server.posts == [DEFAULT]
    except AssertionError as exc:
        failures.append(f"withdrawn saved selection: {exc}; POSTs={server.posts}")
    # In a cold generic-only installation a fully qualified OpenRouter ID
    # must not become a literal slug (and send the prompt to the wrong account).
    class Other(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            self.server.requests.append(("GET", self.path))
            self.send_error(404)

        def do_POST(self):
            if expected := getattr(self.server, "expected_auth", None):
                if self.headers.get("Authorization") != expected:
                    return self.send_error(401, "wrong fixture credential")
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.requests.append(("POST", payload["model"]))
            data = b'data: {"type":"response.output_text.delta","delta":"generic explicit"}\n\ndata: {"type":"response.completed","response":{}}\n\n'
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    try:
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Other) as other:
            other.requests = []
            threading.Thread(target=other.serve_forever, daemon=True).start()
            cold = root / "generic-only"
            cold.mkdir()
            config = {"providers": [{"id": "generic", "base_url": f"http://127.0.0.1:{other.server_port}",
                                     "reasoning_efforts": [], "env_keys": {"api_key": "GENERIC_TEST_KEY"}}]}
            (cold / "providers.json").write_text(json.dumps(config))
            generic_env = dict(env, SAKANA_HOME=str(cold), GENERIC_TEST_KEY="generic-only-test")
            slug = "openrouter/" + CHOSEN
            for change in ({}, {"OPENROUTER_API_KEY": ""}, {"SAKANA_PROVIDER": "openrouter"},
                           {"SAKANA_PROVIDER": "generic"}):
                wrong = run(dict(generic_env, **change), "--model", slug)
                assert wrong.returncode != 0 and not other.requests, f"wrong destination: {other.requests}"
            right = run(generic_env, "--model", "generic/" + slug)
            assert right.returncode == 0 and ("POST", slug) in other.requests, other.requests
            # An explicitly configured provider named "openrouter" is not the
            # unrelated singleton case. It keeps its URL, key and literal IDs
            # even with another default gateway and a built-in key available.
            with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Other) as alias:
                alias.requests = []
                alias.expected_auth = "Bearer legacy-alias-test"
                threading.Thread(target=alias.serve_forever, daemon=True).start()
                config["providers"].append(dict(config["providers"][0], id="openrouter",
                    base_url=f"http://127.0.0.1:{alias.server_port}", env_keys={"api_key": "LEGACY_ALIAS_KEY"}))
                (cold / "providers.json").write_text(json.dumps(config))
                other.requests.clear()
                before = (server.gets, list(server.posts))
                named = run(dict(generic_env, LEGACY_ALIAS_KEY="legacy-alias-test"), "--model",
                            "openrouter/openrouter/free")
                assert named.returncode == 0 and ("POST", "openrouter/free") in alias.requests, (
                    named.stderr[-360:], alias.requests)
                assert not other.requests and (server.gets, server.posts) == before, "wrong endpoint for alias"
                alias.shutdown()
            other.shutdown()
    except AssertionError as exc:
        failures.append(f"cold OpenRouter namespace: {exc}")
    assert not failures, "; ".join(failures)
    server.withdrawn = server.review_cases = server.offline = False
    server.posts.clear()
    server.efforts.clear()


def exercise(binary, root, server):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    for i in range(2):
        (work / f"part{i}.txt").write_text(f"harbor-fixture-{i}")
    env = {"HOME": str(home), "PATH": os.defpath, "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           "SAKANA_BASE_URL": "http://127.0.0.1:9/v1", "OPENROUTER_API_KEY": KEY}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    def run(environment, *args):
        return subprocess.run([binary, *args, "--json", "-p", "Read both fixture files."],
                              env=environment, cwd=work, timeout=60, capture_output=True)

    # Cold default selection needs neither providers.json nor a prior catalog.
    isolated = dict(env, SAKANA_PROVIDER="openrouter", SAKANA_HOME=str(root / "cold"))
    regressions(binary, root, work, env, isolated, run, server)
    first = run(isolated)
    assert first.returncode == 0 and server.posts == [DEFAULT] * 2, (first.stderr, server.errors, server.posts)
    server.posts.clear()
    with terminal(binary, env, work) as (send, see, paste, submit, _):
        see("composer", matches=lambda output: visible(output, "Use /login") or visible(output, "Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("OpenRouter API")
        for _ in range(11):  # after the two standard GLM profiles
            send(b"\x1b[B")
            time.sleep(.06)
        send(b"\r")
        see("Use the configured environment key")
        send(b"\r")
        see("Use /model to select a model.")
        submit("/model")
        see(CHOSEN)
        paste("Harbor")
        see("filter: Harbor")
        send(b"\r")
        wait_pref(see, home / ".sakana", CHOSEN)
        assert not server.posts
    state = json.loads((home / ".sakana/state.json").read_text())
    assert (state["provider"], state["model"]) == ("builtin/openrouter", CHOSEN)
    for environment, flags in [(env, ()), (isolated, ("--model", "openrouter/" + CHOSEN))]:
        result = run(environment, *flags)
        assert result.returncode == 0 and server.posts == [CHOSEN] * 2, (result.stderr, server.errors, server.posts)
        completed, = [e for line in result.stdout.splitlines() if (e := json.loads(line))["type"] == "turn.completed"]
        usage = completed["usage"]
        assert (usage["input_tokens"], usage["cached_input_tokens"], usage["output_tokens"]) == (42, 8, 16)
        server.posts.clear()
    for slug in ("fixture/no-tools", "fixture/chat-only", "fixture/vector", "unknown/missing"):
        failed = run(isolated, "--model", "openrouter/" + slug)
        assert failed.returncode != 0 and b"function tools" in failed.stderr + failed.stdout and not server.posts
    rotated = run(dict(isolated, OPENROUTER_API_KEY="rotated-test"), "--model", "openrouter/" + CHOSEN)
    assert rotated.returncode != 0 and not server.posts, "another account's cache authorized this slug"
    server.offline = True
    failed = run(isolated, "--model", "openrouter/" + CHOSEN)
    assert failed.returncode != 0 and not server.posts, "stale disk catalog authorized a POST"
    n = server.gets
    failed = run(dict({k: v for k, v in isolated.items() if k != "OPENROUTER_API_KEY"},
                      OPENAI_API_KEY="unrelated-test-key"))
    assert failed.returncode != 0 and not server.posts and server.gets == n
    assert not server.errors, server.errors
    for path in (home / ".sakana").rglob("*"):
        if path.is_file():
            assert KEY.encode() not in path.read_bytes()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as server:
            server.hosts, server.model_api = {HOST}, Router
            server.tls = ephemeral_tls(root, server.hosts)
            server.errors, server.posts, server.efforts, server.gets = [], [], [], 0
            server.offline = server.withdrawn = server.review_cases = False
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: OpenRouter login/search, account-filtered models, streamed tool replay and usage")
