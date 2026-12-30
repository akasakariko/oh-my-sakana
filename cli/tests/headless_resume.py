"""Exercise headless continuation in disposable workspaces with a loopback provider."""
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_data(self, mime, data):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.server.gets += 1
        self.send_data("application/json", b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(body)
        if len(self.server.calls) == 1:
            item = {"type": "function_call", "call_id": "read_once", "name": "read_file",
                    "arguments": json.dumps({"path": "note.txt"})}
            events = [{"type": "response.output_item.done", "output_index": 0, "item": item}]
        else:
            events = [{"type": "response.output_text.delta", "delta": "noted"}]
        events.append({"type": "response.completed", "response": {}})
        self.send_data("text/event-stream",
                       "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode())


def check_legacy_backfill(binary, root, server):
    """The interactive --last still verifies the damaged latest transcript."""
    work, home = root / "legacy_workspace", root / "legacy_home"
    sessions = work / ".sakana/sessions"
    sessions.mkdir(parents=True)
    home.mkdir()
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "base_url": f"http://127.0.0.1:{server.server_port}",
         "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
    ]}))
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "SYSTEMROOT", "WINDIR")
           if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
               SAKANA_PROVIDER="fixture", SAKANA_MODEL="local", FIXTURE_KEY="dummy-legacy",
               NO_PROXY="127.0.0.1", RAYON_NUM_THREADS="1")

    def record(ts, role, content):
        return (json.dumps({"type": "message", "ts": ts, "role": role, "content": content},
                           ensure_ascii=False) + "\n").encode("utf-8")

    older = "0000000001000-aaaaaaaa"
    newer = "0000000002000-bbbbbbbb"
    old_path, new_path = (sessions / f"{sid}.jsonl" for sid in (older, newer))
    old_bytes = record(1500, "user", "older healthy prompt")
    old_path.write_bytes(old_bytes)
    new_bytes = (record(2001, "assistant", "not a title")
                 + record(2002, "user", " \t\n") + record(2003, "user", "héllo\n 世界")
                 + record(2500, "assistant", "x" * 512)
                 + b'{"type":"message","ts":"bad"}\n')
    new_path.write_bytes(new_bytes)
    new_path.with_suffix(".name").write_text("Latest damaged fixture\n", encoding="utf-8")
    count = len(server.calls)
    assert not (home / "sessions.db").exists()
    for selector in ("--last", "Latest damaged fixture"):
        p = subprocess.run([binary, "--deny-network", "--permission-mode", "read-only",
                            "--no-web-search", "resume", selector], cwd=work,
                           env=env, capture_output=True, text=True, timeout=45)
        assert p.returncode != 0 and "damaged transcript" in p.stderr, (p.stdout, p.stderr)
        assert newer in p.stderr and "Latest damaged fixture" in p.stderr, p.stderr
        assert len(server.calls) == count, "refusing damaged history must not submit a turn"
        with sqlite3.connect(home / "sessions.db") as db:
            rows = db.execute("select id,title,name,name_is_manual,turns,created_at,updated_at "
                              "from sessions order by id").fetchall()
        assert rows == [(older, "older healthy prompt", None, 0, 1, 1000, 1500),
                        (newer, "héllo 世界", "Latest damaged fixture", 1, 2, 2000, 2500)], rows
        assert old_path.read_bytes() == old_bytes and new_path.read_bytes() == new_bytes
        assert sorted(x.stem for x in sessions.glob("*.jsonl")) == [older, newer]
    print("legacy backfill: exact index metadata and damaged latest refusal passed")


