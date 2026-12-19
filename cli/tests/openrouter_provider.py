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
        if key == "Bearer " + KEY:
            rows.append(model(CHOSEN, "Harbor Coding"))
        self.body(json.dumps({"data": rows}).encode(), "application/json")

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.posts.append(payload.get("model"))
        calls = [{"type": "function_call", "id": f"fc_{i}", "call_id": f"call_{i}",
                  "name": "read_file", "arguments": json.dumps({"path": f"part{i}.txt"})}
                 for i in range(2)]
        try:
            assert self.path == "/api/v1/responses" and self.headers["Authorization"] == "Bearer " + KEY
            assert payload["model"] in (DEFAULT, CHOSEN) and payload["stream"]
            assert payload["provider"] == {"require_parameters": True}
            assert not {"models", "previous_response_id", "reasoning"} & payload.keys()
            assert not payload.get("store")
            assert all(t["type"] == "function" for t in payload["tools"])
            assert any(t["name"] == "read_file" for t in payload["tools"])
            items = payload["input"]
            results = {i["call_id"]: i["output"] for i in items if i.get("type") == "function_call_output"}
            events = []
            if not results:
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
    first = run(isolated)
    assert first.returncode == 0 and server.posts == [DEFAULT] * 2, (first.stderr, server.errors, server.posts)
    server.posts.clear()
    with terminal(binary, env, work) as (send, see, _, submit, _):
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
        send(b"Harbor")
        time.sleep(.15)
        send(b"\r")
        see("Model")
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
            server.errors, server.posts, server.gets, server.offline = [], [], 0, False
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: OpenRouter login/search, account-filtered models, streamed tool replay and usage")
