"""Check automatic title prompt omission on real headless new/resume requests.

A loopback transport returns only fixture text/explicit title comments. It never
requests a tool, authenticates with a real provider, or uses a real home.
"""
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

    def reply(self, mime, data):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply("application/json", b'{"data":[{"id":"title-local"}]}')

    def do_POST(self):
        assert self.path.rstrip("/").endswith("/responses"), self.path
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(body)
        reply = "fixture-ok"
        if "request-explicit-title" in json.dumps(body["input"]):
            reply += '\n<!--pragma[@std/session-title] {"title":"Fixture title"}-->'
        frames = [{"type": "response.output_text.delta", "delta": reply},
                  {"type": "response.completed", "response": {}}]
        self.reply("text/event-stream", "".join("data: " + json.dumps(f) + "\n\n"
                                                for f in frames).encode())


def check(binary, root, server):
    home, work, conf = (root / name for name in ("home", "work", "config"))
    for directory in (home, work, conf):
        directory.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "base_url": f"http://127.0.0.1:{server.server_port}",
         "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
    ]}))
    env = {k: os.environ[k] for k in ("PATH", "LANG", "LD_LIBRARY_PATH", "SYSTEMROOT", "WINDIR")
           if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
               XDG_CONFIG_HOME=str(conf), XDG_CACHE_HOME=str(root / "cache"),
               SAKANA_PROVIDER="fixture", SAKANA_MODEL="title-local", FIXTURE_KEY="dummy",
               NO_PROXY="127.0.0.1", RAYON_NUM_THREADS="1")

    def run(*args, stdin=None):
        before = len(server.calls)
        proc = subprocess.run([binary, "--deny-network", "--permission-mode", "read-only",
                               "--no-web-search", "--json", *args], cwd=work,
                              env=env, text=True, input=stdin, capture_output=True, timeout=120)
        events = [json.loads(line) for line in proc.stdout.splitlines()]
        assert proc.returncode == 0 and events[-1]["type"] == "turn.completed", (events, proc.stderr)
        assert len(server.calls) == before + 1, "expected exactly one ordinary model request"
        header = events[0]
        system = json.dumps([m for m in server.calls[-1]["input"]
                             if m.get("role") in ("system", "developer")])
        assert "Oh My Sakana" in system, system
        return header, system

    def no_default(system):
        assert "pragma[@std/session-title]" not in system, system

    first, system = run("exec", "initial fixture turn")
    no_default(system)
    sid = first["thread_id"]
    transcript = Path(first["transcript"])
    initial = transcript.read_bytes()
    # Explicit title pragma remains accepted even though the instruction was omitted.
    resumed, system = run("exec", "--resume", sid, "request-explicit-title")
    no_default(system)
    assert resumed["thread_id"] == sid and transcript.read_bytes().startswith(initial)
    with sqlite3.connect(home / "sessions.db") as db:
        assert db.execute("select name from sessions where id=?", [sid]).fetchone() == ("Fixture title",)
        db.execute("update sessions set name='Manual title', name_is_manual=1 where id=?", [sid])
    resumed, system = run("-p", "--resume", "--last", stdin="request-explicit-title again")
    no_default(system)
    assert resumed["thread_id"] == sid
    with sqlite3.connect(home / "sessions.db") as db:
        assert db.execute("select name, name_is_manual from sessions where id=?", [sid]).fetchone() == ("Manual title", 1)

    # Well-formed TOML can still have a wrong-shaped runtime container.
    # Keep the historical fallback title prompt; malformed configuration
    # cannot establish that the user wanted default-only omission.
    (home / "config.toml").write_text('runtime = "bad"\n')
    _, system = run("exec", "unknown runtime fixture")
    assert "pragma[@std/session-title]" in system, system

    (home / "config.toml").write_text(
        '[runtime.component_parameters."@std/session-title"]\n'
        'prompt = "misplaced explicit title"\n')
    _, system = run("exec", "unknown component hierarchy fixture")
    assert "pragma[@std/session-title]" in system and "misplaced explicit title" not in system, system

    # A genuine override coexisting with an unknown sibling remains operative.
    (home / "config.toml").write_text(
        '[runtime.component_parameters.components."@std/session-title"]\n'
        'prompt = "explicit custom title for {{ ui_kind }}"\n'
        '[runtime.component_parameters.other]\nunknown = true\n')
    _, system = run("exec", "custom fixture")
    assert "explicit custom title for cli" in system, system
    (home / "config.toml").write_text(
        '[runtime.component_parameters.components."@std/session-title"]\n'
        'prompt = "explicit custom title for {{ ui_kind }}"\n')
    _, system = run("-p", stdin="custom piped fixture")
    assert "explicit custom title for cli" in system, system
    (home / "config.toml").write_text('[runtime.other]\nunknown = true\n')
    _, system = run("exec", "unrelated runtime section fixture")
    no_default(system)

    print("headless_title: default new/resume/piped omitted; explicit title, manual name, custom prompt preserved")


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    with tempfile.TemporaryDirectory() as d, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.calls = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            check(binary, Path(d), server)
        finally:
            server.shutdown()
            thread.join()
