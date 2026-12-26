"""Point the production Vertex Express route at a closed loopback HTTPS fixture."""
import http.server
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit

sys.dont_write_bytecode = True
from provider_presets import Loopback, ModelAPI, ephemeral_tls
from login_picker import terminal

HOST = "aiplatform.googleapis.com"
STUDIO = "generativelanguage.googleapis.com"
MODEL = "gemini-3.8-flash"
KEY = "fixture-only-vertex"
DECOY = "fixture-only-other-account"
SIGNATURE = "dmVydGV4LWZpeHR1cmU="
RESULT = "vertex-secret-file-result"
FINAL = "vertex-stream-finished"


class Vertex(ModelAPI):
    def do_GET(self):
        self.server.errors.append("unexpected discovery request")
        self.send_error(404)

    def do_POST(self):
        s = self.server
        try:
            parsed = urlsplit(self.path)
            host = self.headers["Host"].removesuffix(":443")
            s.posts.append(host)
            assert host == HOST
            assert parsed.path == f"/v1/publishers/google/models/{MODEL}:streamGenerateContent"
            assert parse_qs(parsed.query) == {"alt": ["sse"]}
            assert self.headers["x-goog-api-key"] == KEY
            assert self.headers.get("authorization") is None
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            assert DECOY.encode() not in raw and KEY.encode() not in raw
            status = s.status or (429 if s.retry_probe and len(s.posts) == 1 else None)
            if status:
                self.send_response(status)
                self.send_header("Location", f"https://{STUDIO}/v1beta/models/{MODEL}:streamGenerateContent")
                if status == 429:
                    self.send_header("Retry-After", "0")
                self.end_headers()
                self.wfile.write(KEY.encode())  # never echo even a malicious error body
                if s.retry_probe:
                    s.retry_payload = raw
                return
            req = json.loads(raw)
            if s.expected_effort is None:
                assert "generationConfig" not in req
            else:
                assert req["generationConfig"]["thinkingConfig"]["thinkingLevel"] == s.expected_effort
            assert any(d["name"] == "read_file" for t in req["tools"] for d in t["functionDeclarations"])
            assert "messages" not in req and "input" not in req
            if s.cancel:
                assert len(req["contents"]) == 1 and req["contents"][0]["role"] == "user"
                frame = {"candidates": [{"index": 0, "content": {
                    "role": "model", "parts": [{"text": "vertex-cancelled-prefix"}]}}]}
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(("data: " + json.dumps(frame) + "\n\n").encode())
                self.wfile.flush()
                s.cancel_ready.set()
                try:
                    if not s.cancel_release.wait(20):
                        s.errors.append("cancellation fixture not released")
                finally:
                    s.cancel_done.set()
                return
            if s.text_only:
                chunks = [[{"text": "vertex-response-with-selected-effort"}]]
            elif s.retry_probe:
                assert len(s.posts) == 2 and raw == s.retry_payload
                chunks = [[{"text": "vertex-retried-same-route"}]]
            elif s.resume:
                assert SIGNATURE.encode() not in raw
                assert FINAL.encode() in raw and RESULT.encode() in raw
                assert "Continue our previous turn." in json.dumps(req["contents"][-1])
                chunks = [[{"text": "vertex-resumed-history"}]]
            elif len(s.posts) == 1:
                call = {"functionCall": {"name": "read_file", "args": {"path": "cloud-note.txt"}},
                        "thoughtSignature": SIGNATURE}
                chunks = [[call]]
            else:
                assert len(s.posts) == 2
                calls = [p for c in req["contents"] for p in c["parts"] if "functionCall" in p]
                assert len(calls) == 1 and calls[0]["thoughtSignature"] == SIGNATURE
                assert calls[0]["functionCall"] == {"name":"read_file","args":{"path":"cloud-note.txt"}}
                results = [p["functionResponse"] for c in req["contents"] for p in c["parts"] if "functionResponse" in p]
                assert len(results) == 1 and results[0]["name"] == "read_file"
                assert "id" not in results[0] and RESULT in json.dumps(results[0]["response"])
                chunks = [[{"text": "vertex-stream-"}], [{"text": "finished"}]]
            wire = []
            for index, parts in enumerate(chunks):
                candidate = {"index": 0, "content": {"role":"model", "parts": parts}}
                reply = {"candidates": [candidate]}
                if index == len(chunks) - 1:
                    candidate["finishReason"] = "STOP"
                    reply["usageMetadata"] = {"promptTokenCount": 27, "candidatesTokenCount": 5,
                                              "totalTokenCount": 32}
                wire.append("data: " + json.dumps(reply) + "\n\n")
            self.body("".join(wire).encode(), "text/event-stream")
        except (AssertionError, KeyError, ValueError) as exc:
            s.errors.append(f"invalid request at {exc.__traceback__.tb_lineno}: {type(exc).__name__}")
            self.send_error(400)


