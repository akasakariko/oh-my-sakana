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
    compact = scenario.startswith("compaction")
    changed = scenario == "compaction changed instructions"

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
            if compact and n == 1:
                if changed:
                    (work / "AGENTS.md").write_text("instructions-after")
                frames = [call("accepted", '{"path":"fixture.txt","limit":514}'),
                          {"type":"response.completed","response":{"usage":{
                              "input_tokens":1000000,"output_tokens":1,"total_tokens":1000001}}}]
            elif compact and n == 2:
                frames = [{"type":"response.output_text.delta","delta":"Summary: fixture-end"},
                          {"type":"response.completed","response":{"usage":{
                              "input_tokens":100,"output_tokens":1,"total_tokens":101,
                              "input_tokens_details":{"cached_tokens":0 if changed else 17}}}}]
            elif n == 1:
                frames = [call("accepted", '{"path":"fixture.txt","limit":514}'), DONE]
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
        if compact:
            (work / "AGENTS.md").write_text("instructions-before")
        env = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "SYSTEMROOT", "WINDIR", "LD_LIBRARY_PATH")}
        env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
                   SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                   RAYON_NUM_THREADS="2", XDG_CACHE_HOME=cache, SAKANA_MODEL="local-test", NO_PROXY="127.0.0.1", NO_COLOR="1")
        if compact:
            env["SAKANA_AUTO_COMPACT_TOKEN_LIMIT"] = "100000"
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
        if compact:
            assert p.returncode == 0 and types[-1] == "turn.completed", (types, p.stderr)
            assert len(requests) == 3 and results == [[], [TEXT], []]
            first, summary, next_turn = requests
            assert "instructions-before" in json.dumps(first["input"])
            assert "CONTEXT CHECKPOINT COMPACTION" in summary["input"][-1]["content"]
            assert "Summary: fixture-end" in json.dumps(next_turn["input"])
            assert next_turn.get("tool_choice") is None
            if changed:
                assert "tools" not in summary and "tool_choice" not in summary
                assert "instructions-before" not in json.dumps(summary["input"])
            else:
                assert summary["tools"] == first["tools"] and summary["tool_choice"] == "none"
                assert summary["input"][:len(first["input"])] == first["input"]
            assert events[-1]["usage"]["cached_input_tokens"] == (0 if changed else 17)
            print(f"{scenario}: one tool result, three POSTs, synthetic cached tokens "
                  f"{events[-1]['usage']['cached_input_tokens']}", flush=True)
            return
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
        cases = ["output", "context", "output repeated", "context repeated"]
        if not options.baseline:
            cases += ["compaction", "compaction changed instructions"]
        for case in cases:
            run(str(options.binary.resolve()), case, options.baseline,
                os.environ.get("XDG_CACHE_HOME", cache))
