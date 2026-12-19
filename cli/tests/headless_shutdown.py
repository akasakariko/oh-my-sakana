"""A workspace-confined foreground build must stop with an interrupted oms exec (Linux)."""
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

from headless_tool_status import Fixture


class Build(Fixture):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if any(i.get("type") == "function_call_output" for i in body["input"]):
            # Make refused or broken sandbox launches fail the test promptly.
            frames = [{"type": "response.output_text.delta", "delta": "finished"}]
        else:
            # A bounded stand-in for a build waiting for its helper. The harness
            # holds finish.gate; no live child can release build.lease on its own.
            args = {"command": "flock -x build.lease flock -s finish.gate true",
                    "timeout_ms": 60000}
            frames = [{"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "call_id": "build", "name": "bash",
                "arguments": json.dumps(args)}}]
        frames.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join(f"data: {json.dumps(f)}\n\n" for f in frames).encode())


def held(file):
    try:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return True
    fcntl.flock(file, fcntl.LOCK_UN)
    return False


def check(binary, root, port):
    work, home = root / "work", root / "home"
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    home.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "reasoning_efforts": ["low"], "base_url": f"http://127.0.0.1:{port}"}
    ]}))
    env = dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(home), SAKANA_PROVIDER="fixture",
               SAKANA_MODEL="local", NO_PROXY="127.0.0.1")
    with (work / "finish.gate").open("wb") as gate, (work / "build.lease").open("wb") as lease:
        fcntl.flock(gate, fcntl.LOCK_EX)
        args = [binary, "--permission-mode", "workspace-write", "--deny-network", "--no-web-search",
                "exec", "--json", "run the fixture build"]
        with subprocess.Popen(args, cwd=work, env=env, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as proc:
            try:
                deadline = time.monotonic() + 90
                while not held(lease):
                    if proc.poll() is not None:
                        raise AssertionError(("build never acquired lease", *proc.communicate()))
                    if time.monotonic() >= deadline:
                        raise AssertionError("build never acquired lease")
                    time.sleep(0.02)
                proc.send_signal(signal.SIGINT)  # Only OMS, never the tool process group.
                stdout, stderr = proc.communicate(timeout=15)
                assert proc.returncode == 130, (stdout, stderr)
                # Signals to the tool group land asynchronously. Keep finish.gate
                # locked so a survivor cannot look like a normal build completion.
                deadline = time.monotonic() + 3
                while held(lease):
                    if time.monotonic() >= deadline:
                        raise AssertionError("build still holds its lease after oms exec exited")
                    time.sleep(0.02)
            finally:
                # Also frees the disposable helper if an assertion failed.
                fcntl.flock(gate, fcntl.LOCK_UN)
                if proc.poll() is None:
                    proc.kill()

    events = [json.loads(line) for line in stdout.splitlines()]
    assert events[-1]["type"] == "turn.failed", events
    assert events[-1]["error"]["message"] == "interrupted", events
    records = map(json.loads, Path(events[0]["transcript"]).read_text().splitlines())
    result, = [r for r in records if r.get("role") == "tool" and r.get("tool_call_id") == "build"]
    assert result.get("tool_interruption") == "cancelled" and result.get("exit_code") is None, result


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Build) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(tmp), server.server_port)
        finally:
            server.shutdown()
