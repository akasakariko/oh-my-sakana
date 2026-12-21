"""Profile real OMS inline rendering & native scrollback in a disposable PTY."""
import argparse
import contextlib
import fcntl
from itertools import islice
import http.server
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import statistics
import struct
import subprocess
import tempfile
import termios
import threading
import time

from headless_tool_status import Fixture
from inline_grid import InlineGrid
from pty_cleanup import close_pty_child

BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"
ALT_ENTER, ALT_LEAVE = b"\x1b[?1049h", b"\x1b[?1049l"
GLOBAL_ERASE = (b"\x1b[2J", b"\x1b[3J")
SHELL_MARKER = b"PRE-OMS-SHELL-OUTPUT"
MOUSE_MODES = (b"\x1b[?1000h", b"\x1b[?1002h", b"\x1b[?1003h", b"\x1b[?1006h")
CHAT_FORBIDDEN = (ALT_ENTER, *MOUSE_MODES)
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
EDIT_TAGS = (b"-DIFF_REMOVED", b"+DIFF_ADDED")
DRAFT_VIEW = re.compile(rb" Draft ([1-9][0-9]*)/([1-9][0-9]*) ")
PTY_COLUMNS = 110
RESIZE_COLUMNS = 96


def rgb_background(sgr):
    # Each SGR replaces the style. Skip complete foreground color tuples so
    # a foreground RGB component cannot be mistaken for a background code.
    fields = iter(sgr[2:-1].split(b";"))
    for code in fields:
        if code not in (b"38", b"48"):
            continue
        mode = next(fields, None)
        if mode == b"2":
            rgb = tuple(islice(fields, 3))
            if code == b"48" and len(rgb) == 3:
                return tuple(map(int, rgb))
        elif mode == b"5":
            next(fields, None)
    return None


def painted_edit_rows(frame, width):
    bodies = [tag[1:] for tag in EDIT_TAGS]
    if not any(body in frame for body in bodies):
        return
    for segment in frame.split(b"\r\n"):
        row = segment.rsplit(b"\r", 1)[-1]
        if not any(body in row for body in bodies):
            continue
        text, fills = bytearray(), set()
        at, bg = 0, None
        for csi in CSI.finditer(row):
            if csi.start() > at:
                text.extend(row[at:csi.start()])
                fills.add(bg)
            if csi[0].endswith(b"m"):
                bg = rgb_background(csi[0])
            at = csi.end()
        if at < len(row):
            text.extend(row[at:])
            fills.add(bg)
        # The fixture's rail and code are single-column glyphs. Require the
        # marker and code plus every trailing cell to share the row color.
        if len(text.decode()) != width or not text.endswith(b" ") or len(fills) != 1:
            continue
        fill = fills.pop()
        if fill is not None:
            for tag in EDIT_TAGS:
                if tag in text:
                    yield tag, fill


def corpus(start, end):
    return "\n\n".join(
        f"### Section {i:04d}\n\nRead **文件 {i}** · `src/example.rs`\n\n"
        f"```diff\n-old value {i}\n+新しい値 {i}\n```" for i in range(start, end)
    )


class ScrollFixture(Fixture):
    def do_POST(self):
        assert self.path == "/responses"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        outputs = {i.get("call_id") for i in body["input"] if i.get("type") == "function_call_output"}

        def call(name, args, call_id):
            return {"type": "response.output_item.done", "output_index": 1, "item": {
                "type": "function_call", "name": name, "call_id": call_id, "arguments": json.dumps(args)
            }}

        if "edit" in outputs:
            events = [{"type": "response.output_text.delta", "delta": corpus(474, 480) + "\n\nEND-OF-SCROLL-FIXTURE"}]
        elif "read" in outputs:
            events = [call("edit_file", {"file_path": "note.txt", "old_string": "DIFF_REMOVED",
                                         "new_string": "DIFF_ADDED"}, "edit")]
        else:
            # Put real tool cards in the transcript before the final sections.
            events = [{"type": "response.output_text.delta", "delta": corpus(0, 474)},
                      call("read_file", {"path": "note.txt"}, "read")]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                                for e in events).encode())


