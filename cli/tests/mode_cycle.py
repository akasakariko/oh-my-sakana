"""Drive Shift+Tab on the actual CLI with a disposable, credential-free loopback catalog."""
import sys
from pathlib import Path

from fullscreen import caret_has, fixture, has, terminal


def mode_is(label):
    # At this height the split footer starts its own line with the active
    # mode. Do not match a prior transcript notice or the next-key hint.
    return lambda state: any(row.strip().split(" · work")[0] == label
                             for row in state["live"][state["cursor"] + 1:])


def run(binary, classic):
    args = ["--deny-network", "--no-web-search"]
    if classic:
        args += ["--classic"]
    with fixture() as (server, work, env), terminal(binary, work, env, 110, 32, args, None) as ui:
        ui.wait(mode_is("workspace-write"), "initial confined footer")
        ui.paste("keep this draft")
        ui.wait(caret_has("keep this draft"), "draft ready")
        for label in ("read-only", "Plan · read-only"):
            ui.key(b"\x1b[Z")
            state = ui.wait(mode_is(label), f"active footer: {label}")
            assert caret_has("keep this draft")(state), (label, state)
        ui.key(b"\x1b[Z")
        state = ui.wait(lambda s: has(s, "Use /plan to review") and mode_is("Plan · read-only")(s),
                        "blocked exit must keep the active planner")
        assert caret_has("keep this draft")(state)
        ui.key(b"\x13")  # Stash before typing a separate, explicit command.
        ui.wait(lambda s: mode_is("Plan · read-only")(s) and not caret_has("keep this draft")(s),
                "draft stashed")
        ui.paste("/status")
        ui.wait(caret_has("/status"), "status command ready")
        ui.key(b"\r")
        state = ui.wait(lambda s: has(s, "Off (Plan mode)"), "status describes the planner")
        assert any("Permission" in row and "Plan · read-only" in row for row in state["live"])
        ui.key(b"\x1b")
        ui.wait(mode_is("Plan · read-only"), "dismiss status without changing modes")
        ui.paste("/plan cancel")
        ui.wait(caret_has("/plan cancel"), "cancel command ready")
        ui.key(b"\r")
        ui.wait(mode_is("read-only"), "explicit cancel restores the prior read-only mode")
        ui.key(b"\x1b[Z")
        ui.wait(mode_is("workspace-write"), "next shortcut does not re-enter Plan")
        ui.key(b"\x13")
        ui.wait(caret_has("keep this draft"), "restore the untouched stashed draft")
        ui.key(b"\x15")
        state = ui.wait(caret_has("Ask OMS"), "clear only the fixture draft")

        # A typed /plan restores the permission that was active on entry.
        # Check the next shortcut in both directions, without sending a turn.
        for previous, next_mode in [("workspace-write", "read-only"),
                                    ("read-only", "workspace-write")]:
            assert mode_is(previous)(state), ("manual-entry precondition", previous, state)
            ui.paste("/plan")
            ui.wait(caret_has("/plan"), "manual plan command ready")
            ui.key(b"\r")
            ui.wait(mode_is("Plan · read-only"), "manual command bound the planner")
            ui.paste("/plan cancel")
            ui.wait(caret_has("/plan cancel"), "manual cancel command ready")
            ui.key(b"\r")
            ui.wait(mode_is(previous), "manual cancellation restored " + previous)
            ui.key(b"\x1b[Z")
            state = ui.wait(mode_is(next_mode), "next shortcut requested " + next_mode)

        ui.quit()
        assert server.requests.empty(), "mode selection must never send a model turn"


if __name__ == "__main__":
    for classic in (False, True):
        run(str(Path(sys.argv[1]).resolve()), classic)
        print(f"mode cycle passed ({'classic' if classic else 'fullscreen'})")
