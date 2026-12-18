"""Local /diff from a signed-out OMS PTY, with no model or remote service."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from login_picker import terminal, visible


def exercise(binary, base, baseline):
    work, home = base / "work", base / "home"
    work.mkdir()
    home.mkdir()
    env = dict(HOME=str(home), SAKANA_HOME=str(home / ".sakana"), PATH=os.defpath,
               TERM="xterm-256color", SAKANA_THEME="dark", GIT_CONFIG_NOSYSTEM="1")
    def git(*args):
        subprocess.run(["git", "-c", "user.email=fixture@example.invalid", "-c",
                        "user.name=Fixture", *args], cwd=work, env=env,
                       check=True, stdout=subprocess.DEVNULL)

    git("init", "-q")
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
    with terminal(binary, env, work) as (send, see, paste, submit, stream):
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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        exercise(str(Path(sys.argv[1]).resolve()), Path(root), "--baseline" in sys.argv)
    print("Working tree diff PTY passed")
