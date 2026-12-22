"""Real OMS PTY + xterm.js checks of the classic compositor (no external API).

Run with an absolute path to a built OMS and an installed @xterm/headless:
    python3 cli/tests/classic_layout.py /path/to/oms /path/to/@xterm/headless
"""
import base64
import contextlib
import errno
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import queue
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

from inline_grid import InlineGrid
from pty_cleanup import close_pty_child

SYNC_END = b"\x1b[?2026l"
MARKERS = list(range(1, 76))
UP, DOWN = b"\x1b[A", b"\x1b[B"
CLEAR = b"\x03"


class Responses(http.server.BaseHTTPRequestHandler):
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
        self.server.requests.put(body)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(kind, **fields):
            payload = json.dumps(dict(type=kind, **fields))
            self.wfile.write(f"data: {payload}\n\n".encode())
            self.wfile.flush()

        if self.server.turns == 0:
            self.server.turns += 1
            send("response.created", response={"id": "classic-seed"})
            send("response.output_text.delta", delta=self.server.first_reply)
            self.server.finish.wait(20)
        else:
            send("response.created", response={"id": "classic-echo"})
            send("response.output_text.delta", delta="Synthetic submission seen")
        send("response.completed", response={
            "usage": {"input_tokens": 40, "output_tokens": 250, "total_tokens": 290},
        })