def check(binary, root, server):
    work, other, home = (root / v for v in ("work", "other", "home"))
    for w in [work, other]:
        (w / ".sakana").mkdir(parents=True)
        (w / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    home.mkdir()
    (work / "note.txt").write_text("recorded-local-result")
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "base_url": f"http://127.0.0.1:{server.server_port}",
         "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
    ]}))
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "SYSTEMROOT", "WINDIR")
           if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
               SAKANA_PROVIDER="fixture", SAKANA_MODEL="local", FIXTURE_KEY="dummy-original",
               NO_PROXY="127.0.0.1", RAYON_NUM_THREADS="1")

    def run(*args, cwd=work, key="dummy-original", stdin=None, fail=None):
        p = subprocess.run([binary, "--deny-network", "--permission-mode", "read-only",
                            "--no-web-search", "--json", *args], cwd=cwd,
                           env={**env, "FIXTURE_KEY": key}, text=True, input=stdin,
                           capture_output=True, timeout=90)
        events = [json.loads(line) for line in p.stdout.splitlines()]
        if fail is not None:
            assert p.returncode and len(events) == 1 and not p.stderr, (p.returncode, events, p.stderr)
            assert events[0]["type"] == "turn.failed" and fail in events[0]["error"]["message"], events
            return events[0]["error"].get("code")
        else:
            assert p.returncode == 0 and events[-1]["type"] == "turn.completed", (events, p.stderr)
            return events[0]

    header = run("exec", "Read note.txt once")
    sid, path, log = header["thread_id"], Path(header["transcript"]), Path(header["events"])
    assert len(server.calls) == 2
    initial = path.read_bytes(), log.read_bytes()
    with sqlite3.connect(home / "sessions.db") as db:
        db.execute("update sessions set name='sample note', name_is_manual=1 where id=?", [sid])

    # Both JSONL and the provider request prove we continued the original
    # thread and replayed the tool result, not the read or any other old action.
    (work / "note.txt").write_text("changed-since-read")
    for args, stdin in [
        (["exec", "--resume", sid, "Second turn"], None),
        (["exec", "--resume", "--last", "--json", "Third turn"], None),
        (["-p", "--resume", "sample note"], "Fourth turn"),
    ]:
        assert run(*args, stdin=stdin)["thread_id"] == sid
        items = server.calls[-1]["input"]
        assert [i["output"] for i in items if i.get("call_id") == "read_once"
                and i["type"] == "function_call_output"] == ["recorded-local-result"], items
        assert (stdin or args[-1]) in json.dumps(items)
    assert len(server.calls) == 5 and path.read_bytes().startswith(initial[0])
    assert log.read_bytes().startswith(initial[1])
    assert len([p for p in path.parent.glob("*.jsonl") if not p.name.endswith(".events.jsonl")]) == 1
    snapshot = path.read_bytes(), log.read_bytes()

    assert run("exec", "--resume", "absent", "unused", fail="no unique session") == "session.no_match"
    run("exec", "--resume", sid, "unused", cwd=other, fail="no unique session")
    run("exec", "--resume", sid, "unused", key="dummy-other", fail="different credentials")
    if os.name == "posix":
        import fcntl
        with path.open("ab") as writer:
            fcntl.flock(writer, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert run("exec", "--resume", sid, "unused", fail="open in another") == "session.locked"
    # Higher-priority ambiguous names must not select this unique ID suffix.
    suffix = sid[-8:]
    with sqlite3.connect(home / "sessions.db") as db:
        for number in (1, 2):
            db.execute("insert into sessions(id,project,name,turns,created_at,updated_at) "
                       "select ?,project,?,1,created_at,updated_at from sessions where id=?",
                       [f"fixture-{number}", suffix, sid])
    assert run("exec", "--resume", suffix, "unused", fail="ambiguous") == "session.ambiguous"
    assert (path.read_bytes(), log.read_bytes()) == snapshot
    gets_before_failures = server.gets
    state = path.with_suffix(".middleware-state.json")
    invalid = b'{"fixture":'
    state.write_bytes(invalid)
    count = len(server.calls)
    with sqlite3.connect(home / "sessions.db") as db:
        before = db.execute("select * from sessions where id=?", [sid]).fetchone()
        run("exec", "--resume", sid, "unused", fail="invalid middleware snapshot")
        assert db.execute("select * from sessions where id=?", [sid]).fetchone() == before
    assert server.gets == gets_before_failures
    assert state.read_bytes() == invalid and (path.read_bytes(), log.read_bytes()) == snapshot
    assert len(server.calls) == count
    state.unlink()
    # A complete JSON object without its LF would concatenate with the next
    # append. Leave every byte and the indexed turn count unchanged.
    unterminated = snapshot[0].removesuffix(b"\n")
    assert unterminated != snapshot[0] and json.loads(unterminated.splitlines()[-1])
    path.write_bytes(unterminated)
    count = len(server.calls)
    with sqlite3.connect(home / "sessions.db") as db:
        before = db.execute("select * from sessions where id=?", [sid]).fetchone()
        run("exec", "--resume", sid, "unused", fail="incomplete final record")
        assert db.execute("select * from sessions where id=?", [sid]).fetchone() == before
    assert server.gets == gets_before_failures
    assert path.read_bytes() == unterminated and log.read_bytes() == snapshot[1] and len(server.calls) == count
    for extra, reason in [
        (b'{"type":"queue","ts":10,"pending":[{"text":"deferred fixture"}]}\n', "queued input"),
        (b'incomplete-record\n', "damaged transcript"),
    ]:
        path.write_bytes(snapshot[0] + extra)
        run("exec", "--resume", sid, "unused", fail=reason)
        assert path.read_bytes() == snapshot[0] + extra and log.read_bytes() == snapshot[1]
    path.unlink()
    with sqlite3.connect(home / "sessions.db") as db:
        before = db.execute("select * from sessions where id=?", [sid]).fetchone()
        assert run("exec", "--resume", sid, "unused", fail="no saved transcript") == "session.missing_transcript"
        assert db.execute("select * from sessions where id=?", [sid]).fetchone() == before
    assert server.gets == gets_before_failures
    assert not path.exists() and log.read_bytes() == snapshot[1]
    assert len(server.calls) == 5


    if sys.platform in ("linux", "darwin"):
        # A conflicting archived conversation must neither block an unrelated
        # explicit resume nor silently substitute another session for --last.
        healthy = run("exec", "New healthy conversation")["thread_id"]
        conflict = "0000000009999-feedface"
        active = path.parent / (conflict + ".jsonl")
        marker = path.parent / (".archived-" + conflict + ".transcript")
        active.write_bytes(b"synthetic conflict A")
        marker.write_bytes(b"synthetic conflict B")
        with sqlite3.connect(home / "sessions.db") as db:
            db.execute("insert into sessions (id, project, turns, created_at, updated_at) "
                       "select ?, project, 1, created_at, 9223372036854775807 from sessions where id=?",
                       (conflict, healthy))
        before = (len(server.calls), server.gets)
        for selector in (conflict, "--last"):
            run("exec", "--resume", selector, "must not be sent", fail="both archived and active")
        assert (len(server.calls), server.gets) == before
        assert run("exec", "--resume", healthy, "Continue only the chosen conversation")["thread_id"] == healthy
        assert len(server.calls) == before[0] + 1
        assert (active.read_bytes(), marker.read_bytes()) == (b"synthetic conflict A", b"synthetic conflict B")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.calls = []
        server.gets = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check_legacy_backfill(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
            check(str(Path(sys.argv[1]).resolve()), Path(tmp), server)
        finally:
            server.shutdown()
    print("headless resume: session identity, replay, workspace scope and failure paths passed")
