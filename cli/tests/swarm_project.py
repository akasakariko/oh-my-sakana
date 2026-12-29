"""Signed-out native PTY exercise for explicit private project-file intake.

Only synthetic temporary project files and a local terminal are used. A model
must not start: this verifies the workspace approval, not provider enrollment.
"""
import os
from pathlib import Path
import re
import sys
import tempfile
from unittest.mock import patch

from fullscreen import Screen, has, terminal
from swarm_board import empty_composer
from swarm_consent import composer_command, enter_code, receive_approval_view

TITLE = "Swarm independent project worktree approval"
COMMAND = ("/swarm --project-file a.txt --project-file b.rs --project-new new.txt "
           "--project-allow-executable new.txt --project-allow-delete b.rs inspect fixture")


def quoted_native_path(path):
    """The documented reversible foreground path spelling, not just a suffix."""
    escapes = {" ": r"\x20", '"': r'\"', "'": r"\'", "\\": r"\\",
               "\t": r"\t", "\r": r"\r", "\n": r"\n"}
    return '"' + "".join(escapes.get(ch, ch if "!" <= ch <= "~" else
                         r"\u{" + format(ord(ch), "x") + "}") for ch in str(path)) + '"'


def contains_wrapped_text(rows, exact):
    """A terminal can hard-wrap inside a token or consume the one space at
    a word wrap. Preserve every other character; do not erase arbitrary spaces
    or bridge two distinct paragraphs."""
    words = [r"\n?".join(re.escape(ch) for ch in word) for word in exact.split(" ")]
    return re.search(r"(?: |\n| \n|\n )".join(words), "\n".join(rows)) is not None


def exact_retention(rows, created):
    text = ("Private retention: " + quoted_native_path(created) +
            " (private data validated at staging; cleanup ownership unproven).")
    return contains_wrapped_text(rows, text)


def retention_matcher_controls():
    path = Path("/inert/path with space/oms-swarm-tree-" + "abc123" * 4)
    quoted = quoted_native_path(path)
    status = " (private data validated at staging; cleanup ownership unproven)."
    rows = ["· Private retention:", quoted[:18], quoted[18:] +
            " (private data validated at staging; cleanup", "ownership unproven)."]
    assert exact_retention(rows, path)  # hard wrap in the path and soft wrap in the warning
    assert not exact_retention(rows, path.with_name(path.name[:-1]))
    assert not exact_retention(["Private retention: " + quoted + status.replace(
        "cleanup ownership", "cleanupownership")], path)
    assert not exact_retention(["Private retention parent: " + quoted + status], path)
    assert not exact_retention(["Private retention: " + quoted + status.replace(
        "cleanup ownership", "cleanup unrelated ownership")], path)


def submit_project_command(ui, command=COMMAND):
    # At eighty columns the full explicit manifest spans several composer
    # rows. Verify the entire contiguous command through the live caret,
    # rather than looking for an impossible single-row match.
    def complete_at_caret(state):
        cursor = state["cursor"]
        rows = state["live"][:cursor + 1]
        for i in range(len(rows) - 1, -1, -1):
            start = rows[i].find("/swarm --project-file")
            if start >= 0:
                typed = " ".join([rows[i][start:].strip(),
                                  *[row.strip() for row in rows[i + 1:]]])
                return typed == command
        return False
    def draft_page(state):
        return re.search(r"Draft (\d+)/(\d+)", "\n".join(state["live"]))

    ui.paste(command)
    state = ui.wait(lambda s: complete_at_caret(s) or
                    (draft_page(s) and draft_page(s).group(1) == draft_page(s).group(2)
                     and s["live"][s["cursor"]].strip().endswith(command.split()[-1])),
                    "complete wrapped project command at composer")
    if not complete_at_caret(state):
        # Classic layout intentionally shows just the caret's current wrapped
        # draft row. Navigate each visible row without changing any text.
        total = int(draft_page(state).group(2))
        seen = []
        for page in range(total, 0, -1):
            row = state["live"][state["cursor"]].strip()
            if page == 1:
                row = row[row.index("/swarm --project-file"):]
            seen.append(row)
            if page > 1:
                ui.key(b"\x1b[A")
                state = ui.wait(lambda s: has(s, f"Draft {page - 1}/{total}"),
                                "previous exact composer draft row")
        assert " ".join(reversed(seen)) == command, seen
    ui.key(b"\r")


def open_project(ui):
    submit_project_command(ui)
    state = ui.wait(lambda s: has(s, TITLE) and has(s, "Esc cancels"),
                    "exact project selection approval")
    for expected in ('project\\x20"', "Read and stage privately: a.txt",
                     "Read and stage privately: b.rs",
                     "Create absent path privately: new.txt",
                     "Allow private deletion: b.rs",
                     "Allow private executable mode change: new.txt",
                     "including existing edits",
                     "Separate private disk tree",
                     "automatic deletion is not proven",
                     "64 directory attempts",
                     "no workers will start.",
                     "No changes will be applied to your checkout."):
        assert expected in ''.join(state['live']), (expected, state)
    assert not has(state, "ordinary private fixture text")
    assert not has(state, "INERT_UNSELECTED_SECRET")
    return re.search(r"Type (\d+) and press Enter", "\n".join(state["live"])).group(1)


