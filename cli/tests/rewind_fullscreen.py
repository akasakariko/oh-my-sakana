"""Real fullscreen conversation rewind, with a disposable loopback provider."""
import json
from pathlib import Path
import signal
import sys
import time
from fullscreen import ALT_ENTER, ALT_LEAVE, caret_has, fixture, has, terminal, user_prompts, suite_timeout

PROMPTS = ["rewind-first-prompt", "rewind-middle-prompt", "rewind-last-prompt"]
ANSWERS = ["rewind-first-answer", "rewind-middle-answer", "rewind-last-answer"]
FOLLOWUP, REPLY = "rewind-branch-prompt", "rewind-branch-answer"


def exercise(binary):
    with fixture(replies=dict(zip(PROMPTS + [FOLLOWUP], ANSWERS + [REPLY]))) as (server, work, env):
        note = work / "uncommitted.txt"
        note.write_bytes(b"independent file edit\n")
        logdir = work / ".sakana" / "sessions"
        mode = ("--permission-mode", "read-only")
        def idle(ui, marker):
            state = ui.wait(lambda s: has(s, marker) and caret_has("Ask OMS")(s)
                            and has(s, "enter send"), marker + " and idle composer")
            assert state["type"] == "alternate" and has(state, "read-only"), state
        def submit(ui, text):
            ui.paste(text)
            ui.wait(caret_has(text), "composer: " + text)
            ui.key(b"\r")
        def paths():
            return set(logdir.glob("*.jsonl"))
        with terminal(binary, work, env, 108, 28, mode, None, shell=True) as ui:
            idle(ui, "read-only")
            assert ALT_ENTER in ui.wire
            for i, (prompt, answer) in enumerate(zip(PROMPTS, ANSWERS)):
                submit(ui, prompt)
                idle(ui, answer)
                req = server.requests.get(timeout=3)
                assert req["model"] == "local"
                assert list(user_prompts(req)) == PROMPTS[:i+1]
            [source] = paths()
            original = source.read_bytes()
            submit(ui, "/rewind")
            picker = ui.wait(lambda s: has(s, "Rewind conversation") and has(s, "3: " + PROMPTS[2]) and has(s, "2: " + PROMPTS[1]) and has(s, "1: " + PROMPTS[0]), "all three rewind choices")
            assert picker["type"] == "alternate"
            ui.key(b"\x1b")
            idle(ui, ANSWERS[2])
            assert paths() == {source} and server.requests.empty() and source.read_bytes() == original
            draft = "unsent rewind draft"
            ui.paste(draft)
            ui.wait(caret_has(draft), "draft before double Escape")
            ui.key(b"\x1b")
            ui.wait(lambda s: caret_has(draft)(s) and has(s, "esc again to clear"),
                    "first Escape preserves the draft")
            ui.key(b"\x1b")
            idle(ui, ANSWERS[2])
            assert paths() == {source} and server.requests.empty()
            ui.key(b"\x1b")
            time.sleep(.15)
            ui.key(b"\x1b")
            picker = ui.wait(lambda s: has(s, "Rewind conversation") and has(s, "2: " + PROMPTS[1]), "idle double Escape opens picker")
            assert picker["type"] == "alternate"
            ui.key(b"\x1b[B")  # choose middle, not default latest
            ui.key(b"\r")
            idle(ui, "Forked before the selected prompt")
            [branch] = paths() - {source}
            content = [r.get("content") for r in map(json.loads, branch.read_text().splitlines()) if r.get("type") == "message"]
            assert PROMPTS[0] in content and ANSWERS[0] in content, content
            assert not any(x in content for x in PROMPTS[1:] + ANSWERS[1:]), content
            assert draft not in content and server.requests.empty()
            assert source.read_bytes() == original and note.read_bytes() == b"independent file edit\n"
            assert {p.name for p in work.iterdir()} == {".sakana", note.name}
            submit(ui, FOLLOWUP)
            idle(ui, REPLY)
            req = server.requests.get(timeout=3)
            assert req["model"] == "local"
            assert list(user_prompts(req)) == [PROMPTS[0], FOLLOWUP]
            assert ANSWERS[0] in json.dumps(req["input"])
            assert not any(x in json.dumps(req["input"]) for x in PROMPTS[1:] + ANSWERS[1:])
            assert source.read_bytes() == original
            assert ALT_LEAVE not in ui.wire  # rewind does not leave fullscreen
            ui.quit()
        assert source.read_bytes() == original and note.read_bytes() == b"independent file edit\n"
        with terminal(binary, work, env, 108, 28, ("resume", source.stem, *mode), None) as resumed:
            idle(resumed, ANSWERS[2])
            assert server.requests.empty(), "reopen replay submitted a turn"
            resumed.quit()
        assert paths() == {source, branch} and source.read_bytes() == original
        assert note.read_bytes() == b"independent file edit\n" and server.requests.empty()


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(240)
    exercise(str(Path(sys.argv[1]).resolve()))
    print("PASS: fullscreen selected conversation rewind, untouched original/workspace, branch context and original resume")
