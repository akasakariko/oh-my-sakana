"""Witness a genuinely admitted private-project run waiting for native approval.

Linux only. Run with the unmodified release executable:
  python3 -B cli/tests/swarm_live_board.py /absolute/path/to/oms
No model request is approved. The child inherits a kernel socket/connect
denial, no actual account, and no configured endpoint. This witnesses real
running/approval/control, not a Worker execution or completed verification.
"""
import contextlib
import ctypes
import errno
import fcntl
import os
from pathlib import Path
import pty
import re
import socket
import struct
import sys
import tempfile
import termios
import time
from unittest.mock import patch

from fullscreen import ALT_ENTER, ALT_LEAVE, PAGE_DOWN, SHELL, Screen, caret_has, has
from pty_cleanup import close_pty_child
from swarm_board import F7, ESC, empty_composer
from swarm_consent import composer_command, enter_code, receive_approval_view
from swarm_headless_native import deny_socket_egress, drain_inert_access, watch_inert_vault
from swarm_project import submit_project_command

F9 = b"\x1b[20~"
MODEL = "gpt-6.2-sol"
FAKE_KEY = "oms199-inert-live-board-never-provider-key"
GUARD = b"LIVE-BOARD-KERNEL-EGRESS-DENIED"
PROJECT_TITLE = "Swarm independent project worktree approval"
ROLE_TITLE = "Separate counted provider role approval"
DRAFT = "keep-界-live-draft"
CORRECTION = "local-only-correction-199"
UNSENT = "cancel-this-local-correction"
COMMAND = "/swarm --project-file logic.js --check-js logic.js [{\"input\":2,\"expected\":4}] --budget 100 inspect private fixture"
SOURCE = b"raw => raw\n"
OUTSIDE = SOURCE + b"// concurrent original edit\n"
OTHER = b"UNSELECTED_BOARD_FILE\n"


@contextlib.contextmanager
def blocked_terminal(binary, work, env, classic, *, model=MODEL, plain=False):
    """Set and verify the kernel denial in the child, then exec the *original*
    binary. A failed guard cannot fall through to the executable."""
    columns, rows = 120, 42
    pid, fd = pty.fork()
    if pid == 0:
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
            os.chdir(work)
            os.closerange(3, os.sysconf("SC_OPEN_MAX"))
            deny_socket_egress()
            # Invalid fd would normally yield EBADF even in an isolated
            # network namespace. EPERM verifies our connect filter.
            libc = ctypes.CDLL(None, use_errno=True)
            assert libc.connect(-1, None, 0) == -1 and ctypes.get_errno() == errno.EPERM
            for family in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX):
                try:
                    s = socket.socket(family, socket.SOCK_STREAM)
                except OSError as exc:
                    assert exc.errno == errno.EPERM
                else:
                    s.close()
                    raise AssertionError("socket denial did not take effect")
            os.write(1, GUARD + b"\n" + ("\n".join(SHELL) + "\n").encode())
            # The kernel guard stays on even for a test of actual zero-arg
            # ordinary startup (no mode, account or model selected by us).
            args = [] if plain else ["--deny-network", "--no-web-search", "--permission-mode", "workspace-write"]
            if model is not None:  # None deliberately exercises the real saved ordinary model.
                args += ["--model", "openai/"+model]
            if classic:
                args.append("--classic")
            os.execve(binary, [binary, *args], env)
        except BaseException as exc:
            os.write(2, ("live board guarded startup failed: " + str(exc)).encode())
            os._exit(119)
    try:
        yield Screen(fd, columns, rows, None)
    finally:
        close_pty_child(pid, fd)


def rows_text(state):
    return "\n".join(state["live"])


def scope_pages(ui, title):
    state = ui.wait(lambda s: has(s, title) and has(s, "Esc cancels"), "native scope")
    seen = []
    while True:
        page = re.search(r"Page (\d+)/(\d+)", rows_text(state))
        assert page, state
        current, total = map(int, page.groups())
        assert current == len(seen)+1
        seen.append(rows_text(state))
        if current == total:
            if not re.search(r"Type \d+ and press Enter", rows_text(state)):
                state = ui.wait(lambda s: has(s, f"Page {current}/{total}") and
                                re.search(r"Type \d+ and press Enter", rows_text(s)), "final project challenge")
            seen[-1] = rows_text(state)
            code = re.search(r"Type (\d+) and press Enter", rows_text(state))
            assert code, state
            return code.group(1), "\n".join(seen)
        assert not re.search(r"Type \d+ and press Enter", rows_text(state))
        ui.key(PAGE_DOWN)
        state = ui.wait(lambda s: has(s, f"Page {current+1}/{total}"), "next exact scope page")


