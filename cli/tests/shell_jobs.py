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
from inline_grid import InlineGrid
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


class JobFrames:
    """Replay ratatui cell diffs; yield frames painted after the latest Enter."""
    BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"

    def __init__(self, stream):
        self.stream = stream
        self.offset = 0
        self.grid = InlineGrid(36, 155)  # the existing terminal fixture geometry

    def after_enter(self, output):
        mark = len(self.stream) - len(output)
        while (stop := self.stream.find(self.END, self.offset)) >= 0:
            stop += len(self.END)
            start = self.offset
            frame = self.stream[start:stop]
            self.offset = stop
            begin = frame.find(self.BEGIN)
            after_enter = begin >= 0 and start + begin >= mark
            previous = self.grid.lines() if after_enter else ()
            self.grid.feed(frame)
            if after_enter and self.grid.buffer_type == "alternate":
                yield previous, self.grid.lines()


def require_job_leases(alpha, beta, phase, acquired_at):
    leases = held(alpha), held(beta)
    assert all(leases), (
        f"Shell leases at {phase}, {time.monotonic() - acquired_at:.2f}s after first acquired: "
        f"alpha held={leases[0]}, beta held={leases[1]}"
    )


def see_active_jobs(see, stream, alpha, beta, acquired_at):
    # The result is two complete rows in one frame. Terminal diffs can
    # omit unchanged letters in each command preview; bytes accumulated
    # across frames can accidentally match old notes only after timeout.
    frames = JobFrames(stream)
    pattern = re.compile(r"#(\d+)\s+active\s+\d+s\s+flock -x (alpha|beta)\.lease(?:\s.*)?")
    header = "Active foreground shell calls (/jobs status ID or /jobs stop ID):"
    ids = {}

    def rendered(output):
        for before, rows in frames.after_enter(output):
            if not any(row == header and row != old for old, row in zip(before, rows)):
                continue
            matches = [match for row in rows if (match := pattern.fullmatch(row))]
            candidate = {match[2]: match[1] for match in matches}
            if len(matches) != 2 or set(candidate) != {"alpha", "beta"}:
                continue
            assert candidate["alpha"] != candidate["beta"], candidate
            require_job_leases(alpha, beta, "fresh job-list frame", acquired_at)
            ids.update(candidate)
            return True
        return False

    see("both owned shell job IDs", matches=rendered)
    return ids


def see_exact_job_row(see, stream, expected):
    frames = JobFrames(stream)

    def rendered(output):
        return any(row == expected and row != old
                   for before, rows in frames.after_enter(output)
                   for old, row in zip(before, rows))

    see(expected, matches=rendered)


def see_active_status(see, stream, job, alpha, beta):
    """Check a complete displayed status and record only synthetic diagnostics."""
    prefix = f"Shell job #{job}: "
    expected = prefix + "active (shell start not confirmed)."
    unknown = f"No known status for shell job #{job} in this session."
    states = {
        expected: "active",
        unknown: "unknown job",
        prefix + "stop requested.": "stop requested",
        prefix + "invocation cancelled.": "cancelled",
        prefix + "invocation timed out.": "timed out",
        prefix + "invocation failed without a process status.": "invocation failed",
        prefix + "process or launcher returned no exit code.": "no exit code",
    }
    frames = JobFrames(stream)
    observed = set()
    before = held(alpha), held(beta)
    used_alternate = False

    def rendered(output):
        nonlocal used_alternate
        for previous_rows, rows in frames.after_enter(output):
            used_alternate = True
            observed.update(states[row] for row in rows if row in states)
            if any(re.fullmatch(re.escape(prefix) + r"process or launcher reported code -?\d+\.", row)
                   for row in rows):
                observed.add("process status reported")
            if any(row == expected and row != previous for previous, row in zip(previous_rows, rows)):
                return True
        return False

    try:
        see(expected, matches=rendered)
    except AssertionError:
        raise AssertionError(
            f"Shell job #{job}: expected active; observed {sorted(observed) or ['no known status row']}; "
            f"alternate frame seen={used_alternate}; "
            f"lease held at lookup alpha={before[0]} beta={before[1]}, "
            f"at failure alpha={held(alpha)} beta={held(beta)}"
        ) from None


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
        with terminal(binary, env, work, *opts) as (_send, see, _paste, submit, stream):
            see("Ask")
            submit("run the two disposable builds")
            until(lambda: held(a) and held(b), "two shells must acquire their own lease", 80)
            acquired_at = time.monotonic()
            submit("/jobs")
            ids = see_active_jobs(see, stream, a, b, acquired_at)
            assert ids["alpha"] != ids["beta"]
            submit("/jobs status 999999")
            see_exact_job_row(see, stream, "No known status for shell job #999999 in this session.")
            require_job_leases(a, b, "after unknown-status check", acquired_at)
            submit("/jobs status #" + ids["beta"])
            see_active_status(see, stream, ids["beta"], a, b)
            submit("/jobs stop 999999")
            see("is not active in this session")
            assert held(a) and held(b)
            submit("/jobs stop #" + ids["alpha"])
            see("Stop requested for shell job #" + ids["alpha"])
            until(lambda: not held(a), "stopped shell still holds its lease")
            assert held(b), "stopping alpha also interrupted beta"
            fcntl.flock(b_gate, fcntl.LOCK_UN)
            see("fixture turn continued")
            submit("/jobs")
            see("No active foreground shell calls.")
            submit("/jobs status " + ids["alpha"])
            see("Shell job #" + ids["alpha"] + ": invocation cancelled.")
            submit("/jobs status " + ids["beta"])
            see("Shell job #" + ids["beta"] + ": process or launcher reported code 0.")
            submit("/jobs stop " + ids["alpha"])
            see("is not active in this session")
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
