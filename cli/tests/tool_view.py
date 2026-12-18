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
from login_picker import terminal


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
    helper = root / "wl-copy"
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
        send(b"\x1b")  # clear committed search
        time.sleep(.2)
        send(b"f")
        see("Filter: failed")
        send(b"r")
        see("running")
        send(b"\x1b")
        see("Ask")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), server.server_port)
        finally:
            server.shutdown()
