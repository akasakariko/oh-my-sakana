"""Exercise fullscreen selection in an isolated PTY. No real clipboard or model."""
import base64
import json
from pathlib import Path
import re
import signal
import sys

from fullscreen import caret_has, fixture, has, suite_timeout, terminal
from inline_grid import InlineGrid

CODE = "  echo '日本' " + "x" * 68 + " END"
PROSE = "ink **PROSE** follows.\n\n```bash\n" + CODE + "\n    NEXT\n```\n\nAfter **BOLD**"
COPY = b"\x1b]52;c;"
BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"


def point(ui, needle, *, last=False):
    """One-based physical cell of a unique painted word, before trimming gutters."""
    hits = []
    for y, row in enumerate(ui.grid.rows, 1):
        chars = [(x + 1, row.get(x, " ")) for x in range(max(row, default=-1) + 1)]
        chars = [(x, ch) for x, ch in chars if ch]  # skip trailing half of wide cells
        for match in re.finditer(re.escape(needle), "".join(ch for _, ch in chars)):
            hits.append((chars[match.end() - 1 if last else match.start()][0], y))
    assert len(hits) == 1, (needle, hits, ui.grid.lines())
    return hits[0]


def mouse(code, point, *, up=False):
    x, y = point
    return f"\x1b[<{code};{x};{y}{'m' if up else 'M'}".encode()


def copies(data):
    return [base64.b64decode(encoded, validate=True).decode() for encoded in
            re.findall(rb"\x1b\]52;c;([a-zA-Z0-9+/=]*)\x1b\\", data)]


def selected_prose(wire, after, pos, size):
    """Observe a newly highlighted word in its actual cells of a completed draw."""
    x, y = pos
    grid = InlineGrid(*size, reverse_only=True)
    frames = re.finditer(re.escape(BEGIN) + rb".*?" + re.escape(END), wire, re.S)
    offset, previously = 0, False
    for frame in frames:
        grid.feed(wire[offset:frame.end()])
        offset = frame.end()
        row = grid.rows[y - 1]
        selected = all(row.get(x - 1 + i) == ch for i, ch in enumerate("PROSE"))
        if frame.start() >= after and selected and not previously:
            return True
        previously = selected
    return False


def check_highlight_probe():
    cursor = b"\x1b[2;3H"
    pos, size = (3, 2), (5, 20)

    def probe(body):
        return selected_prose(BEGIN + cursor + body + END, 0, pos, size)

    # Ratatui's backend emits separate SetAttribute, SetColors and Print.
    assert probe(b"\x1b[7m\x1b[1m\x1b[38;2;7;0;12mPRO\x1b[48;5;0mSE")
    assert probe(b"\x1b[0;1;7;38;5;7mPROSE")
    assert not probe(b"\x1b[38;5;7mPROSE")
    assert not probe(b"\x1b[38;2;0;7;0mPROSE")
    assert not probe(b"\x1b[7mPRO\x1b[27mSE")
    assert not probe(b"\x1b[7mPROSE" + cursor + b"\x1b[mPROSE")
    assert not probe(b"\x1b[1;1H\x1b[7mPROSE")
    first = BEGIN + cursor + b"\x1b[7mPROSE" + END
    assert not selected_prose(first[:-1], 0, pos, size)
    assert not selected_prose(first + BEGIN + END, len(first), pos, size)


def seed(work):
    directory = work / ".sakana" / "sessions"
    directory.mkdir()
    session = "1777777777777-c0ffee01"
    # The recorded tool call is *only displayed*, never run. No credentials,
    # actual model requests, workspace commands or real user history needed.
    msgs = [
        dict(role="user", content="selection fixture"),
        dict(role="assistant", content="", tool_calls=[dict(id="saved", type="function",
             function=dict(name="bash", arguments=json.dumps({"command": "recorded-only"})))]),
        dict(role="tool", tool_call_id="saved", exit_code=0,
             content="exit code 0\nelapsed 0.0s\nSAVED-ONE\n    SAVED-TWO"),
        dict(role="assistant", content=PROSE),
    ]
    (directory / (session + ".jsonl")).write_text("".join(
        json.dumps(dict(type="message", ts=i + 1, **msg)) + "\n" for i, msg in enumerate(msgs)))
    return session


