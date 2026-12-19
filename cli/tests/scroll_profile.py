"""Profile real OMS scrolling in a disposable PTY; no real model or terminal GUI."""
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
import signal
import statistics
import struct
import subprocess
import tempfile
import termios
import threading
import time

from headless_tool_status import Fixture

BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"
UP, DOWN = b"\x1b[<64;8;5M", b"\x1b[<65;8;5M"
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PAINTED_ROW = re.compile(rb"\x1b\[[0-9]+;1H\x1b\[2K")
EDIT_TAGS = (b"-DIFF_REMOVED", b"+DIFF_ADDED")
PTY_COLUMNS = 110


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


def painted_edit_rows(frame):
    bodies = [tag[1:] for tag in EDIT_TAGS]
    if not any(body in frame for body in bodies):
        return
    for row in PAINTED_ROW.split(frame)[1:]:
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
        if len(text.decode()) != PTY_COLUMNS or not text.endswith(b" ") or len(fills) != 1:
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
            # The last few sections are separated by real tool cards, so
            # both traversal distances actually paint the colored edit.
            events = [{"type": "response.output_text.delta", "delta": corpus(0, 474)},
                      call("read_file", {"path": "note.txt"}, "read")]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                                for e in events).encode())


class Frames:
    def __init__(self, fd):
        self.fd = fd
        self.buffer = bytearray()
        self.arrived = 0
        self.diff_backgrounds = {}

    def until(self, predicate, timeout=15):
        seen = []
        last_hint = None
        until = time.monotonic() + timeout
        while True:
            end = self.buffer.find(END)
            if end < 0:
                left = until - time.monotonic()
                if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                    raise AssertionError(f"missing expected frame after {len(seen)} frames; last offset: {last_hint}")
                chunk = os.read(self.fd, 65536)
                if not chunk:
                    raise AssertionError("unexpected PTY EOF")
                self.arrived = time.perf_counter_ns()
                self.buffer.extend(chunk)
                continue
            start = self.buffer.find(BEGIN, 0, end)
            frame = bytes(self.buffer[start:end + len(END)]) if start >= 0 else b""
            del self.buffer[:end + len(END)]
            if frame:
                seen.append((self.arrived, len(frame)))
                if len(self.diff_backgrounds) < len(EDIT_TAGS):
                    self.diff_backgrounds.update(painted_edit_rows(frame))
                plain = CSI.sub(b"", frame)
                hints = re.findall(rb"([0-9]+) below", plain)
                if hints:
                    last_hint = hints[-1]
                if predicate(plain):
                    return seen

    def send(self, data):
        start = time.perf_counter_ns()
        os.write(self.fd, data)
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
    pid, fd = pty.fork()
    if not pid:
        os.chdir(work)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 36, PTY_COLUMNS, 0, 0))
        os.execve(binary, [binary, "--no-web-search", "resume", "--last"], env)
    try:
        yield Frames(fd)
    finally:
        os.kill(pid, signal.SIGTERM)
        os.waitpid(pid, 0)
        os.close(fd)


def ms(v):
    return round(v / 1_000_000, 3)


def percentiles(values):
    values = sorted(values)
    return [statistics.median(values), values[math.ceil(len(values) * .95) - 1]]


