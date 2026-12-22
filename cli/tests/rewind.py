"""Branch a synthetic session through the real TUI without submitting anything."""
import http.server
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import threading
import time

from inline_grid import InlineGrid
from login_picker import terminal


def exercise(binary, root, baseline):
    work, home = root / "work", root / "home"
    logdir = work / ".sakana" / "sessions"
    logdir.mkdir(parents=True)
    home.mkdir()
    session = "1777777777777-abcde012"
    source = logdir / (session + ".jsonl")
    turns = [("system", "Test system prompt."), ("user", "first-turn"),
             ("assistant", "first-answer"), ("user", "continuation-fixture"),
             ("assistant", "continued-answer"), ("user", "second-turn"),
             ("assistant", "second-answer")]
    messages = [dict(type="message", ts=i + 1, role=role, content=text)
                for i, (role, text) in enumerate(turns)]
    provenance = dict(by="middleware", module_id="@test/auto")
    messages[3]["input_origin"] = provenance
    # A crash before the old tool's output was written must not hide prompts
    # appended after re-opening this session.
    crashed = "call_lost_before_resume"
    messages[2]["response_items"] = [dict(
        type="function_call", call_id=crashed, name="read_file", arguments="{}"
    )]
    # The host records a tool image in a user-role carrier after its result.
    # Both a human-entered copy of the label and an image-only human prompt
    # must still be offered. Forking at the next prompt must keep the carrier.
    label = "(image from the previous tool call)"
    call = "read_image_1"
    meta = dict(mime="image/png", encodedBytes=4, decodedBytes=3,
                width=1, height=1, sha256="1" * 64)
    carrier = dict(role="user", content=label, tool_output_attachments=[
        dict(call_id=call, meta=meta)])
    attachment = dict(name="photo.png", mime="image/png", size=3, sha256="2" * 64)
    media_turn = [dict(role="assistant", response_items=[dict(type="function_call",
                      call_id=call, name="read_image", arguments="{}")]),
                  dict(role="tool", tool_call_id=call, content="Image read."),
                  carrier, dict(role="user", content=label),
                  dict(role="user", content="", attachments=[attachment])]
    messages[5:5] = [dict(type="message", ts=5, **message) for message in media_turn]
    messages[-2:-2] = [dict(type="message", ts=6, role="assistant", content="\n\n".join(
        f"rewind history row {i:03}" for i in range(160)
    ))]
    source.write_text("".join(json.dumps(msg) + "\n" for msg in messages))
    original = source.read_bytes()
    note = work / "uncommitted.txt"
    note.write_text("independent file edit")
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(home / ".sakana"),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    shell = "BEFORE-OMS-REWIND-SHELL"
    mode = () if baseline else ("--classic",)
    with terminal(binary, env, work, *mode, "resume", session, columns=104,
                  before_launch=shell.encode() + b"\n") as (send, see, paste, submit, stream):
        see("second-answer")
        grid = InlineGrid(36, 104, keep_history=True)
        grid.feed(stream)
        fed = len(stream)
        prior = grid.history.copy()
        assert any(shell in row for row in prior)
        assert any("rewind history row 000" in row for row in prior)
        submit("/rewind")
        if baseline:
            see("Unknown command /rewind")
            return
        see("Rewind conversation")
        see("4: second-turn")
        see("3: [attached file]")
        see(f"2: {label}")
        send(b"\x1b")
        time.sleep(.25)
        assert len(list(logdir.glob("*.jsonl"))) == 1, "dismiss must not fork"
        # A nonempty draft still needs two Esc presses to clear, not to rewind.
        paste("unsent draft")
        see("unsent draft")
        send(b"\x1b")
        time.sleep(.13)
        send(b"\x1b")
        time.sleep(.25)
        # Idle, empty: a new double Esc opens the same picker.
        send(b"\x1b")
        time.sleep(.13)
        send(b"\x1b")
        see("Rewind conversation")
        send(b"\r")
        see("Forked before the selected prompt")
        delta = stream[fed:]
        fed = len(stream)
        assert not any(seq in delta for seq in (b"\x1b[2J", b"\x1b[3J")), "rewind cleared the main screen/history"
        grid.feed(delta)
        assert grid.history[:len(prior)] == prior, "rewind changed preexisting terminal history"
        forks = [path for path in logdir.glob("*.jsonl") if path != source]
        assert len(forks) == 1, forks
        branch = [json.loads(line) for line in forks[0].read_text().splitlines()]
        content = [r.get("content") for r in branch if r["type"] == "message"]
        assert "first-turn" in content and "first-answer" in content, content
        assert "continued-answer" in content, content
        assert [r["tool_output_attachments"] for r in branch
                if r.get("tool_output_attachments")] == [carrier["tool_output_attachments"]]
        assert content.count(label) == 2 and any(r.get("attachments") == [attachment] for r in branch)
        kept = next(r for r in branch if r.get("content") == "continuation-fixture")
        assert kept["input_origin"] == provenance, kept
        assert messages[2]["response_items"] in [r.get("response_items") for r in branch]
        assert "second-turn" not in content and "second-answer" not in content, content
        submit("/resume")
        see("Resume a session")
        paste("second-turn")
        see("second-turn")
        send(b"\r")
        see("Resumed ")
        # ED 2 is allowed only in the borrowed picker's alternate screen.
        delta = bytes(stream[fed:])
        assert b"\x1b[3J" not in delta, "resume purged native terminal history"
        after_alt = delta.rsplit(b"\x1b[?1049l", 1)
        assert len(after_alt) == 2 and b"\x1b[2J" not in after_alt[1], "resume erased the main screen"
        grid.feed(delta)
        assert grid.history[:len(prior)] == prior, "resume changed preexisting terminal history"
    assert source.read_bytes() == original
    assert note.read_text() == "independent file edit"


class LessonFixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local","context_window":10000}]}')

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert not request.get("tools")
        self.server.proposals += 1
        lesson = dict(kind="rule", reason="The project uses a different runner.",
                      text="Run the new suite", replace="- Run the old suite")
        events = [dict(type="response.output_text.delta", delta=json.dumps(lesson)),
                  dict(type="response.completed", response={"usage": {"input_tokens": 8, "output_tokens": 4}})]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())


def exercise_checkpoint(binary, root):
    work, cfg = root / "checkpoint", root / "checkpoint-config"
    work.mkdir()
    cfg.mkdir()
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), LessonFixture) as fixture:
        fixture.proposals = 0
        thread = threading.Thread(target=fixture.serve_forever, daemon=True)
        thread.start()
        (cfg / "providers.json").write_text(json.dumps({"providers": [{
            "id": "fixture",
            "base_url": f"http://127.0.0.1:{fixture.server_port}",
            "reasoning_efforts": [],
        }]}))
        env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(cfg),
                   SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
        if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
            env["XDG_CACHE_HOME"] = cache
        try:
            with terminal(binary, env, work, "--no-web-search") as (_, see, _, submit, stream):
                try:
                    see("enter send", timeout=60)
                except (AssertionError, OSError) as err:
                    details = bytes(stream[-3000:]).decode(errors="replace")
                    raise AssertionError(f"Checkpoint fixture did not start: {details!r}") from err
                path = work / "AGENTS.md"
                path.write_bytes(b"Uncommitted note\r\n- Run the old suite\r\n")
                submit("/rewind files on")
                see("Checkpoint capture is on")
                submit("/learn Update the suite rule")
                codes = []
                def approval(output):
                    plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", output)
                    matches = re.findall(rb"Apply:/learnapprove([0-9a-f]{8})", b"".join(plain.split()))
                    codes[:] = matches
                    return bool(codes)
                see("local approval id", matches=approval)
                submit("/learn approve " + codes[-1].decode())
                see("Lesson saved.")
                expected = b"Uncommitted note\r\n- Run the new suite\r\n"
                assert path.read_bytes() == expected
                submit("/rewind files")
                see("Current bytes match the approved edit.")
                see("Recorded change (read only)")
                path.write_text("new independent edit")
                submit("/rewind files")
                see("Current bytes differ from the approved edit")
                assert path.read_text() == "new independent edit"
                submit("/rewind files off")
                see("saved checkpoint was cleared")
                assert fixture.proposals == 1
        finally:
            fixture.shutdown()
            thread.join()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as base:
        binary = str(Path(sys.argv[1]).resolve())
        exercise(binary, Path(base), "--baseline" in sys.argv)
        if "--baseline" not in sys.argv:
            exercise_checkpoint(binary, Path(base))
    print("Rewind PTY passed")
