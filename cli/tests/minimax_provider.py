"""Four isolated MiniMax accounts on two pinned HTTPS hosts, no real keys/API calls."""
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

# These are fake, purposefully distinguishable credentials.
PROFILES = {
    "minimax": ("api.minimax.io", "MINIMAX_API_KEY", "sk-api-fixture-global"),
    "minimax-cn": ("api.minimax.cn", "MINIMAX_CN_API_KEY", "sk-api-fixture-cn"),
    "minimax-plan": ("api.minimax.io", "MINIMAX_PLAN_KEY", "sk-cp-fixture-global"),
    "minimax-cn-plan": ("api.minimax.cn", "MINIMAX_CN_PLAN_KEY", "sk-cp-fixture-cn"),
}


class ObservedLoopback(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()


class MiniMaxAPI(ModelAPI):
    def do_GET(self):
        self.server.unexpected.append(self.path)
        self.send_error(404)

    def do_POST(self):
        host = self.headers.get("Host", "").removesuffix(":443")
        key = self.headers.get("Authorization")
        profile = next((p for p, (h, _, k) in PROFILES.items() if (host, key) == (h, "Bearer " + k)), None)
        if not profile or self.path != "/v1/responses":
            self.server.unexpected.append(self.path)
            return self.send_error(401)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.posts.append((profile, body))
        input_items = body["input"]
        # The documented input schema is not symmetric with streamed output.
        # Follow InputItem.summary / ContentPart.type in the Responses OpenAPI.
        for item in input_items:
            content = item.get("content")
            if isinstance(content, list) and any(part.get("type") not in
                    {"input_text", "output_text", "input_image", "input_video"} for part in content):
                return self.send_error(400, "unsupported Responses input content type")
            if item.get("type") == "reasoning" and ("content" in item or any(
                    part.get("type") != "summary_text" for part in item.get("summary", []))):
                return self.send_error(400, "invalid reasoning input item")
        if body.get("tool_choice", "auto") != "auto":
            return self.send_error(400, "only tool_choice=auto is supported")
        if not any(i.get("type") == "function_call_output" for i in input_items):
            items = [{"type": "reasoning", "id": "rs_1", "summary": [],
                      "content": [{"type": "reasoning_text", "text": "fixture"}]},
                     {"type": "reasoning", "id": "rs_2", "summary": [
                         {"type": "summary_text", "text": "provided fixture summary"}]},
                     {"type": "function_call", "id": "fc_1", "call_id": "mm_1",
                      "name": "read_file", "arguments": '{"path":"note.txt"}'}]
            events = []
        else:
            text = "fixture answer"
            items = [{"type": "message", "role": "assistant",
                      "content": [{"type": "output_text", "text": text}]}]
            events = [{"type": "response.output_text.delta", "delta": text}]
        events.extend({"type": "response.output_item.done", "output_index": n, "item": item}
                      for n, item in enumerate(items))
        events.append({"type": "response.completed", "response": {"status": "completed", "usage": {
            "input_tokens": 40, "input_tokens_details": {"cached_tokens": 8},
            "output_tokens": 5, "total_tokens": 45}}})
        self.body("".join("data: " + json.dumps(event) + "\n\n" for event in events).encode(),
                  "text/event-stream")


def exercise(binary, root, server):
    work = root / "project"
    work.mkdir()
    (work / "note.txt").write_text("fixture file data")
    home = root / "home"
    home.mkdir()
    env = {"HOME": str(home), "PATH": os.defpath, "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           **{v: k for _, v, k in PROFILES.values()}}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    # Register both products via the real method picker. Selecting an exact
    # model changes the persisted default; merely registering never sends a prompt.
    for profile, method, title, index in [
            ("minimax", 1, "MiniMax International (pay-as-you-go)", 5),
            ("minimax-cn-plan", 0, "MiniMax China (M Plan)", 2)]:
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("signed-out prompt or ready composer", matches=lambda frame:
                visible(frame, "Use /login") or visible(frame, "Ask OMS"))
            submit("/login")
            see("Sign in to OMS")
            if method:
                send(b"\x1b[B")
                time.sleep(.1)
            send(b"\r")
            see(title)
            for _ in range(index):
                send(b"\x1b[B")
                time.sleep(.06)
            send(b"\r")
            see("Use the configured environment key")
            send(b"\r")
            see("Use /model to select a model.")
            submit("/model " + profile + "/MiniMax-M4")
            see("Model")
        state = json.loads((home / ".sakana/state.json").read_text())
        assert state["provider"] == "builtin/" + profile and state["model"] == "MiniMax-M4"
        assert not server.posts
    assert not (home / ".sakana/providers.json").exists()
    assert not (home / ".sakana/credentials.json").exists()

    def run(run_env, *args):
        return subprocess.run([binary, *args, "--json", "-p", "Read note.txt."],
                              cwd=work, env=run_env, capture_output=True, timeout=65)

    # No provider/model override: honor the previous explicit TUI pick.
    restarted = run(env)
    assert restarted.returncode == 0, restarted.stderr
    assert [p for p, _ in server.posts] == ["minimax-cn-plan"] * 2
    for profile, (_, var, _) in PROFILES.items():
        # A clean OMS home + explicit headless choice; no interactive state.
        local = dict(env, SAKANA_HOME=str(root / (profile + "-state")), SAKANA_PROVIDER=profile)
        start = len(server.posts)
        result = run(local, "--model", profile + "/MiniMax-M3.1-Flash", "--effort", "high")
        assert result.returncode == 0, result.stderr
        posts = server.posts[start:]
        assert [p for p, _ in posts] == [profile] * 2
        for _, body in posts:
            assert body["stream"] and body["model"] == "MiniMax-M3.1-Flash"
            assert body["reasoning"]["effort"] == "high" and "previous_response_id" not in body
            assert any(t.get("name") == "read_file" for t in body["tools"])
            assert all(t["type"] == "function" for t in body["tools"])
        items = posts[-1][1]["input"]
        reasoning = [i for i in items if i.get("type") == "reasoning"]
        assert [i["summary"] for i in reasoning] == [[{"type": "summary_text", "text": "provided fixture summary"}]]
        chain = [i.get("type") for i in items if i.get("type") in {"reasoning", "function_call", "function_call_output"}]
        assert chain == ["reasoning", "function_call", "function_call_output"]
        assert any(i.get("call_id") == "mm_1" and i.get("type") == "function_call" for i in items)
        assert any(i.get("call_id") == "mm_1" and "fixture file data" in i.get("output", "") for i in items)
        done = next(e for line in result.stdout.splitlines() if (e := json.loads(line))["type"] == "turn.completed")
        assert (done["usage"]["input_tokens"], done["usage"]["cached_input_tokens"],
                done["usage"]["output_tokens"]) == (80, 16, 10)
        start = len(server.posts)
        attempts = len(server.targets)
        assert run(local, "--model", profile + "/image-01").returncode != 0
        wrong = "sk-api-fixture" if profile.endswith("-plan") else "sk-cp-fixture"
        for invalid in (wrong, "unknown-fixture-key-format"):
            failed = run(dict(local, **{var: invalid}))
            assert failed.returncode != 0 and invalid.encode() not in failed.stdout + failed.stderr
        assert run({k: v for k, v in local.items() if k != var}).returncode != 0
        assert len(server.posts) == start and len(server.targets) == attempts and not server.unexpected
    for path in home.rglob("*"):
        if path.is_file():
            assert not any(key.encode() in path.read_bytes() for _, _, key in PROFILES.values())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), ObservedLoopback) as server:
            server.hosts = {host for host, _, _ in PROFILES.values()}
            server.tls = ephemeral_tls(root, server.hosts)
            server.targets = []
            server.posts, server.unexpected, server.model_api = [], [], MiniMaxAPI
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: MiniMax regional billing isolation, login/restart, streamed tools/replay and usage")
