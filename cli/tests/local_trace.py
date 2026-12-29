"""Real oms exec: compare the same two-file read with plain tools and Code Mode."""
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

NAMES = ["private-a.txt", "private-b.txt"]
VALUES = ["private-alpha", "private-beta"]


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_data(self, code, mime, data):
        self.send_response(code)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.send_data(200, "application/json", b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(body)
        n = len(self.server.calls)
        mode = self.server.mode
        if mode == "retry" and n == 1:
            self.send_data(503, "text/plain", b"private-provider-error")
            return
        events = []
        steps = 1 if mode == "code" else 2
        if mode not in ("retry", "compact") and n <= steps:
            if mode == "code":
                name = "code"
                args = {"code": f"return await Promise.all({json.dumps(NAMES)}.map(path => tools.read({{path}})));"}
            else:
                name = "read_file"
                args = {"path": NAMES[n - 1]}
            events.append({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "name": name, "call_id": f"private-call-{n}",
                "arguments": json.dumps(args)}})
        else:
            events.append({"type": "response.output_text.delta", "delta": "private-answer"})
        usage = {} if mode == "retry" else {"input_tokens": 12, "output_tokens": 3, "total_tokens": 15}
        events.append({"type": "response.completed", "response": {"usage": usage}})
        self.send_data(200, "text/event-stream", "".join(
            "data: " + json.dumps(e) + "\n\n" for e in events).encode())


def check_otlp(home, calls, before_ns, after_ns):
    # The compact reader must never pick up an OTLP envelope by accident.
    assert not list((home / "traces").glob("*.jsonl"))
    files = list((home / "traces/otlp").glob("*.jsonl"))
    assert len(files) == 1, files
    data = files[0].read_text()
    assert "private" not in data
    spans = []
    scope_ids = set()
    for line in data.splitlines():
        envelope, = json.loads(line)["resourceSpans"]
        attrs = {a["key"]: a["value"]["stringValue"] for a in envelope["resource"]["attributes"]}
        assert attrs.keys() == {"service.name", "service.instance.id"}
        assert attrs["service.name"] == "oh-my-sakana"
        scope_ids.add(attrs["service.instance.id"])
        scope, = envelope["scopeSpans"]
        assert scope["scope"]["name"] == "oms.local_trace"
        span, = scope["spans"]
        assert re.fullmatch(r"[0-9a-f]{32}", span["traceId"]) and int(span["traceId"], 16)
        assert re.fullmatch(r"[0-9a-f]{16}", span["spanId"]) and int(span["spanId"], 16)
        assert before_ns <= int(span["startTimeUnixNano"]) <= int(span["endTimeUnixNano"]) <= after_ns
        spans.append(span)
    assert len(scope_ids) == 1 and len({s["traceId"] for s in spans}) == 1
    assert len({s["spanId"] for s in spans}) == len(spans)
    root, = [s for s in spans if s["name"] == "oms.turn"]
    assert "parentSpanId" not in root and root["status"]["code"] == 1
    assert all(s is root or s["parentSpanId"] == root["spanId"] for s in spans)
    requests = [s for s in spans if s["name"] == "oms.model_request"]
    assert len(requests) == len(calls) == 3
    assert sum(s["name"] == "oms.tool" for s in spans) == 2
    for s in requests:
        attrs = {a["key"]: a["value"] for a in s["attributes"]}
        assert s["kind"] == 3
        assert attrs["gen_ai.usage.input_tokens"] == {"intValue": "12"}
        assert attrs["gen_ai.usage.output_tokens"] == {"intValue": "3"}