def pending(state):
    return has(state, "F9 approve") and not has(state, ROLE_TITLE)


def board_pending(state):
    return has(state, "Approval pending") and has(state, "Swarm Board")


def quiet(ui):
    # Allow one settling repaint from the last key; then >4 ordinary 90ms
    # ticks with no input, no new broker event and a stable approval deadline.
    # Count actual terminal traffic including empty synchronized redraws, not
    # the number of times the Python observer polled.
    until = time.monotonic() + 0.20
    while time.monotonic() < until:
        ui.receive(0.04)
    at = len(ui.wire)
    until = time.monotonic() + 0.48
    while time.monotonic() < until:
        ui.receive(0.04)
    assert len(ui.wire) == at, ("unprompted repaint while waiting", ui.wire[at:at+240])


GUIDE = "Swarm project setup"
BARE_LOGIN = "/swarm fix the login state lost when opening a new terminal"


def setup_open(ui, command):
    composer_command(ui, command)
    ui.wait(lambda s: has(s, GUIDE) and has(s, "Which existing files"), "local file setup, not scratch")


def setup_field(ui, value):
    ui.paste(value)
    ui.wait(lambda s: has(s, "> "+value+"|"), "exact guide field, not chat")
    ui.key(b"\r")


def setup_choice(ui, file):
    ui.wait(lambda s: has(s, GUIDE) and has(s, "Required check for "+file+":"),
            "check selection for this exact path")


def setup_review(ui):
    ui.wait(lambda s: has(s, GUIDE) and has(s, "[r] Review project scope"),
            "no automatic approval or model request")
    ui.key(b"r")


def guided_controls(ui, work, scratch):
    # Positive-controlled Linux observers on only these inert fixture files.
    # Start after the ordinary TUI is idle. A guide must not search for a
    # checker or open the selected/unselected contents during setup.
    selected = work/"settings.json"
    unused = work/"unselected.txt"
    watched = [watch_inert_vault(p) for p in (selected, unused, work/"logic.js")]
    try:
        setup_open(ui, BARE_LOGIN)
        setup_field(ui, "../outside")
        ui.wait(lambda s: has(s, GUIDE) and has(s, "invalid or duplicate project selection path"),
                "invalid path was refused, without dropping into scratch")
        ui.key(ESC)
        ui.wait(caret_has(BARE_LOGIN), "native command and conversation survive Esc")
        ui.key(b"\r")
        ui.wait(lambda s: has(s, GUIDE), "reopen task without typing it again")
        setup_field(ui, "logic.js")
        setup_choice(ui, "logic.js")
        ui.key(b"x")
        ui.wait(lambda s: has(s, "app-login and browser checks are not supported"),
                "cannot substitute JSON/JS for a required native login test")
        ui.key(ESC)
        ui.wait(caret_has(BARE_LOGIN), "unsupported scope did not consume draft")
        ui.key(b"\x03")
        ui.wait(empty_composer, "clear only the synthetic command")
        command = "/swarm repair JSON syntax"
        setup_open(ui, command)
        setup_field(ui, "settings.json")
        setup_choice(ui, "settings.json")
        ui.key(b"j")
        setup_review(ui)
        _, display = scope_pages(ui, PROJECT_TITLE)
        assert "Read and stage privately: settings.json" in display
        assert 'Required built-in JSON syntax: "settings.json"' in display
        assert "UNSELECTED_BOARD_FILE" not in display
        ui.key(ESC)
        ui.wait(lambda s: has(s, "Private scope was not approved") and caret_has(command)(s),
                "refusal of native project scope restores original command")
        ui.key(b"\x03")
        ui.wait(empty_composer, "same conversation accepts ordinary input")
        assert_no_private_tree(scratch)
        assert all(not drain_inert_access(fd) for fd in watched)
    finally:
        for fd in watched:
            os.close(fd)
    assert selected.read_bytes() == b"{}\n" and unused.read_bytes() == OTHER
    assert (work/"logic.js").read_bytes() == SOURCE
    print("bare task guide: rejected path and required app login; JSON exact native scope declined; no source open or edits", flush=True)


