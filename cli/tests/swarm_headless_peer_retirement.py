"""Ordered native headless two-Worker stop/settlement witness (sealed, nonshipping CLI only)."""
import errno
import fcntl
import json
import os
import pty
import select
import signal
import struct
from pathlib import Path
import sys
import tempfile
import termios
import time

from swarm_headless_driver import disclosed, unquote
from swarm_headless_native import ACTION
from swarm_live_board_driver import BASE, KEY, MODEL, UNSELECTED, Wire, envelope
from swarm_tui_wire import SealedLoopbackPool

COUNT = b"Exact count JSON (escaped for safe terminal display):"
GENERATE = b"Exact generation JSON (escaped for safe terminal display):"
FILES = ["a.js", "b.js"]
CASES = ("429", "no-usage", "user-stop", "user-decline", "tty-change")


class HeadlessChild:
    """The kernel fixture drops all non-PTY fds; redirect files *after* it seals the process."""
    def __init__(self, args, env, root, work, pool):
        paths = [root / name for name in ("input", "events", "errors")]
        for path in paths:
            path.touch(mode=0o600)
        self.pid, self.master = pty.fork()
        if not self.pid:
            try:
                os.chdir(work)
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 48, 140, 0, 0))
                pool.install_child()
                for n, path in enumerate(paths):
                    fd = os.open(path, os.O_RDONLY if n == 0 else os.O_WRONLY)
                    os.dup2(fd, n)
                    os.close(fd)
                os.execve(args[0], args, env)
            except BaseException as error:
                os.write(2, str(error).encode())
                os._exit(95)
        self.events, self.errors = paths[1:]
        self.tty, self.pos, self.exit = b"", 0, None

    def pump(self):
        if select.select([self.master], [], [], .02)[0]:
            try:
                self.tty += os.read(self.master, 65536)
            except OSError as error:
                # The child briefly closes stdin/out/err on the slave before
                # the real CLI reopens /dev/tty. EIO alone is not child exit.
                if error.errno != errno.EIO:
                    raise
                time.sleep(.002)
        if self.exit is None:
            joined, status = os.waitpid(self.pid, os.WNOHANG)
            if joined:
                self.exit = os.waitstatus_to_exitcode(status)

    def send(self, value):
        os.write(self.master, value)

    def finish(self):
        until = time.monotonic() + 15
        while self.exit is None and time.monotonic() < until:
            self.pump()
        assert self.exit is not None, "scheduler/approval did not join after the first cause"
        return self.exit

    def close(self):
        if self.exit is None:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
        os.close(self.master)


def next_view(proc):
    start = proc.pos
    until = time.monotonic() + 15
    while proc.exit is None and time.monotonic() < until:
        proc.pump()
        match = ACTION.search(proc.tty, proc.pos)
        if match:
            proc.pos = match.end()
            if match.group(1):
                return disclosed(proc.tty[start:proc.pos]), match.group(1)
            proc.send(b"\n")
    raise AssertionError(("missing native disclosure", proc.exit, proc.errors.read_text()[-400:]))


def role_view(proc, wire, role):
    body, code = next_view(proc)
    assert b"Role: " + role.encode() + b"Provider:" in body
    first, last = body.split(GENERATE, 1)
    raw = [unquote(first.split(COUNT, 1)[1]), unquote(last.split(b"One-use local consent.", 1)[0])]
    payload = json.loads(json.loads(raw[1])["input"][1]["content"])
    task = json.loads(payload["task"])
    wire.bind_run(task["run_id"])
    wire.assert_quiet()
    response = envelope("ok", role, payload, task, FILES, [], [])
    return code, raw, task, response