def check(binary, server, root, mode):
    home = root / mode
    home.mkdir()
    work = root / "private-repository"
    if not work.exists():
        work.mkdir()
        (work / ".sakana").mkdir()
        (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        for name, value in zip(NAMES, VALUES):
            (work / name).write_text(value)
    if mode == "plain":
        (home / "config.toml").write_text('[runtime.tool_activation.modules]\n"@std/codemode" = false\n')
    if mode == "broken":
        (home / "traces").write_text("fixture")
    env = dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(home),
               SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}", SAKANA_MODEL="local",
               SAKANA_API_KEY="private-synthetic-credential", NO_PROXY="127.0.0.1",
               RAYON_NUM_THREADS="2", XDG_CACHE_HOME=str(root / "cache"),
               OTEL_RESOURCE_ATTRIBUTES="private.attribute=private-secret",
               OTEL_EXPORTER_OTLP_ENDPOINT=f"http://127.0.0.1:{server.server_port}/unused")
    if mode != "off":
        env["OMS_LOCAL_TRACE"] = "otlp" if mode == "otlp" else "1"
    if mode == "compact":
        env["SAKANA_AUTO_COMPACT_TOKEN_LIMIT"] = "1"
    server.calls = []
    server.mode = mode
    before_ns = time.time_ns()
    run = subprocess.run([binary, "--no-web-search", "exec", "--json", "private-prompt: read both files"],
                         env=env, cwd=work, text=True, capture_output=True, timeout=300)
    assert run.returncode == 0 and "private-answer" in run.stdout, (mode, run.stdout, run.stderr)
    if mode in ("plain", "code"):
        offered = {t.get("name") for t in server.calls[0]["tools"]}
        assert ("code" in offered) == (mode == "code"), (mode, offered)
        assert "code_edit" not in offered, offered
    if mode == "otlp":
        check_otlp(home, server.calls, before_ns, time.time_ns())
        return
    if mode == "off":
        assert not (home / "traces").exists()
        return
    if mode == "broken":
        assert (home / "traces").read_text() == "fixture"
        return
    files = list((home / "traces").glob("*.jsonl"))
    assert len(files) == 1, files
    data = files[0].read_text()
    assert "private" not in data
    rows = sorted(map(json.loads, data.splitlines()), key=lambda r: r["seq"])
    assert len({(r["session"], r["turn"]) for r in rows}) == 1
    assert [r["seq"] for r in rows] == list(range(len(rows))), rows
    required = {"session", "turn", "seq", "kind", "start_us", "duration_us", "outcome"}
    for row in rows:
        assert required <= row.keys() <= required | {"input_tokens", "output_tokens"}, row
    assert rows[-1]["kind"] == "turn" and rows[-1]["outcome"] == "ok", rows
    requests = [r for r in rows if r["kind"] == "model_request"]
    assert len(requests) == len(server.calls), rows
    if mode == "retry":
        assert [r["kind"] for r in rows] == ["model_request", "retry_wait", "model_request", "turn"], rows
        assert [r["outcome"] for r in requests] == ["error", "ok"]
        assert all("input_tokens" not in r and "output_tokens" not in r for r in requests)
    elif mode == "compact":
        assert any(r["kind"] == "compaction" and r["outcome"] == "ok" for r in rows), rows
    else:
        output = str([i["output"] for i in server.calls[-1]["input"] if i.get("type") == "function_call_output"])
        assert all(v in output for v in VALUES), output
        kinds = [r["kind"] for r in rows]
        assert (kinds.count("tool"), kinds.count("code_tool")) == ((0, 1) if mode == "code" else (2, 0))
        assert len(requests) == (2 if mode == "code" else 3)
        assert sum(r["input_tokens"] for r in requests) == 12 * len(requests)
        assert sum(r["output_tokens"] for r in requests) == 3 * len(requests)


def check_comparison(root):
    # These are real OMS traces of a scripted local fixture, not live token savings.
    script = Path(__file__).resolve().parents[2] / "scripts/trace_summary.py"
    plain, = (root / "plain/traces").glob("*.jsonl")
    code, = (root / "code/traces").glob("*.jsonl")

    def run(left, right, error=None):
        proc = subprocess.run([sys.executable, script, "--compare", left, right],
                              capture_output=True, text=True, timeout=10)
        if error is not None:
            assert proc.returncode != 0 and error in proc.stderr, (proc.stdout, proc.stderr)
            assert not proc.stdout, proc.stdout
            return
        assert proc.returncode == 0, proc.stderr
        assert "Tool attempts do not prove execution." in proc.stdout, proc.stdout
        return {label: (a, b, d) for label, a, b, d in
                (line.rsplit(None, 3) for line in proc.stdout.splitlines()[3:])}

    assert run(plain, code) == {
        "model requests": ("3", "2", "-1"), "input tokens": ("36", "24", "-12"),
        "output tokens": ("9", "6", "-3"), "ordinary tool attempts": ("2", "0", "-2"),
        "Code Mode attempts": ("0", "1", "+1"),
    }
    run(code, plain, "plain:")
    run(plain, plain, "no Code Mode attempt reported ok")

    rows = [json.loads(line) for line in code.read_text().splitlines()]
    variant = root / "variant.jsonl"

    def write(records):
        variant.write_text("".join(json.dumps(r) + "\n" for r in records))
        return variant

    # A synthetic gate can return an approval prompt or short-circuit before
    # dispatch, leaving this same "ok" span. The compact trace has no separate
    # dispatch marker; the report must describe attempts, not execution.
    gate_rows = [
        {"session": 1, "turn": 1, "seq": i, "kind": kind, "outcome": "ok",
         "start_us": 0, "duration_us": 1}
        for i, kind in enumerate(("model_request", "code_tool", "model_request", "turn"))
    ]
    gate_metrics = run(plain, write(gate_rows))
    assert gate_metrics["Code Mode attempts"] == ("0", "1", "+1"), gate_metrics
    assert gate_metrics["input tokens"] == ("36", "unknown", "unknown"), gate_metrics

    # Insertion order is not span order. A missing input count isn't a zero,
    # and doesn't prevent reporting output counts from that same request.
    first_request = next(r for r in rows if r["kind"] == "model_request")
    del first_request["input_tokens"]
    metrics = run(plain, write(reversed(rows)))
    assert metrics["input tokens"] == ("36", "unknown", "unknown"), metrics
    assert metrics["output tokens"] == ("9", "6", "-3"), metrics
    terminal = next(r for r in rows if r["kind"] == "turn")
    run(plain, write(r for r in rows if r is not terminal), "complete, successful turn")
    run(plain, write(r for r in rows if r is not first_request), "complete, successful turn")
    run(plain, write([*rows, dict(terminal, seq=terminal["seq"] + 1)]), "one terminal")
    run(plain, write([*rows, dict(terminal, turn=terminal["turn"] + 1)]), "one foreground turn")
    terminal["outcome"] = "cancelled"
    run(plain, write(rows), "complete, successful turn")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for mode in ("off", "plain", "code", "retry", "compact", "broken", "otlp"):
                check(str(Path(sys.argv[1]).resolve()), server, Path(tmp), mode)
            check_comparison(Path(tmp))
        finally:
            server.shutdown()
