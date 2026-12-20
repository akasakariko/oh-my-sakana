"""Check skill discovery and read_skill in real OMS with an isolated home and loopback model."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, mime, body):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply("application/json", b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        if len(self.server.requests) == 1:
            events = [
                {"type": "response.output_item.done", "output_index": i,
                 "item": {"type": "function_call", "call_id": "probe-" + name,
                          "name": "read_skill", "arguments": json.dumps({"id": name})}}
                for i, name in enumerate(self.server.ids)
            ]
        else:
            events = [{"type": "response.output_text.delta", "delta": "done"}]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                               for e in events).encode())


def write_skill(parent, name, marker):
    pkg = parent / name
    pkg.mkdir(parents=True)
    (pkg / "SKILL.md").write_text(f"---\nname: {name}\ndescription: {marker} description\n---\n{marker} body")


def check(binary, tmp, server):
    home, work = tmp / "home", tmp / "work"
    conf = home / ".sakana"
    conf.mkdir(parents=True)
    (conf / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "base_url": f"http://127.0.0.1:{server.server_port}",
         "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
    ]}))
    env = {"HOME": str(home), "SAKANA_HOME": str(conf), "PATH": os.defpath,
           "XDG_CONFIG_HOME": str(tmp / "config"), "XDG_CACHE_HOME": str(tmp / "cache"),
           "SAKANA_PROVIDER": "fixture", "SAKANA_MODEL": "local", "FIXTURE_KEY": "local",
           "NO_PROXY": "127.0.0.1", "RAYON_NUM_THREADS": "1"}
    log = conf / "cli-log.txt"

    def run(ids):
        server.ids = ids
        server.requests = []
        start = log.stat().st_size if log.exists() else 0
        result = subprocess.run([binary, "--deny-network", "--no-web-search", "exec", "--json",
                                 "inspect fixture skills"], cwd=work, env=env, text=True,
                                capture_output=True, timeout=150)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        assert result.returncode == 0 and events[-1]["type"] == "turn.completed", (events, result.stderr)
        first, second = server.requests
        index = json.dumps([i for i in first["input"] if i.get("role") in ("system", "developer")])
        bodies = {i["call_id"].removeprefix("probe-"): i["output"] for i in second["input"]
                  if i.get("type") == "function_call_output"}
        warnings = [line.split("skills_loader: ", 1)[1] for line in
                    log.read_bytes()[start:].decode().splitlines()
                    if "[WARN]" in line and "skills_loader: " in line]
        assert all(str(tmp) not in value for value in [*warnings, *bodies.values()])
        return index, bodies, warnings

    # An entire root and an individual skill both use ordinary relative links
    # inside the fixture's project. Missing links never reference a host file.
    skills = work / ".agents/demo-set"
    skills.mkdir(parents=True)
    link = work / ".agents/skills"
    link.symlink_to("demo-set", target_is_directory=True)
    write_skill(skills, "ordinary", "SIBLING")
    (skills / "alias").symlink_to("ordinary", target_is_directory=True)
    (skills / "gone").symlink_to("absent-dir", target_is_directory=True)
    (skills / "shadowed").symlink_to("absent-duplicate", target_is_directory=True)
    missing_doc = skills / "missingdoc"
    missing_doc.mkdir()
    (missing_doc / "SKILL.md").symlink_to("absent-document")
    damaged = skills / "damaged"
    damaged.mkdir()
    (damaged / "SKILL.md").write_bytes(b"\xff")  # unreadable as UTF-8, even as root
    (skills / "extras").mkdir()  # an ordinary non-skill directory is not a warning
    lower = work / ".sakana/skills"
    write_skill(lower, "shadowed", "FALLBACK")
    index, bodies, warnings = run(["alias", "ordinary", "gone", "missingdoc", "damaged", "shadowed", "absent", "extras"])
    for name, marker in [("alias", "SIBLING"), ("ordinary", "SIBLING"), ("shadowed", "FALLBACK")]:
        assert f"`{name}`: {marker} description" in index, index
        assert marker + " body" in bodies[name], bodies
    for name in ("gone", "missingdoc", "damaged"):
        assert f"`{name}`:" not in index and "declared but" in bodies[name], (name, bodies)
    for name in ("absent", "extras"):
        assert f"skill not found: {name}" in bodies[name], bodies
    assert warnings and set(warnings) == {
        "project .agents/skills: 4 unavailable skill entries skipped; check linked directories and their SKILL.md"
    }, warnings

    link.unlink()
    link.symlink_to("absent-root", target_is_directory=True)
    index, bodies, warnings = run(["shadowed"])
    assert "FALLBACK description" in index and "FALLBACK body" in bodies["shadowed"]
    assert warnings and set(warnings) == {
        "project .agents/skills: declared skills root unavailable; other roots still scanned"
    }, warnings


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Model) as fixture:
        thread = threading.Thread(target=fixture.serve_forever, daemon=True)
        thread.start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(root).resolve(), fixture)
        finally:
            fixture.shutdown()
            thread.join()
    print("skill link discovery, read, root diagnostics and fallback passed")
