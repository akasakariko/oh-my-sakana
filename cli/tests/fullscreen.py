"""Run real fullscreen and classic OMS PTYs with a disposable Responses provider.

Run with Python 3 and a built OMS. An installed @xterm/headless module may
optionally be supplied for an independent replay of the same PTY bytes.
"""
import argparse
import base64
import contextlib
import errno
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import fcntl
import json
import os
from pathlib import Path
import pty
import queue
import re
import select
import signal
import struct
import sys
import subprocess
import tempfile
import termios
import threading
import time

from classic_layout import Session as ClassicSession
from inline_grid import InlineGrid
from pty_cleanup import close_pty_child

SYNC_END = b"\x1b[?2026l"
ALT_ENTER, ALT_LEAVE = b"\x1b[?1049h", b"\x1b[?1049l"
PAGE_UP, PAGE_DOWN, LIVE_END = b"\x1b[5~", b"\x1b[6~", b"\x1b[1;5F"
WHEEL_UP, WHEEL_DOWN = b"\x1b[<64;3;4M", b"\x1b[<65;3;4M"
SHELL = [f"PRE-OMS-SHELL-{i:02}" for i in range(38)]
EARLY, LATE = "stream-080", "stream-120"
PROMPT, DRAFT = "stream a fixture", "unsent draft"
MARKDOWN_PROMPT = "stream a markdown link list"
PRIOR = {"first earlier prompt": "first earlier answer",
         "second earlier prompt": "second earlier answer"}


def corpus(start, stop):
    return "\n\n".join(f"stream-{i:03}" for i in range(start, stop))


class Responses(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        try:
            self.wfile.write(b'{"data":[{"id":"local"}]}')
        except (BrokenPipeError, ConnectionResetError):
            pass  # A rapid exit can cancel the asynchronous catalog request.

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.put(request)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(kind, **fields):
            payload = json.dumps(dict(type=kind, **fields))
            self.wfile.write(f"data: {payload}\n\n".encode())
            self.wfile.flush()

        try:
            prompt = list(user_prompts(request))[-1]
            output_tokens = 0
            if prompt == PROMPT:
                output_tokens = 311
                send("response.output_text.delta", delta=corpus(1, 81) + "\n\n")
                if not self.server.release_tail.wait(75):
                    return
                send("response.output_text.delta", delta=corpus(81, 121))
            elif prompt == MARKDOWN_PROMPT:
                # The raw in-progress list takes more rows than its settled
                # Markdown: long link destinations disappear after rendering.
                entries = "\n".join(
                    f"- [item {i:03}](https://example.test/doc/{'a' * 45}/{i:03})"
                    for i in range(80)
                )
                send("response.output_text.delta", delta=entries)
                if not self.server.release_tail.wait(75):
                    return
                send("response.output_text.delta", delta="\n\nDone.")
            else:
                send("response.output_text.delta", delta=self.server.replies.get(prompt, "piped-reply"))
            send("response.completed", response={
                "usage": {"input_tokens": 37, "output_tokens": output_tokens, "total_tokens": 37 + output_tokens},
            })
        except (BrokenPipeError, ConnectionResetError):
            # If an assertion fails, cleanup may close a waiting fixture stream.
            pass


def user_prompts(request):
    for message in request["input"]:
        if message.get("role") != "user":
            continue
        content = message["content"]
        if isinstance(content, list):
            content = "".join(part.get("text", "") for part in content)
        yield content


def setup(root, server):
    work, cfg = root / "work", root / "cfg"
    (work / ".sakana").mkdir(parents=True)
    cfg.mkdir()
    (work / ".sakana" / "config.toml").write_text(
        "[runtime.middleware_activation]\nenabled = false\n"
    )
    (cfg / "config.toml").write_text("[runtime.client]\nweb_search = false\n")
    url = f"http://127.0.0.1:{server.server_port}"
    (cfg / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "reasoning_efforts": ["low"], "base_url": url,
    }]}))
    # A release-stamped binary's startup update requests cannot leave loopback:
    # this HTTP handler cannot forward a CONNECT and serves the fixture only.
    env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color",
               SAKANA_HOME=str(cfg), SAKANA_MODEL="local", SAKANA_PROVIDER="fixture",
               SAKANA_THEME="dark", NO_PROXY="127.0.0.1",
               HTTPS_PROXY=url, HTTP_PROXY=url, ALL_PROXY=url)
    # The test runner owns LLVM's output location. Without forwarding it,
    # instrumented OMS children use default_*.profraw in the synthetic
    # project, losing their coverage and polluting Git staging fixtures.
    # Do not inherit the rest of the host environment; retain only this
    # explicit test instrumentation setting, anchored before changing cwd.
    profile = os.environ.get("LLVM_PROFILE_FILE")
    if profile is not None:
        if not profile:
            raise ValueError("LLVM_PROFILE_FILE must name a coverage output file")
        output = Path(profile).absolute()
        # The collector supplies a real directory and a filename pattern
        # (for example %p-%m.profraw). LLVM must not expand a directory token
        # relative to the child's disposable HOME/workspace.
        parent = output.parent.resolve()
        if "%" in str(output.parent) or "%" in str(parent):
            raise ValueError("LLVM_PROFILE_FILE needs an explicit coverage directory")
        # Keep the supported cargo-llvm-cov filename tokens exactly. Other
        # substitutions (including %t when TMPDIR is absent) or two merge
        # specifiers can make LLVM fall back to a file inside the workspace.
        tokens = r"%p|%[1-9]?m"
        substitutions = re.findall(tokens, output.name)
        if "%" in re.sub(tokens, "", output.name) or sum(t.endswith("m") for t in substitutions) > 1:
            raise ValueError("LLVM_PROFILE_FILE filename permits only literal text, %p, and one %m or %1m..%9m")
        output = parent / output.name
        if output.resolve().is_relative_to(root.resolve()):
            raise ValueError("LLVM_PROFILE_FILE must stay outside the fixture")
        env["LLVM_PROFILE_FILE"] = str(output)
    return work, env


