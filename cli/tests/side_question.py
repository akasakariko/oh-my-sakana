"""Real /btw and F6 while an independent main turn is held at a loopback provider."""
import collections
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import struct
import sys
import tempfile
import termios
import threading
import time

from inline_grid import InlineGrid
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


def fixture_workspace(root, server):
    config, work = root / "home", root / "work"
    config.mkdir(parents=True)
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (work / "note.txt").write_text("PRIVATE_TOOL_BODY_CANARY")
    (config / "providers.json").write_text(json.dumps({"providers": [{"id":"fixture",
        "base_url":f"http://127.0.0.1:{server.server_port}","reasoning_efforts":["low"]}]}))
    env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(config),
               SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
    return work, env


def exercise(binary, root, server):
    work, env = fixture_workspace(root, server)
    rows, columns = 32, 120
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        os.chdir(work)
        os.execve(binary, [binary], env)
    try:
        grid = InlineGrid(rows, columns)
        pending = bytearray()
        sync_end = b"\x1b[?2026l"

        def wait(test, title, *, forbidden=None):
            until = time.monotonic() + 25
            clean = ""
            while time.monotonic() < until:
                if not select.select([fd], [], [], 0.06)[0]:
                    continue
                pending.extend(os.read(fd, 65536))
                # A ratatui update may replace just a few cells in a line. Read
                # full rendered rows, preserving earlier cells and comparing
                # only after each complete synchronized frame.
                while (end := pending.find(sync_end)) >= 0:
                    end += len(sync_end)
                    grid.feed(pending[:end])
                    del pending[:end]
                    clean = "\n".join(grid.lines())
                    assert forbidden is None or forbidden not in clean, (title, clean)
                    if test(clean):
                        return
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
        wait(lambda text: "MAIN_FINISHED_MARKER" in text, "main finished before held side response",
             forbidden="STALE_SIDE_MARKER")
        server.answer_release.set()
        wait(lambda text: "FINAL_SIDE_MARKER" in text and "Side tokens: 920 in / ? out" in text and
             "STALE_SIDE_MARKER" not in text, "correct independent answer and partial usage",
             forbidden="STALE_SIDE_MARKER")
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


def exercise_narrow(binary, root, server):
    columns, rows = 50, 12
    work, env = fixture_workspace(root, server)
    recalled = "restoreprefix previously sent line"
    (work / ".sakana/history.jsonl").write_text(json.dumps(recalled) + "\n")
    winsize = struct.pack("HHHH", rows, columns, 0, 0)
    pid, fd = pty.fork()
    if pid == 0:
        # Set geometry before the first frame so grid assertions see one size.
        fcntl.ioctl(0, termios.TIOCSWINSZ, winsize)
        os.chdir(work)
        os.execve(binary, [binary], env)

    try:
        grid = InlineGrid(rows, columns)
        def until(test, label):
            end = time.monotonic() + 20
            while time.monotonic() < end:
                if select.select([fd], [], [], 0.05)[0]:
                    grid.feed(os.read(fd, 65536))
                if test():
                    return
            raise AssertionError(f"{label}: cursor {(grid.r, grid.c, grid.cursor_visible)}, {grid.lines()}")

        def paste(s):
            os.write(fd, b"\x1b[200~" + s.encode() + b"\x1b[201~")

        def caret_line():
            return grid.lines()[grid.r] if grid.cursor_visible else ""

        def at_edit(*, before, after):
            line = grid.rows[grid.r]
            next_cell = line.get(grid.c)
            # An incremental renderer may explicitly blank a stale cell. Both
            # unset and U+0020 are visually blank; a wide-cell continuation is not.
            matches = next_cell in (None, " ") if after is None else next_cell == after
            return grid.cursor_visible and line.get(grid.c - 1) == before and matches

        until(lambda: "Ask OMS" in caret_line(), "main editor")
        paste("PRIVATE_MAIN_NARROW")
        os.write(fd, b"\r")
        until(server.main_started.is_set, "main still blocked on its own response")
        paste("restoreprefix")
        until(lambda: caret_line().endswith("restoreprefix"), "original main draft")
        os.write(fd, b"\x1b[A")
        until(lambda: caret_line().endswith(recalled), "main history walk")
        os.write(fd, b"\x1b[17~")
        until(lambda: any("Type a question" in line for line in grid.lines()), "F6 in history walk")

        # Well within the limit; the last (wide) word and real caret must be
        # visible even with a main turn and only 12 terminal rows.
        prompt = "Q_SIDE_NARROW " + "x" * 600 + " 界FINALWORD"
        paste(prompt)
        until(lambda: "界FINALWORD" in caret_line() and at_edit(before="D", after=None),
              "tail and hardware cursor after long paste")
        assert any("enter send" in line for line in grid.lines()), grid.lines()
        os.write(fd, b"\x1b[D!")
        until(lambda: "界FINALWOR!D" in caret_line() and at_edit(before="!", after="D"),
              "insertion before D at the real cursor")
        os.write(fd, b"\x1b[A")
        until(lambda: caret_line().startswith("xxxx"), "Up moves within wrapped side input")
        os.write(fd, b"\x1b[B")
        until(lambda: "界FINALWOR!D" in caret_line() and at_edit(before="!", after="D"),
              "Down returns to the side insertion")
        os.write(fd, b"\x01")  # Ctrl+A goes to the start and scrolls it into view.
        until(lambda: "Q_SIDE_NARROW" in caret_line() and grid.c == 2, "side input start")
        os.write(fd, b"\x05")  # Ctrl+E goes back to the tail.
        until(lambda: "界FINALWOR!D" in caret_line() and at_edit(before="D", after=None), "side input end")
        os.write(fd, b"\r")
        until(lambda: any(key == "Q_SIDE_NARROW" for key, _, _ in server.requests),
              "the edited question reaches the loopback provider")
        [wire] = [b for key, b, _ in server.requests if key == "Q_SIDE_NARROW"]
        assert not wire.get("tools")
        assert (prompt[:-1] + "!D") in json.dumps(wire["input"], ensure_ascii=False), wire
        until(lambda: any("SIDE_ANSWER_MARKER" in line for line in grid.lines()), "only the side response completes")
        os.write(fd, b"\x1b")
        until(lambda: caret_line().endswith(recalled), "close gives back recalled main line")
        os.write(fd, b"\x1b[B")
        until(lambda: caret_line().endswith("restoreprefix") and recalled not in caret_line(),
              "Down restores the original draft behind history walk")
        os.write(fd, b"!")
        until(lambda: caret_line().endswith("restoreprefix!"), "original draft is still editable")
        assert collections.Counter(k for k, _, _ in server.requests) == {"main": 2, "Q_SIDE_NARROW": 1}
        server.main_finish.set()
        until(lambda: any("MAIN_FINISHED_MARKER" in line for line in grid.lines()), "main task still finishes")
    finally:
        server.main_finish.set()
        close_pty_child(pid, fd)


def run_fixture(binary, exercise, queries):
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.queries = queries
        server.main_started, server.main_finish, server.cancel_release, server.answer_release = (
            threading.Event() for _ in range(4))
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(binary, Path(tmp), server)
        finally:
            server.shutdown()


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    run_fixture(binary, exercise, ("Q_SIDE_OK", "Q_SIDE_CANCEL", "Q_SIDE_ERROR", "Q_SIDE_NOTOOL", "Q_SIDE_HOLD"))
    run_fixture(binary, exercise_narrow, ("Q_SIDE_NARROW",))
    print("PASS: separate text-only /btw; scoped cancellation/usage; visible side editor and restored main draft/history")