def exercise(frames, step):
    frames.until(lambda plain: b"END-OF-SCROLL-FIXTURE" in plain, 120)

    def below(n):
        return lambda plain: re.search(rb"(?<![0-9])" + str(n).encode() + rb" below", plain)

    # Isolated gestures: each sample starts after the previous paint.
    laps, frame_sizes = [], []
    for i in range(1, 31):
        start = frames.send(UP)
        seq = frames.until(below(i * step))
        laps.append(seq[-1][0] - start)
        frame_sizes.append(seq[-1][1])
    pos = 30 * step
    # One second of sustained high-resolution wheel input (120 reports/s).
    # The writer does not wait for a draw. Handles coalesced reports; do not
    # treat the child's output as proof a GUI compositor presented the frame.
    count, sent, ack = 120, [], []
    def paced_input():
        deadline = time.perf_counter()
        for _ in range(count):
            time.sleep(max(0., deadline - time.perf_counter()))
            sent.append(time.perf_counter_ns())
            os.write(frames.fd, UP)
            deadline += 1 / 120

    writer = threading.Thread(target=paced_input)
    writer.start()
    def reached(plain):
        hints = re.findall(rb"([0-9]+) below", plain)
        if hints:
            n = int(hints[-1])
            if pos < n <= pos + count * step:
                ack.extend([frames.arrived] * ((n - pos) // step - len(ack)))
        return len(ack) == count

    try:
        steady = frames.until(reached)
    finally:
        writer.join()
    steady_latency = [a - t for a, t in zip(ack, sent)]
    steady_intervals = [b[0] - a[0] for a, b in zip(steady, steady[1:])]
    pos += count * step
    # A burst, abrupt reversal and a typed key follow the same queue. Check
    # exact final distance in *each direction*, not just a zero-net total.
    def bursts(start_row, *, equal_distance=False):
        elapsed, sizes, gaps, row = [], [], [], start_row
        for amount, direction in [(48, 1), (24, -1), (36, 1), (48, -1)]:
            # Same reports compares identical input; matching rows
            # isolates batching from the change to the per-report distance.
            reports = amount // step if equal_distance else amount
            start = frames.send((UP if direction == 1 else DOWN) * reports)
            row += reports * direction * step
            seq = frames.until(below(row))
            elapsed.append(ms(seq[-1][0] - start))
            sizes.extend(n for _, n in seq)
            gaps.extend(b[0] - a[0] for a, b in zip(seq, seq[1:]))
        return row, elapsed, sizes, gaps

    pos, burst, all_frames, gaps = bursts(pos)
    draft = "Ω".encode()  # unique to the input field, never in the fixture
    start = frames.send(UP * 35 + DOWN * 30 + draft)
    last_offset, saw_peak = pos, False
    def reversed_then_key(plain):
        nonlocal last_offset, saw_peak
        for n in re.findall(rb"([0-9]+) below", plain):
            last_offset = int(n)
            saw_peak |= last_offset == pos + 35 * step
        if draft in plain:
            assert saw_peak and last_offset == pos + 5 * step, (
                "key overtook the reversal or final scroll position was lost", saw_peak, last_offset
            )
            return True
        return False

    seq = frames.until(reversed_then_key)
    key_ms = ms(seq[-1][0] - start)
    # Ctrl+End with a nonempty draft returns to the actual latest row.
    frames.send(b"\x1b[1;5F")
    frames.until(lambda plain: b"END-OF-SCROLL-FIXTURE" in plain)
    frames.send(b"!")
    frames.until(lambda plain: draft + b"!" in plain)
    _, _, equal_sizes, _ = bursts(0, equal_distance=True)
    removed = frames.diff_backgrounds.get(b"-DIFF_REMOVED")
    added = frames.diff_backgrounds.get(b"+DIFF_ADDED")
    assert (removed and removed[0] > max(removed[1], removed[2])
            and added and added[1] > max(added[0], added[2])), (
        f"missing full-width red removal or green addition: {frames.diff_backgrounds!r}"
    )
    return dict(isolated_input_to_draw_ms=[ms(x) for x in percentiles(laps)],
                isolated_bytes_per_frame=percentiles(frame_sizes),
                sustained_input_to_draw_ms=[ms(x) for x in percentiles(steady_latency)],
                sustained_frame_interval_ms=[ms(x) for x in percentiles(steady_intervals)] if steady_intervals else [],
                sustained_bytes_per_frame=percentiles([n for _, n in steady]),
                sustained_frames=len(steady), burst_total_ms=burst,
                burst_frames=len(all_frames), burst_bytes=sum(all_frames),
                burst_bytes_per_frame=percentiles(all_frames),
                burst_frame_interval_ms=[ms(x) for x in percentiles(gaps)] if gaps else [],
                reversal_through_key_ms=key_ms, equal_distance_frames=len(equal_sizes),
                equal_distance_bytes=sum(equal_sizes))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda x: str(Path(x).resolve()))
    parser.add_argument("--step", type=int, choices=(1, 3), default=1, help="expected transcript rows per wheel report (older OMS: 3)")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), ScrollFixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with cli(args.binary, Path(tmp), server.server_port) as f:
                print(json.dumps(exercise(f, args.step), indent=2))
        finally:
            server.shutdown()
