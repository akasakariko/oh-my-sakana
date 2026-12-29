"""An immediate repeat opens the fullscreen paste chip without sending a copy."""
from pathlib import Path
import sys

from fullscreen import EARLY, PROMPT, caret_has, fixture, has, terminal, user_prompts


def exercise(binary):
    a = "A" * 1001
    b = "\n".join([f"paste-{i:02}" for i in range(10)] + ["末尾"])
    label_a = "[Pasted text #1 1001 chars]"
    label_b = "[Pasted text #2 +11 lines]"
    expected = "prefix:" + a + b + "!?"
    with fixture(replies={expected: "paste-verified"}) as (server, work, env), terminal(
        binary, work, env, 120, 36, ("--permission-mode", "read-only"), None
    ) as ui:
        def see(text):
            return ui.wait(caret_has(text), "composer: " + text)

        assert see("Ask OMS")["type"] == "alternate"
        ui.paste(PROMPT)
        see(PROMPT)
        ui.key(b"\r")
        ui.wait(lambda s: has(s, EARLY) and has(s, "esc interrupt"), "gated active turn")
        assert list(user_prompts(server.requests.get(timeout=5))) == [PROMPT]

        ui.paste("prefix:?")
        see("prefix:?")
        ui.key(b"\x1b[D")  # before '?'
        ui.paste(a)
        see("prefix:" + label_a + "?")
        ui.paste(b)
        see("prefix:" + label_a + label_b + "?")

        def expanded(state):
            row = state["live"][state["cursor"]]
            assert "[Pasted text #3 +11 lines]" not in row, (
                "repeat inserted a second chip instead of expanding its own text", row)
            return "末尾?" in row

        ui.paste(b)
        ui.wait(expanded, "expanded in place, cursor on final paste line")
        ui.key(b"\x1a")  # Ctrl+Z restores the second chip as one undo step
        see("prefix:" + label_a + label_b + "?")
        ui.key(b"\x1a")  # undo the original B paste
        see("prefix:" + label_a + "?")
        ui.paste(b)
        see("prefix:" + label_a + "[Pasted text #3 +11 lines]?")
        ui.paste(b)
        see("末尾?")
        ui.key(b"!")
        see("末尾!?")
        assert server.requests.empty(), "expansion or editing submitted a turn"
        ui.key(b"\r")
        ui.wait(lambda s: has(s, "Current turn · unread: prefix:")
                and caret_has("Ask OMS")(s), "exactly one pending follow-up")
        assert server.requests.empty(), "gated turn was not released"
        server.release_tail.set()
        req = server.requests.get(timeout=45)
        assert list(user_prompts(req)) == [PROMPT, expected]
        ui.wait(lambda s: has(s, "paste-verified") and caret_has("Ask OMS")(s)
                and not has(s, "esc interrupt"), "follow-up completed")
        ui.quit()
        assert server.requests.empty()


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
