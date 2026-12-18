"""Exercise inline @ completion in an unconfigured OMS in a synthetic workspace."""
import os
import sys
import tempfile
import time
from pathlib import Path

from login_picker import terminal, visible


def exercise(binary, root, baseline):
    workspace = root / "work"
    src = workspace / "src"
    src.mkdir(parents=True)
    (src / "auth.rs").touch()
    (src / "日本 auth.md").touch()
    (src / "design @home.md").touch()
    (src / "auth-ignored.txt").touch()
    (workspace / ".gitignore").write_text("*-ignored.txt\n")
    outside = root / "unrelated"
    outside.mkdir()
    (outside / "auth-private.txt").touch()
    (workspace / "linked").symlink_to(outside)
    home = root / "home"
    home.mkdir()
    env = dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(home / ".sakana"),
               TERM="xterm-256color", SAKANA_THEME="dark")
    with terminal(binary, env, workspace) as (send, see, paste, _, stream):
        see("Use /login")
        paste("check @auth:120-160")
        see("check @auth:120-160")
        if baseline:
            send(b"\t")
            time.sleep(.2)
            send(b"!")
            see("check @auth:120-160!")
            assert not visible(stream, "src/auth.rs")
            return
        see("src/auth.rs")
        see("src/日本 auth.md")
        assert not visible(stream, "auth-ignored") and not visible(stream, "auth-private")
        send(b"\x1b[B")  # select the second match
        time.sleep(.1)
        send(b"\t")
        see('check @"src/日本 auth.md":120-160')
        send(b"\x1a")  # Ctrl+Z undoes just the completion
        see("check @auth:120-160")
        see("src/日本 auth.md")
        send(b"\x1b")
        time.sleep(.15)
        send(b"!")
        see("check @auth:120-160!")
        send(b"\x03")  # clear the draft, not history
        before = 'please check @"design @ho'
        after = " before publishing"
        paste(before + after)
        see(before + after)
        send(b"\x1b[D" * len(after))  # put caret in the middle of the draft
        see("src/design @home.md")
        send(b"\t")
        see('please check @"src/design @home.md" before publishing')



if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(str(Path(sys.argv[1]).resolve()), Path(tmp), "--baseline" in sys.argv)
    print("File mention PTY checks passed.")
