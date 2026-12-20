"""Real /btw and F6 while an independent main turn is held at a loopback provider."""
import collections
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import sys
import tempfile
import termios
import threading
import time

from pty_cleanup import close_pty_child


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        raw = json.dumps(body)
        key = next((q for q in self.server.queries if q in raw), "main")
        self.server.requests.append((key, body, self.headers.get("x-session-id")))
        if key == "Q_SIDE_ERROR":
            return self.send_error(503, "fixture error private detail")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(kind, **fields):
            self.wfile.write(("data: " + json.dumps(dict(type=kind, **fields)) + "\n\n").encode())
            self.wfile.flush()

        def done(inp, out=None):
            usage = {"input_tokens": inp}
            if out is not None:
                usage.update(output_tokens=out, total_tokens=inp+out)
            send("response.completed", response={"usage": usage})

        try:
            send("response.created", response={"id": "fixture-response"})
            if key == "main":
                if not any(i.get("type") == "function_call_output" for i in body["input"]):
                    send("response.output_item.done", output_index=0, item={"type": "function_call",
                         "call_id": "fixture-read", "name": "read_file", "arguments": '{"path":"note.txt"}'})
                    done(61, 3)
                    return
                self.server.main_started.set()
                send("response.in_progress", response={"usage": {"input_tokens": 81}})
                if not self.server.main_finish.wait(40):
                    return
                send("response.output_text.delta", delta="MAIN_FINISHED_MARKER")
                done(81, 7)
            elif key == "Q_SIDE_CANCEL":
                if self.server.cancel_release.wait(40):
                    send("response.output_text.delta", delta="STALE_SIDE_MARKER")
                    done(333, 9)
            elif key == "Q_SIDE_HOLD":
                if self.server.answer_release.wait(40):
                    send("response.output_text.delta", delta="FINAL_SIDE_MARKER")
                    done(920)
            elif key == "Q_SIDE_NOTOOL":
                # A benign made-up call cannot reach the engine or trigger a followup request.
                send("response.output_item.done", output_index=0, item={"type":"function_call",
                     "call_id":"mock-noop", "name":"fixture_noop", "arguments":"{}"})
                done(921, 5)
            else:
                send("response.output_text.delta", delta="SIDE_ANSWER_MARKER")
                done(919, 13)
        except (BrokenPipeError, ConnectionResetError):
            pass  # The user cancelled this one HTTP response.


