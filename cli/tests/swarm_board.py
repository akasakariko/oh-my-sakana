"""Exercise the passive swarm board on a real, signed-out PTY.

The terminal is real; there is no provider, credential, swarm run, or worker.
The synthetic active-event tests live in tui::app::swarm and tui::runtime.
"""
import os
from pathlib import Path
import re
import sys
import tempfile

from fullscreen import ALT_ENTER, ALT_LEAVE, SHELL, caret_has, has, terminal

F7, ESC = b"\x1b[18~", b"\x1b"


def empty_composer(state):
    # Short signed-out screens use the login shortcut as the placeholder.
    return caret_has("Ask OMS")(state) or caret_has("/login")(state)


def exercise(binary, *, classic, resize):
    columns, rows = (36, 18) if resize else (100, 30)
    expected = "normal" if classic else "alternate"
    with tempfile.TemporaryDirectory() as home:
        root = Path(home)
        work = root / "workspace"
        cfg = root / "config"
        (work / ".sakana").mkdir(parents=True)
        cfg.mkdir()
        (work / ".sakana/config.toml").write_text(
            "[runtime.middleware_activation]\nenabled = false\n", encoding="utf-8")
        env = {"HOME": home, "SAKANA_HOME": str(cfg), "PATH": os.defpath, "CI": "1",
               "TERM": "xterm-256color", "SAKANA_THEME": "dark"}
        args = ["--deny-network", "--no-web-search", "--permission-mode", "read-only"]
        if classic:
            args.append("--classic")
        with terminal(binary, work, env, columns, rows, args, None, shell=True) as ui:
            start = ui.wait(empty_composer, "signed-out chat starts")
            assert start["type"] == expected, start
            assert ui.wire.count(ALT_ENTER) == (0 if classic else 1)
            assert ALT_LEAVE not in ui.wire

            draft = "keep-界-draft"
            ui.paste(draft)
            ui.wait(caret_has(draft), "keep unsent CJK draft")
            ui.key(F7)
            board = ui.wait(lambda st: has(st, "Swarm Board") and has(st, "esc back"), "F7 board")
            assert board["type"] == "alternate" and not has(board, draft), board
            assert ui.wire.count(ALT_ENTER) == 1 and ALT_LEAVE not in ui.wire
            ui.key(b"c")
            ui.wait(lambda st: has(st, "swarm is not running"), "no correction without active run")
            ui.key(b"x")
            ui.wait(lambda st: has(st, "swarm is already stopped"), "honest idle stop result")

            if resize:
                ui.resize(20, 5)
                short = ui.wait(lambda st: len(st["live"]) == 5 and has(st, "Swarm Board"),
                                "20x5 board frame")
                assert short["type"] == "alternate", short
                ui.resize(36, 18)
                ui.wait(lambda st: len(st["live"]) == 18 and has(st, "esc back"), "expanded board")

            ui.key(ESC)
            returned = ui.wait(
                lambda st: st["type"] == expected and caret_has(draft)(st)
                and not has(st, "Swarm Board"), "Esc returns to same draft")
            assert returned["type"] == expected
            assert ui.wire.count(ALT_ENTER) == 1
            assert ui.wire.count(ALT_LEAVE) == (1 if classic else 0)

            if resize:
                # Editing across a separate resize must change the draft just
                # once, without a lost key or a ghost from the board.
                ui.resize(25, 8)
                # Witness the narrow reflow separately: a key frame from the
                # old geometry could otherwise win before SIGWINCH is read.
                ui.wait(caret_has(draft), "narrow reflow with an editable draft")
                ui.key(b"Z")
                ui.wait(caret_has(draft + "Z"), "type in the resized returned draft")
                ui.resize(36, 18)
                ui.wait(caret_has(draft + "Z"), "restore the resized draft")

            # Do not submit the draft. ^C clears it; /exit is a local command.
            ui.key(b"\x03")
            ui.wait(empty_composer, "discard test-only draft")
            ended = ui.quit()
            assert ui.wire.count(ALT_ENTER) == ui.wire.count(ALT_LEAVE) == 1
            assert b"\x1b[3J" not in ui.wire, "board or exit purged terminal history"
            tokens = re.findall(r"PRE-OMS-SHELL-\d{2}", "\n".join(ended["history"] + ended["live"]))
            # The small test VT has no primary-buffer reflow on resize.
            # Its original offscreen scrollback is still an exact witness.
            if resize:
                expected_history = SHELL[:len(SHELL) - rows + 1]
                assert tokens[:len(expected_history)] == expected_history, tokens
            else:
                assert tokens == SHELL, tokens


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    for classic in (False, True):
        for resize in (False, True):
            exercise(binary, classic=classic, resize=resize)
            print(f"passive board: {'classic' if classic else 'default fullscreen'}, "
                  f"{'20x5 and typing resize' if resize else '100x30'}: passed")
