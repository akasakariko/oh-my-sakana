"""OMS AI Studio smoke test: isolated HOME, synthetic keys, HTTPS loopback only."""
import base64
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
import struct
import zlib

sys.dont_write_bytecode = True
from provider_presets import Loopback, ModelAPI, ephemeral_tls

HOST = "generativelanguage.googleapis.com"
MODEL = "gemini-3.8-flash"
LITE = "gemini-3.5-flash-lite"
PRIMARY = "synthetic-google-key"
ALIAS = "synthetic-gemini-key"
OPAQUE = "synthetic-provider-state"
CALLS = [{"functionCall": {"name": "read_image", "args": {"path": "dot.png", "detail": "original"}},
          "thoughtSignature": OPAQUE},
         {"functionCall": {"name": "read_file", "id": "read-text-fixture", "args": {"path": "note.txt"}}}]


def tiny_png():
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b'IHDR',struct.pack(">IIBBBBB",1,1,8,2,0,0,0)) +
            chunk(b'IDAT',zlib.compress(b"\x00\x12\x34\x56")) + chunk(b'IEND',b''))


class Gemini(ModelAPI):
    def do_POST(self):
        s = self.server
        try:
            assert self.headers["Host"].removesuffix(":443") == HOST
            model = LITE if s.phase == "minimal-lite" else MODEL
            assert self.path == f"/v1beta/models/{model}:streamGenerateContent?alt=sse"
            assert self.headers.get("x-goog-api-key") == s.key
            assert not self.headers.get("Authorization")
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            if s.phase in ("error401", "error429"):
                s.error_posts += 1
                self.send_response(int(s.phase[5:]))
                self.send_header("Retry-After", "0")
                self.end_headers()
                self.wfile.write((s.key + " auth error fixture").encode())
                return
            request = json.loads(raw)
            assert not {"model", "input", "stream", "reasoning"} & request.keys()
            assert request["systemInstruction"]["parts"]
            declarations = request["tools"][0]["functionDeclarations"]
            assert any(d["name"] == "read_file" and "parametersJsonSchema" in d for d in declarations)
            if s.phase == "minimal-lite":
                assert request["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "MINIMAL"
            elif s.phase not in ("interactive", "invalid-effort"):
                assert request["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "HIGH"
            rows = request["contents"]
            if s.phase == "cancel":
                s.cancel_posts += 1
                assert len(rows) == 1 and rows[0]["role"] == "user"
                frame = {"candidates": [{"index": 0, "content": {
                    "role": "model", "parts": [{"text": "gemini-cancelled-prefix"}]}}]}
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
            if s.phase == "tool":
                assert len(rows) == 1 and rows[0]["role"] == "user"
                parts = CALLS
                s.phase = "result"
            elif s.phase == "result":
                assert rows[-2] == {"role": "model", "parts": CALLS}
                pic, part = rows[-1]["parts"]
                r = pic["functionResponse"]
                assert r["name"] == "read_image" and "id" not in r
                [image] = r["parts"]
                blob = image["inlineData"]
                assert blob["mimeType"] == "image/png" and base64.b64decode(blob["data"], validate=True) == tiny_png()
                assert {"$ref": blob["displayName"]} in r["response"]["images"]
                assert part["functionResponse"]["name"] == "read_file" and part["functionResponse"]["id"] == "read-text-fixture"
                assert "read-fixture-value" in part["functionResponse"]["response"]["output"]
                parts = [{"text": "settled-read"}]
                s.phase = "settled"
            elif s.phase == "resume":
                assert "settled-read" in json.dumps(rows) and "read-fixture-value" in json.dumps(rows)
                assert OPAQUE not in json.dumps(request)
                assert "read-text-fixture" in json.dumps(rows)
                assert not any("inlineData" in json.dumps(row) for row in rows)
                assert any("unavailableImages" in json.dumps(row) for row in rows)
                parts = [{"text": "resumed-with-context"}]
                s.phase = "done"
            elif s.phase == "interactive":
                assert "TUI check" in json.dumps(rows)
                parts = [{"text": "interactive-ok"}]
                s.phase = "interactive-done"
            elif s.phase == "invalid-effort":
                s.invalid_posts += 1
                parts = [{"text": "unexpected-inference"}]
            elif s.phase == "minimal-lite":
                parts = [{"text": "lite-minimal-ok"}]
                s.phase = "lite-done"
            elif s.phase == "alias":
                parts = [{"text": "alias-accepted"}]
                s.phase = "alias-done"
            else:
                raise AssertionError("unexpected extra request")
            chunks = [{"candidates": [{"index": 0, "content": {"role": "model", "parts": parts}}]},
                      {"candidates": [{"index": 0, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 8,
                                         "totalTokenCount": 38}}]
            self.body("".join("data: " + json.dumps(x) + "\n\n" for x in chunks).encode(), "text/event-stream")
        except (AssertionError, KeyError, ValueError) as exc:
            tb = exc.__traceback__
            while tb.tb_next:
                tb = tb.tb_next
            s.errors.append(tb.tb_lineno)
            self.send_error(400, "unexpected native payload")


def exercise(binary, root, s):
    work, home = root / "project", root / "home"
    work.mkdir(); home.mkdir()
    (work / "dot.png").write_bytes(tiny_png())
    (work / "note.txt").write_text("read-fixture-value")
    env = {"HOME": str(home), "TERM": "xterm-256color", "PATH": os.defpath, "GOOGLE_API_KEY": PRIMARY,
           "GEMINI_API_KEY": ALIAS, "SAKANA_PROVIDER": "gemini", "OPENAI_API_KEY": "unrelated-test-key",
           "HTTPS_PROXY": f"http://127.0.0.1:{s.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "wasm-cache"))}

    def execute(*args):
        proc = subprocess.run([binary, "--json", "--effort", "high", *args],
                              env=env, cwd=work, capture_output=True, timeout=90)
        for secret in [PRIMARY, ALIAS, OPAQUE, env["OPENAI_API_KEY"]]:
            assert secret.encode() not in proc.stdout + proc.stderr
        assert not s.errors and proc.returncode == 0, (s.errors, proc.returncode, (proc.stdout + proc.stderr)[-700:])
        return [json.loads(x) for x in proc.stdout.splitlines()]

    s.key, s.phase = PRIMARY, "tool"
    rows = execute("--model", MODEL, "exec", "Read dot.png and note.txt with read_image and read_file.")
    sid = next(x["thread_id"] for x in rows if x["type"] == "thread.started")
    assert s.phase == "settled" and "settled-read" in json.dumps(rows)
    s.phase = "resume"
    rows = execute("exec", "--resume", sid, "What did the file contain?")
    assert s.phase == "done" and "resumed-with-context" in json.dumps(rows)
    assert any(x.get("thread_id") == sid for x in rows)
    for path in (work / ".sakana" / "sessions").glob("*.jsonl"):
        for secret in [PRIMARY, ALIAS, OPAQUE]:
            assert secret.encode() not in path.read_bytes()
    del env["GOOGLE_API_KEY"]
    s.key, s.phase = ALIAS, "alias"
    rows = execute("--model", MODEL, "exec", "Reply briefly.")
    assert s.phase == "alias-done" and "alias-accepted" in json.dumps(rows)

    # Flash-Lite accepts minimal; Flash must reject the same explicit level
    # before inference, both on startup and when restoring a settled chat.
    s.phase = "minimal-lite"
    lite = subprocess.run([binary, "--json", "--model", LITE, "--effort", "minimal", "exec", "test low latency"],
                          env=env, cwd=work, capture_output=True, timeout=45)
    assert not s.errors and lite.returncode == 0 and b"lite-minimal-ok" in lite.stdout and s.phase == "lite-done"
    s.key = PRIMARY
    outcomes = []
    for label, args in [("fresh", ["--model", MODEL, "exec"]), ("resume", ["exec", "--resume", sid])]:
        s.phase, s.invalid_posts = "invalid-effort", 0
        denied = subprocess.run([binary, "--json", "--effort", "minimal", *args, "test unsupported effort"],
                                env=dict(env, GOOGLE_API_KEY=PRIMARY), cwd=work, capture_output=True, timeout=45)
        diag = denied.stderr + denied.stdout
        assert all(x.encode() not in diag for x in (PRIMARY, ALIAS, OPAQUE))
        outcomes.append((label, denied.returncode != 0, s.invalid_posts, b"effort" in diag.lower()))
    assert not s.errors and outcomes == [("fresh", True, 0, True), ("resume", True, 0, True)], outcomes

    s.key = ALIAS
    for status in (401, 429):
        s.phase, s.error_posts = f"error{status}", 0
        failed = subprocess.run([binary, "--json", "--model", MODEL, "exec", "Test error handling"],
                                env=dict(env, SAKANA_MAX_RETRIES="0"), cwd=work,
                                capture_output=True, timeout=45)
        data = failed.stdout + failed.stderr
        assert failed.returncode != 0 and s.error_posts == 1 and not s.errors
        assert f"api error {status}".encode() in data
        assert all(x.encode() not in data for x in (PRIMARY, ALIAS, OPAQUE, "auth error fixture"))

    # Interrupt a fresh turn at the same synthetic AI Studio endpoint.
    s.cancel_ready, s.cancel_release, s.cancel_done = (threading.Event() for _ in range(3))
    s.cancel_posts = 0
    s.phase = "cancel"
    with subprocess.Popen([binary, "--json", "--effort", "high", "--model", MODEL,
                           "exec", "Cancel the streamed reply."], env=env, cwd=work,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert s.cancel_ready.wait(35), "did not reach AI Studio streaming inference"
            proc.send_signal(signal.SIGINT)
            output, error = proc.communicate(timeout=10)
            rows = [json.loads(line) for line in output.splitlines()]
            assert proc.returncode == 130 and rows[-1]["type"] == "turn.failed"
            assert rows[-1]["error"]["message"] == "interrupted"
            assert not any(row["type"] in ("turn.completed", "item.started", "item.completed")
                           for row in rows)
            assert b"gemini-cancelled-prefix" not in output
            assert all(x.encode() not in output + error for x in
                       (PRIMARY, ALIAS, OPAQUE, env["OPENAI_API_KEY"]))
        finally:
            s.cancel_release.set()
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
    assert s.cancel_done.wait(5) and s.cancel_posts == 1 and not s.errors

    # Inspect the displayed selection rather than assuming an index that moves
    # whenever another provider gets added to /login.
    from login_picker import terminal, visible
    gui = root / "tui-home"
    gui.mkdir()
    tui_env = dict(env, HOME=str(gui))
    del tui_env["SAKANA_PROVIDER"]
    s.phase = "interactive"
    with terminal(binary, tui_env, work) as (send, see, _, submit, _):
        see("composer", matches=lambda out: visible(out, "Use /login") or visible(out, "Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        distance = []

        def locate(out):
            grid = see._mark_grid()
            grid.feed(out)
            rows = {r: grid.row_bytes(r).decode() for r in grid.rows}
            here = next((r for r, text in rows.items() if "› " in text), None)
            dest = next((r for r, text in rows.items() if "Google Gemini (AI Studio API key)" in text), None)
            if here is None or dest is None:
                return False
            distance[:] = [dest-here]
            return True

        see("Google Gemini login choice", matches=locate, timeout=15)
        for _ in range(distance[0]):
            send(b"\x1b[B")
            time.sleep(.06)
        send(b"\r")
        see("Use the configured environment key")
        send(b"\r")
        see("Use /model to select a model.")
        submit("/model")
        see(MODEL)
        send(b"\x1b")
        time.sleep(.25)
        submit("/model gemini/" + MODEL)
        state = gui / ".sakana/state.json"

        def saved(_):
            try:
                prefs = json.loads(state.read_text())
            except (FileNotFoundError, json.JSONDecodeError):
                return False
            return prefs.get("provider") == "builtin/gemini" and prefs.get("model") == MODEL

        see("saved Gemini selection", matches=saved)
        submit("TUI check")
        see("interactive-ok", timeout=45)
        assert s.phase == "interactive-done" and not s.errors


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as s:
            s.hosts = [HOST]
            s.tls, s.model_api, s.errors = ephemeral_tls(root, [HOST]), Gemini, []
            thread = threading.Thread(target=s.serve_forever, daemon=True)
            thread.start()
            try:
                exercise(str(Path(sys.argv[1]).resolve()), root, s)
            finally:
                s.shutdown()