@contextlib.contextmanager
def fixture(*, replies=None, handler=Responses):
    with tempfile.TemporaryDirectory() as home, ThreadingHTTPServer(
        ("127.0.0.1", 0), handler
    ) as server:
        server.requests, server.release_tail = queue.Queue(), threading.Event()
        server.replies = PRIOR if replies is None else PRIOR | replies
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server, *setup(Path(home), server)
        finally:
            server.release_tail.set()
            server.shutdown()
            worker.join()


class Screen:
    """Track native primary/alternate buffers and synchronized paint boundaries."""

    def __init__(self, fd, columns, rows, emulator):
        self.fd = fd
        self.grid = InlineGrid(rows, columns, keep_history=True)
        self.pending, self.wire = bytearray(), bytearray()
        self.eof = False
        self.term = None
        if emulator is not None:
            self.term = subprocess.Popen(
                ["node", str(Path(__file__).with_name("classic_layout.cjs")), emulator,
                 str(columns), str(rows)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            )

    def parse(self, frame):
        if self.term is not None:
            return ClassicSession.exchange(self.term, bytes=base64.b64encode(frame).decode())
        self.grid.feed(frame)
        return dict(type=self.grid.buffer_type, cursor=self.grid.r, live=self.grid.lines(),
                    history=list(self.grid.history or []))

    def receive(self, timeout):
        if not self.eof and select.select([self.fd], [], [], timeout)[0]:
            try:
                data = os.read(self.fd, 65536)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                data = b""
            self.eof = not data
            self.wire.extend(data)
            self.pending.extend(data)
        if self.eof:
            frame, self.pending = self.pending, bytearray()
        elif SYNC_END in self.pending:
            prefix, _, self.pending = self.pending.rpartition(SYNC_END)
            frame = prefix + SYNC_END
        else:
            return None
        return self.parse(frame)

    def wait(self, predicate, label, *, wire_updates=False):
        until = time.monotonic() + 20
        current = None
        while time.monotonic() < until and not self.eof:
            before = len(self.wire) if wire_updates else 0
            state = self.receive(min(.1, max(0, until - time.monotonic())))
            if state is not None:
                current = state
            # A wire-only record may follow the last synchronized render.
            # Reuse its complete frame without rendering any partial buffer.
            if current is not None and (state is not None or (wire_updates and len(self.wire) > before)):
                if predicate(current):
                    return current
        raise AssertionError((label, current))

    def key(self, data):
        assert os.write(self.fd, data) == len(data)

    def paste(self, value):
        self.key(b"\x1b[200~" + value.encode() + b"\x1b[201~")

    def resize(self, columns, rows):
        if self.term is not None:
            ClassicSession.exchange(self.term, size=[columns, rows])
        else:
            self.grid.resize(rows, columns)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))

    def quit(self):
        self.paste("/exit")
        self.wait(caret_has("/exit"), "exit at the composer")
        self.key(b"\r")
        return self.wait(lambda state: self.eof and state["type"] == "normal", "restore shell on exit")


