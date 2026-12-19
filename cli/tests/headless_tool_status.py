"""Check the command item lifecycle in real oms exec --json output using loopback."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, content_type, data):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.reply("application/json", b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        outputs = [i for i in body["input"] if i.get("type") == "function_call_output"]
        # This handler is shared with PTY tests using a plain HTTP server.
        timeout_mode = getattr(self.server, "check_timeout", False)
        if outputs:
            if timeout_mode:
                self.server.tool_outputs = outputs
            events = [{"type": "response.output_text.delta", "delta": "done"}]
        elif timeout_mode:
            # A fixed synthetic build: both streams emit diagnostics, then stall.
            args = {"command": self.server.timeout_command,
                    "timeout_ms": 1500}
            events = [{"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "call_id": "timed-build",
                "name": "bash", "arguments": json.dumps(args)}}]
        else:
            events = [
                {"type": "response.output_item.done", "output_index": n, "item": {
                    "type": "function_call", "call_id": "call_" + path,
                    "name": "read_file", "arguments": json.dumps({"path": path})}}
                for n, path in enumerate(("empty", "missing"))
            ]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                               for e in events).encode())


def check(binary, root, server):
    port = server.server_port
    server.check_timeout = False
    work = root / "work"
    work.mkdir()
    (work / "empty").touch()
    # These fixed tools do not need middleware or its cold-start compilation.
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    config = root / "config"
    config.mkdir()
    (config / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "reasoning_efforts": ["low"], "base_url": f"http://127.0.0.1:{port}"}
    ]}))
    env = {"HOME": str(root), "PATH": os.defpath, "SAKANA_HOME": str(config),
           "SAKANA_PROVIDER": "fixture", "SAKANA_MODEL": "local"}
    proc = subprocess.run([binary, "--no-web-search", "exec", "--json", "test"], env=env,
                          cwd=work, capture_output=True, text=True, timeout=120)
    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    assert events[-1]["type"] == "turn.completed", events
    commands = [(e["type"], e["item"]) for e in events
                if e.get("item", {}).get("type") == "command_execution"]
    assert len(commands) == 4, commands
    ids = set()
    for path in ("empty", "missing"):
        (begin, start), (end, result) = [(t, i) for t, i in commands if path in i["command"]]
        assert (begin, end) == ("item.started", "item.completed")
        assert start["id"] == result["id"] and start["id"] not in ids, commands
        ids.add(start["id"])
        assert (start["status"], start["exit_code"]) == ("in_progress", None), start
        if path == "empty":
            assert (result["status"], result["aggregated_output"], result["exit_code"]) == (
                "completed", "", None), result
        else:
            assert result["status"] == "failed" and result["exit_code"] not in (0, None), result

    # Exercise the user's headless entry point and the diagnostic sent back to
    # the model. Permission behaviour has separate OS tests: this fixture
    # runs only the fixed local diagnostic commands in its temporary project.
    small = "printf compile-start; printf compile-warning >&2; exec sleep 30"
    for text in timeout_outputs(binary, env, work, server, small):
        assert all(s in text for s in ("timed out after", "compile-start", "compile-warning"))

    # Both streams exceed the collector's one-MiB cap and the model's smaller
    # tool-result cap. Prefixes and capture accounting must reach BOTH consumers.
    n = 1024 * 1024
    for file, marker, fill, extra in [
        ("out.log", b"compile-start", b"X", 177),
        ("err.log", b"compiler diagnostic", b"Y", 111),
    ]:
        (work / file).write_bytes(marker + fill * (n + extra - len(marker)))
    command = "cat out.log; cat err.log >&2; exec sleep 30"
    for text in timeout_outputs(binary, env, work, server, command):
        for part in ("stdout:", "177 bytes dropped", "stderr:", "111 bytes dropped",
                     "compile-start", "compiler diagnostic"):
            assert part in text, f"missing {part!r} in {len(text)}-byte timeout result"
        assert len(text.encode()) <= 272_000
        assert min(text.count("X"), text.count("Y")) >= 100_000


def timeout_outputs(binary, env, work, server, command):
    server.check_timeout = True
    server.timeout_command = command
    server.tool_outputs = []
    proc = subprocess.run([binary, "--no-web-search", "--permission-mode", "full-access",
                           "exec", "--json", "test timeout"], env=env, cwd=work,
                          capture_output=True, text=True, timeout=120)
    assert proc.returncode == 0, (proc.stdout, proc.stderr)
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    assert events[-1]["type"] == "turn.completed", events
    result, = [e["item"] for e in events if e["type"] == "item.completed"
               and e["item"].get("type") == "command_execution"]
    assert result["status"] == "failed" and result["exit_code"] not in (0, None), result
    on_wire, = [i["output"] for i in server.tool_outputs if i["call_id"] == "timed-build"]
    return result["aggregated_output"], on_wire


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            server.shutdown()
