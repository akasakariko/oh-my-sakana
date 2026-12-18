"""Exercise real terminal mouse reporting without touching a system clipboard."""
import base64
import os
from pathlib import Path
import re
import sys
import tempfile

from login_picker import terminal


def mouse(code, x, y, release=False):
    return f"\x1b[<{code};{x};{y}{'m' if release else 'M'}".encode()


def fixture_env(root, disabled=False):
    home = root / "home"
    config = home / ".sakana"
    config.mkdir(parents=True)
    if disabled:
        (config / "config.toml").write_text('[runtime.tui]\ncopy_on_select = "never"\n')
    # SSH makes the clipboard write-only OSC 52, captured in this detached PTY,
    # never sent to pbcopy, an X server, or the user's real terminal.
    return dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(config),
                TERM="xterm-256color", SAKANA_THEME="dark", SSH_TTY="fixture")


def exercise(binary, root, disabled):
    env = fixture_env(root, disabled)
    draft = "first abc日👩‍💻END\nsecond finish"
    with terminal(binary, env, root) as (send, see, paste, _, stream):
        see("Use /login")
        paste(draft)
        see("second finish")

        # At 36 rows, bottom draft row is terminal row 34 (one-based).
        before_drag = len(stream)
        send(mouse(0, 8, 34) + mouse(32, 13, 33))  # reverse, trailing half of 日
        see("second")  # repaint while the button is DOWN
        highlight = rb"\x1b\[0;7(?:;[0-9;]+)?m"
        assert re.search(highlight + "日👩‍💻END".encode(), stream[before_drag:])
        assert re.search(highlight + b"second", stream[before_drag:])
        assert b"\x1b]52;" not in stream
        send(mouse(0, 13, 33, True))
        expected = base64.b64encode("日👩‍💻END\nsecond".encode())
        if not disabled:
            see(expected.decode())

        # The first edit must act on the same selection after release.
        send(b"\x7f" if disabled else b"!")
        see("first abc finish" if disabled else "first abc! finish")
        # A click and an extra release must not cause a second copy.
        send(mouse(0, 3, 34) + mouse(32, 3, 34) + mouse(0, 3, 34, True)
             + mouse(0, 3, 34, True) + b"?")
        see("?first abc")
        count = 0 if disabled else 1
        assert stream.count(b"\x1b]52;c;") == count
        assert stream.count(b"\x1b]52;c;" + expected + b"\x1b\\") == count


def folded_paste(binary, root):
    env = fixture_env(root)
    original = "first\n\n" + "日👩‍💻\n" * 10
    with terminal(binary, env, root) as (send, see, paste, _, stream):
        see("Use /login")
        paste("head ")
        see("head")
        paste(original)
        see("[Pasted text #1 +12 lines]")
        paste(" tail")
        see("tail")
        # Both endpoints are inside the chip; copy its logical text anyway.
        send(mouse(0, 9, 34) + mouse(32, 16, 34) + mouse(0, 16, 34, True))
        expected = base64.b64encode(original.encode())
        see(expected.decode())
        assert stream.count(b"\x1b]52;c;") == 1
        assert b"\x1b]52;c;" + expected + b"\x1b\\" in stream
        send(b"!")
        see("head ! tail")


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    for disabled in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            exercise(binary, Path(tmp), disabled)
    with tempfile.TemporaryDirectory() as tmp:
        folded_paste(binary, Path(tmp))
    print("PASS: prompt drag highlighting, copy-on-release, editing, opt-out and folded paste")