def prepare(ui, scratch, original, *, test_guide=False):
    ui.wait(empty_composer, "synthetic local model profile starts")
    assert GUARD in ui.wire
    if test_guide:
        guided_controls(ui, original.parent, scratch)
    submit_project_command(ui, COMMAND)
    code, displayed = scope_pages(ui, PROJECT_TITLE)
    assert "Read and stage privately: logic.js" in displayed
    assert "Required pure JS function:" in displayed
    for role in ("coordinator", "worker", "reviewer"):
        assert f"{role}=openai/{MODEL}" in "".join(displayed.splitlines())
    assert "No changes will be applied to your checkout" in displayed
    assert "UNSELECTED_BOARD_FILE" not in displayed
    enter_code(ui, code, before_enter=lambda: assert_no_private_tree(scratch))
    ui.wait(pending, "real Coordinator request waiting for separate direct approval")
    trees = list(scratch.glob("oms-swarm-tree-*"))
    assert len(trees) == 1 and trees[0].is_dir()
    assert set(trees[0].iterdir()) == {trees[0]/"logic.js"}
    assert (trees[0]/"logic.js").read_bytes() == SOURCE
    assert trees[0].stat().st_mode & 0o777 == 0o700
    assert original.read_bytes() == SOURCE
    return trees[0]


def assert_no_private_tree(scratch):
    assert not list(scratch.glob("oms-swarm-tree-*"))


def correction(ui):
    ui.key(b"c")
    ui.wait(lambda s: has(s, "esc cancel") and has(s, "enter send"), "correction editor")
    ui.paste(UNSENT)
    ui.wait(lambda s: has(s, UNSENT), "unsent correction is visible")
    ui.key(ESC)
    ui.wait(lambda s: board_pending(s) and not has(s, UNSENT), "cancel correction without queuing")
    ui.key(b"c")
    ui.wait(lambda s: has(s, "enter send"), "open new correction")
    ui.paste(CORRECTION)
    ui.wait(lambda s: has(s, CORRECTION), "exact broadcast correction before send")
    ui.key(b"\r")
    state = ui.wait(lambda s: has(s, "correction queued") and has(s, "not yet applied")
                    and has(s, CORRECTION), "real board append receipt and entry")
    receipt = re.search(r"correction queued for all workers \(#(\d+)\); not yet applied", rows_text(state))
    assert receipt, state
    seq = receipt.group(1)
    assert has(state, f"#{seq} r1 user (correction): {CORRECTION}"), state
    assert sum(CORRECTION in line for line in state["live"]) == 1, state
    assert not has(state, UNSENT)
    return seq


