"""Exercise the real headless CLI against an isolated, scripted Responses server.

Usage: python3 cli/tests/headless_limits.py path/to/oms [--baseline]
No API key, network service or third-party Python packages are needed.
"""
import argparse
import json
import os
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

TEXT = "fixture-start\n" + ("abcdefghijklmnopqrstuvwxyz\n" * 512) + "fixture-end"
DONE = {"type": "response.completed", "response": {
    "usage": {"input_tokens": 23, "output_tokens": 7, "total_tokens": 30}}}


def call(call_id, args):
    return {"type": "response.output_item.done", "output_index": 0,
            "item": {"type": "function_call", "name": "read_file", "call_id": call_id,
                     "arguments": args}}


def run(binary, scenario, baseline, cache):
    requests = []
    context = "context" in scenario
    repeated = "repeated" in scenario

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def send_body(self, status, mime, body):
            self.send_response(status)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            self.send_body(200, "application/json", b'{"data":[{"id":"local-test"}]}')

        def do_POST(self):
            assert self.path.rstrip("/").endswith("/responses")
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(body)
            n = len(requests)
            if n == 1:
                frames = [call("accepted", '{"path":"fixture.txt"}'), DONE]
            elif n == 2 or repeated:
                if context:
                    self.send_body(400, "application/json", b'{"error":{"code":"context_length_exceeded","message":"context limit"}}')
                    return
                frames = [{"type":"response.output_text.delta","delta":"discard this text"},
                          call("discard-me", '{"path":'), {"type": "response.incomplete",
                          "response": {"incomplete_details": {"reason": "max_output_tokens"},
                                       "usage": {"input_tokens": 10, "output_tokens": 5,
                                                 "total_tokens": 15}}}]
            else:
                frames = [{"type": "response.output_text.delta", "delta": "answer-ok"}, DONE]
            self.send_body(200, "text/event-stream",
                           "".join(f"data: {json.dumps(e)}\n\n" for e in frames).encode())

    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        home, work = Path(tmp, "home"), Path(tmp, "work")
        home.mkdir()
        work.mkdir()
        (work / "fixture.txt").write_text(TEXT)
        env = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "SYSTEMROOT", "WINDIR", "LD_LIBRARY_PATH")}
        env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
                   SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                   RAYON_NUM_THREADS="2", XDG_CACHE_HOME=cache, SAKANA_MODEL="local-test", NO_PROXY="127.0.0.1", NO_COLOR="1")
        try:
            p = subprocess.run([binary, "--no-web-search", "exec", "--json", "Read fixture.txt"],
                               cwd=work, env=env, capture_output=True, text=True, timeout=300)
        finally:
            server.shutdown()
        events = [json.loads(line) for line in p.stdout.splitlines()]
        types = [e["type"] for e in events]
        assert types.count("item.started") == 1, (types, p.stderr)
        results = [[i["output"] for i in r["input"] if i.get("type") == "function_call_output"
                    and i["call_id"] == "accepted"] for r in requests]
        transcript = [json.loads(line) for line in Path(events[0]["transcript"]).read_text().splitlines()]
        assert [m["content"] for m in transcript if m.get("role") == "tool"] == [TEXT]
        assert "discard-me" not in json.dumps(transcript)
        assert "discard this text" not in p.stdout
        assert results[0] == [] and results[1] == [TEXT], [list(map(len, r)) for r in results]
        assert len(requests) == (2 if baseline else 3), (types, len(requests))
        assert p.returncode == int(baseline or repeated), (types, p.stderr)
        assert types.count("turn.retrying") == int(not baseline), types
        terminal = "turn.failed" if baseline or repeated else "turn.completed"
        assert types[-1] == terminal and types.count(terminal) == 1, types
        if not baseline:
            assert len(results[2]) == 1 and (len(results[2][0]) < len(TEXT)) == context
            assert "discard-me" not in json.dumps(requests[2]["input"])
            assert any(("context" if context else "output") in e["message"].lower()
                       for e in events if e["type"] == "turn.retrying")
            if not repeated:
                assert events[-2]["item"]["text"] == "answer-ok", events[-2]
        print(f"{scenario}: exit={p.returncode}, POSTs={len(requests)}, tool=1, "
              f"retries={types.count('turn.retrying')}, terminal={terminal}, "
              f"result bytes={[len(v[0]) for v in results if v]}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", action="store_true")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as cache:
        for case in ["output", "context", "output repeated", "context repeated"]:
            run(str(options.binary.resolve()), case, options.baseline,
                os.environ.get("XDG_CACHE_HOME", cache))
