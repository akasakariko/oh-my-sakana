"""Linux release-CLI guards for the opt-in fixed OMS login verifier.

Checks parser help, signed-out startup, the real interactive setup and the
real headless unavailable-worker path. This deliberately does NOT run a
checker or mint a result. All files are temporary; socket/connect are denied
in every child, so neither a verifier nor any model can be contacted.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest.mock import patch

from fullscreen import Screen, caret_has, has
from swarm_board import empty_composer
from swarm_consent import receive_approval_view
from swarm_headless_native import (TerminalChild, deny_socket_egress,
                                   drain_inert_access, watch_inert_vault)
from swarm_live_board import (GUIDE, GUARD, PROJECT_TITLE, ROLE_TITLE, assert_no_private_tree,
                              blocked_terminal, setup_field, setup_open)

FILE = "cli/src/prefs.rs"
FLAG = "--check-oms-login"
TASK = "/swarm fix the saved login selection"
UNAVAILABLE = "fixed OMS login verifier unavailable"


def run(binary):
    with tempfile.TemporaryDirectory(prefix="oms-fixed-login-") as home:
        root = Path(home)
        project, cfg, scratch = (root / name for name in ("project", "cfg", "scratch"))
        for folder in (project, cfg, scratch):
            folder.mkdir(mode=0o700)
        (project / ".sakana").mkdir()
        (project / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled=false\n")
        selected, unselected = project / FILE, project / "unselected.txt"
        selected.parent.mkdir(parents=True)
        selected.write_bytes(b"// synthetic ineligible fixture, not enrolled or executed\n")
        unselected.write_bytes(b"untouched\n")
        env = {"HOME": home, "SAKANA_HOME": str(cfg), "TMPDIR": str(scratch),
               "TMP": str(scratch), "TEMP": str(scratch), "PATH": os.defpath,
               "TERM": "xterm-256color", "CI": "1", "SAKANA_THEME": "dark"}

        for args in [[], ["swarm"]]:
            result = subprocess.run([binary, *args, "--help"], env=env, cwd=project,
                                    stdin=subprocess.DEVNULL, capture_output=True, check=True,
                                    preexec_fn=deny_socket_egress, timeout=10)
            help_text = result.stdout.decode()
            assert (FLAG in help_text) == bool(args)
            if args:
                assert FILE in help_text and "--check-json" in help_text and "--check-js" in help_text

        # Watch both a selected file and an unrelated one. The positive
        # controls prove this detector observes a real open on these files.
        watched = [watch_inert_vault(path) for path in (selected, unselected)]
        try:
            for classic in (False, True):
                with patch.object(Screen, "receive", receive_approval_view):
                    with blocked_terminal(binary, project, env, classic, model=None, plain=True) as ui:
                        first = ui.wait(empty_composer, "ordinary signed-out startup")
                        assert GUARD in ui.wire and not has(first, GUIDE) and not has(first, ROLE_TITLE)
                        ui.paste("ordinary unsent draft")
                        ui.wait(caret_has("ordinary unsent draft"), "normal editable draft")
                        ui.key(b"\x03")
                        ui.wait(empty_composer, "clear draft without sending")
                        setup_open(ui, TASK)
                        setup_field(ui, FILE)
                        choice = ui.wait(lambda s: has(s, GUIDE) and has(s, "[l] Fixed OMS login"),
                                         "fixed option for only the typed exact path")
                        assert all(has(choice, k) for k in ("[j]", "[s]", "[n]", "[x]"))
                        ui.key(b"l")
                        summary = ui.wait(lambda s: has(s, "1 required check(s).") and has(s, "Pinned public OMS base:"),
                                          "one check on a pinned base; no auto-approval")
                        assert not has(summary, PROJECT_TITLE) and not has(summary, ROLE_TITLE)
                        ui.key(b"r")
                        blocked = ui.wait(lambda s: UNAVAILABLE.replace(" ", "") in
                                          "".join("".join(s["live"]).split()) and caret_has(TASK)(s),
                                          "unavailable worker blocks before roles and keeps draft")
                        assert not has(blocked, PROJECT_TITLE) and not has(blocked, ROLE_TITLE)
                        assert_no_private_tree(scratch)
                        ui.key(b"\x03")
                        ui.wait(empty_composer, "native request left the original draft editable")
                        ui.quit()
                assert all(not drain_inert_access(fd) for fd in watched)

            # Invalid provider in an empty account: worker preflight must win
            # before profile resolution. No consent text is supplied on stdin.
            child = TerminalChild([binary, "-C", str(project), "--model", "not-enrolled/unused",
                                   "--json", "swarm", "--project-file", FILE, FLAG, "repair"],
                                  env, deny=True)
            try:
                assert child.finish(timeout=20) != 0
                assert UNAVAILABLE.encode() in child.out + child.err, (child.out, child.err)
                assert b"Type " not in child.tty and b"role approval" not in child.tty
                assert_no_private_tree(scratch)
            finally:
                child.close()
            assert all(not drain_inert_access(fd) for fd in watched)
        finally:
            for fd in watched:
                os.close(fd)
        assert selected.read_bytes() == b"// synthetic ineligible fixture, not enrolled or executed\n"
        assert unselected.read_bytes() == b"untouched\n"


if __name__ == "__main__":
    if not sys.platform.startswith("linux"):
        raise SystemExit("requires Linux terminal, inotify and socket-denial guard")
    run(str(Path(sys.argv[1]).resolve()))
    print("fixed-login CLI: help, signed-out classic/fullscreen guide and explicit headless denial passed; no check executed")