@contextlib.contextmanager
def terminal(binary, work, env, columns, rows, args, emulator, *, shell=False):
    pid, fd = pty.fork()
    if not pid:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        os.chdir(work)
        # Actual previous shell output on this same PTY, in both history and
        # the visible primary screen, before the CLI takes over.
        if shell:
            os.write(1, ("\n".join(SHELL) + "\n").encode())
        os.execve(binary, [binary, *args], env)
    screen = None
    try:
        screen = Screen(fd, columns, rows, emulator)
        yield screen
    finally:
        try:
            close_pty_child(pid, fd)
        finally:
            if screen and screen.term is not None:
                screen.term.stdin.close()
                screen.term.wait(timeout=5)


def caret_has(text):
    return lambda state: text in state["live"][state["cursor"]]


def has(state, text):
    return any(text in row for row in state["live"])


def foot_position(state):
    for n, row in enumerate(state["live"]):
        if "workspace-write" in row:
            return n
    return -1


def markers(state):
    return re.findall(r"stream-\d{3}", "\n".join(state["live"]))


def check_launch(binary, emulator, classic=False):
    with fixture() as (server, work, env), terminal(
        binary, work, env, 108, 28, ("--classic",) if classic else (), emulator, shell=True
    ) as ui:
        start = ui.wait(caret_has("Ask OMS"), "render the empty composer")
        if classic:
            assert start["type"] == "normal" and ALT_ENTER not in ui.wire, start
            assert not re.search(rb"\x1b\[\?(?:1000|1002|1003|1006)h", ui.wire), (
                "classic must leave mouse selection to the terminal", start)
            assert all(any(line in row for row in start["history"] + start["live"]) for line in SHELL)
        else:
            assert start["type"] == "alternate" and ALT_ENTER in ui.wire, (
                "bare interactive OMS did not enter the alternate screen", start,
            )
            assert not any("PRE-OMS-SHELL" in row for row in start["live"]) and not start["history"]
        if not classic:
            ui.key(b"\x0f")  # Ctrl+O borrows the fullscreen surface, not the shell buffer.
            panel = ui.wait(lambda s: has(s, "No tool calls yet"), "show the in-session tool panel")
            assert panel["type"] == "alternate" and not has(panel, "Ask OMS")
            ui.key(b"\x1b")
            returned = ui.wait(caret_has("Ask OMS"), "return from panel to chat")
            assert returned["type"] == "alternate"
            assert ui.wire.count(ALT_ENTER) == 1 and ALT_LEAVE not in ui.wire
        before_quit = len(ui.wire)
        ended = ui.quit()
        assert b"\x1b[3J" not in ui.wire, "quit must not purge native scrollback"
        found = re.findall(r"PRE-OMS-SHELL-\d{2}", "\n".join(ended["history"] + ended["live"]))
        assert found == SHELL, ("shell history was lost, changed, or duplicated", found)
        if not classic:
            exit_wire = ui.wire[before_quit:]
            assert ALT_LEAVE in exit_wire and not has(ended, "Ask OMS")
            assert b"\x1b[?1006h" in ui.wire and b"\x1b[?1006l" in exit_wire
            assert exit_wire.index(b"\x1b[?1006l") < exit_wire.index(ALT_LEAVE)
            assert b"\x1b[?2004l" in exit_wire
            assert ended["live"] == SHELL[-27:] + [""], (
                "original visible shell screen was not restored", ended["live"],
            )
        assert server.requests.empty(), "startup/exit unexpectedly submitted a turn"