class Session:
    def __init__(self, binary, module, server, home, width, height):
        self.width, self.height = width, height
        self.module = module
        self.server = server
        self.wire = bytearray()
        self.pending = bytearray()
        self.state = None
        self.ended = False
        root = Path(home)
        work, cfg = root / "work", root / "cfg"
        (work / ".sakana").mkdir(parents=True)
        cfg.mkdir()
        (work / ".sakana" / "config.toml").write_text(
            "[runtime.middleware_activation]\nenabled = false\n"
        )
        (cfg / "providers.json").write_text(json.dumps({"providers": [{
            "id": "fixture",
            "reasoning_efforts": ["low"],
            "base_url": f"http://127.0.0.1:{server.server_port}",
        }]}))
        env = dict(HOME=home, PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(cfg),
                   SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
        gate_r, gate_w = os.pipe()
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.close(gate_w)
            os.read(gate_r, 1)
            os.close(gate_r)
            os.chdir(work)
            os.execve(binary, [binary, "--classic", "--no-web-search", "--deny-network"], env)
        os.close(gate_r)
        self.set_pty_size(width, height)
        os.write(gate_w, b"x")
        os.close(gate_w)
        if module is None:
            # The native CI case never resizes or manually scrolls. Replay its
            # real PTY bytes in the existing in-process main-buffer grid.
            self.term = None
            self.grid = InlineGrid(height, width, keep_history=True)
        else:
            self.term = subprocess.Popen(
                ["node", str(Path(__file__).with_suffix(".cjs")), module, str(width), str(height)],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            )

    def set_pty_size(self, width, height):
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    @staticmethod
    def exchange(term, **request):
        term.stdin.write(json.dumps(request) + "\n")
        term.stdin.flush()
        data = term.stdout.readline()
        assert data, "xterm helper exited"
        return json.loads(data)

    def terminal(self, **request):
        if self.term is None:
            assert set(request) <= {"bytes"}
            self.grid.feed(base64.b64decode(request.get("bytes", "")))
            self.state = dict(live=self.grid.lines(), history=list(self.grid.history),
                              base=len(self.grid.history), cursor=self.grid.r)
        else:
            self.state = self.exchange(self.term, **request)
        return self.state

    @contextlib.contextmanager
    def native_control(self, module, state):
        # Replay the already-captured *wire* into an independent emulator,
        # then place it at the same native scroll offset. Subsequent resizes
        # of this control receive no application redraw.
        term = subprocess.Popen(
            ["node", str(Path(__file__).with_suffix(".cjs")), module,
             str(self.width), str(self.height)], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True,
        )
        try:
            self.exchange(term, bytes=base64.b64encode(self.wire).decode(),
                          scroll=state["viewport"] - state["base"])
            yield lambda width: self.exchange(term, size=[width, self.height])
        finally:
            term.stdin.close()
            term.wait(timeout=5)

    def receive(self, timeout=0.05):
        if not self.ended and select.select([self.fd], [], [], timeout)[0]:
            try:
                data = os.read(self.fd, 65536)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                data = b""
            self.ended = not data
            self.wire.extend(data)
            self.pending.extend(data)
        if self.ended:
            frame, self.pending = self.pending, bytearray()
        elif SYNC_END in self.pending:
            prefix, _, self.pending = self.pending.rpartition(SYNC_END)
            frame = prefix + SYNC_END
        else:
            frame = b""
        if frame:
            return self.terminal(bytes=base64.b64encode(frame).decode())
        return None

    def wait(self, predicate, label):
        until = time.monotonic() + 12
        while time.monotonic() < until and not self.ended:
            current = self.receive()
            if current and predicate(current):
                return current
        caret = self.state["live"][self.state["cursor"]] if self.state else None
        raise AssertionError((label, caret))

    def key(self, key):
        os.write(self.fd, key)

    def paste(self, text):
        self.key(b"\x1b[200~" + text.encode() + b"\x1b[201~")

    def seed(self, *, right_bound=False):
        self.wait(is_idle, "startup")
        self.paste("Measure classic layout")
        self.wait(caret_has("Measure classic layout"), "initial draft")
        self.key(b"\r")
        self.wait(lambda s: latest(s) and has(s, "esc interrupt"), "last streamed marker")
        if right_bound:
            self.wait(lambda s: s["fishColumn"] >= 100 and has(s, "esc interrupt"),
                      "same active fish reaches the right side before settling")
        self.server.finish.set()
        self.server.requests.get(timeout=5)
        return self.wait(lambda s: latest(s) and is_idle(s) and not has(s, "esc interrupt"),
                         "settled reply")

    def exit(self):
        self.key(b"/exit\r")
        end = time.monotonic() + 8
        while not self.ended and time.monotonic() < end:
            self.receive()
        assert self.ended, "/exit did not stop the real PTY"
        return self.terminal()

    def close(self):
        self.server.finish.set()
        close_pty_child(self.pid, self.fd)
        if self.term is not None:
            self.term.stdin.close()
            self.term.wait(timeout=5)


@contextlib.contextmanager
def session(binary, module, width, height):
    with tempfile.TemporaryDirectory() as home, http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), Responses
    ) as fixture:
        fixture.requests, fixture.finish, fixture.turns = queue.Queue(), threading.Event(), 0
        fixture.first_reply = "\n\n".join(f"Classic output marker {i:02}" for i in MARKERS) + " LAST"
        worker = threading.Thread(target=fixture.serve_forever, daemon=True)
        worker.start()
        instance = None
        try:
            instance = Session(binary, module, fixture, home, width, height)
            yield instance
        finally:
            if instance:
                instance.close()
            fixture.shutdown()
            worker.join()


def has(state, text):
    return any(text in row for row in state["live"])


def caret_has(text):
    return lambda state: text in state["live"][state["cursor"]]


def is_idle(state):
    return caret_has("Ask OMS")(state)


def latest(state):
    return has(state, "75 LAST")


def footer(state):
    return max(i for i, row in enumerate(state["live"], start=1) if row)


def rows(state):
    return state["history"] + state["live"]


def transcript_once(state):
    text = "\n".join(rows(state))
    got = [int(n) for n in re.findall(r"Classic output marker (\d\d)", text)]
    assert got == MARKERS, f"transcript lost, reordered or duplicated: {got}"