def run(binary, classic):
    with tempfile.TemporaryDirectory(prefix="oms199-independent-project-retention-regression-") as home:
        root = Path(home).resolve()
        work = root / "project "
        config = root / "config"
        scratch = root / "temporary"
        config.mkdir()
        scratch.mkdir()
        (work / ".sakana").mkdir(parents=True)
        (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        (work / "a.txt").write_text("ordinary private fixture text")
        (work / "b.rs").write_text("fn before() {}\n")
        (work / "settings.json").write_text('{"ordinary":true}\n')
        (work / ".env").write_text("INERT_UNSELECTED_SECRET")
        before = {p: p.read_bytes() for p in (work / "a.txt", work / "b.rs", work / ".env", work / "settings.json")}
        env = {"HOME": home, "SAKANA_HOME": str(config), "PATH": os.defpath,
               "TMPDIR": str(scratch), "TEMP": str(scratch), "TMP": str(scratch),
               "CI": "1", "TERM": "xterm-256color", "SAKANA_THEME": "dark"}
        args = ["--deny-network", "--no-web-search", "--permission-mode", "workspace-write"]
        if classic:
            args.append("--classic")
        with patch.object(Screen, "receive", receive_approval_view):
            with terminal(binary, work, env, 80, 24, args, None, shell=True) as ui:
                ui.wait(empty_composer, "start signed-out project")
                submit_project_command(
                    ui, "/swarm --project-file settings.json --check-json settings.json inspect JSON")
                ui.wait(lambda state:
                        "noworkersstartedorfilesstaged" in re.sub(r"\s+", "", "".join(state["live"]))
                        and empty_composer(state) and not has(state, TITLE),
                        "unsupported signed-out builtin model route refuses before source staging")
                assert not list(scratch.glob("oms-swarm-tree-*"))

                if sys.platform != "linux":
                    submit_project_command(ui)
                    ui.wait(lambda s: has(s, "owner-only native private worktree") and
                            not has(s, TITLE) and empty_composer(s),
                            "unsupported native ACL platform refuses before project intake")
                    ui.quit()
                    assert all(p.read_bytes() == content for p, content in before.items())
                    assert not any(scratch.glob("oms-swarm-tree-*"))
                    return
                old_code = open_project(ui)
                ui.key(b"\x1b")
                ui.wait(lambda s: not has(s, TITLE) and empty_composer(s), "cancel selected worktree")
                assert not any(scratch.glob("oms-swarm-tree-*"))
                assert all(p.read_bytes() == content for p, content in before.items())
                code = open_project(ui)
                assert code != old_code
                # Simulate an outside user's edit before snapshot confirmation.
                (work / "a.txt").write_text("ordinary newer project text")
                before[work / "a.txt"] = b"ordinary newer project text"
                def not_created_before_enter():
                    assert not any(scratch.glob("oms-swarm-tree-*")), "project tree created before final approval Enter"
                after_approval = enter_code(ui, code, before_enter=not_created_before_enter)
                blocked = ui.wait(lambda s: has(s, "project-") and has(s, "blocked") and empty_composer(s),
                                  "approved private project staging remains provider-blocked")
                created = list(scratch.glob("oms-swarm-tree-*"))
                assert len(created) == 1, created
                fresh_output = ui.wire[after_approval:]
                # Do not match "Private retention parent:" from the
                # pre-confirmation manifest; require the actual post-approval
                # notification and its unique newly created child directory.
                assert b"Private retention:" in fresh_output, blocked
                # Match the entire generated, quoted absolute path and the
                # actual warning in one post-staging notice, including long
                # TMPDIR word/hard wraps. A parent preview or basename alone
                # is not evidence of the retained private child.
                rows = blocked.get("history", []) + blocked["live"]
                assert exact_retention(rows, created[0].resolve()), blocked
                composer_command(ui, "/swarm status")
                def truthful_status(state):
                    # Exact phrase may be split midword by the 80-column
                    # status panel; joining displayed rows preserves it.
                    rows = state["live"]
                    return (contains_wrapped_text(rows,"Private worktree staged") and
                            contains_wrapped_text(rows,"no workers started"))
                ui.wait(truthful_status, "truthful selected private worktree status")
                ui.key(b"\x1b")
                ui.wait(empty_composer, "close local status")
                ui.quit()
                assert b"\x1b[3J" not in ui.wire
            assert all(p.read_bytes() == content for p, content in before.items())
            assert not (work / "new.txt").exists()
            trees = list(scratch.glob("oms-swarm-tree-*"))
            assert len(trees) == 1, trees
            assert (trees[0] / "a.txt").read_text() == "ordinary newer project text"
            assert not (trees[0] / ".env").exists()
            assert trees[0].stat().st_mode & 0o777 == 0o700


if __name__ == "__main__":
    retention_matcher_controls()
    binary = str(Path(sys.argv[1]).resolve())
    for classic in (False, True):
        run(binary, classic)
        print(f"private project agreement ({'classic' if classic else 'fullscreen'}): passed")
