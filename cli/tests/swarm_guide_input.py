"""Linux, real release PTY: distinguish input before and after project consent owns it."""
import contextlib
import fcntl
import os
from pathlib import Path
import select
import struct
import tempfile
import termios
import time
from unittest.mock import patch

from fullscreen import Screen, caret_has, has
from swarm_board import empty_composer
from swarm_consent import receive_approval_view
from swarm_headless_native import drain_inert_access, watch_inert_vault
from swarm_live_board import (FAKE_KEY, GUIDE, GUARD, MODEL, PROJECT_TITLE, ROLE_TITLE,
                              assert_no_private_tree, blocked_terminal, scope_pages,
                              setup_choice, setup_field, setup_open)


TASK = "/swarm repair JSON"
EARLY = " 未送信の追記"
LATE = "do-not-replay-this"


def at_last_guide_step(ui, task=TASK):
    setup_open(ui, task)
    setup_field(ui, "settings.json")
    setup_choice(ui, "settings.json")
    ui.key(b"j")
    ui.wait(lambda s: has(s, GUIDE) and has(s, "[r] Review project scope"), "guide is ready")


def paste_before_first_frame(ui, config, task, *, historical):
    # No sleep-dependent race with the user-visible screen: only pause the
    # *output* of our own child PTY. Input and OMS's normal reader stay live.
    # The selected, synthetic settings file is read by the project preflight
    # after the idle gate but before the first native approval paint.
    seen = watch_inert_vault(config)
    # Linux TIOCGPTPEER returns a new FD for this exact master’s slave.
    slave = fcntl.ioctl(ui.fd, getattr(termios, "TIOCGPTPEER", 0x5441),
                        os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        termios.tcflow(slave, termios.TCOOFF)
        try:
            assert not select.select([], [slave], [], 0)[1], "PTY output gate not active"
            ui.key(b"r")
            assert select.select([seen], [], [], 5)[0], "project preflight did not read its settings"
            assert drain_inert_access(seen)
            ui.paste(EARLY)
            # Wait for the normal reader to take the complete bracketed paste
            # out of the slave input queue, without reading any of it here.
            timeout = time.monotonic() + 3
            while struct.unpack("I", fcntl.ioctl(slave, termios.FIONREAD, bytes(4)))[0]:
                assert time.monotonic() < timeout, "ordinary TUI reader did not consume PTY bytes"
                time.sleep(.005)
            # Input is staged while *all* approval output is still held. Give
            # the reader one idle-poll interval to post the decoded event.
            time.sleep(.05)
        finally:
            termios.tcflow(slave, termios.TCOON)
    finally:
        os.close(slave)
        os.close(seen)
    if historical:
        # Confirm this is the scoped rejection, *not* a role/budget preflight
        # refusal. A subsequent direct key proves the old reader settled.
        ui.wait(lambda s: has(s, "Private scope was not approved") and caret_has(task)(s),
                "had entered the original native scope before the reader rejected it")
        ui.key(b"Z")
        state = ui.wait(caret_has(task + "Z"), "unchanged old draft followed by a new direct key")
        assert EARLY not in state["live"][state["cursor"]], "old version unexpectedly kept the early paste"
    else:
        state = ui.wait(lambda s: has(s, "Private scope was not approved")
                        and caret_has(task + EARLY)(s) and not has(s, PROJECT_TITLE),
                        "unclaimed paste returned unchanged to the unsent original draft")
    assert not has(state, ROLE_TITLE)


@contextlib.contextmanager
def isolated_guide(binary, classic, *, model=MODEL, settings="", saved_model=None):
    with tempfile.TemporaryDirectory(prefix="oms-guide-input-") as root:
        home = Path(root)
        work, account, scratch = (home / name for name in ("project", "config", "private"))
        for directory in (work, account, scratch):
            directory.mkdir(mode=0o700)
        (work / ".sakana").mkdir()
        config = account / "config.toml"
        disabled = "[runtime.middleware_activation]\nenabled = false\n"
        account_bytes = (disabled + settings).encode()
        config.write_bytes(account_bytes)
        saved = account / "state.json"
        if saved_model is not None:
            saved.write_bytes(saved_model)
        (work / ".sakana/config.toml").write_text(disabled, encoding="utf-8")
        selected = work / "settings.json"
        selected.write_bytes(b"{}\n")
        env = {"HOME":root, "SAKANA_HOME":str(account), "TMPDIR":str(scratch),
               "TMP":str(scratch), "TEMP":str(scratch), "TERM":"xterm-256color",
               "PATH":os.defpath, "CI":"1", "SAKANA_THEME":"dark",
               "SAKANA_PROVIDER":"openai", "OPENAI_API_KEY":FAKE_KEY}
        with patch.object(Screen, "receive", receive_approval_view):
            with blocked_terminal(binary, work, env, classic, model=model) as ui:
                ui.wait(empty_composer, "isolated ordinary conversation")
                assert GUARD in ui.wire
                yield ui, config, selected, scratch
        assert selected.read_bytes() == b"{}\n"
        assert config.read_bytes() == account_bytes, "running the guide changed saved swarm settings"
        if saved_model is not None:
            assert saved.read_bytes() == saved_model, "the guide changed the saved ordinary model"


def run(binary, classic, *, historical=False):
    # Only the old control needs a one-run override: its factory balanced
    # budget was unusable, so the unflagged command refused *before* consent.
    task = "/swarm --budget 100 repair JSON" if historical else TASK
    model = "gpt-5-2025-08-07" if historical else MODEL
    with isolated_guide(binary, classic, model=model) as (ui, config, selected, scratch):
        opened = watch_inert_vault(selected)
        try:
            at_last_guide_step(ui, task)
            paste_before_first_frame(ui, config, task, historical=historical)
            assert_no_private_tree(scratch)
            assert not drain_inert_access(opened), "early paste approved source access"
            ui.key(b"\x03")
            ui.wait(empty_composer, "only the user clears the preserved draft")
            if not historical:
                at_last_guide_step(ui)
                ui.key(b"r")
                code, display = scope_pages(ui, PROJECT_TITLE)
                assert "Read and stage privately: settings.json" in display
                # Even the exact displayed code and a newline inside a paste
                # are *not* consent. This time the visible modal owns it.
                ui.paste(code + "\n" + LATE)
                state = ui.wait(lambda s: has(s, "Private scope was not approved")
                                and not has(s, PROJECT_TITLE) and caret_has(TASK)(s),
                                "owned paste rejects the visible scope")
                assert not has(state, LATE) and not has(state, ROLE_TITLE)
                assert code not in state["live"][state["cursor"]]
                assert_no_private_tree(scratch)
                assert not drain_inert_access(opened), "the pasted challenge approved source access"
                ui.key(b"\x03")
                ui.wait(empty_composer, "conversation remains independently editable")
            ui.quit()
        finally:
            os.close(opened)


if __name__ == "__main__":
    import argparse
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("binary")
    args.add_argument("--b147-control", action="store_true",
                      help="Old release only: use its historical model and an eligible 100-token budget; witness actual lost text.")
    opts = args.parse_args()
    for classic_mode in (False, True):
        run(str(Path(opts.binary).resolve()), classic_mode, historical=opts.b147_control)
        result = ("old control lost early text on a refused native scope" if opts.b147_control else
                  "early draft kept; visible pasted code denied without replay or staging")
        print(f"first consent input ({'classic' if classic_mode else 'fullscreen'}): {result}", flush=True)