def exercise(binary):
    with fixture() as (server, work, env):
        # Remote clipboard route emits a write-only OSC 52; the private PTY
        # captures it rather than forwarding it to a terminal or pasteboard.
        env["SSH_TTY"] = "isolated-selection-fixture"
        with terminal(binary, work, env, 48, 45, ("resume", seed(work)), None) as ui:
            painted = ui.wait(lambda s: caret_has("Ask OMS")(s) and has(s, "SAVED-TWO") and
                              has(s, "After BOLD"), "resumed transcript and active composer")
            assert painted["type"] == "alternate"

            def drag(start, end, expected, *, highlight=False):
                target = point(ui, "PROSE") if highlight else None
                before = len(ui.wire)
                ui.key(mouse(0, start) + mouse(32, end))
                if highlight:
                    size = (ui.grid.height, ui.grid.width)
                    ui.wait(lambda _: selected_prose(ui.wire, before, target, size),
                            "selected PROSE before release")
                    assert COPY not in ui.wire[before:], "clipboard changed while button was down"
                ui.key(mouse(0, end, up=True) + mouse(0, end, up=True))
                # A later, acknowledged edit proves the terminal processed the
                # gesture (also on the failing baseline), without a sleep.
                ui.paste("ptymark")
                ui.wait(caret_has("ptymark"), "edit after release")
                sent = ui.wire[before:]
                assert sent.count(COPY) == 1 and copies(sent) == [expected], (
                    "release must copy selection exactly once", expected, copies(sent))
                ui.key(b"\x03")
                ui.wait(caret_has("Ask OMS"), "clear the draft for the next selection")

            drag(point(ui, "follows."), point(ui, "follows.", last=True), "follows.")
            drag(point(ui, "ink"), point(ui, "follows.", last=True),
                 "ink PROSE follows.", highlight=True)
            assert b"\x1b[?1002h" in ui.wire and b"\x1b[?1003h" not in ui.wire

            # Select across the code gutter and a real newline. The long
            # source line demonstrably wraps on screen but not in the payload.
            first, last = point(ui, "echo"), point(ui, "NEXT", last=True)
            assert first[1] < point(ui, "END")[1] < last[1]
            drag((1, first[1]), last, CODE + "\n    NEXT")
            drag(point(ui, "BOLD", last=True), point(ui, "NEXT"), "NEXT\n\nAfter BOLD")
            drag((1, point(ui, "SAVED-ONE")[1]), point(ui, "SAVED-TWO", last=True),
                 "SAVED-ONE\n    SAVED-TWO")

            ui.paste("leave 日本\nkeep END")
            ui.wait(caret_has("keep END"), "multiline draft")
            # Select backwards, ending on the trailing cell of the wide 日.
            x, y = point(ui, "leave 日本", last=True)
            drag(point(ui, "keep END", last=True), (x - 1, y), "日本\nkeep END")
            assert server.requests.empty(), "selection submitted an unexpected turn"

            mark = len(ui.wire)
            ui.quit()
            assert b"\x1b[?1002l" in ui.wire[mark:], "leaked drag capture on exit"


def local_clipboard(binary):
    """Exercise the local clipboard route with an isolated stand-in for its writer."""
    with fixture() as (server, work, env):
        home = Path(env["HOME"])
        helpers = home / "helpers"
        helpers.mkdir()
        # No real platform clipboard utility is on this child's PATH.
        for program in ("pbcopy", "wl-copy"):
            helper = helpers / program
            helper.write_text('#!/bin/sh\nprintf "BEGIN:" >> "$HOME/copy.log"\n'
                              '/bin/cat >> "$HOME/copy.log"\nprintf ":END\\n" >> "$HOME/copy.log"\n')
            helper.chmod(0o700)
        env["PATH"] = str(helpers)
        with terminal(binary, work, env, 72, 30, (), None) as ui:
            ui.wait(caret_has("Ask OMS"), "fresh default fullscreen composer")
            ui.paste("before LOCAL-WORD after")
            ui.wait(caret_has("before LOCAL-WORD after"), "draft before local selection")
            start, stop = point(ui, "LOCAL-WORD"), point(ui, "LOCAL-WORD", last=True)
            ui.key(mouse(0, start) + mouse(32, stop) + mouse(0, stop, up=True))
            ui.paste("localmark")
            ui.wait(caret_has("localmark"), "edit after local release")
            log = home / "copy.log"
            sent = log.read_bytes() if log.exists() else b""
            assert sent == b"BEGIN:LOCAL-WORD:END\n", ("local clipboard bytes", sent)
            assert COPY not in ui.wire and server.requests.empty()
            ui.key(b"\x03")
            ui.wait(caret_has("Ask OMS"), "clear local draft")
            ui.quit()


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(150)
    check_highlight_probe()
    binary = str(Path(sys.argv[1]).resolve())
    local_clipboard(binary)
    exercise(binary)
    print("PASS: fullscreen drag highlight and logical transcript, tool and composer copy on release")