class Frames:
    def __init__(self, fd):
        self.fd = fd
        self.buffer = bytearray()
        self.raw = bytearray()
        self.arrived = 0
        self.width = PTY_COLUMNS
        self.diff_backgrounds = {}

    def until(self, predicate, timeout=15, *, raw_frame=False):
        seen = []
        until = time.monotonic() + timeout
        while True:
            end = self.buffer.find(END)
            if end < 0:
                left = until - time.monotonic()
                if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                    raise AssertionError(f"missing expected frame after {len(seen)} frames")
                chunk = os.read(self.fd, 65536)
                if not chunk:
                    raise AssertionError("unexpected PTY EOF")
                self.arrived = time.perf_counter_ns()
                self.raw.extend(chunk)
                self.buffer.extend(chunk)
                continue
            start = self.buffer.find(BEGIN, 0, end)
            frame = bytes(self.buffer[start:end + len(END)]) if start >= 0 else b""
            del self.buffer[:end + len(END)]
            if frame:
                seen.append((self.arrived, len(frame)))
                if len(self.diff_backgrounds) < len(EDIT_TAGS):
                    self.diff_backgrounds.update(painted_edit_rows(frame, self.width))
                plain = CSI.sub(b"", frame)
                if predicate(frame if raw_frame else plain):
                    return seen

    def send(self, data):
        start = time.perf_counter_ns()
        os.write(self.fd, data)
        return start

    def resize(self, rows, cols):
        self.width = cols
        start = time.perf_counter_ns()
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        return start


@contextlib.contextmanager
def cli(binary, root, port):
    work, home = root / "work", root / "home"
    (work / ".sakana").mkdir(parents=True)
    home.mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (work / "note.txt").write_text("DIFF_REMOVED\ntool output: " + "0123456789 中文\n" * 200)
    (home / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "base_url": f"http://127.0.0.1:{port}", "reasoning_efforts": ["low"]
    }]}))
    (home / "config.toml").write_text('[runtime.tool_activation.modules]\n"@std/edit-file" = true\n')
    env = dict(HOME=str(home), SAKANA_HOME=str(home), PATH=os.defpath,
               SAKANA_THEME="dark", SAKANA_PROVIDER="fixture", SAKANA_MODEL="local",
               TERM="xterm-256color", COLORTERM="truecolor", NO_PROXY="127.0.0.1")
    # Measure a completed transcript, not a race with streaming/turn shutdown.
    # A real tool result and assistant message are persisted and replayed.
    seed = subprocess.run([binary, "--no-web-search", "exec", "--json", "scroll fixture"],
                          cwd=work, env=env, capture_output=True, timeout=120, check=True)
    events = [json.loads(line) for line in seed.stdout.splitlines()]
    assert events[-1]["type"] == "turn.completed" and any(
        e.get("item", {}).get("type") == "command_execution"
        and "tool output:" in e["item"].get("aggregated_output", "") for e in events
    ), "fixture did not exercise the read tool"
    assert "DIFF_ADDED" in (work / "note.txt").read_text(), "edit fixture did not succeed"
    launched = time.perf_counter_ns()
    pid, fd = pty.fork()
    if not pid:
        os.chdir(work)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 36, PTY_COLUMNS, 0, 0))
        os.write(1, SHELL_MARKER + b"\n")  # previous command on this same PTY
        os.execve(binary, [binary, "--classic", "--no-web-search", "resume", "--last"], env)
    try:
        yield Frames(fd), launched
    finally:
        close_pty_child(pid, fd)


def ms(v):
    return round(v / 1_000_000, 3)


def percentiles(values):
    values = sorted(values)
    return [statistics.median(values), values[math.ceil(len(values) * .95) - 1]]


def assert_absent(stream, forbidden, label):
    for seq in forbidden:
        assert seq not in stream, f"unexpected escape {seq!r} during {label}"


