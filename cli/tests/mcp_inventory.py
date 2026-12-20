"""Signed-out local /mcp inventory with independent user and workspace declarations."""
import os
import sys
import tempfile
from pathlib import Path

from login_picker import terminal, visible


def exercise(binary, base):
    work, home = base / "work", base / "home"
    user = home / ".sakana"
    user.mkdir(parents=True)
    workspace = work / ".sakana"
    workspace.mkdir(parents=True)
    (user / "config.toml").write_text(
        '[runtime.mcp.servers.fixture]\ntransport="stdio"\ncommand="private-fixture-command"\n')
    (workspace / "config.toml").write_text(
        '[runtime.mcp.servers.local]\ntransport="streamable-http"\nurl="http://127.0.0.1/private-path"\n')
    env = dict(HOME=str(home), SAKANA_HOME=str(user), PATH=os.defpath,
               TERM="xterm-256color", SAKANA_THEME="dark")
    with terminal(binary, env, work) as (send, see, _, submit, stream):
        see("Use /login")
        submit("/mcp")
        see("MCP inventory (offline)")
        see("connections not checked")
        see("user: fixture")
        see("workspace: local")
        see("streamable-http")
        assert not visible(stream, "private-fixture-command")
        assert not visible(stream, "private-path")
        send(b"\x1b")
        submit("/status")
        see("Status")
    for transcript in user.rglob("*.jsonl"):
        assert "private-fixture-command" not in transcript.read_text()
        assert "user: fixture" not in transcript.read_text()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(str(Path(sys.argv[1]).resolve()), Path(tmp))
