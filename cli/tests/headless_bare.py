"""Exercise the real --bare entry points; never use a real home, provider or credential."""
import json
import os
import shutil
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
        self.server.gets += 1
        self.reply("application/json", b'{"data":[{"id":"bare-local"}]}')

    def do_POST(self):
        assert self.path.rstrip("/").endswith("/responses"), self.path
        self.server.requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        frames = [{"type": "response.output_text.delta", "delta": "fixture-ok"},
                  {"type": "response.completed", "response": {}}]
        self.reply("text/event-stream", "".join("data: " + json.dumps(f) + "\n\n"
                                                for f in frames).encode())


def check(binary, root, server):
    home, work, clean, conf = (root / name for name in ("home", "work", "clean", "config"))
    for directory in (home, work, clean, conf):
        directory.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"id": "fixture", "base_url": f"http://127.0.0.1:{server.server_port}",
         "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
    ]}))
    env = {k: os.environ[k] for k in ("PATH", "LANG", "LD_LIBRARY_PATH", "SYSTEMROOT", "WINDIR")
           if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
               XDG_CONFIG_HOME=str(conf), XDG_CACHE_HOME=str(root / "cache"),
               SAKANA_PROVIDER="fixture", SAKANA_MODEL="bare-local", FIXTURE_KEY="local-fixture",
               NO_PROXY="127.0.0.1", RAYON_NUM_THREADS="1")

    def run(args, *, stdin=None, cwd=work, failure=None, config=None):
        before = len(server.requests), server.gets
        p = subprocess.run([binary, "--deny-network", "--no-web-search", "--json", *args],
                           env=env if config is None else {**env, **config},
                           cwd=cwd, text=True, input=stdin, capture_output=True, timeout=120)
        events = [json.loads(line) for line in p.stdout.splitlines()]
        if failure:
            assert p.returncode and len(events) == 1 and events[0]["type"] == "turn.failed", (p, events)
            assert failure in events[0]["error"]["message"], events
            assert before == (len(server.requests), server.gets), "provider contacted during refusal"
            return
        assert p.returncode == 0 and events[-1]["type"] == "turn.completed", (p.stderr, events)
        assert any("fixture-ok" in json.dumps(e) for e in events), events
        assert len(server.requests) == before[0] + 1
        return server.requests[-1]

    def system(request):
        return [m for m in request["input"] if m.get("role") in ("system", "developer")]

    baseline = run(["exec", "normal control"])
    assert "Oh My Sakana" in json.dumps(system(baseline)), baseline["input"]
    names = {t.get("name") for t in baseline["tools"]}
    assert {"read_file", "edit_file"} <= names, names
    # Check the descriptions actually serialized on a normal provider request,
    # rather than just the on-disk manifest. Both editing dialects remain usable.
    schemas = {t.get("name"): t for t in baseline["tools"]}
    patch = schemas["apply_patch"]["description"]
    assert len(patch.encode()) < 1800 and "*** Begin Patch" in patch and "*** End Patch" in patch
    assert "default 2000" in schemas["read_file"]["parameters"]["properties"]["limit"]["description"]
    for args, data in [(["exec", "--bare", "direct probe"], None),
                       (["--bare", "-p"], "piped probe")]:
        request = run(args, stdin=data)
        assert system(request) == system(baseline) and request["tools"] == baseline["tools"]
        assert (data or "direct probe") in json.dumps(request["input"]), request["input"]

    run(["exec", "--bare", "--resume", "--last", "probe"], failure="fresh headless")
    run(["exec", "--bare", "--engine", "unused.toml", "probe"], failure="external engine")
    run(["--bare", "--yolo", "-p"], stdin="probe", failure="sandboxed permission mode")

    # All inputs below are authored by this fixture. The known counter plugin
    # only appends its benign test label. No sandboxed command is requested.
    marker = "BIRCH_NOTE_138"
    (work / "AGENTS.md").write_text(marker)
    # Match dirs::config_dir on the platforms that run the smoke.
    config_root = home / "Library/Application Support" if sys.platform == "darwin" else conf
    plug = config_root / "ai.sakana.sakanacode/wasm_middleware/counter"
    plug.mkdir(parents=True)
    repo = Path(__file__).resolve().parents[2]
    shutil.copyfile(repo / "core/testdata/wasm_middleware/counter/counter.wasm", plug / "counter.wasm")
    manifest = (repo / "test_modules/counter/manifest.toml").read_text()
    (plug / "manifest.toml").write_text(manifest.replace(
        "../../core/testdata/wasm_middleware/counter/counter.wasm", "./counter.wasm"))
    normal = run(["exec", "trusted fixture control"])
    assert marker in json.dumps(system(normal)) and "current counter value is" in json.dumps(system(normal))
    run(["exec", "--bare", "probe"], failure="AGENTS.md")
    run(["--bare", "-p"], stdin="probe", failure="AGENTS.md")
    run(["exec", "--bare", "probe"], cwd=clean, failure="external plugin directory")
    # The project file and the plugin remain intact for regular runs.
    assert (work / "AGENTS.md").read_text() == marker and (plug / "counter.wasm").is_file()
    (clean / ".agents/skills/demo").mkdir(parents=True)
    (clean / ".agents/skills/demo/SKILL.md").write_text("---\nname: fixture\ndescription: marker\n---\n")
    run(["--bare", "-p"], cwd=clean, stdin="probe", failure=".agents/skills")


if __name__ == "__main__":
    binary = str(Path(sys.argv[1]).resolve())
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.requests, server.gets = [], 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(binary, Path(directory), server)
            print("bare: direct and piped JSON requests matched the normal clean profile; overlays refused")
        finally:
            server.shutdown()
