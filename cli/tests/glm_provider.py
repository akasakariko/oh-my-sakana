"""Real OMS login/model/restart and headless calls against two synthetic HTTPS services."""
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

# Dedicated environment variables, account namespaces, hosts, and synthetic keys.
REGIONS = {
    "glm": ("api.z.ai", "ZAI_API_KEY", "sk-test-overseas"),
    "glm-cn": ("open.bigmodel.cn", "ZHIPU_API_KEY", "sk-test-mainland"),
}


class Proxy(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()


class GlmAPI(ModelAPI):
    def do_GET(self):
        self.server.errors.append("unexpected catalog GET")
        self.send_error(404)

    def do_POST(self):
        host = self.headers.get("Host", "").removesuffix(":443")
        region = next((p for p, (h, _, _) in REGIONS.items() if h == host), None)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        calls = [
            {"id": "call-a", "type": "function", "function": {"name": "read_file", "arguments": '{"path":"note.txt"}'}},
            {"id": "call-b", "type": "function", "function": {"name": "read_file", "arguments": '{"path":"other.txt"}'}},
        ]
        def chunk(delta, finish=None):
            return {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
        def first(i):
            return dict(calls[i], index=i, function={"name": "read_file", "arguments": '{"path":'})
        def last(i):
            return {"index": i, "function": {"arguments": calls[i]["function"]["arguments"][8:]}}
        try:
            assert region and self.path == "/api/paas/v4/chat/completions", (region, self.path)
            assert self.headers.get("Authorization") == "Bearer " + REGIONS[region][2]
            assert set(body) <= {"model", "messages", "tools", "stream", "tool_stream", "reasoning_effort"}
            assert body["stream"] and body["tool_stream"] and body["model"] == "glm-5.4"
            assert any(t["function"]["name"] == "read_file" for t in body["tools"])
            assert all(set(t) == {"type", "function"} and t["type"] == "function" for t in body["tools"])
            assert any(m["role"] == "system" for m in body["messages"])
            self.server.posts.append((region, body))
            tools = [m for m in body["messages"] if m["role"] == "tool"]
            length_case = any(m.get("content") == "GLM length fixture" for m in body["messages"])
            if length_case:
                assert not tools and not any(m.get("tool_calls") for m in body["messages"])
                if body["messages"][-1]["content"] == "GLM length fixture":
                    events = [chunk({"tool_calls":[{"id":"discard-me", "index":0, "type":"function",
                                    "function":{"name":"read_file", "arguments":'{"path":'}}]}, "length")]
                else:
                    assert "shorter complete answer" in body["messages"][-1]["content"]
                    events = [chunk({"content":"shorter answer"}, "stop")]
            elif tools:
                reply, = [m for m in body["messages"] if m.get("tool_calls")]
                assert isinstance(reply["content"], str), "GLM assistant request content must be a string"
                assert reply == {"role":"assistant", "content":"", "reasoning_content":"opaque fixture", "tool_calls":calls}
                by_id = {m["tool_call_id"]: m["content"] for m in tools}
                assert len(tools) == 2 and "glm-first-fixture" in by_id["call-a"] and "glm-second-fixture" in by_id["call-b"]
                events = [chunk({"content":"fixture "}), chunk({"content":"answer"}, "stop")]
            else:
                events = [chunk({"reasoning_content":"opaque "}), chunk({"reasoning_content":"fixture"}),
                          chunk({"tool_calls":[first(1), first(0)]}),
                          chunk({"tool_calls":[last(0), last(1)]}, "tool_calls")]
            events.append({"choices":[], "usage":{"prompt_tokens":31, "completion_tokens":6,
                           "total_tokens":37, "prompt_tokens_details":{"cached_tokens":9}}})
        except (AssertionError, KeyError, TypeError, ValueError) as exc:
            self.server.errors.append(f"request failed schema check at line {exc.__traceback__.tb_lineno}")
            return self.send_error(400, self.server.errors[-1])
        self.body(("".join("data: " + json.dumps(v) + "\n\n" for v in events)
                   + "data: [DONE]\n\n").encode(), "text/event-stream")


def exercise(binary, root, server):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    (work / "note.txt").write_text("glm-first-fixture")
    (work / "other.txt").write_text("glm-second-fixture")
    env = {"HOME": str(home), "PATH": os.defpath, "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "SAKANA_BASE_URL": "http://127.0.0.1:9/v1",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           **{var: key for _, var, key in REGIONS.values()}}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    def run(environment, *args, prompt="Read note.txt."):
        return subprocess.run([binary, *args, "--json", "-p", prompt],
                              env=environment, cwd=work, timeout=60, capture_output=True)

    # A capped first attempt still consumed tokens. Neither its partial call
    # nor its ID may escape, and only one shorter generation should follow.
    recovery = run(dict(env, SAKANA_PROVIDER="glm", SAKANA_HOME=str(root / "recovery")),
                   prompt="GLM length fixture")
    events = [json.loads(l) for l in recovery.stdout.splitlines()]
    types = [e["type"] for e in events]
    recovery_error = None
    try:
        assert recovery.returncode == 0 and types[-1] == "turn.completed", (types, server.errors, recovery.stderr)
        assert types.count("turn.retrying") == 1 and "item.started" not in types, types
        assert [region for region, _ in server.posts] == ["glm", "glm"]
        assert b"discard-me" not in recovery.stdout
        billed = events[-1]["usage"]
        assert (billed["input_tokens"], billed["cached_input_tokens"], billed["output_tokens"]) == (62, 18, 12)
    except AssertionError as exc:
        recovery_error = f"GLM length recovery failed: {exc}; POST count {len(server.posts)}"
        print(recovery_error, file=sys.stderr, flush=True)
    server.posts.clear()

    for n, (region, (host, _, _)) in enumerate(REGIONS.items()):
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("composer", matches=lambda frame: visible(frame, "Use /login") or visible(frame, "Ask OMS"))
            submit("/login")
            see("Sign in to OMS")
            send(b"\x1b[B")
            time.sleep(.1)
            send(b"\r")
            see("GLM / Z.AI International (standard API)")
            for _ in range(9 + n):
                send(b"\x1b[B")
                time.sleep(.06)
            send(b"\r")
            see(host)
            see("not a GLM Coding Plan key")
            send(b"\r")
            see("Use /model to select a model.")
            submit("/model " + region + "/glm-5.4")
            see("Model")
        state = json.loads((home / ".sakana/state.json").read_text())
        assert (state["provider"], state["model"]) == ("builtin/" + region, "glm-5.4")
        assert not server.posts and not server.errors
    cfg = home / ".sakana"
    assert not (cfg / "providers.json").exists() and not (cfg / "credentials.json").exists()
    # Without a model override, restart on the explicitly selected CN account.
    result = run(env)
    assert result.returncode == 0, (server.errors, result.stderr)
    assert [p for p, _ in server.posts] == ["glm-cn"] * 2
    for region, (_, var, _) in REGIONS.items():
        isolated = dict(env, SAKANA_HOME=str(root / region), SAKANA_PROVIDER=region)
        start = len(server.posts)
        result = run(isolated, "--model", region + "/glm-5.4", "--effort", "high")
        assert result.returncode == 0, (server.errors, result.stderr)
        posts = server.posts[start:]
        assert [p for p, _ in posts] == [region] * 2
        assert all(b["model"] == "glm-5.4" and b["reasoning_effort"] == "high" for _, b in posts)
        usage = next(e["usage"] for l in result.stdout.splitlines() if (e := json.loads(l))["type"] == "turn.completed")
        assert (usage["input_tokens"], usage["cached_input_tokens"], usage["output_tokens"]) == (62, 18, 12)
        attempts = len(server.targets)
        for failed in [
            run(isolated, "--model", region + "/glm-image"),
            run(dict({k: v for k, v in isolated.items() if k != var},
                     GLM_CODING_PLAN_KEY="fake-coding-plan-key")),
        ]:
            assert failed.returncode != 0 and b"fake-coding-plan-key" not in failed.stdout + failed.stderr
        assert len(server.targets) == attempts and not server.errors
    assert not recovery_error, recovery_error
    assert set(server.targets) <= {h + ":443" for h, _, _ in REGIONS.values()}
    for path in cfg.rglob("*"):
        if path.is_file():
            assert all(key.encode() not in path.read_bytes() for _, _, key in REGIONS.values())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            server.hosts = {h for h, _, _ in REGIONS.values()}
            server.tls = ephemeral_tls(root, server.hosts)
            server.targets, server.posts, server.errors, server.model_api = [], [], [], GlmAPI
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: regional GLM login/restart, no key fallback, streaming, replay and usage")