def check_stream(binary, emulator):
    with fixture() as (server, work, env), terminal(
        binary, work, env, 108, 28, (), emulator, shell=True
    ) as ui:
        ui.wait(caret_has("Ask OMS"), "wide composer")
        for prompt, answer in PRIOR.items():
            ui.paste(prompt)
            ui.wait(caret_has(prompt), "enter a prior turn")
            ui.key(b"\r")
            ui.wait(lambda s: has(s, answer) and caret_has("Ask OMS")(s)
                    and not has(s, "esc interrupt"), "complete a prior turn")
            assert list(user_prompts(server.requests.get(timeout=3)))[-1] == prompt
        ui.paste(PROMPT)
        ui.wait(caret_has(PROMPT), "streaming turn draft")
        ui.key(b"\r")
        flowing = ui.wait(lambda s: has(s, EARLY) and has(s, "esc interrupt"), "follow first stream chunk")
        long_request = server.requests.get(timeout=3)
        assert list(user_prompts(long_request))[-3:] == [*PRIOR, PROMPT]
        assert all(answer in json.dumps(long_request["input"]) for answer in PRIOR.values())
        pinned = flowing["cursor"], foot_position(flowing)
        assert pinned[0] >= 22 and pinned[1] > pinned[0], pinned
        ui.key(PAGE_UP)
        older = ui.wait(lambda s: markers(s) and not has(s, EARLY), "PageUp moves the viewport")
        assert (older["cursor"], foot_position(older)) == pinned
        previous = markers(older)
        ui.key(WHEEL_UP)
        wheeled = ui.wait(lambda s: markers(s) and markers(s) != previous, "wheel scrolls further back")
        anchor = markers(wheeled)
        assert anchor[0] < previous[0] and (wheeled["cursor"], foot_position(wheeled)) == pinned
        ui.paste(DRAFT)
        editing = ui.wait(caret_has(DRAFT), "edit while viewing older output")
        assert markers(editing) == anchor
        assert (editing["cursor"], foot_position(editing)) == pinned
        server.release_tail.set()
        settled = ui.wait(lambda s: caret_has(DRAFT)(s) and has(s, "311 out")
                          and not has(s, "esc interrupt"),
                          "stream completed while viewport stayed detached")
        assert markers(settled) == anchor and not has(settled, LATE), settled
        assert (settled["cursor"], foot_position(settled)) == pinned
        ui.key(LIVE_END)
        live = ui.wait(lambda s: has(s, LATE) and caret_has(DRAFT)(s),
                       "Ctrl+End resumes follow without discarding the draft")
        assert foot_position(live) > live["cursor"]
        ui.key(PAGE_UP * 18)
        prior = ui.wait(lambda s: all(has(s, answer) for answer in PRIOR.values())
                        and caret_has(DRAFT)(s), "browse preceding completed turns")
        assert not has(prior, LATE)
        ui.key(LIVE_END)
        ui.wait(lambda s: has(s, LATE) and caret_has(DRAFT)(s), "return from preceding turns")
        # Do not send test input in the same event batch as SIGWINCH. A real
        # short frame must appear first, then we prove it still accepts input.
        ui.resize(34, 8)
        narrow = ui.wait(lambda s: len(s["live"]) == 8 and caret_has(DRAFT)(s)
                         and has(s, LATE) and foot_position(s) == 7, "resize to 34x8")
        assert narrow["type"] == "alternate" and narrow["cursor"] >= 4, narrow
        ui.paste("!")
        ui.wait(caret_has(DRAFT + "!"), "editing in short terminal")
        ui.resize(108, 28)
        ui.wait(lambda s: len(s["live"]) == 28 and caret_has(DRAFT + "!")(s)
                and has(s, LATE) and (s["cursor"], foot_position(s)) == pinned, "restore size")
        ui.key(b"\x03")  # clear the unsent draft, then exercise a real user exit
        ui.wait(caret_has("Ask OMS"), "clear the draft before exit")
        ended = ui.quit()
        # Resizing the terminal can reflow recent primary rows and real turns
        # may append a resume hint. Preexisting scrollback must stay intact.
        assert (ended["history"] + ended["live"])[:11] == SHELL[:11], ended
        assert not has(ended, LATE) and b"\x1b[3J" not in ui.wire
        assert server.requests.empty(), "scrolling, resizing, editing, or exiting submitted a turn"


