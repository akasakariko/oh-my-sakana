"""Linux release PTY: a fresh bare project uses balanced; a stored or explicit budget is never clamped."""
import os
from pathlib import Path
import sys

from fullscreen import caret_has, has
from swarm_board import ESC, F7, empty_composer
from swarm_consent import enter_code
from swarm_guide_input import TASK, at_last_guide_step, isolated_guide
from swarm_headless_native import drain_inert_access, watch_inert_vault
from swarm_live_board import (MODEL, PROJECT_TITLE, ROLE_TITLE, assert_no_private_tree,
                              board_pending, pending, scope_pages)

SAVED = ("[runtime.swarm.presets.balanced]\nmax_agents=3\nmax_rounds=3\n"
         "token_budget=150000 # explicitly mine\n")


def opens_exact_scope(ui, task, expected, selected, scratch, *, accept=False):
    watched = watch_inert_vault(selected)
    try:
        at_last_guide_step(ui, task)
        ui.key(b"r")
        code, text = scope_pages(ui, PROJECT_TITLE)
        compact = "".join(text.split())
        # Native disclosure quotes literal spaces in the untrusted summary.
        assert rf'shared\x20tokens\x20{expected}"' in compact, text
        for role in ("coordinator", "worker", "reviewer"):
            assert f"{role}=openai/{MODEL}" in compact, text
        assert "Read and stage privately: settings.json" in text
        assert not drain_inert_access(watched), "selected source opened before native confirmation"
        assert_no_private_tree(scratch)
        if accept:
            enter_code(ui, code, before_enter=lambda: assert_no_private_tree(scratch))
            ui.wait(pending, "unflagged factory run admitted and awaiting separate role consent")
            assert drain_inert_access(watched), "approved file was never actually opened"
            trees = list(scratch.glob("oms-swarm-tree-*"))
            assert len(trees) == 1 and set(trees[0].iterdir()) == {trees[0]/"settings.json"}
            assert (trees[0]/"settings.json").read_bytes() == b"{}\n"
            ui.key(F7)
            ui.wait(board_pending, "real board is waiting on coordinator, which was never approved")
            ui.key(b"x")
            ui.wait(lambda s: has(s, "cancelled") and has(s, "Swarm Board") and not board_pending(s),
                    "stop joins the actual pending run with no provider approval")
            ui.key(ESC)
        else:
            ui.key(ESC)
            ui.wait(lambda s: has(s, "Private scope was not approved") and caret_has(task)(s),
                    "one-run override accepted for review, never persisted")
            assert_no_private_tree(scratch)
            assert not drain_inert_access(watched)
            ui.key(b"\x03")
        ui.wait(empty_composer, "ordinary conversation restored after declining or stopping")
    finally:
        os.close(watched)


def denies(ui, task, reason, selected, scratch):
    watched = watch_inert_vault(selected)
    try:
        at_last_guide_step(ui, task)
        ui.key(b"r")
        state = ui.wait(lambda s: has(s, reason) and caret_has(task)(s),
                        "specific fail-closed explanation and original command")
        assert not has(state, PROJECT_TITLE) and not has(state, ROLE_TITLE)
        assert not drain_inert_access(watched), "denied budget/model nevertheless opened source"
        assert_no_private_tree(scratch)
        ui.key(b"\x03")
        ui.wait(empty_composer, "only explicit clearing removes the rejected command")
    finally:
        os.close(watched)


def exercise(binary):
    with isolated_guide(binary, False) as (ui, _, selected, scratch):
        opens_exact_scope(ui, TASK, 100000, selected, scratch, accept=True)
        ui.quit()
    print("fresh config, unflagged /swarm: real 100000-token scope approved; file staged; separate Coordinator stopped", flush=True)
    with isolated_guide(binary, False, settings=SAVED) as (ui, _, selected, scratch):
        for task, amount in ((TASK, 150000), ("/swarm --budget 350000 repair JSON", 350000),
                             ("/swarm --budget 15 repair JSON", 15)):
            denies(ui, task, f"budget {amount} refused; use --budget 16..128000", selected, scratch)
        opens_exact_scope(ui, "/swarm --budget 16 repair JSON", 16, selected, scratch)
        ui.quit()
    print("saved 150000, explicit 350000/15 all refused before staging; explicit boundary 16 only used for this run", flush=True)
    with isolated_guide(binary, False, settings=SAVED.replace("token_budget", "token_budegt")) as (ui, _, selected, scratch):
        denies(ui, TASK, "saved swarm configuration is invalid or unreadable", selected, scratch)
        ui.quit()
    print("misspelled saved budget refused; no silent default", flush=True)
    old_state = b'{"model":"gpt-5","provider":"builtin/openai","active":true}\n'
    with isolated_guide(binary, False, model=None, saved_model=old_state) as (ui, _, selected, scratch):
        denies(ui, TASK, "no fallback or model request", selected, scratch)
        ui.quit()
    print("untouched saved ordinary gpt-5 refused; ordinary model state not migrated", flush=True)


if __name__ == "__main__":
    if not __debug__ or not sys.platform.startswith("linux"):
        raise SystemExit("requires Linux and enabled Python assertions")
    exercise(str(Path(sys.argv[1]).resolve(strict=True)))
