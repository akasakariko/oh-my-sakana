"""Drive the real oms TUI against a gated, local Responses stream (no credentials)."""
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import sys
import tempfile
import termios
import threading
import time


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local","context_window":10000},{"id":"second","context_window":20000}]}')

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.server.phase == "reject":
            return self.send_error(400, "local fixture rejection")
        if self.server.phase == "retry":
            self.server.phase = "healthy"
            return self.send_error(503)
        if self.server.phase == "healthy" and not self.server.gates[3].wait(60):
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(kind, **fields):
            self.wfile.write(("data: " + json.dumps(dict(type=kind, **fields)) + "\n\n").encode())
            self.wfile.flush()

        gates = self.server.gates
        if self.server.phase == "longhistory":
            send("response.output_text.delta", delta="large restored context " * 400)
            send("response.completed", response={"usage": {"input_tokens":300,"output_tokens":2000,"total_tokens":2300}})
            return
        if self.server.phase in ("compact", "compactmetered", "postcompact"):
            n = 2300 if self.server.phase == "compactmetered" else 3000
            response = {} if self.server.phase == "compact" else {
                "usage": {"input_tokens": n, "output_tokens": 10, "total_tokens": n+10}}
            send("response.output_text.delta", delta="The conversation has been summarized.")
            send("response.completed", response=response)
            return
        if self.server.phase in ("zero", "inputonly"):
            n = 0 if self.server.phase == "zero" else 1200
            send("response.output_text.delta", delta="Partial usage fixture.")
            send("response.completed", response={"usage": {"input_tokens": n}})
            return
        if self.server.phase == "unmetered":
            send("response.output_text.delta", delta="unmeteredanswer")
            send("response.completed", response={})
            return
        if any(i.get("type") == "function_call_output" for i in body["input"]):
            # Completed first call must stay on screen without a lifetime-total baseline.
            send("response.in_progress", response={})
            if not gates[2].wait(60):
                return
            send("response.output_text.delta", delta="done")
            send("response.completed", response={"usage": {"input_tokens": 2400, "output_tokens": 4, "total_tokens": 2404}})
        else:
            send("response.created", response={"id": "accepted-retry"})
            send("response.in_progress", response={"id": "accepted-retry"})
            if not gates[4].wait(60):
                return
            send("response.in_progress", response={"usage": {"input_tokens": 120}})
            send("response.output_item.added", item={"type": "reasoning", "id": "r"})
            if not gates[0].wait(60):
                return
            send("response.output_text.delta", delta="abcdefgh")
            if not gates[1].wait(60):
                return
            send("response.output_item.done", output_index=0, item={"type": "function_call", "call_id": "c1",
                 "name": "read_file", "arguments": json.dumps({"path": "note.txt"})})
            send("response.completed", response={"usage": {"input_tokens": 120, "output_tokens": 21, "total_tokens": 141}})


