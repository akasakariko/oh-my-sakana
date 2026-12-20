"""Ctrl+O in a real PTY, with two loopback tool calls and a private clipboard stub."""
import http.server
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time

from headless_tool_status import Fixture
from login_picker import see_notice_expire, terminal


def exercise(binary, root, port):
    work = root / "work"
    config = root / "config"
    work.mkdir()
    config.mkdir()
    # Fixture requests read_file on "empty" and "missing". Only the former
    # exists. Its middle is deliberately longer than a screen.
    (work / "empty").write_text("needle-42\n" + "fixture-line\n" * 45 + "X" * 5000 + "\nfinal-line")
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (config / "providers.json").write_text(json.dumps({"providers": [{
        "id": "local", "base_url": f"http://127.0.0.1:{port}", "reasoning_efforts": ["low"],
    }]}))
    for name in ("wl-copy", "pbcopy"):
        helper = root / name
        helper.write_text('#!/bin/sh\ncat > "$HOME/clipboard.tmp" && mv "$HOME/clipboard.tmp" "$HOME/clipboard"\n')
        helper.chmod(0o700)
    env = {"PATH": str(root) + ":" + os.defpath, "TERM": "xterm-256color", "HOME": str(root),
           "SAKANA_HOME": str(config), "SAKANA_THEME": "dark"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    with terminal(binary, env, work, "--model", "local/local", "--no-web-search") as ui:
        send, see, _, submit, _ = ui
        see("Ask")
        submit("synthetic tool viewer test")
        see("done")
        send(b"\x0f")
        see("Tool calls")
        send(b"/needle-42")
        see("needle-42")
        send(b"\x1b")
        time.sleep(.2)
        # A second search still runs inside the viewer after Escape.
        send(b"/needle-42")
        see("needle-42")
        send(b"\r")  # commit search
        time.sleep(.15)
        send(b"\r")  # fold the call
        time.sleep(.15)
        send(b"Y")
        see("Copied available output (truncated)")
        output = (root / "clipboard").read_text()
        assert "needle-42" in output and "final-line" in output and output.count("fixture-line") == 45
        assert "…[line truncated; 5000 bytes total]" in output and "X" * 5000 not in output
        send(b"y")
        see("Copied command")
        command = (root / "clipboard").read_text()
        assert "read_file" in command and '"empty"' in command and "fixture-line" not in command
        see_notice_expire(see, "Copied command")
        send(b"\x1b")  # clear committed search
        time.sleep(.2)
        send(b"f")
        see("Filter: failed")
        send(b"r")
        see("running")
        send(b"\x1b")
        see("Ask")


class MarkerFixture(Fixture):
    """Only loopback, with deterministic synthetic tools, never credentials."""
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.step += 1

        def call(index, name, **args):
            return {"type": "response.output_item.done", "output_index": index, "item": {
                "type": "function_call", "call_id": f"mark-{self.server.step}-{index}",
                "name": name, "arguments": json.dumps(args)}}

        if self.server.step == 1:
            events = [call(0, "read_file", path="界面.txt"),
                      call(1, "read_file", path="missing.txt"),
                      call(2, "bash", command="printf '完成'"),
                      call(3, "write_file", path="改动.txt", content="新内容")]
        elif self.server.step == 3:
            events = [call(0, "bash", command="printf ready > started; exec sleep 45")]
        else:
            events = [{"type": "response.output_text.delta", "delta": "marker-finished"}]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                                for e in events).encode())


def markers(binary, root, port):
    """An interrupted shell remains cancelled after resume on a narrow, colorless TTY."""
    work = root / "work"
    cfg = root / "config"
    work.mkdir()
    cfg.mkdir()
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    # A successful read can return these exact bytes; never mistake that for a cancellation.
    (work / "界面.txt").write_text("error: cancelled")
    (cfg / "providers.json").write_text(json.dumps({"providers": [{
        "id": "local", "base_url": f"http://127.0.0.1:{port}", "reasoning_efforts": ["low"],
    }]}))
    env = {"HOME": str(root), "PATH": os.defpath, "SAKANA_HOME": str(cfg),
           "SAKANA_THEME": "dark", "TERM": "xterm-256color"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    # The isolated fixture supplies every command; host-specific sandbox
    # availability is not what this terminal regression is testing.
    opts = ("--model", "local/local", "--no-web-search", "--permission-mode", "full-access")
    with terminal(binary, env, work, *opts, columns=54) as (send, see, _, submit, _stream):
        see("Ask")
        submit("marker fixture")
        see("marker-finished")
        see("><> Read  界面.txt")
        see("><> Wrote  改动.txt")
        see("│ 完成")
        assert (work / "改动.txt").read_text() == "新内容"
        submit("marker interrupt")
        # The dispatch actually entered the shell; observing its begin event alone
        # would let a fast Escape test cancellation before the command even runs.
        deadline = time.monotonic() + 20
        while not (work / "started").exists():
            assert time.monotonic() < deadline, "synthetic shell did not start"
            time.sleep(.05)
        see("><> Ran")
        send(b"\x1b")
        see("cancelled")
        see("Interrupted")
    session = next((work / ".sakana/sessions").glob("*.jsonl"))
    rows = [json.loads(line) for line in session.read_text().splitlines()]
    marked = [r for r in rows if r.get("tool_interruption") == "cancelled"]
    assert len(marked) == 1 and marked[0]["tool_call_id"] == "mark-3-0", marked
    # Resume the same recorded session at both sides of the layout boundary.
    # Ctrl+O reserves its own selection gutter; its card width, not the whole
    # terminal width, determines which mark fits.
    for columns, term, chat_marker, list_marker in [
        (80, "xterm-256color", "><>", "><>"),
        (40, "xterm-256color", "><>", "◆"),
        (32, "xterm-256color", "◆", "◆"),
        (80, "linux", "◆", "◆"),
    ]:
        with terminal(binary, {**env, "TERM": term, "NO_COLOR": "1"}, work, *opts, "resume", session.stem,
                      columns=columns) as (send, see, *_):
            see(f"{chat_marker} Read  界面.txt")
            see(f"{chat_marker} Read  failed")
            see(f"{chat_marker} Ran  cancelled")
            see("● marker-finished")  # assistant marker is independent
            send(b"\x0f")
            see("Tool calls")
            see(f"{list_marker} Ran  cancelled")


class GroupFixture(Fixture):
    """Pause the provider between responses so the inline group stays live for F3."""
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.step += 1

        def tool(index, call_id, name, **args):
            return {"type": "response.output_item.done", "output_index": index, "item": {
                "type": "function_call", "call_id": call_id, "name": name,
                "arguments": json.dumps(args)}}

        if self.server.step == 1:
            events = [tool(0, "write-a", "write_file", path="alpha.txt", content="first"),
                      tool(1, "write-b", "write_file", path="beta.txt", content="second")]
        elif self.server.step == 2:
            self.server.results = {i["call_id"]: i["output"] for i in body["input"]
                                   if i.get("type") == "function_call_output"}
            if not self.server.release.wait(90):
                return self.send_error(504)
            events = [tool(0, "missing", "read_file", path="missing.txt")]
        else:
            events = [{"type": "response.output_text.delta", "delta": "group-finished"}]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                                for e in events).encode())


