"""Real OMS entry points against a non-forwarding Bedrock HTTPS fixture."""
import http.server
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

from login_picker import terminal, visible
from provider_presets import Loopback, ModelAPI, ephemeral_tls

EAST, WEST = "us-east-1", "us-west-2"
REGIONS = (EAST, WEST)
US, GLOBAL, EXTRA = "us.amazon.ergo-1.0", "global.amazon.ergo-1.0", "us.vendor.fixture-v1:0"
CALL = {"type": "function_call", "id": "fc-1", "call_id": "read-1",
        "name": "read_file", "arguments": '{"path":"note.txt"}'}
TOKEN = {r: "fixture-only-" + r for r in REGIONS}


def host(region):
    return f"bedrock-runtime.{region}.amazonaws.com"


def key_env(region):
    return "OMS_BEDROCK_" + region.upper().replace("-", "_") + "_API_KEY"


class Proxy(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()


class BedrockAPI(ModelAPI):
    def do_GET(self):
        self.server.errors.append("unexpected catalog discovery or redirect")
        self.send_error(404)

    def do_POST(self):
        s = self.server
        try:
            region = next(r for r in REGIONS if host(r) == self.headers["Host"].split(":")[0])
            assert self.path == "/openai/v1/responses"
            assert self.headers["Authorization"] == "Bearer " + TOKEN[region]
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert body["model"] in (US, GLOBAL, EXTRA)
            assert body["stream"] is True and body["store"] is False
            assert body.get("max_output_tokens") == (8192 if body["model"] in (US, GLOBAL) else None)
            assert body.keys() <= {"model", "stream", "store", "max_output_tokens", "input", "tools"}
            assert any(t["name"] == "read_file" for t in body["tools"])
            assert all(t["type"] == "function" for t in body["tools"])
            s.posts.append((region, body["model"]))
            if s.mode == "hold":
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b": fixture\n\n")
                self.wfile.flush()
                s.parked.set()
                s.release.wait(15)
                return
            statuses = {"denied": 403, "redirect": 307, "limit": 429, "bad-request": 400, "too-large": 413}
            if s.mode in statuses:
                status = statuses[s.mode]
                if s.mode == "limit":
                    s.mode = "text"
                self.send_response(status)
                if status == 307:
                    self.send_header("Location", "https://" + host(WEST) + "/must-not-follow")
                if status == 429:
                    self.send_header("Retry-After", "0")
                # Neither a 400 nor a 413 proves context-window overflow on
                # this API. An arbitrary message substring must not trigger
                # auto-compaction or leak the body into the transcript.
                diagnostic = "fixture-only-service-body context_length_exceeded " + TOKEN[region]
                msg = json.dumps({"error": {"code": "invalid_request_error", "message": diagnostic}}).encode()
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(msg)))
                self.end_headers()
                self.wfile.write(msg)
                return
            results = [i for i in body["input"] if i.get("type") == "function_call_output"]
            if s.mode == "tools" and not results:
                items, events = [CALL], []
            else:
                if s.mode in ("tools", "resume"):
                    assert len(results) == 1 and results[0]["call_id"] == CALL["call_id"]
                    assert "bedrock-fixture-file" in results[0]["output"]
                text = "answer-" + region
                events = [{"type": "response.output_text.delta", "delta": part} for part in ("answer-", region)]
                items = [{"type": "message", "role": "assistant",
                          "content": [{"type": "output_text", "text": text}]}]
            events.extend({"type": "response.output_item.done", "output_index": n, "item": item}
                          for n, item in enumerate(items))
            events.append({"type": "response.completed", "response": {"usage": {
                "input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}})
            self.body("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(),
                      "text/event-stream")
        except (AssertionError, KeyError, TypeError, StopIteration) as exc:
            s.errors.append(f"invalid request, fixture line {exc.__traceback__.tb_lineno}")
            self.send_error(400, s.errors[-1])


def exercise(binary, root, server):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    (work / "note.txt").write_text("bedrock-fixture-file")
    cfg = home / ".sakana"
    cfg.mkdir()
    (cfg / "providers.json").write_text(json.dumps({"providers": [
        {"builtin": "bedrock", "region": EAST, "model_ids": [EXTRA]},
        {"builtin": "bedrock", "region": WEST}]}))
    env = dict(HOME=str(home), PATH=os.defpath, TERM="xterm-256color", SAKANA_THEME="dark",
               HTTPS_PROXY=f"http://127.0.0.1:{server.server_port}", SSL_CERT_FILE=str(root / "ca.pem"),
               SAKANA_BASE_URL="http://127.0.0.1:9/v1", OPENAI_API_KEY="unrelated-openai",
               **{key_env(r): TOKEN[r] for r in REGIONS})
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache

    def run(environment, *args):
        return subprocess.run([binary, "--json", *args], cwd=work, env=environment,
                              timeout=90, capture_output=True)

    def successful(result):
        assert result.returncode == 0, (server.errors, result.stdout[-1200:], result.stderr)
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        assert rows[-1]["type"] == "turn.completed", rows[-1]
        return rows

    server.mode = "tools"
    east = dict(env, SAKANA_PROVIDER="bedrock-" + EAST)
    # First assertion doubles as the matched red-on-baseline case.
    rows = successful(run(east, "--model", "bedrock-" + EAST + "/" + EXTRA, "exec", "Read note.txt"))
    assert server.posts == [(EAST, EXTRA)] * 2
    assert rows[-1]["usage"]["input_tokens"] == 20
    sid = next(e["thread_id"] for e in rows if e["type"] == "thread.started")
    server.mode = "resume"
    successful(run(env, "exec", "--resume", sid, "What did the file contain?"))
    assert server.posts == [(EAST, EXTRA)] * 3

    # Render the menu and choose the Bedrock group independent of preceding vendors.
    # Running past the last option remains on the group, as it is appended after
    # the non-regional choices (including configured custom providers).
    with terminal(binary, env, work) as (send, see, _, submit, _):
        see("composer", matches=lambda frame: visible(frame, "Use /login") or visible(frame, "Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.12)
        send(b"\r")
        see("Amazon Bedrock (choose source region)")
        for _ in range(40):
            send(b"\x1b[B")
            time.sleep(.025)
        send(b"\r")
        see("Amazon Bedrock source region")
        send(b"\x1b[B")
        time.sleep(.12)
        send(b"\r")
        see(host(WEST))
        send(b"\r")
        see("Use /model to select a model.")
        submit("/model bedrock-" + WEST + "/" + GLOBAL)
        see("Model")
    saved = json.loads((cfg / "state.json").read_bytes())
    assert (saved["provider"], saved["model"]) == ("builtin/bedrock-" + WEST, GLOBAL), saved
    server.mode = "text"
    successful(run(env, "exec", "Hello, west."))
    assert server.posts[-1] == (WEST, GLOBAL)
    server.mode = "resume"
    successful(run(env, "exec", "--resume", sid, "Resume east, despite the saved west default."))
    assert server.posts[-1] == (EAST, EXTRA)
    previous = len(server.targets)
    for target_env, args in [
        (east, ["--model", "bedrock-" + EAST + "/amazon.ergo-1.0", "exec", "Unsupported model"]),
        ({k: v for k, v in east.items() if k != key_env(EAST)}, ["exec", "Missing key"])]:
        bad = run(target_env, *args)
        assert bad.returncode != 0 and len(server.targets) == previous, (bad.stdout, bad.stderr)

    expected_errors = {
        "denied": (b"403", b"check the Bedrock API key"),
        "redirect": (b"307", b"Bedrock Runtime request did not succeed"),
        "bad-request": (b"400", b"check Runtime Responses and function-tool support"),
        "too-large": (b"413", b"shorten the prompt/history"),
    }
    for mode in (*expected_errors, "limit"):
        server.mode = mode
        start = len(server.posts)
        res = run(east, "--model", "bedrock-" + EAST + "/" + US, "exec", "Check fixture status.")
        diagnostic = res.stdout + res.stderr
        assert TOKEN[EAST].encode() not in diagnostic and b"fixture-only-service-body" not in diagnostic
        if mode == "limit":
            rows = successful(res)
            assert any(e["type"] == "turn.retrying" for e in rows)
            assert server.posts[start:] == [(EAST, US)] * 2
        else:
            assert res.returncode and server.posts[start:] == [(EAST, US)]
            assert all(expected in diagnostic for expected in expected_errors[mode]), diagnostic
            assert b"turn.retrying" not in diagnostic and b"context_length_exceeded" not in diagnostic

    server.mode = "hold"
    with subprocess.Popen([binary, "--json", "--model", "bedrock-" + EAST + "/" + US,
                           "exec", "Cancel this stream."], env=east, cwd=work,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert server.parked.wait(30)
            proc.send_signal(signal.SIGINT)
            output, _ = proc.communicate(timeout=8)
            assert proc.returncode == 130 and b"turn.completed" not in output
        finally:
            server.release.set()
            if proc.poll() is None:
                proc.kill()
    assert not server.errors and set(server.targets) <= {host(r) + ":443" for r in REGIONS}
    for path in cfg.rglob("*"):
        if path.is_file():
            assert not any(token.encode() in path.read_bytes() for token in TOKEN.values())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            server.hosts = {host(r) for r in REGIONS}
            server.tls = ephemeral_tls(root, server.hosts)
            server.targets, server.posts, server.errors, server.model_api = [], [], [], BedrockAPI
            server.parked, server.release = threading.Event(), threading.Event()
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.shutdown()
    print("PASS: Bedrock login/region/profile selection, tool execution, resume, errors and cancellation")