def check(binary, root, s):
    home = root / "home"
    cfg = root / "config"
    work = root / "project"
    for p in (home, cfg, work):
        p.mkdir()
    (cfg / "providers.json").write_text(json.dumps({"providers": [
        {"builtin": "vertex-express"}, {"builtin": "gemini"}]}))
    (work / "cloud-note.txt").write_text(RESULT)
    env = {"PATH": os.defpath, "HOME": str(home), "TERM":"xterm-256color", "SAKANA_HOME": str(cfg),
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "cache")),
           "SAKANA_BASE_URL": "https://unused.invalid/v1", "GEMINI_API_KEY": DECOY,
           "GOOGLE_API_KEY": DECOY, "SAKANA_API_KEY": DECOY,
           "VERTEX_EXPRESS_API_KEY": KEY,
           "HTTPS_PROXY": f"http://127.0.0.1:{s.server_port}", "SSL_CERT_FILE": str(root / "ca.pem")}
    def run(e, model, effort, *, resume=None):
        args = ["--effort", effort] if effort is not None else []
        if resume:
            args.extend(["exec", "--resume", resume, "Continue our previous turn."])
        else:
            args.extend(["--model", "vertex-express/" + model, "exec", "Read cloud-note.txt."])
        proc = subprocess.run([binary, "--json", *args],
                              env=e, cwd=work, capture_output=True, timeout=60)
        data = proc.stdout + proc.stderr
        for secret in (KEY, DECOY, SIGNATURE):
            assert secret.encode() not in data
        return proc.returncode, data

    rc, output = run(env, MODEL, "high")
    assert rc == 0 and FINAL.encode() in output, (rc, s.posts, s.errors, output[-1500:])
    assert s.posts == [HOST, HOST] and not s.errors
    sid = next(json.loads(line)["thread_id"] for line in output.splitlines()
               if line.startswith(b"{") and json.loads(line).get("type") == "thread.started")
    s.resume = True
    s.expected_effort = "MEDIUM"
    rc, output = run(env, MODEL, "medium", resume=sid)
    assert rc == 0 and b"vertex-resumed-history" in output, (rc, s.posts, s.errors, output[-1500:])
    assert s.posts == [HOST] * 3 and not s.errors

    # Both Google profiles offer this same model ID and key header. The new
    # process's AI Studio default must not redirect the saved Vertex turn.
    rc, output = run(dict(env, SAKANA_PROVIDER="gemini"), MODEL, "medium", resume=sid)
    assert rc == 0 and b"vertex-resumed-history" in output, (rc, s.posts, s.errors, output[-1500:])
    assert s.posts == [HOST] * 4 and not s.errors
    resumed = next(json.loads(line)["thread_id"] for line in output.splitlines()
                   if line.startswith(b"{") and json.loads(line).get("type") == "thread.started")
    assert resumed == sid
    s.resume = False
    s.expected_effort = "HIGH"
    s.posts.clear()
    for e, model, effort in [
        ({k:v for k,v in env.items() if k != "VERTEX_EXPRESS_API_KEY"}, MODEL, "high"),
        (env, "outside-supported-catalog", "high"),
    ]:
        rc, output = run(e, model, effort)
        assert rc != 0 and not s.posts and not s.errors, (rc, s.posts, s.errors, output[-1500:])
    for e, effort, session, rejected in [
        (env, "minimal", None, "minimal"),
        (env, "unsupported-level", sid, "unsupported-level"),
        (dict(env, SAKANA_REASONING_EFFORT="unknown-level"), None, None, "unknown-level"),
    ]:
        rc, output = run(e, MODEL, effort, resume=session)
        assert rc != 0 and not s.posts and not s.errors, (rc, s.posts, s.errors, output[-1500:])
        assert f"does not support reasoning effort {rejected}".encode() in output
    s.text_only = True
    for effort, wire in [(None, None), ("low", "LOW")]:
        s.expected_effort = wire
        rc, output = run(env, MODEL, effort)
        assert rc == 0 and b"vertex-response-with-selected-effort" in output, (rc, s.posts, s.errors, output[-1500:])
        assert s.posts == [HOST] and not s.errors
        s.posts.clear()
    s.text_only = False
    s.expected_effort = "HIGH"
    for status in (307, 401, 429):
        s.status = status
        rc, output = run(dict(env, SAKANA_MAX_RETRIES="0"), MODEL, "high")
        assert rc != 0 and s.posts == [HOST] and not s.errors, (status, rc, s.posts, s.errors)
        assert f"api error {status}".encode() in output, output[-1500:]
        s.posts.clear()
    s.status = None
    s.retry_probe = True
    rc, output = run(dict(env, SAKANA_MAX_RETRIES="1"), MODEL, "high")
    assert rc == 0 and b"vertex-retried-same-route" in output, (rc, s.posts, s.errors, output[-1500:])
    assert s.posts == [HOST, HOST] and not s.errors
    s.posts.clear()
    s.retry_probe = False
    # Interrupt a fresh turn on the bound synthetic Express endpoint.
    s.cancel_ready, s.cancel_release, s.cancel_done = (threading.Event() for _ in range(3))
    s.cancel = True
    with subprocess.Popen([binary, "--json", "--effort", "high", "--model",
                           "vertex-express/" + MODEL, "exec", "Cancel the streamed reply."],
                          env=env, cwd=work, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert s.cancel_ready.wait(35), "did not reach Vertex Express streaming inference"
            proc.send_signal(signal.SIGINT)
            output, error = proc.communicate(timeout=10)
            rows = [json.loads(line) for line in output.splitlines()]
            assert proc.returncode == 130 and rows[-1]["type"] == "turn.failed"
            assert rows[-1]["error"]["message"] == "interrupted"
            assert not any(row["type"] in ("turn.completed", "item.started", "item.completed")
                           for row in rows)
            assert b"vertex-cancelled-prefix" not in output
            assert all(x.encode() not in output + error for x in (KEY, DECOY, SIGNATURE))
        finally:
            s.cancel_release.set()
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
    assert s.cancel_done.wait(5) and s.posts == [HOST] and not s.errors
    s.cancel = False
    s.posts.clear()

    # The number/order of other providers is not part of the UI contract.
    # Navigate by the rendered row positions, rather than hardcoding an index.
    with terminal(binary, env, work) as (send, see, _, submit, _):
        see("Ask OMS", timeout=35)
        submit("/login")
        see("Sign in to OMS", timeout=10)
        send(b"\x1b[B")
        see("› API key", timeout=10)
        send(b"\r")
        distance = []
        label = b"Google Vertex AI (Express mode)"
        def menu_rows(out):
            grid = see._mark_grid()
            grid.feed(out)
            rows = [(r, grid.row_bytes(r)) for r in grid.rows]
            selected = next((r for r, row in rows if row.lstrip().startswith("›".encode())), None)
            vertex = next((r for r, row in rows if label in row), None)
            if selected is None or vertex is None or selected > vertex:
                return False
            distance[:] = [vertex - selected]
            return True
        see("Vertex in API key menu", timeout=10, matches=menu_rows)
        if distance[0]:
            send(b"\x1b[B" * distance[0])
            see("› Google Vertex AI (Express mode)", timeout=10)
        send(b"\r")
        see("Use a Google Cloud Express mode API key", timeout=10)
        send(b"\r")
        see("Use /model to select a model.", timeout=10)
    assert not s.posts and not s.errors



if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as s:
            s.hosts = [HOST, STUDIO]
            s.tls = ephemeral_tls(root, s.hosts)
            s.model_api = Vertex
            s.posts, s.errors, s.status, s.resume = [], [], None, False
            s.retry_probe, s.retry_payload = False, None
            s.text_only, s.expected_effort = False, "HIGH"
            s.cancel = False
            threading.Thread(target=s.serve_forever, daemon=True).start()
            try:
                check(str(Path(sys.argv[1]).resolve()), root, s)
            finally:
                s.shutdown()
