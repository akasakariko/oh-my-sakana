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

from pty_diagnostics import diagnostic_mark, start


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
               SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark",
               SAKANA_AUTO_COMPACT_TOKEN_LIMIT="9000")
    diagnostic_mark("progress.interactive.fork.begin")
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--no-web-search"], env)
    diagnostic_mark("progress.interactive.fork.return", pid=pid)
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        pending = bytearray()

        def wait_for(text):
            diagnostic_mark("progress.interactive.wait")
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
            diagnostic_mark("progress.footer.drain.begin")
            reported_eof = False
            while select.select([fd], [], [], 0)[0]:
                if not os.read(fd, 65536) and not reported_eof:
                    diagnostic_mark("progress.footer.drain.eof")
                    reported_eof = True
            diagnostic_mark("progress.footer.drain.end")
            pending.clear()
            if struct.unpack("HHHH", fcntl.ioctl(fd, termios.TIOCGWINSZ, bytes(8)))[1] == columns:
                columns += 1
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, columns, 0, 0))
            text = collect(0.8)
            assert "Ask OMS" in text, "PTY did not repaint the footer"
            return text.rsplit("Ask OMS", 1)[1]

        def expect_limits_only(columns, window="10k", threshold="8500"):
            expected = f"Context window {window} · Auto-compact at {threshold}"
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                text = force_footer(columns)
                if expected in text and "%)" not in text and "context used" not in text:
                    return
                columns = 120 if columns != 120 else 124
            raise AssertionError(f"expected only {expected!r} in the footer: {text[-500:]}")

        wait_for("Ask OMS")
        log = next((work / ".sakana/sessions").glob("*.jsonl"))

        def usage_rows():
            # Do not parse a still-being-appended final line.
            return [r for r in map(json.loads, log.read_bytes().split(b"\n")[:-1])
                    if r["type"] == "token_usage"]

        def wait_usage(after, check):
            diagnostic_mark("progress.usage.wait")
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                for r in usage_rows()[after:]:
                    if check(r):
                        return r
                time.sleep(0.025)
            raise AssertionError(f"matching settled usage after index {after} was not recorded")

        expect_limits_only(119)  # override capped by the active model, before any request
        enter("First call, no usage")
        wait_for("unmeteredanswer")
        wait_usage(0, lambda r: "measurement" not in r)
        expect_limits_only(123)  # the unmetered history seed is not a measurement
        server.phase = "zero"
        mark = len(usage_rows())
        enter("observed zero")
        wait_for("Context 0 / 10k (0%) · Auto-compact at 8500")
        wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 0)
        server.phase = "inputonly"
        mark = len(usage_rows())
        enter("no output or total usage")
        wait_for("Context 1200 / 10k (12%) · Auto-compact at 8500")
        last = wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 1200)
        assert last["total_output_tokens"] == 0
        server.phase = "unmetered"
        mark = len(usage_rows())
        enter("a materially different accepted prompt " * 10)
        wait_for("unmeteredanswer")
        wait_usage(mark, lambda r: "measurement" not in r)
        expect_limits_only(122)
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
        wait_for("Context 2400 / 10k (24%) · Auto-compact at 8500")  # 2400 / 10000, not cumulative 2520 / 10000
        narrow = force_footer(70)
        assert "workspace-write" in narrow and "24% context used" in narrow, narrow
        assert "Auto-compact at" not in narrow, narrow
        enter("/model second")
        wait_for("Model → second")
        collect(0.4)
        expect_limits_only(121, "20k", "9k")  # same override, higher model cap
    finally:
        for gate in server.gates:
            gate.set()
        diagnostic_mark("progress.interactive.kill.begin", pid=pid)
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        diagnostic_mark("progress.interactive.waitpid.begin", pid=pid)
        os.waitpid(pid, 0)
        diagnostic_mark("progress.interactive.waitpid.end")
        diagnostic_mark("progress.interactive.close.begin")
        os.close(fd)
        diagnostic_mark("progress.interactive.close.end")

    # Reopen a persisted session. Budget data may replay but the new live
    # binding must see a measured prompt before the footer reports usage.
    logs = list((work / ".sakana/sessions").glob("*.jsonl"))
    assert len(logs) == 1, logs
    for model, mode in [("local", "resume"), ("second", "cross"),
                        ("local", "compact"), ("local", "budget")]:
        diagnostic_mark("progress.resume.fork.begin")
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary, "--model", model, "--no-web-search", "resume", logs[0].stem], env)
        diagnostic_mark("progress.resume.fork.return", pid=pid)
        try:
            pending = bytearray()
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
            wait_for("Ask OMS")
            if model == "local":
                expect_limits_only(118)
            else:
                expect_limits_only(118, "20k", "9k")
            if mode == "compact":
                for i, kind in enumerate(("compact", "compactmetered")):
                    server.phase = kind
                    mark = len(usage_rows())
                    enter("/compact")
                    wait_for("Compacted ")
                    wait_usage(mark, lambda r: "measurement" not in r)
                    expect_limits_only(121 + i)
                    server.phase = "postcompact"
                    mark = len(usage_rows())
                    enter("next measured turn")
                    wait_for("Context 3k / 10k (30%) · Auto-compact at 8500")
                    wait_usage(mark, lambda r: r.get("measurement", {}).get("tokens") == 3000)
                server.phase = "longhistory"
                mark = len(usage_rows())
                enter("prepare a longer response")
                wait_for("Context 300 / 10k (3%) · Auto-compact at 8500")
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
            diagnostic_mark("progress.resume.kill.begin", pid=pid)
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            diagnostic_mark("progress.resume.waitpid.begin", pid=pid)
            os.waitpid(pid, 0)
            diagnostic_mark("progress.resume.waitpid.end")
            diagnostic_mark("progress.resume.close.begin")
            os.close(fd)
            diagnostic_mark("progress.resume.close.end")


if __name__ == "__main__":
    start()
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.phase = "unmetered"
        server.gates = [threading.Event() for _ in range(5)]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            diagnostic_mark("progress.server.shutdown.begin")
            server.shutdown()
            diagnostic_mark("progress.server.shutdown.end")
    print("PASS: live turn totals, retry reasoning, unmetered footer, model switching, restart/resume, compaction remeasurement and independent budgets")
