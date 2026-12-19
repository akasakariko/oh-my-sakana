"""Local /diff from a signed-out OMS PTY, with no model or remote service."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from login_picker import terminal, visible


def fixture(base):
    work, home = base / "work", base / "home"
    work.mkdir()
    home.mkdir()
    env = dict(HOME=str(home), SAKANA_HOME=str(home / ".sakana"), PATH=os.defpath,
               TERM="xterm-256color", SAKANA_THEME="dark", GIT_CONFIG_NOSYSTEM="1",
               GIT_DEFAULT_HASH="sha1")
    def git(*args, expected=0):
        result = subprocess.run(["git", "-c", "user.email=fixture@example.invalid", "-c",
                        "user.name=Fixture", *args], cwd=work, env=env,
                       check=False, capture_output=True)
        assert result.returncode == expected, (args, result.stderr)

    git("init", "-q")
    return home, work, env, git


def exercise(binary, base, baseline):
    home, work, env, git = fixture(base)
    original = "\n".join(f"line {n}" for n in range(30)) + "\n"
    (work / "sample.txt").write_text(original)
    git("add", "sample.txt")
    git("commit", "-qm", "benign fixture")
    # The modal is bottom-aligned. With two short hunks both already fit;
    # n can leave the last hunk in unchanged terminal cells, which are not
    # emitted again by the incremental renderer. Make navigation necessary.
    first = "AAAAAA\n" + "left change\n" * 48
    last = "ZZZZZZ\n" + "right change\n" * 48
    (work / "sample.txt").write_text(original.replace("line 0\n", first)
                                            .replace("line 29\n", last))
    (work / "untracked.txt").write_text("NEW FILE\n")
    index = (work / ".git/index").read_bytes()
    # A normal relative -C is resolved by OMS before opening the viewer.
    with terminal(binary, env, home, "-C", "../work") as (send, see, paste, submit, stream):
        see("Use /login")
        submit("/diff")
        if baseline:
            see("Unknown command /diff")
            return
        see("Working tree diff")
        see("sample.txt")
        see("untracked.txt")
        assert not visible(stream, ".sakana/sessions")
        send(b"\r")
        see("AAAAAA")
        assert not visible(stream, "ZZZZZZ"), "second hunk must begin off screen"
        send(b"n")
        see("ZZZZZZ")
        send(b"p")
        see("AAAAAA")
        send(b"\r")
        see("untracked.txt")
        send(b"\x1b[B")
        send(b"\r")
        see("NEW FILE")
        send(b"\x1b")
        paste("unsent draft")
        see("unsent draft")
        send(b"\x1bOS")  # xterm F4
        see("Working tree diff")
        send(b"\x1b")
        see("unsent draft")
    assert (work / ".git/index").read_bytes() == index


def exercise_status(binary, base):
    home, work, env, git = fixture(base)
    executable = work / "mode.sh"
    executable.write_text("# benign mode fixture\n")
    executable.chmod(0o644)
    (work / "removed.txt").touch()
    large = work / "large.bin"
    large.write_bytes(bytes(300 * 1024))
    git("add", ".")
    git("commit", "-qm", "status fixture")
    executable.chmod(0o755)
    git("add", "--chmod=+x", "--", "mode.sh")
    (work / "removed.txt").unlink()
    large.write_bytes(b"\x00\x03" + bytes(300 * 1024 - 2))
    index = (work / ".git/index").read_bytes()

    with terminal(binary, env, home, "-C", "../work") as (send, see, _, submit, stream):
        see("Use /login")
        submit("/diff")
        see("Partial view")
        see("staged  mode.sh  · mode 100644 → 100755")
        see("unreviewed  large.bin  · working file unavailable; change not determined")
        see("unstaged  removed.txt  +0 −0  · deleted file")
        assert not visible(stream, "No changes in reviewed files")
        send(b"\x1b[B")
        send(b"\x1b[B")  # select the deletion after the mode and unreviewed rows
        send(b"\r")
        see("deleted file")
    assert (work / ".git/index").read_bytes() == index


def exercise_intent(binary, base):
    home, work, env, git = fixture(base)
    (work / "staged.txt").write_text("already staged\n")
    git("add", "staged.txt")
    (work / "draft.txt").write_text("draft contents\n")
    git("add", "-N", "draft.txt")
    index = (work / ".git/index").read_bytes()
    with terminal(binary, env, home, "-C", "../work") as (send, see, _, submit, _):
        see("Use /login")
        submit("/diff")
        see("staged  staged.txt  +1 −0")
        see("unstaged  draft.txt  +1 −0  · intent to add")
        send(b"\x1b[B")
        send(b"\r")
        see("+draft contents")
    assert (work / ".git/index").read_bytes() == index


def exercise_conflict(binary, base):
    home, work, env, git = fixture(base)
    git("branch", "-m", "original")
    path = work / "agenda.txt"
    path.write_text("base line\n")
    git("add", "agenda.txt")
    git("commit", "-qm", "base")
    git("checkout", "-qb", "incoming")
    path.write_text("incoming change\n")
    git("commit", "-qam", "incoming")
    git("checkout", "-q", "original")
    path.write_text("local change\n")
    git("commit", "-qam", "local")
    git("merge", "--no-edit", "incoming", expected=1)
    (work / "draft.txt").write_text("independent draft\n")
    index = (work / ".git/index").read_bytes()
    contents = path.read_bytes()

    with terminal(binary, env, home, "-C", "../work") as (send, see, _, submit, _):
        see("Use /login")
        submit("/diff")
        see("conflicted  agenda.txt")
        see("untracked  draft.txt")
        send(b"\r")
        see("index stages: base, ours, theirs")
        send(b"\x1b")
    assert (work / ".git/index").read_bytes() == index
    assert path.read_bytes() == contents

    # The unresolved index is unchanged, but this path now hides a subtree
    # from the viewer. The UI must say the untracked scan was incomplete.
    path.unlink()
    path.mkdir()
    note = path / "human-note.txt"
    note.write_text("note in the replacement directory\n")
    with terminal(binary, env, home, "-C", "../work") as (_, see, _, submit, stream):
        see("Use /login")
        submit("/diff")
        see("Partial view")
        see("conflicted  agenda.txt")
        see("untracked  draft.txt")
        assert not visible(stream, "human-note.txt")
    assert (work / ".git/index").read_bytes() == index
    assert note.read_text() == "note in the replacement directory\n"


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    baseline = "--baseline" in sys.argv
    with tempfile.TemporaryDirectory() as root:
        exercise(binary, Path(root), baseline)
    if not baseline:
        with tempfile.TemporaryDirectory() as root:
            exercise_status(binary, Path(root))
        with tempfile.TemporaryDirectory() as root:
            exercise_conflict(binary, Path(root))
        with tempfile.TemporaryDirectory() as root:
            exercise_intent(binary, Path(root))
    print("Working tree diff PTY passed")
