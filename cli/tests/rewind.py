"""Branch a synthetic session through the real TUI without submitting anything."""
import json
import os
from pathlib import Path
import sys
import tempfile
import time

from login_picker import terminal


def exercise(binary, root, baseline):
    work, home = root / "work", root / "home"
    logdir = work / ".sakana" / "sessions"
    logdir.mkdir(parents=True)
    home.mkdir()
    session = "1777777777777-abcde012"
    source = logdir / (session + ".jsonl")
    turns = [("system", "Test system prompt."), ("user", "first-turn"),
             ("assistant", "first-answer"), ("user", "continuation-fixture"),
             ("assistant", "continued-answer"), ("user", "second-turn"),
             ("assistant", "second-answer")]
    messages = [dict(type="message", ts=i + 1, role=role, content=text)
                for i, (role, text) in enumerate(turns)]
    provenance = dict(by="middleware", module_id="@test/auto")
    messages[3]["input_origin"] = provenance
    # A crash before the old tool's output was written must not hide prompts
    # appended after re-opening this session.
    crashed = "call_lost_before_resume"
    messages[2]["response_items"] = [dict(
        type="function_call", call_id=crashed, name="read_file", arguments="{}"
    )]
    source.write_text("".join(json.dumps(msg) + "\n" for msg in messages))
    original = source.read_bytes()
    note = work / "uncommitted.txt"
    note.write_text("independent file edit")
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(home / ".sakana"),
           "TERM": "xterm-256color", "SAKANA_THEME": "dark"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    with terminal(binary, env, work, "resume", session) as (send, see, paste, submit, _):
        see("second-answer")
        submit("/rewind")
        if baseline:
            see("Unknown command /rewind")
            return
        see("Rewind conversation")
        see("2: second-turn")
        send(b"\x1b")
        time.sleep(.25)
        assert len(list(logdir.glob("*.jsonl"))) == 1, "dismiss must not fork"
        # A nonempty draft still needs two Esc presses to clear, not to rewind.
        paste("unsent draft")
        see("unsent draft")
        send(b"\x1b")
        time.sleep(.13)
        send(b"\x1b")
        time.sleep(.25)
        # Idle, empty: a new double Esc opens the same picker.
        send(b"\x1b")
        time.sleep(.13)
        send(b"\x1b")
        see("Rewind conversation")
        send(b"\r")
        see("Forked before the selected prompt")
        forks = [path for path in logdir.glob("*.jsonl") if path != source]
        assert len(forks) == 1, forks
        branch = [json.loads(line) for line in forks[0].read_text().splitlines()]
        content = [r.get("content") for r in branch if r["type"] == "message"]
        assert "first-turn" in content and "first-answer" in content, content
        assert "continued-answer" in content, content
        kept = next(r for r in branch if r.get("content") == "continuation-fixture")
        assert kept["input_origin"] == provenance, kept
        assert messages[2]["response_items"] in [r.get("response_items") for r in branch]
        assert "second-turn" not in content and "second-answer" not in content, content
    assert source.read_bytes() == original
    assert note.read_text() == "independent file edit"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as base:
        exercise(str(Path(sys.argv[1]).resolve()), Path(base), "--baseline" in sys.argv)
    print("Conversation-only rewind PTY passed")