def check_wheel_after_stream_growth(binary, emulator):
    def number_range(state):
        visible = [int(marker.split("-")[1]) for marker in markers(state)]
        assert visible and visible == list(range(visible[0], visible[-1] + 1)), (
            "visible stream paragraphs should be contiguous and unique", visible,
        )
        return visible

    with fixture() as (server, work, env), terminal(
        binary, work, env, 108, 28, (), emulator
    ) as ui:
        ui.wait(caret_has("Ask OMS"), "composer before near-live stream")
        ui.paste(PROMPT)
        ui.wait(caret_has(PROMPT), "near-live stream prompt")
        ui.key(b"\r")
        ui.wait(lambda s: has(s, EARLY) and has(s, "esc interrupt"), "follow output to 080")
        assert list(user_prompts(server.requests.get(timeout=3))) == [PROMPT]
        ui.key(WHEEL_UP)
        detached = ui.wait(lambda s: markers(s) and not has(s, EARLY), "wheel up one step")
        server.release_tail.set()
        settled = ui.wait(lambda s: has(s, "311 out") and not has(s, "esc interrupt"),
                          "more data settled below the detached reader")
        before = number_range(detached)
        assert number_range(settled) == before and not has(settled, LATE), (
            "growing output moved the detached reader before input", before, markers(settled),
        )
        chrome = next(i for i, row in enumerate(settled["live"]) if "ctrl+end latest" in row)
        ui.key(WHEEL_DOWN)
        step = ui.wait(lambda s: markers(s) != markers(settled), "wheel down one step")
        after = number_range(step)
        assert step["live"][:chrome - 3] == settled["live"][3:chrome] and not has(step, LATE), (
            "one wheel step must advance three display rows, not jump to live", before, after,
        )

        # Every page overlaps the prior viewport or starts at its successor.
        # Reach live by ordinary downward navigation without a hole or repeat.
        visited = set(before + after)
        for _ in range(12):
            if after[-1] == 120:
                break
            previous = after
            ui.key(PAGE_DOWN)
            step = ui.wait(lambda s: markers(s) != markers(step), "PageDown moves toward new output")
            after = number_range(step)
            assert previous[0] < after[0] <= previous[-1] + 1, (previous, after)
            visited.update(after)
        assert after[-1] == 120 and visited == set(range(before[0], 121)), (after, visited)
        ui.key(PAGE_UP)
        ui.wait(lambda s: markers(s) and not has(s, LATE), "detach again near the live end")
        ui.key(LIVE_END)
        ui.wait(lambda s: has(s, LATE) and not has(s, "ctrl+end latest"), "Ctrl+End rejoins live")
        assert server.requests.empty(), "scrolling unexpectedly submitted a turn"