def exercise(binary, classic, stop):
    with tempfile.TemporaryDirectory(prefix="oms199-live-board-") as temp:
        root = Path(temp)
        work, account, scratch = root/"project", root/"config", root/"temporary"
        for directory in (work, account, scratch):
            directory.mkdir(mode=0o700)
        (work/".sakana").mkdir(mode=0o700)
        (work/".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        original, other = work/"logic.js", work/"unselected.txt"
        original.write_bytes(SOURCE)
        other.write_bytes(OTHER)
        (work/"settings.json").write_bytes(b"{}\n")
        # Replace the environment entirely, so no host credentials, proxy,
        # provider URL, active effort, or user settings can enter the child.
        env = {"HOME":temp,"SAKANA_HOME":str(account),"TMPDIR":str(scratch),
               "TEMP":str(scratch),"TMP":str(scratch),"PATH":os.defpath,
               "TERM":"xterm-256color","CI":"1","SAKANA_THEME":"dark",
               "SAKANA_PROVIDER":"openai","OPENAI_API_KEY":FAKE_KEY}
        with patch.object(Screen, "receive", receive_approval_view):
            with blocked_terminal(binary, work, env, classic) as ui:
                tree = prepare(ui, scratch, original, test_guide=not classic and stop)
                # The real private snapshot is already committed. An external
                # edit made after it must never be overwritten by stop/refusal.
                original.write_bytes(OUTSIDE)
                ui.paste(DRAFT)
                ui.wait(lambda s: pending(s) and caret_has(DRAFT)(s), "pending request does not steal draft")
                ui.key(F7)
                state = ui.wait(board_pending, "actual live swarm board")
                assert state["type"] == "alternate" and not has(state,DRAFT)
                assert has(state, "coordinator") and has(state,"x stop"), state
                assert not has(state, ROLE_TITLE), "arrival must never automatically open native consent"
                quiet(ui)
                seq = correction(ui)
                ui.key(ESC)
                ui.wait(lambda s: pending(s) and caret_has(DRAFT)(s), "Esc restores original draft")
                ui.key(F7)
                reopened = ui.wait(lambda s: board_pending(s) and has(s, CORRECTION),
                                   "same live append appears on reopened board")
                assert has(reopened, f"#{seq} r1 user (correction): {CORRECTION}")
                assert sum(CORRECTION in line for line in reopened["live"]) == 1
                assert not has(reopened, UNSENT)
                if stop:
                    ui.key(b"x")
                    ui.wait(lambda s: has(s,"cancelled") and has(s,"Swarm Board")
                            and not board_pending(s), "x stops and joins the real pending run")
                    ui.key(ESC)
                else:
                    ui.key(ESC)
                    ui.wait(lambda s: pending(s) and caret_has(DRAFT)(s), "close board before F9")
                    ui.key(F9)
                    scope = ui.wait(lambda s: has(s, ROLE_TITLE)
                                    and has(s, "Role: coordinator")
                                    and has(s, "Provider: openai at https://api.openai.com/v1")
                                    and has(s, "Selected OpenAI model ID: "+MODEL)
                                    and has(s, "Exact count JSON")
                                    and has(s, "Esc cancels"), "real Coordinator consent, not a preview")
                    assert not has(scope, "Role: worker")
                    # Never advance or type the provider-role challenge.
                    ui.key(ESC)
                ui.wait(lambda s: has(s, "cancelled") and caret_has(DRAFT)(s)
                        and not pending(s) and not has(s, ROLE_TITLE), "cancelled run, draft still editable")
                ui.key(F7)
                idle = ui.wait(lambda s: has(s,"cancelled") and has(s,"Swarm Board"),
                               "reaped cancellation on board")
                assert not has(idle,"verified") and not board_pending(idle)
                if stop:
                    # We saw the first approval, never confirmed a provider call,
                    # and joined this exact run. No token receipt is not a $0 invoice.
                    assert has(idle, "no confirmed token usage") and has(idle, "cost unknown"), idle
                    assert not has(idle, "held unconfirmed") and not has(idle, "est $"), idle
                ui.key(b"c")
                ui.wait(lambda s: has(s, "swarm is not running"), "late correction is refused")
                ui.key(b"x")
                ui.wait(lambda s: has(s, "swarm is already stopped"), "repeated stop is idle")
                ui.key(ESC)
                ui.wait(caret_has(DRAFT), "cancelled run leaves composer draft untouched")
                ui.key(b"Z")
                ui.wait(caret_has(DRAFT+"Z"), "draft accepts one more edit")
                ui.key(b"\x03")
                ui.wait(empty_composer, "clear only the unsent draft")
                ended = ui.quit()
                assert ended["type"] == "normal"
                assert ui.wire.count(ALT_ENTER) == ui.wire.count(ALT_LEAVE)
                assert b"\x1b[3J" not in ui.wire
                markers = re.findall(r"PRE-OMS-SHELL-\d{2}", "\n".join(ended["history"]+ended["live"]))
                assert markers == SHELL, markers
                assert FAKE_KEY.encode() not in ui.wire and OTHER.strip() not in ui.wire
                assert not list(scratch.glob("oms-swarm-export-*"))
                assert original.read_bytes() == OUTSIDE and other.read_bytes() == OTHER
                assert tree.exists(), "retention not silently treated as cleanup"
                assert set(tree.iterdir()) == {tree/"logic.js"}
                assert (tree/"logic.js").read_bytes() == SOURCE
                print(f"production live board: {'classic' if classic else 'fullscreen'} "
                      f"{'stop' if stop else 'reject role'}; real queued #{seq}; "
                      "kernel outbound denial, no model/check approval",flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("This security-boundary test requires assertions enabled")
    assert sys.platform == "linux", "Linux kernel egress witness required"
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    modes = sys.argv[2:] or ("fullscreen-stop", "fullscreen-reject", "classic-stop", "classic-reject")
    for mode in modes:
        assert mode in ("fullscreen-stop","fullscreen-reject","classic-stop","classic-reject")
        exercise(binary, mode.startswith("classic"), mode.endswith("stop"))
