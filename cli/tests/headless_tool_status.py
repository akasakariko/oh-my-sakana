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
        if any(i.get("type") == "function_call_output" for i in body["input"]):
            events = [{"type": "response.output_text.delta", "delta": "done"}]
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


def check(binary, root, port):
    work = root / "work"
    work.mkdir()
    (work / "empty").touch()
    # Neither read needs middleware or its cold-start compilation.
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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(tmp), server.server_port)
        finally:
            server.shutdown()