def check_markdown_anchor(binary, emulator):
    def items(state):
        return re.findall(r"item \d{3}", "\n".join(state["live"]))

    with fixture() as (server, work, env), terminal(
        binary, work, env, 64, 23, (), emulator
    ) as ui:
        ui.wait(caret_has("Ask OMS"), "Markdown fixture composer")
        ui.paste(MARKDOWN_PROMPT)
        ui.wait(caret_has(MARKDOWN_PROMPT), "Markdown fixture draft")
        ui.key(b"\r")
        state = ui.wait(lambda s: has(s, "item 079") and has(s, "esc interrupt"),
                        "follow the unfinished Markdown list")
        assert list(user_prompts(server.requests.get(timeout=3))) == [MARKDOWN_PROMPT]
        pinned = state["cursor"], foot_position(state)
        for _ in range(3):
            previous = items(state)[0]
            ui.key(PAGE_UP)
            state = ui.wait(lambda s: items(s) and items(s)[0] < previous,
                            "page backward through the unfinished list")
        ui.paste(DRAFT)
        detached = ui.wait(caret_has(DRAFT), "retain a draft while viewing the older list")
        assert (detached["cursor"], foot_position(detached)) == pinned
        before = items(detached)
        assert before == items(state) and "item 079" not in before
        server.release_tail.set()
        settled = ui.wait(lambda s: caret_has(DRAFT)(s) and has(s, "ctrl+end latest")
                          and not has(s, "esc interrupt"), "Markdown list settled while detached")
        after = items(settled)
        # A line can move by one or two rows when its Markdown prefix changes;
        # the reader's source item must remain in the top of the viewport.
        assert before[0] in after[:3] and not has(settled, "Done."), (
            "settling Markdown moved the detached viewport", before, after,
        )
        assert (settled["cursor"], foot_position(settled)) == pinned
        for columns, rows in ((72, 21), (64, 23)):
            ui.resize(columns, rows)
            resized = ui.wait(lambda s: len(s["live"]) == rows and caret_has(DRAFT)(s)
                              and "─" * columns in s["live"] and foot_position(s) == rows - 1,
                              f"repaint the detached Markdown at {columns}x{rows}")
            assert before[0] in items(resized)[:3] and not has(resized, "Done."), (
                "resizing Markdown moved the detached viewport", columns, rows, before, items(resized),
            )
        def source_ids(state):
            visible = [int(item.split()[1]) for item in items(state)]
            assert visible and visible == list(range(visible[0], visible[-1] + 1)), (
                "settled Markdown items should be contiguous and unique", visible,
            )
            return visible

        first = source_ids(resized)
        ui.key(WHEEL_DOWN)
        step = ui.wait(lambda s: items(s) != items(resized) and caret_has(DRAFT)(s),
                       "wheel down in the finalized Markdown list")
        current = source_ids(step)
        assert first[0] < current[0] <= first[0] + 3 and not has(step, "Done."), (
            "wheel down skipped Markdown items instead of moving locally", first, current,
        )
        visited = set(first + current)
        for _ in range(12):
            if has(step, "Done."):
                break
            previous = current
            ui.key(PAGE_DOWN)
            step = ui.wait(lambda s: items(s) != items(step) and caret_has(DRAFT)(s),
                           "page across the finalized Markdown list")
            current = source_ids(step)
            assert current[0] <= previous[-1] + 1, (previous, current)
            if not has(step, "Done."):
                assert current[0] > previous[0], (previous, current)
            visited.update(current)
        assert has(step, "Done.") and current[-1] == 79 and visited == set(range(first[0], 80)), (
            "page navigation must reveal all later Markdown items, then completion", current, visited,
        )
        ui.key(PAGE_UP)
        ui.wait(lambda s: items(s) and not has(s, "Done."), "detach at the Markdown tail")
        ui.key(LIVE_END)
        ui.wait(lambda s: has(s, "Done.") and caret_has(DRAFT)(s),
                "resume following the complete Markdown with the same draft")
        assert server.requests.empty(), "browsing or typing unexpectedly submitted a turn"


def check_settled_paragraph_resize(binary, emulator):
    def words(state):
        return re.findall(r"wd[0-9]{4}", "\n".join(state["live"]))

    prompt, draft = "word corpus", "keep reading draft"
    paragraph = " ".join(f"wd{i:04d}" for i in range(1200))
    with fixture(replies={prompt: paragraph}) as (server, work, env), terminal(
        binary, work, env, 78, 24, (), emulator
    ) as ui:
        ui.wait(caret_has("Ask OMS"), "wide historical composer")
        ui.paste(prompt)
        ui.wait(caret_has(prompt), "ask for the long settled paragraph")
        ui.key(b"\r")
        ui.wait(lambda s: has(s, "wd1199") and caret_has("Ask OMS")(s)
                and not has(s, "esc interrupt"), "settle the whole paragraph")
        assert list(user_prompts(server.requests.get(timeout=3))) == [prompt]
        ui.key(PAGE_UP)
        detached = ui.wait(lambda s: words(s) and not has(s, "wd1199")
                           and has(s, "ctrl+end latest"), "read earlier in settled paragraph")
        anchor = words(detached)[0]
        ui.paste(draft)
        held = ui.wait(caret_has(draft), "edit a draft while reading")
        assert words(held)[0] == anchor
        for columns in (38, 78):
            ui.resize(columns, 24)
            state = ui.wait(lambda s: caret_has(draft)(s) and "─" * columns in s["live"]
                            and has(s, "ctrl+end latest"), f"reflow historical view to {columns} columns")
            # The new wrapped row may start shortly before the old anchor
            # word, but it must not jump to a different part of the paragraph.
            actual = words(state)
            assert anchor in actual[:8] and not has(state, "wd1199"), (
                "reflow changed the settled reading position", columns, anchor, actual[:10],
            )
        assert server.requests.empty(), "editing/resizing unexpectedly submitted a turn"


