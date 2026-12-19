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
    "moonshot": ("api.moonshot.ai", "MOONSHOT_API_KEY", "sk-test-overseas"),
    "moonshot-cn": ("api.moonshot.cn", "MOONSHOT_CN_API_KEY", "sk-test-mainland"),
}
SUMMARY = {"type": "summary_text", "text": "synthetic summary"}
CALL = {"type": "function_call", "id": "fc1", "status": "completed",
        "call_id": "read_0", "name": "read_file", "arguments": '{"path":"note.txt"}'}


class Proxy(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()


class MoonshotAPI(ModelAPI):
    def do_GET(self):
        self.server.errors.append("unexpected catalog GET")
        self.send_error(404)

    def do_POST(self):
        host = self.headers.get("Host", "").removesuffix(":443")
        region = next((p for p, (h, _, _) in REGIONS.items() if h == host), None)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        try:
            assert region and self.path == "/v1/responses"
            assert self.headers.get("Authorization") == "Bearer " + REGIONS[region][2]
            assert body.keys() <= {"input", "model", "tools", "stream", "reasoning"}
            assert body["stream"] and all(t["type"] == "function" for t in body["tools"])
            assert any(t["name"] == "read_file" for t in body["tools"])
            assert not any(i.get("role") == "system" for i in body["input"])
            assert any(i.get("role") == "developer" for i in body["input"])
            self.server.posts.append((region, body))
            chain = [i for i in body["input"] if i.get("type") in
                     {"reasoning", "function_call", "function_call_output"}]
            if chain:
                assert len(chain) == 3
                assert chain[0] == {"type": "reasoning", "id": "r1",
                                   "status": "completed", "summary": [SUMMARY]}
                assert chain[1] == CALL
                assert chain[2]["call_id"] == CALL["call_id"] and "moonshot-fixture-file" in chain[2]["output"]
                events = [{"type": "response.output_text.delta", "delta": "fixture answer"}]
                items = [{"type": "message", "role": "assistant",
                          "content": [{"type": "output_text", "text": "fixture answer"}]}]
            else:
                events = []
                items = [{"type": "reasoning", "id": "r1", "status": "completed",
                          "summary": [SUMMARY], "encrypted_content": None}, CALL]
        except (AssertionError, KeyError, TypeError) as exc:
            self.server.errors.append(f"request failed schema check at line {exc.__traceback__.tb_lineno}")
            return self.send_error(400, self.server.errors[-1])
        events.extend({"type": "response.output_item.done", "output_index": n, "item": v}
                      for n, v in enumerate(items))
        events.append({"type": "response.completed", "response": {"status": "completed", "usage": {
            "input_tokens": 31, "input_tokens_details": {"cached_tokens": 9},
            "output_tokens": 6, "total_tokens": 37}}})
        self.body("".join("data: " + json.dumps(v) + "\n\n" for v in events).encode(),
                  "text/event-stream")


def exercise(binary, root, server):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    (work / "note.txt").write_text("moonshot-fixture-file")
    env = {"HOME": str(home), "PATH": os.defpath, "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "SAKANA_BASE_URL": "http://127.0.0.1:9/v1",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           **{var: key for _, var, key in REGIONS.values()}}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    def run(environment, *args):
        return subprocess.run([binary, *args, "--json", "-p", "Read note.txt."],
                              env=environment, cwd=work, timeout=60, capture_output=True)

    for n, (region, (host, _, _)) in enumerate(REGIONS.items()):
        with terminal(binary, env, work) as (send, see, _, submit, _):
            see("composer", matches=lambda frame: visible(frame, "Use /login") or visible(frame, "Ask OMS"))
            submit("/login")
            see("Sign in to OMS")
            send(b"\x1b[B")
            time.sleep(.1)
            send(b"\r")
            see("Kimi / Moonshot International (pay-as-you-go)")
            for _ in range(7 + n):
                send(b"\x1b[B")
                time.sleep(.06)
            send(b"\r")
            see(host)
            see("not a Kimi Code membership key")
            send(b"\r")
            see("Use /model to select a model.")
            submit("/model " + region + "/kimi-k3.1-pro")
            see("Model")
        state = json.loads((home / ".sakana/state.json").read_text())
        assert (state["provider"], state["model"]) == ("builtin/" + region, "kimi-k3.1-pro")
        assert not server.posts and not server.errors
    cfg = home / ".sakana"
    assert not (cfg / "providers.json").exists() and not (cfg / "credentials.json").exists()
    # Without a model override, restart on the explicitly selected CN account.
    result = run(env)
    assert result.returncode == 0, (server.errors, result.stderr)
    assert [p for p, _ in server.posts] == ["moonshot-cn"] * 2
    for region, (_, var, _) in REGIONS.items():
        isolated = dict(env, SAKANA_HOME=str(root / region), SAKANA_PROVIDER=region)
        start = len(server.posts)
        result = run(isolated, "--model", region + "/kimi-k3.1-pro-highspeed", "--effort", "high")
        assert result.returncode == 0, (server.errors, result.stderr)
        posts = server.posts[start:]
        assert [p for p, _ in posts] == [region] * 2
        assert all(b["model"] == "kimi-k3.1-pro-highspeed" and b["reasoning"]["effort"] == "high" for _, b in posts)
        usage = next(e["usage"] for l in result.stdout.splitlines() if (e := json.loads(l))["type"] == "turn.completed")
        assert (usage["input_tokens"], usage["cached_input_tokens"], usage["output_tokens"]) == (62, 18, 12)
        attempts = len(server.targets)
        for failed in [
            run(isolated, "--model", region + "/kimi-for-coding"),
            run(dict(isolated, **{var: "sk-kimi-fixture-membership"})),
            run(dict({k: v for k, v in isolated.items() if k != var},
                     KIMI_API_KEY="sk-kimi-fixture-membership")),
        ]:
            assert failed.returncode != 0 and b"sk-kimi-fixture-membership" not in failed.stdout + failed.stderr
        assert len(server.targets) == attempts and not server.errors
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
            server.targets, server.posts, server.errors, server.model_api = [], [], [], MoonshotAPI
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: regional Moonshot login/restart, no membership fallback, streaming, replay and usage")
