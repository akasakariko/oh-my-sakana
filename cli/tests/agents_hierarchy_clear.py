"""Verify the actual fullscreen /clear rebind against an isolated loopback fixture."""
import json
from pathlib import Path
import sys

from fullscreen import fixture, user_prompts
from login_picker import terminal


def check(binary):
    first, second = "first-clear-fixture", "second-clear-fixture"
    replies = {first: "clear-answer-one", second: "clear-answer-two"}
    with fixture(replies=replies) as (server, root, env):
        (root / ".git").mkdir()
        leaf = root / "pkg"
        leaf.mkdir()
        (root / "AGENTS.md").write_text("CLEAR_APPROVED_PARENT")
        (leaf / "AGENTS.md").write_text("CLEAR_LOCAL_CONTROL")
        with terminal(binary, env, leaf, "--no-web-search", "--permission-mode", "read-only") as (send, see, _, enter, _):
            see("[y/N]", timeout=60)
            send(b"y\n")
            see("Ask OMS", timeout=90)

            def request(text):
                enter(text)
                see(replies[text], timeout=90)
                see("state=done:app=", timeout=30)
                req = server.requests.get(timeout=3)
                assert list(user_prompts(req)) == [text], "expected a fresh conversation"
                system = json.dumps([m for m in req["input"] if m.get("role") in ("developer", "system")])
                assert "CLEAR_LOCAL_CONTROL" in system, "cwd instruction control missing"
                return system

            assert request(first).count("CLEAR_APPROVED_PARENT") == 1, "initial trust control missing"
            # Even a same-directory rebuild must not reload this unapproved change.
            (root / "AGENTS.md").write_text("CLEAR_UNAPPROVED_CHANGE")
            enter("/clear")
            see("Ask OMS")
            after = request(second)
            assert "CLEAR_UNAPPROVED_CHANGE" not in after, "unapproved parent reloaded"
            assert after.count("CLEAR_APPROVED_PARENT") == 1, "/clear dropped approved parent"


if __name__ == "__main__":
    check(str(Path(sys.argv[1]).resolve()))