def check_terminal_resume(binary, emulator):
    prompt, answer = "fixture terminal resume", "piped-reply"
    advertised = re.compile(rb"\x1b\]7577;[^\x1b]*?:argv=([A-Za-z0-9+/=,]+):")
    for mode in (("--classic",), ()):
        with fixture() as (server, work, env):
            # A synthetic opt-in requests a real resume advertisement from
            # OMS. Read only its command arguments; the signature is opaque.
            env["OSC7577_TOKEN"] = "fullscreen-resume-fixture"
            with terminal(binary, work, env, 108, 28, mode, emulator) as ui:
                ui.wait(caret_has("Ask OMS"), "prepare a resumable terminal session")
                ui.paste(prompt)
                ui.wait(caret_has(prompt), "resumable terminal prompt")
                ui.key(b"\r")
                ui.wait(lambda s: has(s, answer) and caret_has("Ask OMS")(s)
                        and advertised.search(ui.wire), "capture the real advertised resume arguments",
                        wire_updates=True)
                assert list(user_prompts(server.requests.get(timeout=3))) == [prompt]
                [log] = (work / ".sakana" / "sessions").glob("*.jsonl")
                [encoded] = advertised.findall(ui.wire)
                argv = [base64.b64decode(part, validate=True).decode() for part in encoded.split(b",")]
                assert argv[:4] == [binary, "resume", log.stem, "-C"], argv
                assert Path(argv[4]).samefile(work), argv
                # Check the complete command before executing it. Only this
                # same fixture binary, workspace, session and mode are allowed.
                expected = ["--permission-mode", "workspace-write", "--no-web-search", *mode]
                assert sorted(argv[5:]) == sorted(expected), ("unexpected resume mode", argv)
                ui.quit()
            with terminal(binary, work, env, 108, 28, argv[1:], emulator) as resumed:
                before = resumed.wait(lambda s: has(s, answer) and caret_has("Ask OMS")(s),
                                      "relaunch the exact advertised session")
                assert before["type"] == ("normal" if mode else "alternate"), before
                resumed.quit()
            assert server.requests.empty(), "resuming should not resend a completed turn"


def check_wire_only_readiness():
    from itertools import count
    from unittest.mock import patch

    frame = (b"\x1b[?2026h\x1b[11;1Hpiped-reply"
             b"\x1b[16;1HAsk OMS\x1b[16;1H" + SYNC_END)
    marker = b"<opaque fixture wire marker>"
    label = "synthetic frame and wire"

    def observe(pieces, expect_ready, *, wire_updates=True):
        reader, writer = os.pipe()
        chunks = iter(pieces)

        class Staged(Screen):
            def receive(self, timeout):
                chunk = next(chunks, None)
                if chunk is not None:
                    os.write(writer, chunk)
                return super().receive(0)

        try:
            ui = Staged(reader, 108, 28, None)
            def predicate(state):
                return has(state, "piped-reply") and caret_has("Ask OMS")(state) and marker in ui.wire

            with patch.object(time, "monotonic", side_effect=count()):
                try:
                    ui.wait(predicate, label, wire_updates=wire_updates)
                except AssertionError as failure:
                    if expect_ready or failure.args[0][0] != label:
                        raise
                else:
                    assert expect_ready, "wire observer used an incomplete frame or marker"
        finally:
            os.close(reader)
            os.close(writer)

    observe([frame, marker[:7], marker[7:]], True)
    observe([frame, marker], False, wire_updates=False)
    observe([frame, marker[:7]], False)
    observe([frame[:-len(SYNC_END)], marker], False)
    observe([frame.replace(b"Ask OMS", b"Ask Other"), marker], False)


