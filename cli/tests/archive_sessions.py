"""Drive the shipped slash commands in an isolated PTY; no remote credentials."""
import http.server
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import threading

from login_picker import terminal


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.received.append(body)
        marker = "RESTORED_FOLLOWUP_OK" if "CONTINUE_RESTORED_HISTORY" in json.dumps(body["input"]) else "ARCHIVE_HISTORY_ANSWER"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in [{"type": "response.output_text.delta", "delta": marker},
                      {"type": "response.completed", "response": {"usage": {"input_tokens": 4, "output_tokens": 2}}}]:
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
        self.wfile.flush()


def metadata(database, sid):
    with sqlite3.connect(database) as db:
        return db.execute("select project, title, name, created_at, updated_at, turns, provider, model "
                          "from sessions where id=?", (sid,)).fetchone()


def exercise(binary, root, server, baseline=False):
    work, cfg = root / "project", root / "config"
    log = work / ".sakana" / "sessions"
    log.mkdir(parents=True)
    cfg.mkdir()
    (work / ".sakana" / "config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    env = dict(HOME=str(root), PATH=os.defpath, TERM="xterm-256color", SAKANA_HOME=str(cfg),
               SAKANA_MODEL="local", SAKANA_PROVIDER="fixture", SAKANA_THEME="dark")
    (cfg / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "reasoning_efforts": ["low"], "base_url": f"http://127.0.0.1:{server.server_port}"}]}))
    # The first conversation is created by OMS itself, binding the saved model
    # and provider through the normal login/config route, not by updating SQLite.
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("enter send")
        submit("ARCHIVE_HISTORY_QUESTION")
        see("ARCHIVE_HISTORY_ANSWER", timeout=30)
        submit("/rename My idle session")
        see('Renamed to "My idle session"', timeout=20)
    live = [f for f in log.glob("*.jsonl") if not f.name.endswith(".events.jsonl")]
    assert len(live)==1, live
    source=live[0]; sid=source.stem
    archived=log/(".archived-"+sid+".transcript")
    original=source.read_bytes(); stat=source.stat()
    assert b"ARCHIVE_HISTORY_QUESTION" in original and b"ARCHIVE_HISTORY_ANSWER" in original
    name, attachment, events = log/(sid+".name"), log/(sid+".files")/"image.bin", log/(sid+".events.jsonl")
    # The optional legacy name sidecar is distinct from the indexed manual name.
    if not name.exists():
        name.write_bytes(b"legacy sidecar")
    attachment.parent.mkdir(exist_ok=True)
    attachment.write_bytes(b"original-attachment-\x00\xff")
    events.write_bytes(b'{"type":"message","role":"user","content":"not another session"}\n')
    sidecars = [f.read_bytes() for f in [name,attachment,events]]
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("enter send")
        submit("/archive")
        if baseline:
            see("Unknown command /archive", timeout=15)
            assert source.read_bytes() == original and not archived.exists()
            return
        see("Archive a session", timeout=20)
        see("My idle session")
        row = metadata(cfg/"sessions.db", sid)
        assert row and row[2] == "My idle session" and row[-2] and row[-1], row
        send(b"\r")
        see(f"Session {sid} archived", timeout=20)
        assert not source.exists() and archived.read_bytes() == original
        assert row == metadata(cfg/"sessions.db", sid)
        submit("/resume")
        see("No past sessions", timeout=15)
        submit("/restore")
        see("Restore a session")
        see("My idle session")
        send(b"\x1b")
    assert archived.exists() and not source.exists()
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("enter send")
        submit("/restore")
        see("Restore a session"); see("My idle session")
        send(b"\r"); see(f"Session {sid} restored")
        assert source.read_bytes() == original and not archived.exists()
        assert (source.stat().st_ino, source.stat().st_mtime_ns) == (stat.st_ino, stat.st_mtime_ns)
        assert metadata(cfg/"sessions.db", sid) == row
        assert [f.read_bytes() for f in [name,attachment,events]]==sidecars
        with sqlite3.connect(cfg/"sessions.db") as db:
            assert db.execute("select count(*) from sessions where id=?", (sid+".events",)).fetchone()==(0,)
        submit("/resume")
        see("Resume a session"); see("My idle session")
        send(b"\r"); see("ARCHIVE_HISTORY_ANSWER")
        submit("CONTINUE_RESTORED_HISTORY")
        see("RESTORED_FOLLOWUP_OK", timeout=30)
    followups=[r for r in server.received if "CONTINUE_RESTORED_HISTORY" in json.dumps(r["input"])]
    assert len(followups)==1, len(followups)
    request=json.dumps(followups[0]["input"])
    assert all(x in request for x in ("ARCHIVE_HISTORY_QUESTION","ARCHIVE_HISTORY_ANSWER","CONTINUE_RESTORED_HISTORY"))
    assert b"CONTINUE_RESTORED_HISTORY" in source.read_bytes()
    assert all(x not in request for x in ("not another session","original-attachment-"))

    # A malformed row makes the whole display-index query fail. The project
    # filenames still identify archives, without reading any archive payload.
    # This entire workspace and SQLite DB belong to this one test invocation.
    updated = source.read_bytes()
    before_recovery = [f.read_bytes() for f in [name, attachment, events]]
    source.rename(archived)
    with sqlite3.connect(cfg / "sessions.db") as db:
        db.execute("insert into sessions (id, project, turns, created_at, updated_at) "
                   "select ?, project, X'01', created_at, updated_at from sessions where id=?",
                   ("invalid-display-row", sid))
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("enter send")
        submit("/restore")
        see("Restore a session")
        see(sid)
        send(b"\r")
        see(f"Session {sid} restored")
    assert source.read_bytes() == updated and not archived.exists()
    assert [f.read_bytes() for f in [name, attachment, events]] == before_recovery


if __name__ == "__main__":
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.received = []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory() as t:
            exercise(str(Path(sys.argv[1]).resolve()), Path(t), server, "--baseline" in sys.argv[2:])
        print("archive/restore real CLI fixture passed")
    finally:
        server.shutdown()
        server.server_close()