def check_rest(session, start, state, step):
    height = session.height
    padding = 2 if height >= 40 else int(height >= 32)
    footer_rows = 1 if height <= 24 else 3 + padding
    assert (start["cursor"] + 1, footer(start)) == (height - footer_rows - 1, height - padding)
    assert (state["cursor"], footer(state), latest(state)) == (
        start["cursor"], footer(start), True
    ), (step, (state["cursor"] + 1, footer(state), latest(state)),
        (start["cursor"] + 1, footer(start), True))
    assert state["type"] == "normal"
    transcript_once(state)
    assert b"\x1b[3J" not in session.wire and b"\x1b[?1049h" not in session.wire


def sparse_idle_shrink(session):
    # One real, completed short turn in a roomy primary-screen terminal.
    shell, prompt, reply = "Pre-OMS shell line", "One short turn", "Small CJK reply さかな"
    session.terminal(bytes=base64.b64encode((shell + "\r\n").encode()).decode())
    # A large OSC link target is not visible terminal content.
    url = "https://example.com/" + "path/" * 100
    session.server.first_reply = f"**Styled** [link]({url}) {reply}"
    session.wait(is_idle, "startup")
    session.paste(prompt)
    session.wait(caret_has(prompt), "short prompt")
    session.key(b"\r")
    session.wait(lambda s: has(s, reply) and has(s, "esc interrupt"), "streaming short reply")
    session.server.finish.set()
    session.wait(lambda s: is_idle(s) and has(s, reply) and not has(s, "esc interrupt"),
                 "short reply settled")
    for width in (40, session.width):
        session.terminal(size=[width, session.height])
        session.set_pty_size(width, session.height)
        session.wait(lambda s: is_idle(s) and has(s, "─" * width), "idle resize")
    draft = ["First draft row", "中間の行", "Last draft row"]
    session.paste("\n".join(draft))
    editing = session.wait(caret_has(draft[-1]), "multiline after widening")
    visible = [line for line in draft if has(editing, line)]
    assert visible == draft, f"expected all draft rows after idle resize; saw {visible!r}"
    session.key(CLEAR)
    session.wait(is_idle, "clear multiline")
    # The full catalog fits at 160 rows. At more ordinary heights compare
    # a small filtered menu, not a catalog that itself can cause pressure.
    token, matches = (("/", ("/help", "/status", "/mcp")) if session.height >= 160
                      else ("/re", ("/resume", "/rewind", "/rename")))
    session.paste(token)
    menu = session.wait(caret_has("› " + token), "open slash menu")
    assert all(has(menu, name) for name in matches), "only the selected slash match is visible"
    for state in (editing, menu):
        assert state["type"] == "normal" and state["base"] == 0
        for marker in (shell, prompt, reply):
            count = sum(marker in row for row in rows(state))
            assert count == 1, f"{marker!r} occurred {count} times"
    assert b"\x1b[3J" not in session.wire and b"\x1b[?1049h" not in session.wire


def slash_case(session):
    start = session.seed()
    session.key(b"/")
    palette = lambda s: caret_has("› /")(s) and has(s, "/help")
    opened = session.wait(palette, "open palette")
    session.key(b"re")
    session.wait(caret_has("› /re"), "filter palette")
    session.key(b"\x7f\x7f")
    session.wait(palette, "reopen palette")
    session.key(CLEAR)
    cleared = session.wait(is_idle, "close palette")
    session.key(b"Ordinary reply")
    typed = session.wait(caret_has("Ordinary reply"), "type ordinary reply")
    for state, step in [(cleared, "clear suggestions"), (typed, "ordinary typing"),
                        (opened, "open suggestions")]:
        check_rest(session, start, state, step)
    # Keyboard behavior (same key handling, single selected match displayed).
    session.key(CLEAR)
    session.wait(is_idle, "clear ordinary reply")
    session.key(b"/")
    initial = session.wait(palette, "open keyboard palette")
    assert has(initial, "/help (1/"), initial["live"]
    session.key(DOWN)
    second = session.wait(lambda s: has(s, "/status (2/"), "choose next with Down")
    check_rest(session, start, second, "keyboard navigation")
    session.key(UP)
    session.wait(lambda s: has(s, "/help (1/"), "choose previous with Up")
    session.key(b"\t")
    session.wait(caret_has("› /help"), "complete with Tab")
    session.key(b"\r")
    help_shown = session.wait(lambda s: has(s, "─ Help ─"), "run with Enter")
    transcript_once(help_shown)


