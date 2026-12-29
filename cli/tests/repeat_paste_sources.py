"""Prove an inferred chunk or intervening edit never consumes a copy."""
from pathlib import Path
import sys

from fullscreen import caret_has, fixture, has, terminal, user_prompts


def exercise(binary):
    # Eleven short lines exceed the collapse threshold without a long raw TTY
    # write. The last line has no trailing Enter that could submit the buffer.
    chunk = "\n".join(["source"] * 10 + ["tail"])
    expected = chunk * 4
    with fixture() as (server, work, env), terminal(
        binary, work, env, 160, 36, ("--permission-mode", "read-only"), None
    ) as ui:
        def see(text):
            return ui.wait(caret_has(text), "draft: " + text)

        assert see("Ask OMS")["type"] == "alternate"
        ui.paste(chunk)
        assert has(see("[Pasted text #1 +11 lines]"), "paste again to expand")
        # Unbracketed input looks identical *after* OMS regroups its keys.
        ui.key(chunk.replace("\n", "\r").encode())
        assert not has(see("[Pasted text #2 +11 lines]"), "paste again to expand")
        ui.paste(chunk)
        see("[Pasted text #3 +11 lines]")
        ui.key(b"x")
        see("+11 lines]x")
        ui.key(b"\x7f")
        see("[Pasted text #3 +11 lines]")
        ui.paste(chunk)
        see("[Pasted text #4 +11 lines]")
        ui.paste(chunk)
        assert not has(see("tail"), "paste again to expand")
        assert server.requests.empty()
        ui.key(b"\r")
        assert list(user_prompts(server.requests.get(timeout=25))) == [expected]
        ui.wait(lambda s: caret_has("Ask OMS")(s)
                and any("piped-reply" in row for row in s["live"]), "follow-up complete")
        ui.quit()


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