def groups(binary, root, server):
    work, config = root / "work", root / "config"
    work.mkdir()
    config.mkdir()
    (work / ".sakana").mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (config / "providers.json").write_text(json.dumps({"providers": [{
        "id": "local", "base_url": f"http://127.0.0.1:{server.server_port}",
        "reasoning_efforts": ["low"]}]}))
    env = {"HOME": str(root), "PATH": os.defpath, "SAKANA_HOME": str(config),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    opts = ("--model", "local/local", "--no-web-search", "--permission-mode", "workspace-write")
    with terminal(binary, env, work, *opts, columns=80) as (send, see, _, submit, _):
        see("Ask")
        submit("file groups fixture")
        see("><> Wrote  2 files")
        send(b"\x1bOR")  # xterm F3: expand the running turn's completed file calls
        see("wrote 5 bytes to alpha.txt")
        see("wrote 6 bytes to beta.txt")
        send(b"\x1bOR")
        see("><> Wrote  2 files")
        server.release.set()
        see("group-finished")
        see("Read  failed")
        send(b"\x0f")
        see("Tool calls")
        send(b"/alpha.txt")
        see("alpha.txt")
    # UI folding must not send a summary to the model or rewrite either file.
    assert server.results == {"write-a": "wrote 5 bytes to alpha.txt",
                              "write-b": "wrote 6 bytes to beta.txt"}, server.results
    assert (work / "alpha.txt").read_text() == "first" and (work / "beta.txt").read_text() == "second"
    session = next((work / ".sakana/sessions").glob("*.jsonl"))
    with terminal(binary, env, work, *opts, "resume", session.stem, columns=32) as (send, see, *_):
        see("◆ Wrote  2 files")
        see("Read  failed")
        send(b"\x0f")
        see("Tool calls")
        send(b"/beta.txt")
        see("beta.txt")

    # An archived, ordinary attachment-only user input is still a boundary.
    # Supply only metadata: the renderer has no reason to open any attachment.
    def call(call_id, path):
        return [{"type": "message", "ts": 1, "role": "assistant", "content": "", "tool_calls": [
                    {"id": call_id, "type": "function", "function": {"name": "write_file",
                     "arguments": json.dumps({"path": path, "content": call_id})}}]},
                {"type": "message", "ts": 1, "role": "tool", "tool_call_id": call_id,
                 "exit_code": 0, "content": "recorded " + call_id}]
    archived = session.with_name("0000000017000-a61bb123.jsonl")
    secret_label = "not-on-screen-or-needed.png"
    records = [{"type": "message", "ts": 1, "role": "user", "content": "archive fixture"},
               *call("a", "same.txt"), *call("b", "./same.txt"),
               {"type": "message", "ts": 1, "role": "user", "content": "",
                "attachments": [{"name": secret_label, "mime": "image/png", "size": 7,
                                 "sha256": "0" * 64, "path": "absent/" + secret_label}]},
               *call("c", "after-a.txt"), *call("d", "after-b.txt"),
               {"type": "message", "ts": 1, "role": "assistant", "content": "archive-finished"}]
    archived.write_text("".join(json.dumps(row) + "\n" for row in records))
    with terminal(binary, env, work, *opts, "resume", archived.stem, columns=80) as (send, see, _, _, stream):
        see("><> Wrote  2 calls · same.txt")
        see("▌ [1 attachment]")
        see("><> Wrote  2 files")
        see("archive-finished")
        assert secret_label.encode() not in stream
        send(b"\x0f")
        see("Tool calls")
        send(b"/after-b.txt")
        see("after-b.txt")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), server.server_port)
        finally:
            server.shutdown()

    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), MarkerFixture) as server:
        server.step = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            markers(str(Path(sys.argv[1]).resolve()), Path(tmp), server.server_port)
        finally:
            server.shutdown()

    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), GroupFixture) as server:
        server.step, server.release = 0, threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            groups(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            server.release.set()
            server.shutdown()
