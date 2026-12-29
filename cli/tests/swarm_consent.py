"""Signed-out real PTY tests for the memory-only swarm consent boundary.

No provider, command executor, networking, or real checkout is used.
Run with Python 3 and the built OMS binary.
"""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from unittest.mock import patch

from fullscreen import SHELL, Screen, caret_has, has, terminal
from swarm_board import empty_composer

TITLE = "Swarm private scratch approval"
CANCELLED = "Private scope was not approved"
START = "/swarm --scratch ordinary synthetic task"
SYNC_RECEIVE = Screen.receive


def receive_approval_view(self, timeout):
    # Critical AltScreen paints flush directly, not with the synchronized
    # chat renderer's trailer. Feed the real bytes to the same VT parser.
    state = SYNC_RECEIVE(self, timeout)
    if state is None and self.pending:
        frame, self.pending = self.pending, bytearray()
        return self.parse(frame)
    return state


def composer_command(ui, command):
    ui.paste(command)
    ui.wait(caret_has(command), "slash command at the composer")
    ui.key(b"\r")


def open_scope(ui):
    composer_command(ui, START)
    state = ui.wait(
        lambda s: has(s, TITLE) and has(s, "Esc cancels"),
        "exact flushed scratch consent",
    )
    for expected in (
        "Scope: scratch.rs - virtual slot 1",
        "Initial contents (revision 0, no final newline):",
        "fn scratch_example() {}",
        "Memory only. No project files, provider, or workers.",
        "No changes will be applied to your checkout.",
    ):
        assert has(state, expected), state
    text = "\n".join(state["live"])
    code = re.search(r"Type (\d+) and press Enter", text).group(1)
    dest = re.search(r"Destination: memory-([0-9a-f]{32})", text).group(1)
    assert state["type"] == "alternate", state
    assert not has(state, "fn untouched() {}"), state
    return code, dest


def enter_code(ui, code, before_enter=None):
    entered = ""
    for digit in code:
        entered += digit
        ui.key(digit.encode())
        ui.wait(lambda s: has(s, f"Entered: {entered}_"), "direct raw digit on consent surface")
    if before_enter is not None:
        before_enter()
    wire_offset = len(ui.wire)
    ui.key(b"\r")
    return wire_offset


def aborted(ui):
    return ui.wait(
        lambda s: has(s, CANCELLED) and not has(s, TITLE) and empty_composer(s),
        "denied scope never sends input to the normal composer",
    )


def run(binary, *, classic, resize_only=False):
    with tempfile.TemporaryDirectory() as home:
        root = Path(home)
        work = root / "project"
        config = root / "config"
        config.mkdir()
        (work / ".sakana").mkdir(parents=True)
        (work / ".sakana/config.toml").write_text(
            "[runtime.middleware_activation]\nenabled = false\n", encoding="utf-8")
        collision = work / "scratch.rs"
        collision.write_bytes(b"fn untouched() {}")
        env = {
            "HOME": home, "SAKANA_HOME": str(config), "PATH": os.defpath,
            "TERM": "xterm-256color", "SAKANA_THEME": "dark", "CI": "1",
        }
        args = ["--deny-network", "--no-web-search", "--permission-mode", "workspace-write"]
        if classic:
            args.append("--classic")
        with patch.object(Screen, "receive", receive_approval_view):
            with terminal(binary, work, env, 100, 30, args, None, shell=True) as ui:
                ui.wait(empty_composer, "start signed-out session")
                if resize_only:
                    open_scope(ui)
                    ui.resize(40, 20)
                    aborted(ui)
                    # This small VT deliberately truncates the retained
                    # primary viewport on a row shrink. History-preservation
                    # assertions belong to the separate no-resize run.
                    ui.quit()
                    assert collision.read_bytes() == b"fn untouched() {}"
                    return

                # A VT sends a focus-out report only while DECSET 1004 is on.
                # Observe the actual emitted sequences rather than unconditionally
                # injecting an input that ordinary terminals would never produce.
                assert b"\x1b[?1004h" not in ui.wire
                open_scope(ui)
                assert b"\x1b[?1004h" in ui.wire
                ui.key(b"\x1b[O")
                aborted(ui)
                assert ui.wire.rfind(b"\x1b[?1004l") > ui.wire.rfind(b"\x1b[?1004h")

                old_code, old_dest = open_scope(ui)
                ui.key(b"\x1b")
                aborted(ui)
                _, dest = open_scope(ui)
                assert dest != old_dest
                ui.key(b"\r")
                aborted(ui)
                code, _ = open_scope(ui)
                ui.paste(code)
                aborted(ui)
                code, _ = open_scope(ui)
                assert code != old_code
                enter_code(ui, old_code)
                aborted(ui)
                code, dest = open_scope(ui)
                enter_code(ui, code)
                blocked = ui.wait(
                    lambda s: has(s, f"private-{dest}-1 (blocked)") and empty_composer(s),
                    "only approved displayed destination admitted, no workers",
                )
                assert not has(blocked, TITLE)
                composer_command(ui, "/swarm status")
                ui.wait(lambda s: has(s, "no restricted executor"), "truthful blocked reason")
                ui.key(b"\x1b")
                ui.wait(empty_composer, "return to ordinary conversation")
                draft = "keep-界-draft"
                ui.paste(draft)
                ui.wait(caret_has(draft), "ordinary draft still editable")
                ui.key(b"\x03")
                ui.wait(empty_composer, "clear synthetic draft")
                ended = ui.quit()
                assert b"\x1b[3J" not in ui.wire, "consent purged native history"
                history = "\n".join(ended["history"] + ended["live"])
                assert re.findall(r"PRE-OMS-SHELL-\d{2}", history) == SHELL
                assert TITLE not in history and "fn scratch_example() {}" not in history
            assert collision.read_bytes() == b"fn untouched() {}"
        result = subprocess.run(
            [binary, "--json", "--deny-network", "--model", "never-resolve/no-model",
             "swarm", "ordinary synthetic task"],
            cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, check=False,
            timeout=15,
        )
        assert result.returncode == 1, result
        assert b"no workers started" in result.stdout and b"turn.failed" in result.stdout, result
        assert TITLE.encode() not in result.stdout, result


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    for classic in (False, True):
        run(binary, classic=classic)
        run(binary, classic=classic, resize_only=True)
        print(f"signed-out scratch consent ({'classic' if classic else 'fullscreen'}): passed")
