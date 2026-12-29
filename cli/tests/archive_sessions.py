"""Drive the shipped slash commands in an isolated PTY; no remote credentials."""
import http.server
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import threading

from inline_grid import SynchronizedRows
from login_picker import terminal, visible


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
        history = json.dumps(body["input"])
        if "AFTER_INDEX_RECOVERY" in history:
            marker = "RECOVERED_INDEX_FOLLOWUP_OK"
        elif "CONTINUE_RESTORED_HISTORY" in history:
            marker = "RESTORED_FOLLOWUP_OK"
        else:
            marker = "ARCHIVE_HISTORY_ANSWER"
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


def after_resumed_chat(stream):
    # The old answer also appears in the picker preview. The PTY reader may
    # queue those bytes after the selection key; wait for the restored chat,
    # not the first bytes bearing the old answer.
    frames = SynchronizedRows(stream, 36, 155)

    def matches(output):
        mark = len(stream) - len(output)
        for _ in frames.changed_after(mark):
            rows = frames.grid.lines()
            if (
                any('Resumed "My idle session"' in row for row in rows)
                and any("ARCHIVE_HISTORY_ANSWER" in row for row in rows)
                and "Ask OMS" in rows[frames.grid.r]
                and not any("Resume a session" in row for row in rows)
            ):
                return True
        return False

    return matches


def check_resume_readiness_frame():
    begin, end = SynchronizedRows.BEGIN, SynchronizedRows.END
    picker = b"\x1b[?1049h" + begin + b"\x1b[2;1HResume a session\x1b[8;1HMy idle session"
    pending_preview = b"\x1b[29;1HARCHIVE_HISTORY_ANSWER" + end
    resumed_chat = (
        begin + b"\x1b[2J\x1b[5;1HARCHIVE_HISTORY_ANSWER"
        b'\x1b[6;1HResumed "My idle session"\x1b[34;4HAsk OMS\x1b[34;4H'
    )
    for leave_picker in (b"", b"\x1b[?1049l"):
        # Fullscreen borrows the alt buffer; classic returns to the main one.
        stream = bytearray(picker)
        mark = len(stream)
        ready = after_resumed_chat(stream)
        stream.extend(pending_preview)
        assert not ready(stream[mark:]), "the pending picker preview is not resumed chat"
        stream.extend(leave_picker + resumed_chat)
        assert not ready(stream[mark:]), "the resumed chat frame is not complete"
        stream.extend(end)
        assert ready(stream[mark:]), "the completed resumed chat frame is ready"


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
        send(b"\r")
        see("restored conversation with the composer on the cursor row",
            matches=after_resumed_chat(stream))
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
    # Give the malformed display row its own harmless, readable transcript.
    # It must not be offered as a substitute for the healthy restored session.
    invalid = log / "invalid-display-row.jsonl"
    invalid.write_bytes(original)
    valid_binding = metadata(cfg / "sessions.db", sid)[-2:]
    before_posts = len(server.received)
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("enter send")
        submit("/restore")
        see("Restore a session")
        see(sid)
        send(b"\r")
        see(f"Session {sid} restored")
        assert source.read_bytes() == updated and not archived.exists()
        submit("/resume")
        def picker_or_empty(output):
            if visible(output, "No past sessions in this workspace yet"):
                raise AssertionError("restored healthy session hidden by unrelated malformed index row")
            return visible(output, "Resume a session")
        see("healthy restored session in /resume", matches=picker_or_empty, timeout=20)
        see("My idle session")
        see("1 unreadable index row omitted")
        frames = SynchronizedRows(stream, 36, 155)
        def only_healthy_row(output):
            mark = len(stream) - len(output)
            for _ in frames.changed_after(mark):
                rows = frames.grid.lines()
                if (any("Resume a session" in row for row in rows)
                        and any("1 session" in row and "1 unreadable index row omitted" in row for row in rows)
                        and any("My idle session" in row for row in rows)
                        and not any("invalid-display-row" in row for row in rows)):
                    return True
            return False
        see("one healthy restored session, one unreadable row omitted", matches=only_healthy_row, timeout=20)
        assert len(server.received) == before_posts
        send(b"\r")
        see("restored chat ready after malformed index row", matches=after_resumed_chat(stream))
        submit("AFTER_INDEX_RECOVERY")
        see("RECOVERED_INDEX_FOLLOWUP_OK", timeout=30)
    assert not archived.exists() and source.read_bytes().startswith(updated)
    assert b"AFTER_INDEX_RECOVERY" in source.read_bytes()
    assert invalid.read_bytes() == original
    assert metadata(cfg / "sessions.db", sid)[-2:] == valid_binding
    assert len(server.received) == before_posts + 1
    request = json.dumps(server.received[-1]["input"])
    assert all(x in request for x in ("ARCHIVE_HISTORY_QUESTION", "ARCHIVE_HISTORY_ANSWER",
                                       "CONTINUE_RESTORED_HISTORY", "AFTER_INDEX_RECOVERY"))
    assert all(x not in request for x in ("not another session", "original-attachment-"))
    assert [f.read_bytes() for f in [name, attachment, events]] == before_recovery


if __name__ == "__main__":
    check_resume_readiness_frame()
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
