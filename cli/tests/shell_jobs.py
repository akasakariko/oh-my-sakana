"""Stop one of two native foreground shell calls through the actual OMS TUI."""
import fcntl
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

from headless_shutdown import held
from headless_tool_status import Fixture
from login_picker import terminal


class Builds(Fixture):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if any(i.get("type") == "function_call_output" for i in body["input"]):
            events = [{"type": "response.output_text.delta", "delta": "fixture turn continued"}]
        else:
            events = []
            for i, name in enumerate(("alpha", "beta")):
                args = {"command": f"flock -x {name}.lease flock -s {name}.gate true",
                        "timeout_ms": 90000}
                events.append({"type": "response.output_item.done", "output_index": i,
                               "item": {"type": "function_call", "call_id": name, "name": "bash",
                                        "arguments": json.dumps(args)}})
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream",
                   "".join(f"data: {json.dumps(e)}\n\n" for e in events).encode())


def until(predicate, message, limit=30):
    deadline = time.monotonic() + limit
    while not predicate():
        assert time.monotonic() < deadline, message
        time.sleep(.02)


def check(binary, root, port):
    work, home = root / "project", root / "settings"
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    home.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "base_url": f"http://127.0.0.1:{port}", "reasoning_efforts": ["low"],
    }]}))
    env = dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(home), TERM="xterm-256color",
               NO_COLOR="1", NO_PROXY="127.0.0.1")
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    with (work / "alpha.gate").open("wb") as a_gate, (work / "beta.gate").open("wb") as b_gate, \
            (work / "alpha.lease").open("wb") as a, (work / "beta.lease").open("wb") as b:
        for gate in (a_gate, b_gate):
            fcntl.flock(gate, fcntl.LOCK_EX)
        opts = ("--model", "fixture/local", "--permission-mode", "workspace-write",
                "--deny-network", "--no-web-search")
        with terminal(binary, env, work, *opts) as (_send, see, _paste, submit, _stream):
            see("Ask")
            submit("run the two disposable builds")
            until(lambda: held(a) and held(b), "two shells must acquire their own lease", 80)
            submit("/jobs")
            ids, processes = {}, {}

            def rows(data):
                plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data)
                compact = b"".join(plain.split())
                row = rb"#(\d+)(running|launcheractive\(shellunconfirmed\))\d+sflock-x(alpha|beta)\.lease"
                for match in re.finditer(row, compact):
                    name = match[3].decode()
                    ids[name] = match[1].decode()
                    processes[name] = match[2]
                return set(ids) == {"alpha", "beta"}

            see("both owned shell job IDs", matches=rows)
            assert ids["alpha"] != ids["beta"]
            assert processes["alpha"] == processes["beta"]
            submit("/jobs stop 999999")
            see("is not running in this session")
            assert held(a) and held(b)
            submit("/jobs stop #" + ids["alpha"])
            see("Stop requested for shell job #" + ids["alpha"])
            until(lambda: not held(a), "stopped shell still holds its lease")
            assert held(b), "stopping alpha also interrupted beta"
            fcntl.flock(b_gate, fcntl.LOCK_UN)
            see("fixture turn continued")
            submit("/jobs")
            see("No foreground shell jobs running.")

            def recent_rows(data):
                plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", data)
                compact = b"".join(plain.split())
                # workspace-write can select either a direct Landlock child or
                # an outer bwrap process. Its exit must match what was observed.
                if processes["beta"] == b"running":
                    stopped, done = "cancelled", "completed(exit0)"
                else:
                    stopped, done = "cancelled(shellunconfirmed)", "launcherexit0(shellunconfirmed)"
                return all(row.encode() in compact for row in (
                    f'#{ids["alpha"]}{stopped}bash',
                    f'#{ids["beta"]}{done}bash',
                ))

            see("both finished shell job IDs and outcomes", matches=recent_rows)
            submit("/jobs stop " + ids["alpha"])
            see("is not running in this session")
    log, = (work / ".sakana/sessions").glob("*.jsonl")
    tools = {r["tool_call_id"]: r for r in map(json.loads, log.read_text().splitlines())
             if r.get("role") == "tool"}
    assert tools["alpha"].get("tool_interruption") == "cancelled", tools
    assert tools["alpha"].get("exit_code") is None, tools
    assert "stopped by user" in tools["alpha"].get("content", ""), tools
    assert tools["beta"].get("exit_code") == 0 and not tools["beta"].get("tool_interruption"), tools


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), Builds) as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(temp), srv.server_port)
        finally:
            srv.shutdown()
