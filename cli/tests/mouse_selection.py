"""Exercise fullscreen selection in an isolated PTY. No real clipboard or model."""
import base64
import json
from pathlib import Path
import re
import signal
import sys
import os
import time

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


def configure_private_route(env, route):
    # No actual display/socket or clipboard tool is used; these names only
    # select a private helper (or OSC to the isolated PTY).
    for name in ("SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION", "WAYLAND_DISPLAY",
                 "WAYLAND_SOCKET", "DISPLAY"):
        env.pop(name, None)
    if route == "wayland":
        env["WAYLAND_DISPLAY"] = "oms-private-fixture"
    elif route == "x11":
        env["DISPLAY"] = ":9876"


def local_clipboard(binary, route):
    """Exercise the local clipboard route with an isolated stand-in for its writer."""
    with fixture() as (server, work, env):
        home = Path(env["HOME"])
        helpers = home / "helpers"
        helpers.mkdir()
        # No real platform clipboard utility is on this child's PATH.
        for program in ("pbcopy", "wl-copy", "xclip"):
            helper = helpers / program
            helper.write_text('#!/bin/sh\n'
                              'printf "%s" "${0##*/}" > "$HOME/helper-name"\n'
                              'printf "BEGIN:" >> "$HOME/copy.log"\n'
                              '/bin/cat >> "$HOME/copy.log"\nprintf ":END\\n" >> "$HOME/copy.log"\n')
            helper.chmod(0o700)
        env["PATH"] = str(helpers)
        configure_private_route(env, route)
        with terminal(binary, work, env, 72, 30, (), None) as ui:
            ui.wait(caret_has("Ask OMS"), "fresh default fullscreen composer")
            ui.paste("before LOCAL-WORD after")
            ui.wait(caret_has("before LOCAL-WORD after"), "draft before local selection")
            start, stop = point(ui, "LOCAL-WORD"), point(ui, "LOCAL-WORD", last=True)
            ui.key(mouse(0, start) + mouse(32, stop) + mouse(0, stop, up=True))
            ui.paste("localmark")
            ui.wait(caret_has("localmark"), "edit after local release")
            log = home / "copy.log"
            if route == "none":
                assert not log.exists() and not (home / "helper-name").exists()
                assert copies(ui.wire) == ["LOCAL-WORD"], "no-desktop route must use OSC"
            else:
                wait_file(log, 3, suffix=":END\n")
                sent = log.read_bytes()
                expected = "pbcopy" if sys.platform == "darwin" else ("wl-copy" if route == "wayland" else "xclip")
                assert (home / "helper-name").read_text() == expected
                assert sent == b"BEGIN:LOCAL-WORD:END\n", ("local clipboard bytes", sent)
                assert COPY not in ui.wire
            assert server.requests.empty()
            ui.key(b"\x03")
            ui.wait(caret_has("Ask OMS"), "clear local draft")
            ui.quit()


def stalled_helper(binary, handoff):
    """A real PTY and a private, deliberately stalled helper/editor shim."""
    with fixture() as (server, work, env):
        home = Path(env["HOME"])
        helpers = home / "helpers"
        helpers.mkdir()
        # OMS runs the configured editor through "sh" on Unix. Expose
        # only that shell, not the host's clipboard tools.
        (helpers / "sh").symlink_to("/bin/sh")
        pid_file = home / "helper.pid"
        for program in ("pbcopy", "wl-copy"):
            helper = helpers / program
            # No descendants or clipboard operations. The same PID stays
            # alive until the owner kills/reaps it.
            helper.write_text('#!/bin/sh\nprintf "%s\\n" "$$" > "$HOME/helper.pid"\n'
                              'while :; do :; done\n')
            helper.chmod(0o700)
        editor = helpers / "synthetic-editor"
        editor.write_text('#!/bin/sh\nIFS= read -r pid < "$HOME/helper.pid"\n'
                          'if kill -0 "$pid" 2>/dev/null; then\n'
                          '  printf "alive" > "$HOME/editor-state"\n'
                          'else\n  printf "reaped" > "$HOME/editor-state"\nfi\n')
        editor.chmod(0o700)
        env["PATH"] = str(helpers)
        env["EDITOR"] = env["VISUAL"] = str(editor)
        configure_private_route(env, "wayland")
        with terminal(binary, work, env, 72, 30, (), None) as ui:
            ui.wait(caret_has("Ask OMS"), "fresh fullscreen composer")
            ui.paste("PRIVATE-SYNTHETIC")
            ui.wait(caret_has("PRIVATE-SYNTHETIC"), "draft before stalled selection")
            start, stop = point(ui, "PRIVATE-SYNTHETIC"), point(ui, "PRIVATE-SYNTHETIC", last=True)
            before = len(ui.wire)
            try:
                started = time.monotonic()
                ui.key(mouse(0, start) + mouse(32, stop) + mouse(0, stop, up=True))
                pid = int(wait_file(pid_file, 1))
                ui.paste("responsive")
                ui.wait(caret_has("responsive"), "edit while helper is alive")
                os.kill(pid, 0)
                assert time.monotonic() - started < 2, "ordinary UI stalled until timeout"
                if handoff == "editor":
                    ui.key(b"\x07")  # Ctrl+G, explicitly isolated editor
                    state = home / "editor-state"
                    assert wait_file(state, 3) == "reaped", "helper survived terminal handoff"
                    ui.wait(caret_has("responsive"), "composer returned after synthetic editor")
                elif handoff == "picker":
                    ui.key(b"\x0c")  # Ctrl+L, stop at the first menu
                    ui.wait(lambda state: has(state, "Sign in to OMS"), "login picker reached")
                    assert _reaped(pid), "helper survived picker handoff"
                    ui.key(b"\x1b")
                    ui.wait(caret_has("responsive"), "composer returned after picker cancellation")
                else:
                    ui.wait(lambda _: _reaped(pid), "owned timeout kills and reaps helper")
                assert _reaped(pid)
                assert COPY not in ui.wire[before:], "unexpected OSC replay after spawn"
                assert server.requests.empty(), "fixture submitted a model request"
                ui.key(b"\x03")
                ui.wait(caret_has("Ask OMS"), "clear stalled fixture draft")
                ui.quit()
            finally:
                if pid_file.exists():
                    pid = int(pid_file.read_text())
                    if not _reaped(pid):
                        os.kill(pid, signal.SIGKILL)


def wait_file(path, seconds, suffix=None):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if path.exists():
            value = path.read_text()
            if value and (suffix is None or value.endswith(suffix)):
                return value
        time.sleep(.01)
    raise AssertionError(("private shim did not report", path.name))


def _reaped(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(150)
    check_highlight_probe()
    binary = str(Path(sys.argv[1]).resolve())
    local_clipboard(binary, route="wayland")
    if sys.platform.startswith("linux"):
        local_clipboard(binary, route="x11")
        local_clipboard(binary, route="none")
    stalled_helper(binary, handoff=None)
    stalled_helper(binary, handoff="editor")
    stalled_helper(binary, handoff="picker")
    exercise(binary)
    print("PASS: fullscreen drag highlight and logical transcript, tool and composer copy on release")
