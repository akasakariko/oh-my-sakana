"""Exercise Git's actual index after a fullscreen turn in a disposable worktree."""
import json
import signal
import subprocess
import sys
from pathlib import Path

from fullscreen import caret_has, fixture, has, suite_timeout, terminal


def check(binary):
    prompt, answer = "local history fixture", "local staging fixture"
    with fixture(replies={prompt: answer}) as (server, work, env):
        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "core.excludesFile=/dev/null", *args], cwd=work,
                env={**env, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"})

        def put(name, data=b"synthetic\n"):
            path = work / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            return path

        git("init", "-q", "--template=")
        rules = put(".gitignore", b"/keep-private.txt\n")
        put("keep-private.txt")
        tracked = ".sakana/sessions/already.name"
        put(tracked)
        git("add", "--", tracked)
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "commit", "-qm", "fixture before OMS")
        put(tracked, b"updated synthetic value\n")
        skill = ".sakana/skills/demo/sessions/example.md"
        put(skill)
        with terminal(binary, work, env, 108, 28, ("--permission-mode", "read-only"), None) as ui:
            ui.wait(caret_has("Ask OMS"), "fullscreen composer")
            ui.paste(prompt)
            ui.wait(caret_has(prompt), "synthetic prompt")
            ui.key(b"\r")
            ui.wait(lambda s: has(s, answer) and caret_has("Ask OMS")(s), "completed local turn")
            server.requests.get(timeout=5)
            ui.quit()

        private = work / ".sakana"
        assert prompt in [json.loads(v) for v in (private / "history.jsonl").read_text().splitlines()]
        [transcript] = (private / "sessions").glob("*.jsonl")
        assert prompt in transcript.read_text() and answer in transcript.read_text()
        # Event-log, archived transcript, partial fork and attachment shapes are
        # real OMS writer paths. relocation/ is an upstream compatibility fixture.
        for name in [f"sessions/{transcript.stem}.events.jsonl",
                     "sessions/.archived-fixture.transcript", "sessions/fixture.partial",
                     "sessions/fixture.files/attachment.txt", "relocation/legacy.jsonl"]:
            put(".sakana/" + name)
        assert (Path(env["SAKANA_HOME"]) / "cli-log.txt").is_file()
        git("add", "-A")
        indexed = set(git("ls-files", "-z").decode().split("\0")) - {""}
        expected = {".gitignore", tracked, ".sakana/config.toml", skill}
        assert indexed == expected, f"unexpected index: {sorted(indexed ^ expected)}"
        assert git("show", ":" + tracked) == b"updated synthetic value\n"
        assert rules.read_bytes() == b"/keep-private.txt\n"


def check_headless(binary):
    with fixture(replies={"log fixture": "event fixture"}) as (_, work, env):
        clean = {**env, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}
        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "core.excludesFile=/dev/null", *args], cwd=work, env=clean)
        git("init", "-q", "--template=")
        run = subprocess.run([binary, "--no-web-search", "--deny-network", "--permission-mode",
                              "read-only", "exec", "log fixture"], cwd=work, env=env,
                             text=True, capture_output=True, check=True, timeout=45)
        assert "event fixture" in run.stdout
        sessions = work / ".sakana/sessions"
        [events] = sessions.glob("*.events.jsonl")
        transcript = sessions / (events.name.removesuffix(".events.jsonl") + ".jsonl")
        assert events.stat().st_size and "log fixture" in transcript.read_text()
        git("add", "-A")
        assert git("ls-files", "-z") == b".sakana/config.toml\0", "headless session was staged"


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(120)
    check(str(Path(sys.argv[1]).resolve()))
    check_headless(str(Path(sys.argv[1]).resolve()))
    print("PASS: generated records private, tracked and shared files visible")