def exercise(binary, root, server):
    work, config = root / "work", root / "config"
    work.mkdir()
    config.mkdir()
    (work / "note.txt").write_text("a note")
    # Keep the fixture isolated from any real provider or middleware.
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (config / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "reasoning_efforts": ["low"], "base_url": f"http://127.0.0.1:{server.server_port}"}
    ]}))
    env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(config),
               SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--no-web-search"], env)
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        pending = bytearray()

        def wait_for(text):
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                # The renderer rewrites rows, coloring individual letters in the label.
                clean = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", pending).decode(errors="replace")
                if text in clean:
                    pending.clear()
                    return
                if select.select([fd], [], [], 0.1)[0]:
                    pending.extend(os.read(fd, 65536))
            raise AssertionError(f"missing {text!r}: {clean[-750:]}")

        def enter(text):
            os.write(fd, b"\x1b[200~" + text.encode() + b"\x1b[201~")
            time.sleep(0.25)
            os.write(fd, b"\r")

        def collect(seconds):
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                if select.select([fd], [], [], 0.075)[0]:
                    pending.extend(os.read(fd, 65536))
            return re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", pending).decode(errors="replace")

        def force_footer(columns):
            # Discard already queued animation/output before asking for a
            # full repaint. Inspect the status after the latest composer, not
            # a transient Compacting… label in the transcript or earlier frames.
            while select.select([fd], [], [], 0)[0]:
                os.read(fd, 65536)
            pending.clear()
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, columns, 0, 0))
            text = collect(0.8)
            assert "Ask OMS" in text, "PTY did not repaint the footer"
            return text.rsplit("Ask OMS", 1)[1]

        def wait_hidden_footer(columns):
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                text = force_footer(columns)
                if "context used" not in text:
                    return
                columns = 120 if columns != 120 else 124
            raise AssertionError(f"unknown context remained in the settled footer: {text[-500:]}")

        wait_for("Ask OMS")
        log = next((work / ".sakana/sessions").glob("*.jsonl"))

        def usage_rows():
            # Do not parse a still-being-appended final line.
            return [r for r in map(json.loads, log.read_bytes().split(b"\n")[:-1])
                    if r["type"] == "token_usage"]

        def wait_usage(after, check):
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                for r in usage_rows()[after:]:
                    if check(r):
                        return r
                time.sleep(0.025)
            raise AssertionError(f"matching settled usage after index {after} was not recorded")

        enter("First call, no usage")
        wait_for("unmeteredanswer")
        wait_usage(0, lambda r: "measurement" not in r)
        assert "context used" not in force_footer(119), "history seed displayed as measured tokens"
        server.phase = "zero"
        mark = len(usage_rows())
        enter("observed zero")
        wait_for("0% context used")
        wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 0)
        server.phase = "inputonly"
        mark = len(usage_rows())
        enter("no output or total usage")
        wait_for("12% context used")
        last = wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 1200)
        assert last["total_output_tokens"] == 0
        server.phase = "unmetered"
        mark = len(usage_rows())
        enter("a materially different accepted prompt " * 10)
        wait_for("unmeteredanswer")
        wait_usage(mark, lambda r: "measurement" not in r)
        assert "context used" not in force_footer(122), "an unmetered prompt reused an older input measurement"
        server.phase = "retry"
        enter("inspect note.txt")
        wait_for("Retrying…")
        server.gates[3].set()
        wait_for("Working…")  # only response.created / in_progress, no token counters
        server.gates[4].set()
        wait_for("Thinking…")  # a reasoning item on the retried stream, no text/summary yet
        server.gates[0].set()
        wait_for("↓ ~2 tokens")
        server.gates[1].set()
        wait_for("↑ 120 ↓ 21 tokens")
        server.gates[2].set()
        wait_for("24% context used")  # 2400 / 10000, not cumulative 2520 / 10000
        collect(0.5)
        enter("/model second")
        wait_for("Model → second")
        collect(0.4)
        assert "context used" not in force_footer(121), "new model reused the old model's usage"
    finally:
        for gate in server.gates:
            gate.set()
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        os.close(fd)

    # Restart the actual CLI on the measured session. An explicit same-model
    # resume must recover its token sample; a different model must hide it.
    logs = list((work / ".sakana/sessions").glob("*.jsonl"))
    assert len(logs) == 1, logs
    for model, percent, mode in [("local", 24, "resume"), ("second", None, "cross"),
                                 ("local", 24, "compact"), ("local", 3, "budget")]:
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary, "--model", model, "--no-web-search", "resume", logs[0].stem], env)
        try:
            pending = bytearray()
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
            wait_for("Ask OMS")
            text = force_footer(118)
            if percent is None:
                assert "context used" not in text
            else:
                assert f"{percent}% context used" in text, (model, text[-700:])
            if mode == "compact":
                for i, kind in enumerate(("compact", "compactmetered")):
                    server.phase = kind
                    mark = len(usage_rows())
                    enter("/compact")
                    wait_for("Compacted ")
                    wait_usage(mark, lambda r: "measurement" not in r)
                    wait_hidden_footer(121 + i)
                    server.phase = "postcompact"
                    mark = len(usage_rows())
                    enter("next measured turn")
                    wait_for("30% context used")
                    wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 3000)
                server.phase = "longhistory"
                mark = len(usage_rows())
                enter("prepare a longer response")
                wait_for("3% context used")
                wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 300)
            if mode == "budget":
                # The resumed model's previous measured prompt is small; the
                # core's current budget includes the intervening large reply.
                server.phase = "reject"
                mark = len(usage_rows())
                enter("a rejected request")
                wait_usage(mark, lambda r: r["context_tokens"] > 1024
                           and r.get("measurement", {}).get("tokens") == 300)
                server.phase = "compact"
                mark = len(usage_rows())
                enter("/compact")
                wait_for("Compacted ")
                wait_usage(mark, lambda r: "measurement" not in r)
        finally:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
            os.close(fd)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.phase = "unmetered"
        server.gates = [threading.Event() for _ in range(5)]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            server.shutdown()
    print("PASS: live turn totals, retry reasoning, unmetered footer, model switching, restart/resume, compaction remeasurement and independent budgets")