def multiline_case(session):
    right_bound = session.width == 120 and session.height in (12, 15, 16)
    start = session.seed(right_bound=right_bound)
    draft = [f"Multi draft {i:02}" for i in range(1, 11)]
    session.paste("\n".join(draft))
    pasted = session.wait(caret_has(draft[-1]), "10-row draft")
    session.key(CLEAR)
    cleared = session.wait(is_idle, "clear 10-row draft")
    session.key(b"Ordinary reply")
    typed = session.wait(caret_has("Ordinary reply"), "type after multiline")
    for state, step in [(cleared, "clear 10-row draft"), (typed, "ordinary typing"),
                        (pasted, "paste 10-row draft")]:
        check_rest(session, start, state, step)
    session.key(CLEAR)
    session.wait(is_idle, "clear scratch")
    wide = "x" * (session.width - 3)
    session.paste(wide)
    edge = session.wait(caret_has(wide), "draft at right edge")
    check_rest(session, start, edge, "caret on last usable column")
    if right_bound:
        if session.height <= 15:
            assert 0 <= start["fishColumn"] <= 28 and 0 <= edge["fishColumn"] <= 28
        else:
            assert start["fishColumn"] >= 100 and edge["fishColumn"] >= 100
    assert edge["column"] == session.width - 1
    assert not has(edge, "Draft 1/"), "a narrower rule must not affect the draft's wrap width"
    session.paste("Wrapped draft")
    wrapped = session.wait(caret_has("Wrapped draft"), "follow wrapped caret")
    check_rest(session, start, wrapped, "wrap long draft")
    assert has(wrapped, "Draft 2/2"), "the label follows the actual two wrapped rows"
    session.key(CLEAR)
    session.wait(is_idle, "clear wrapped draft")

    session.paste("\n".join(draft))
    session.wait(caret_has(draft[-1]), "edit multiline")
    session.key(UP)
    session.wait(caret_has(draft[-2]), "move caret to preceding wrapped row")
    # Same UTF-8 text the terminal delivers after a committed IME composition.
    session.key("終".encode())
    draft[-2] += "終"
    edited = session.wait(caret_has(draft[-2]), "edit preceding row with UTF-8")
    check_rest(session, start, edited, "edit preceding draft row")
    session.key(b"\r")
    body = session.server.requests.get(timeout=10)
    last_user = [message for message in body["input"] if message.get("role") == "user"][-1]
    content = last_user["content"]
    if isinstance(content, str):
        sent = content
    else:
        assert isinstance(content, list), content
        assert all(c["type"] == "input_text" for c in content), content
        sent = "".join(c["text"] for c in content)
    assert sent.encode() == "\n".join(draft).encode(), (sent, draft)
    after_answer = session.wait(
        lambda s: has(s, "Synthetic submission seen") and is_idle(s) and not has(s, "esc interrupt"),
        "new reply after submitting the whole draft",
    )
    transcript_once(after_answer)
    assert footer(after_answer) == footer(start)
    # On the resting 80x24 frame, the prior wide draft needed a temporary
    # guard. Once there is actual new output, it must occupy those rows.
    if session.width == 80:
        final_reply = next(i for i, row in enumerate(after_answer["live"])
                           if "Synthetic submission seen" in row)
        seed_reply = next(i for i, row in enumerate(start["live"]) if "75 LAST" in row)
        assert final_reply == seed_reply, (final_reply, seed_reply)