def check_mixed_tty(binary):
    # Bare OMS historically keeps the classic session when just one endpoint
    # is redirected. In particular neither redirect may activate mouse mode or
    # switch the screen on whichever descriptor remains a TTY.
    # Linux also supports the controlling-tty fallback in this fixture.
    # Do not require that incidental /dev/tty behavior with piped-EOF stdin
    # on macOS. For mixed terminals, the startup screen is the contract; the
    # two-TTY tests separately require real /exit and restoration everywhere.
    require_exit = sys.platform == "linux"
    begin = b"\x1b[?2026h"

    def painted_classic_startup(stdout):
        offset = 0
        while (start := stdout.find(begin, offset)) >= 0:
            stop = stdout.find(SYNC_END, start + len(begin))
            if stop < 0:
                break
            if b"Ask OMS" in stdout[start + len(begin):stop]:
                return True
            offset = stop + len(SYNC_END)
        return False

    for redirected in (0, 1):
        with fixture() as (server, work, env):
            pipe_read, pipe_write = os.pipe()
            pid, master = pty.fork()
            if not pid:
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 108, 0, 0))
                os.dup2(pipe_read if redirected == 0 else pipe_write, redirected)
                os.close(pipe_read)
                os.close(pipe_write)
                os.chdir(work)
                os.execve(binary, [binary], env)
            os.close(pipe_write)  # piped stdin is deliberately EOF
            if redirected == 0:
                os.close(pipe_read)
            captures = {master: bytearray()}
            if redirected == 1:
                captures[pipe_read] = bytearray()
            active = set(captures)
            deadline = time.monotonic() + 12
            painted = sent = False
            try:
                while active and (left := deadline - time.monotonic()) > 0:
                    ready, _, _ = select.select(sorted(active), [], [], left)
                    for fd in ready:
                        try:
                            data = os.read(fd, 65536)
                        except OSError as exc:
                            if fd != master or exc.errno != errno.EIO:
                                raise
                            data = b""
                        if data:
                            captures[fd].extend(data)
                        else:
                            active.remove(fd)
                    stdout = captures[master if redirected == 0 else pipe_read]
                    if not painted and painted_classic_startup(stdout):
                        painted = True
                        if not require_exit:
                            # Cleanup below closes the fixture and reaps it;
                            # this is not an application /exit assertion.
                            break
                        if master in active:
                            assert os.write(master, b"/exit\r") == len(b"/exit\r")
                            sent = True
                wire = b"".join(captures.values())
                assert painted, ("mixed TTY classic startup frame", redirected, len(wire))
                if require_exit:
                    assert sent and not active, ("mixed TTY /exit on Linux", redirected, len(wire))
                forbidden = (ALT_ENTER, ALT_LEAVE, b"\x1b[?1000h", b"\x1b[?1002h",
                             b"\x1b[?1003h", b"\x1b[?1006h")
                assert not any(seq in wire for seq in forbidden), (
                    "redirection activated fullscreen or mouse mode", redirected,
                )
                assert server.requests.empty(), "an EOF or /exit must not submit a turn"
            finally:
                if redirected == 1:
                    os.close(pipe_read)
                close_pty_child(pid, master)


def check_pipes(binary):
    with fixture() as (server, work, env):
        for args in (("-p", "--json"), ("exec", "-")):
            result = subprocess.run([binary, "--deny-network", *args], cwd=work, env=env,
                                    input=b"piped-input", capture_output=True, timeout=30)
            assert result.returncode == 0, result
            assert ALT_ENTER not in result.stdout + result.stderr
            assert ALT_LEAVE not in result.stdout + result.stderr
            assert list(user_prompts(server.requests.get(timeout=3))) == ["piped-input"]
            assert b"piped-reply" in result.stdout
            if "--json" in args:
                events = [json.loads(line) for line in result.stdout.splitlines()]
                assert events[-1]["type"] == "turn.completed", events


def suite_timeout(_signum, _frame):
    # Raise in Python so the active fixture closes/reaps its PTY instead
    # of abruptly killing the test driver and skipping its cleanup.
    raise TimeoutError("fullscreen PTY suite exceeded its 240-second bound")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(240)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--xterm", help="path to the installed @xterm/headless")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    emulator = str(Path(args.xterm).resolve()) if args.xterm else None
    check_wire_only_readiness()
    check_pipes(binary)
    print("Plain and JSON piped stdin/stdout passed.")
    check_mixed_tty(binary)
    print("Bare OMS preserved classic behavior when either endpoint was piped.")
    check_launch(binary, emulator)
    check_launch(binary, emulator, classic=True)
    print("Fullscreen, nested panel, and classic exit restored the correct buffers.")
    check_stream(binary, emulator)
    check_wheel_after_stream_growth(binary, emulator)
    check_markdown_anchor(binary, emulator)
    check_settled_paragraph_resize(binary, emulator)
    check_terminal_resume(binary, emulator)
    print("Fullscreen default, classic opt-out, shell restore, scroll hold/follow, resize, and pipes passed.")