def exercise(binary, root, server):
    config, work = root / "home", root / "work"
    config.mkdir()
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (work / "note.txt").write_text("PRIVATE_TOOL_BODY_CANARY")
    (config / "providers.json").write_text(json.dumps({"providers": [{"id":"fixture",
        "base_url":f"http://127.0.0.1:{server.server_port}","reasoning_efforts":["low"]}]}))
    env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(config),
               SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary], env)
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 120, 0, 0))
        buf = bytearray()
        def wait(test, title):
            until = time.monotonic() + 25
            while time.monotonic() < until:
                clean = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", buf).decode(errors="replace")
                if test(clean):
                    buf.clear()
                    return
                if select.select([fd], [], [], 0.06)[0]:
                    buf.extend(os.read(fd, 65536))
            raise AssertionError(f"Missing {title}: {clean[-650:]}")

        def see(label):
            wait(lambda text: label in text, label)

        def paste(text):
            os.write(fd, b"\x1b[200~" + text.encode() + b"\x1b[201~")

        def enter(text):
            paste(text)
            os.write(fd, b"\r")

        see("Ask OMS")
        enter("PRIVATE_MAIN_PROMPT_CANARY")
        wait(lambda _: server.main_started.is_set(), "main awaiting second response")
        # The direct slash is local: it doesn't steer an active turn.
        enter("/btw Q_SIDE_OK")
        see("Side tokens: 919 in / 13 out")
        os.write(fd, b"\x1b")
        see("Ask OMS")
        # An existing draft goes through neither the side request nor disk.
        paste("UNSENT_DRAFT_CANARY")
        os.write(fd, b"\x1b[17~")  # xterm F6
        see("Type a question")
        enter("Q_SIDE_CANCEL")
        wait(lambda _: any(k == "Q_SIDE_CANCEL" for k, _, _ in server.requests), "in-flight side request")
        os.write(fd, b"\x1b")
        see("UNSENT_DRAFT_CANARY")
        os.write(fd, b"\x1b[17~")
        see("Type a question")
        enter("Q_SIDE_ERROR")
        see("The side request did not finish")
        os.write(fd, b"\x1b")
        see("UNSENT_DRAFT_CANARY")
        os.write(fd, b"\x1b[17~")
        see("Type a question")
        enter("Q_SIDE_NOTOOL")
        see("No text-only side answer")
        os.write(fd, b"\x1b")
        see("UNSENT_DRAFT_CANARY")
        os.write(fd, b"\x1b[17~")
        see("Type a question")
        enter("Q_SIDE_HOLD")
        wait(lambda _: any(k == "Q_SIDE_HOLD" for k, _, _ in server.requests), "last side request")
        server.cancel_release.set()  # obsolete response must not fill the new panel
        server.main_finish.set()
        see("MAIN_FINISHED_MARKER")  # main finished before held side response
        server.answer_release.set()
        wait(lambda text: "FINAL_SIDE_MARKER" in text and "Side tokens: 920 in / ? out" in text and
             "STALE_SIDE_MARKER" not in text, "correct independent answer and partial usage")
        os.write(fd, b"\x1b")
        see("UNSENT_DRAFT_CANARY")

        grouped = collections.Counter(k for k, _, _ in server.requests)
        assert grouped == {"main": 2, **dict.fromkeys(server.queries, 1)}, grouped
        main_id = server.requests[0][2]
        assert main_id and all(sid == main_id for _, _, sid in server.requests)
        for key, body, _ in server.requests:
            if key == "main":
                assert body.get("tools"), "main tools must remain enabled"
                continue
            assert body["model"] == "local" and not body.get("tools") and "metadata" not in body
            assert [i.get("role") for i in body["input"]] == ["system", "user"]
            wire = json.dumps(body["input"])
            assert "user message" in wire and "file read completed" in wire and key in wire, wire
            assert not any(marker in wire for marker in ("PRIVATE_", "UNSENT_", "note.txt",
                                                          "function_call", "fixture-read", "SIDE_ANSWER"))
        log = next((work / ".sakana/sessions").glob("*.jsonl"))
        rows = [json.loads(s) for s in log.read_text().splitlines()]
        assert not any("Q_SIDE_" in str(row) or "SIDE_MARKER" in str(row) or "SIDE_ANSWER" in str(row)
                       for row in rows), "side text was persisted"
        counts = [r for r in rows if r.get("type") == "token_usage"]
        # The main turn settles once, with the sum of its two provider calls,
        # not a row per call and never any side request's counts.
        assert len(counts) == 1 and counts[0].get("measurement", {}).get("tokens") == 81, counts
        assert (counts[0]["total_input_tokens"], counts[0]["total_output_tokens"]) == (142, 10), counts
        for hist in root.rglob("*history*"):
            if hist.is_file():
                assert b"Q_SIDE_" not in hist.read_bytes(), hist
    finally:
        server.main_finish.set()
        server.cancel_release.set()
        server.answer_release.set()
        close_pty_child(pid, fd)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.queries = ("Q_SIDE_OK", "Q_SIDE_CANCEL", "Q_SIDE_ERROR", "Q_SIDE_NOTOOL", "Q_SIDE_HOLD")
        server.main_started, server.main_finish, server.cancel_release, server.answer_release = (
            threading.Event() for _ in range(4))
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            server.shutdown()
    print("PASS: separate text-only /btw, scoped cancellation/failure/usage and untouched main draft/history")