def stash_wide_short_case(session):
    start = session.seed()
    saved = "Saved draft: original café"
    session.paste(saved)
    session.wait(caret_has(saved), "draft ready to stash")
    session.key(b"\x13")
    stashed = session.wait(lambda s: is_idle(s) and has(s, "Draft saved · ctrl+s restore"),
                           "stash leaves its original restore hint visible")
    wide = "Q" * (session.width - 3)
    session.paste(wide)
    edge = session.wait(
        lambda s: caret_has(wide)(s) and has(s, "Draft saved · ctrl+s restore"),
        "right-edge draft with unchanged stash hint",
    )
    check_rest(session, start, edge, "full-width draft with stashed hint")
    check_rest(session, start, stashed, "stash original draft")
    assert edge["column"] == session.width - 1

    session.key(b"\x13")
    armed = session.wait(lambda s: has(s, "Draft saved · ctrl+s again to swap"),
                         "first Ctrl+S displays the whole swap warning")
    check_rest(session, start, armed, "arming stash swap")
    assert caret_has(wide)(armed)
    session.key(b"\x13")
    restored = session.wait(caret_has(saved), "second Ctrl+S restores original draft")
    check_rest(session, start, restored, "restoring original draft")
    session.key(CLEAR)
    session.wait(is_idle, "clear restored draft")
    session.key(b"\x13")
    recovered = session.wait(caret_has(wide), "restore the full-width draft after swapping")
    check_rest(session, start, recovered, "restoring wide draft")
    session.key(CLEAR)
    session.wait(is_idle, "leave input clear before exit")
    ended = session.exit()
    transcript_once(ended)
    assert not any(saved in row or wide in row or "Draft saved" in row for row in rows(ended))


def scrolled_and_resized(session):
    start = session.seed()
    before = session.terminal(scroll=-(session.height + 11))
    assert before["viewport"] < before["base"]
    session.key(b"/")
    session.wait(lambda s: caret_has("› /")(s) and has(s, "/help"), "scrolled-up slash")
    session.key(CLEAR)
    session.wait(is_idle, "scrolled-up clear")
    session.key(b"Resize draft")
    after = session.wait(caret_has("Resize draft"), "scrolled-up ordinary typing")
    assert after["visible"] == before["visible"]
    assert after["viewport"] == before["viewport"]
    assert after["history"][:len(before["history"])] == before["history"]
    transcript_once(after)

    narrow = {120: 80, 80: 64, 45: 36}[session.width]
    with session.native_control(session.module, after) as native_resize:
        for width, char in [(narrow, "X"), (session.width, "Y")]:
            control = native_resize(width)
            assert control["viewport"] < control["base"]
            session.terminal(size=[width, session.height])
            session.set_pty_size(width, session.height)

            def repainted(state):
                y = state["cursor"]
                rule = "─" * width
                return (state["live"][y] == "› Resize draft"
                        and state["live"][y - 1] == rule and state["live"][y + 1] == rule)

            resized = session.wait(repainted, f"draft and resized composer rule at {width} columns")
            transcript_once(resized)
            assert resized["viewport"] == control["viewport"] < resized["base"]
            session.key(char.encode())
            session.wait(caret_has(f"Resize draft{char}"), "type after resize")
            session.key(b"\x7f")
            session.wait(lambda s: s["live"][s["cursor"]] == "› Resize draft",
                         "backspace after resize")
    session.terminal(scroll=2000)
    session.key(CLEAR)
    session.wait(is_idle, "clear resize draft")
    exited = session.exit()
    transcript_once(exited)
    assert not any("Resize draft" in row or "Ask OMS" in row for row in rows(exited))
    assert exited["type"] == "normal"
    assert b"\x1b[3J" not in session.wire and b"\x1b[?1049h" not in session.wire
    assert start["viewport"] == start["base"]