def finish_case(mode, proc, wire, first_id, second_id):
    exit_code = proc.finish()
    if mode in ("user-stop", "user-decline", "tty-change"):
        wire.held_closed()
    wire.finish()  # Every unused slot reached EOF with zero bytes, including after teardown.
    assert len(wire.frames) == 4
    rows = [json.loads(line) for line in proc.events.read_bytes().splitlines()]
    finished = [row for row in rows if row["type"] == "finished"]
    assert len(finished) == 1 and rows[-1] == finished[0]
    final = finished[0]
    assert final["patch_export"]["status"] == "not_exported" and not final["patch_export"]["original_applied"]
    report = final["report"]
    assert report["run_id"] == wire.run_id and report.get("last_reviewed_round") is None
    assert not report["unresolved_findings"] and len(report["checks"]) == 2
    assert all(c["status"] == "skipped" for c in report["checks"])
    usage = report["usage"]
    assert (usage["total_input_tokens"], usage["total_output_tokens"], usage["total_tokens"],
            usage["held_unconfirmed_tokens"], usage["unconfirmed_submitted"], usage["unconfirmed_reserved"]) == (3, 2, 5, 28, 1, 0)
    assert usage["by_role"]["coordinator"]["requests"] == 1 and usage["by_role"]["worker"]["requests"] == 0
    assert usage["by_role"]["worker"]["held_unconfirmed_tokens"] == 28
    outcome, summary = report["outcome"], report["summary"]
    tasks = {t["id"]: t for t in report["tasks"]}
    assert set(tasks) == {first_id, second_id} and tasks[second_id]["status"] == "cancelled"
    if mode == "429":
        reason = {"kind": "provider_refused", "role": "worker", "provider_id": "openai", "http_status": 429}
        pauses = [row["reason"] for row in rows if row["type"] == "paused"]
        assert exit_code == 1 and pauses == [reason] and outcome == {"status": "paused", "reason": reason}, outcome
        assert summary == "paused: worker on 'openai': rate or quota limit (HTTP 429); no automatic retry or fallback", summary
        assert tasks[first_id]["status"] == "blocked" and "HTTP 429" in tasks[first_id]["reason"]
    elif mode == "no-usage":
        cause = f"UnverifiedUsage: response did not include a usage receipt (openai/{MODEL})"
        reason = "counted provider run first frozen by worker: " + cause
        assert exit_code == 1 and outcome == {"status": "blocked", "reason": reason} and summary == reason, outcome
        assert tasks[first_id]["status"] == "blocked" and cause in tasks[first_id]["reason"]
        assert not any(row["type"] == "paused" for row in rows)
    elif mode == "tty-change":
        reason = "foreground terminal, geometry or input state changed"
        assert exit_code == 1 and outcome == {"status": "blocked", "reason": reason} and reason in summary, (outcome, summary)
    else:
        assert exit_code == 130 and outcome == {"status": "cancelled"}, (outcome, summary)
        reason = "run cancelled during native approval" if mode == "user-stop" else "user rejected the native approval"
        assert reason in summary or (mode == "user-stop" and "user stopped the run" in summary), summary
    print(f"headless peer {mode}: {outcome['status']}; 4 approved HTTP frames, 5 settled + 28 held; no sibling dispatch/export")


def run(binary, mode):
    with tempfile.TemporaryDirectory(prefix="oms-headless-peer-") as tmp:
        root = Path(tmp)
        work, config, scratch = root / "project", root / "config", root / "tmp"
        for path in (work, config, scratch):
            path.mkdir(mode=0o700)
        for path in FILES:
            (work / path).write_text(BASE)
        (work / "unused").write_text(UNSELECTED)
        (config / "providers.json").write_text('{"providers":[{"builtin":"openai"}]}')
        (config / "state.json").write_text(json.dumps({"provider": "builtin/openai", "model": MODEL, "active": True}))
        env = {"HOME": tmp, "SAKANA_HOME": str(config), "TMPDIR": str(scratch), "PATH": os.defpath,
               "TERM": "xterm-256color", "CI": "1", "OPENAI_API_KEY": KEY}
        args = [binary, "-C", str(work), "--deny-network", "--no-web-search", "--model", "openai/" + MODEL,
                "--json", "swarm", "--project-file", "a.js", "--project-file", "b.js",
                "--check-js", "a.js", '[{"input":2,"expected":4}]', "--check-js", "b.js", '[{"input":2,"expected":6}]',
                "--budget", "100", "--agents", "2", "--rounds", "1", "repair synthetic functions"]
        with SealedLoopbackPool(count=12) as pool:
            proc = HeadlessChild(args, env, root, work, pool)
            wire = Wire(pool.parent_after_fork())
            try:
                view, code = next_view(proc)
                assert b"Swarm independent project worktree approval" in view
                wire.assert_quiet()
                proc.send(code + b"\n")
                code, raw, _, response = role_view(proc, wire, "coordinator")
                proc.send(code + b"\n")
                wire.role(raw, response)
                code, raw, first, response = role_view(proc, wire, "worker")
                proc.send(code + b"\n")
                wire.role(raw, response, hold=True)
                # The first authorized generation is already on the wire. Do
                # not release it until the other exact disclosure is complete;
                # never send the second code, before or after the peer stops.
                _, _, second, _ = role_view(proc, wire, "worker")
                first_id, second_id = first["task"]["id"], second["task"]["id"]
                assert {first_id, second_id} == {"repair-a", "repair-b"}
                wire.held_open()
                if mode in ("429", "no-usage"):
                    sock, response = wire.held
                    wire.held = None
                    if mode == "429":
                        sock.sendall(b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    else:
                        del response["usage"]
                        wire.reply(sock, response)
                elif mode == "user-stop":
                    proc.send(b"\x03")
                elif mode == "user-decline":
                    proc.send(b"no\n")
                else:
                    assert mode == "tty-change"
                    fcntl.ioctl(proc.master, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 110, 0, 0))
                finish_case(mode, proc, wire, first_id, second_id)
                assert all((work / f).read_text() == BASE for f in FILES) and (work / "unused").read_text() == UNSELECTED
                assert not list(scratch.glob("oms-swarm-export-*"))
                assert all(x.encode() not in proc.events.read_bytes() + proc.errors.read_bytes() + proc.tty for x in (KEY, UNSELECTED))
            finally:
                proc.close()


if __name__ == "__main__":
    if not __debug__ or sys.platform != "linux":
        raise SystemExit("Linux and active assertions required")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    for case in sys.argv[2:] or CASES:
        assert case in CASES
        run(binary, case)