def exercise(frames, launched):
    ready = frames.until(lambda plain: b"END-OF-SCROLL-FIXTURE" in plain, 120)
    resume_ms = ms(ready[-1][0] - launched)
    resume_bytes = len(frames.raw)
    assert_absent(frames.raw, CHAT_FORBIDDEN, "inline chat resume")

    removed = frames.diff_backgrounds.get(b"-DIFF_REMOVED")
    added = frames.diff_backgrounds.get(b"+DIFF_ADDED")
    assert (removed and removed[0] > max(removed[1], removed[2])
            and added and added[1] > max(added[0], added[2])), (
        f"missing full-width red removal or green addition: {frames.diff_backgrounds!r}"
    )

    # Isolated typing updates only the live tail, never re-flushing scrollback.
    draft = bytearray("Ω".encode())
    frames.send(bytes(draft))
    frames.until(lambda plain: bytes(draft) in plain)
    laps, frame_sizes = [], []
    for i in range(30):
        ch = bytes([ord("a") + (i % 26)])
        draft.extend(ch)
        expected = bytes(draft)
        start = frames.send(ch)
        seq = frames.until(lambda plain, target=expected: target in plain)
        laps.append(seq[-1][0] - start)
        frame_sizes.append(seq[-1][1])
    assert_absent(frames.raw, CHAT_FORBIDDEN, "inline chat typing")

    # Replay actual OMS bytes on a VT grid with saved lines. The previous
    # shell command AND the start of the long transcript are already off-screen.
    grids = [InlineGrid(36, PTY_COLUMNS, keep_history=True) for _ in range(2)]
    for grid in grids:
        grid.feed(frames.raw)
        for mark in (SHELL_MARKER.decode(), "Section 0000"):
            assert sum(mark in line for line in grid.history) == 1, f"missing pre-resize {mark}"
    initial_history = grids[0].history.copy()
    resize_measurement = None
    for width in (RESIZE_COLUMNS, 56, PTY_COLUMNS):
        before_resize = len(frames.raw)
        resize_start = frames.resize(36, width)
        reflow = frames.until(lambda plain: bytes(draft) in plain, 30)
        output = frames.raw[before_resize:]
        if width == RESIZE_COLUMNS:
            resize_measurement = (ms(reflow[-1][0] - resize_start), len(output))
        assert_absent(output, (*CHAT_FORBIDDEN, *GLOBAL_ERASE), "inline resize")
        assert b"END-OF-SCROLL-FIXTURE" not in output and b"Section " not in output, (
            "committed history must not be re-emitted on resize"
        )
        for grid, rewrap in zip(grids, (False, True)):
            grid.resize_columns(width, rewrap=rewrap)
            grid.feed(output)
            assert grid.history[:len(initial_history)] == initial_history, "native history changed"
            assert grid.cursor_visible and draft.decode() in grid.lines()[grid.r]
            assert grid.c == len(draft.decode()) + 2, "hardware caret was not at the insertion cell"
            assert sum(draft.decode() in line for line in grid.lines()) == 1

    reflow_ms, reflow_bytes = resize_measurement

    def input_frame(keys, *, visible=None, move=False):
        pos = len(frames.raw)
        frames.send(keys)
        if move:
            frames.until(lambda frame: b"\x1b[?25h" in frame, raw_frame=True)
        else:
            frames.until(lambda plain: visible in plain)
        for grid in grids:
            grid.feed(frames.raw[pos:])

    def expect_after_wide_char(grid, marker):
        row = grid.rows[grid.r]
        matches = [x for x, ch in row.items() if ch == marker]
        assert grid.cursor_visible and len(matches) == 1, (
            f"hardware cursor was not on the live {marker!r} line: {grid.lines()[grid.r]!r}"
        )
        assert grid.c == matches[0] + 2, "wide CJK glyph did not advance the native caret two cells"

    input_frame(b"\x7f" * len(draft.decode()), visible=b"Ask OMS")
    input_frame("Test入力".encode(), visible="Test入力".encode())
    for grid in grids:
        assert grid.c == 10
        expect_after_wide_char(grid, "力")
    input_frame(b"\x1b[D", move=True)
    for grid in grids:
        assert grid.cursor_visible and grid.c == 8 and grid.rows[grid.r][8] == "力"
    input_frame(b"\x1b[C", move=True)
    input_frame(b"\x7f" * len("Test入力"), visible=b"Ask OMS")

    long_draft = "QAUNSENT" * 39 + "QAEND甲乙丙"
    assert len(long_draft) == 320
    input_frame(long_draft.encode(), visible="丙".encode())
    for grid in grids:
        expect_after_wide_char(grid, "丙")
    pos = len(frames.raw)
    frames.resize(36, 32)

    def resized_draft(plain):
        if "丙".encode() not in plain:
            return False
        view = DRAFT_VIEW.search(plain)
        if view is None:
            return b"QAUN" in plain  # Expanded editor: both ends paint together.
        return view[1] == view[2]  # Compact editor: the last wrapped row owns the caret.

    frames.until(resized_draft)
    output = frames.raw[pos:]
    assert_absent(output, (*CHAT_FORBIDDEN, *GLOBAL_ERASE), "long draft resize")
    for grid, rewrap in zip(grids, (False, True)):
        grid.resize_columns(32, rewrap=rewrap)
        grid.feed(output)
        expect_after_wide_char(grid, "丙")

    view = DRAFT_VIEW.search(CSI.sub(b"", output))
    if view is not None:
        # Compact layout does not paint all the wrapped rows at once. Visit
        # every row with the real editor and reconstruct the draft from the
        # live caret's row on both grids, not from the wire's title alone.
        total = int(view[2])
        assert 1 < total <= len(long_draft)
        assert int(view[1]) == total
        rows = []
        caret_rows = [grid.r for grid in grids]
        start = len(frames.raw)
        for i in range(1, total + 1):
            keys = b"\x01" if i == 1 else b"\x1b[B"  # Ctrl+A, then Down.
            input_frame(keys, visible=f" Draft {i}/{total} ".encode())
            texts = []
            for grid, caret_row in zip(grids, caret_rows):
                assert grid.cursor_visible and (grid.r, grid.c) == (caret_row, 2)
                text = grid.lines()[grid.r]
                if i == 1:
                    assert text.startswith("› ")
                    text = text.removeprefix("› ")
                texts.append(text)
            assert texts[0] == texts[1], "narrow draft differs between terminal models"
            rows.append(texts[0])
        assert "".join(rows).encode() == long_draft.encode(), "wrapped draft bytes changed"

        input_frame(b"\x05", move=True)  # Ctrl+E returns to the final wide glyph.
        for grid in grids:
            expect_after_wide_char(grid, "丙")
        assert_absent(frames.raw[start:], (*CHAT_FORBIDDEN, *GLOBAL_ERASE), "compact draft navigation")
    input_frame(b"\x7f" * len(long_draft), visible=b"Ask OMS")
    for grid in grids:
        lines = grid.history + grid.lines()
        assert not any("QAUN" in line or "丙" in line for line in lines), (
            "old unsent draft survived deletion after resize"
        )
        assert grid.history[:len(initial_history)] == initial_history
        assert sum("END-OF-SCROLL-FIXTURE" in line for line in lines) == 1, (
            "resize erased recent visible history"
        )
        assert grid.cursor_visible and grid.c == 2 and "Ask OMS" in grid.lines()[grid.r]
    pos = len(frames.raw)
    frames.resize(36, PTY_COLUMNS)
    frames.until(lambda plain: b"Ask OMS" in plain)
    for grid, rewrap in zip(grids, (False, True)):
        grid.resize_columns(PTY_COLUMNS, rewrap=rewrap)
        grid.feed(frames.raw[pos:])
    input_frame(bytes(draft), visible=bytes(draft))

    # Ctrl+O temporarily borrows the alternate screen (still with no mouse capture),
    # then Escape returns cleanly to the inline main-screen tail.
    before_alt = len(frames.raw)
    alt_start = frames.send(b"\x0f")
    frames.until(lambda plain: b"Toolcalls" in b"".join(plain.split()))
    assert ALT_ENTER in frames.raw[before_alt:], "Ctrl+O did not enter alternate screen"
    frames.send(b"\x1b")
    returned = frames.until(lambda plain, target=bytes(draft): target in plain)
    ctrl_o_ms = ms(returned[-1][0] - alt_start)
    assert ALT_LEAVE in frames.raw[before_alt:], "closing Ctrl+O did not leave alternate screen"
    assert_absent(frames.raw, MOUSE_MODES, "entire session including Ctrl+O")

    return dict(
        resume_to_ready_ms=resume_ms,
        resume_bytes=resume_bytes,
        typing_input_to_draw_ms=[ms(x) for x in percentiles(laps)],
        typing_bytes_per_frame=percentiles(frame_sizes),
        resize_reflow_ms=reflow_ms,
        resize_reflow_bytes=reflow_bytes,
        ctrl_o_roundtrip_ms=ctrl_o_ms,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda x: str(Path(x).resolve()))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), ScrollFixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with cli(args.binary, Path(tmp), server.server_port) as (f, launched):
                print(json.dumps(exercise(f, launched), indent=2))
        finally:
            server.shutdown()