def fresh_slash(session):
    # Classic starts at the existing shell cursor, not at viewport row zero.
    # The emulator receives shell output before it receives any OMS PTY bytes.
    shell = [f"pre-OMS-shell-{i:03}" for i in range(2 * session.height + 30)]
    seed = "\r\n".join(shell) + "\r\n"
    session.terminal(bytes=base64.b64encode(seed.encode()).decode())
    start = session.wait(is_idle, "fresh welcome")
    assert start["history"] and shell[-1] in start["live"]
    assert any("OMS" in row for row in start["live"][:start["cursor"] - 1])
    anchor = (start["cursor"], footer(start), start["base"])
    frames = []
    for key, text in [(b"/", "› /"), (b"m", "› /m"), (b"\x7f", "› /"), (b"\x7f", "› Ask OMS")]:
        session.key(key)
        frames.append(session.wait(caret_has(text), text))
    positions = [(f["cursor"], footer(f), f["base"]) for f in frames]
    assert positions == [anchor] * len(frames), (anchor, positions, "cursor, footer, scrollback")
    fixed_end = start["live"].index(shell[-1]) + 1
    for state in frames:
        assert state["history"] == start["history"]
        assert state["live"][:fixed_end] == start["live"][:fixed_end]
        assert [row for row in state["live"][:anchor[0] - 1] if "OMS" in row] == [
            row for row in start["live"][:anchor[0] - 1] if "OMS" in row]
    session.paste("/no-such-fixture-command")
    unmatched = session.wait(caret_has("› /no-such-fixture-command"), "empty filter result")
    assert (unmatched["cursor"], footer(unmatched), unmatched["base"]) == anchor
    session.key(CLEAR)
    session.wait(is_idle, "clear unmatched filter")
    session.key(b"/")
    session.wait(lambda s: has(s, "/help (1/"), "selected command and count")
    session.key(DOWN)
    selected = session.wait(lambda s: has(s, "/status (2/"), "select second command")
    assert (selected["cursor"], footer(selected), selected["base"]) == anchor
    session.key(b"\t")
    completed = session.wait(caret_has("› /status"), "complete selected slash command")
    assert (completed["cursor"], footer(completed), completed["base"]) == anchor
    if session.term is not None:
        # Holding a deliberately older viewport must not snap the terminal
        # back to live history when another edit changes the palette.
        older = session.terminal(scroll=-(session.height + 2))
        assert older["viewport"] < older["base"]
        session.key(CLEAR)
        cleared = session.wait(is_idle, "clear while reading older shell history")
        assert cleared["viewport"] == older["viewport"] and cleared["visible"] == older["visible"]
    assert b"\x1b[3J" not in session.wire and b"\x1b[?1049h" not in session.wire
    assert session.server.requests.empty(), "editing must not submit a turn"


def fresh_cases(binary, module):
    failed = 0
    for width, height in ((169, 53), (120, 36), (80, 24)):
        try:
            with session(binary, module, width, height) as cli:
                fresh_slash(cli)
        except AssertionError as error:
            failed += 1
            print(f"{width}x{height} fresh_slash: FAIL {error}", flush=True)
        else:
            print(f"{width}x{height} fresh_slash: PASS", flush=True)
    return failed


def main(binary, module):
    failed = fresh_cases(binary, module)
    sparse_sizes = [(144, 160), (120, 80), (144, 100)]
    for width, height in sparse_sizes + [(120, 40), (80, 24), (45, 15), (120, 12), (120, 15), (120, 16)]:
        cases = ((slash_case, multiline_case) if width == 120 and height <= 16
                 else (slash_case, multiline_case, scrolled_and_resized))
        if (width, height) in sparse_sizes:
            cases = (sparse_idle_shrink,)
        if (width, height) == (120, 12):
            cases += (stash_wide_short_case,)
        for case in cases:
            try:
                with session(binary, module, width, height) as cli:
                    case(cli)
            except AssertionError as error:
                failed += 1
                print(f"{width}x{height} {case.__name__}: FAIL {error}", flush=True)
            else:
                print(f"{width}x{height} {case.__name__}: PASS", flush=True)
    return int(failed > 0)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--native-fresh":
        raise SystemExit(int(fresh_cases(str(Path(sys.argv[2]).resolve()), None) != 0))
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    raise SystemExit(main(str(Path(sys.argv[1]).resolve()), str(Path(sys.argv[2]).resolve())))
