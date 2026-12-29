"""Post-fix native file-tool admission with empty fixtures and a loopback model."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

from headless_tool_status import Fixture


class FileTools(Fixture):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        outputs = [i for i in data["input"] if i.get("type") == "function_call_output"]
        if outputs:
            self.server.outputs = {i["call_id"]: i["output"] for i in outputs}
            events = [{"type": "response.output_text.delta", "delta": "complete"}]
        else:
            events = [{"type": "response.output_item.done", "output_index": i, "item": {
                "type": "function_call", "call_id": label, "name": tool,
                "arguments": json.dumps(args),
            }} for i, (label, tool, args) in enumerate(self.server.cases)]
        events.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join("data: " + json.dumps(e) + "\n\n"
                                                for e in events).encode())



def assert_native_success(events, model_result):
    # This batch contains exactly one shell tool. Do not count text from a
    # failed command (which can quote its input) as native enforcement.
    items = [e["item"] for e in events if e.get("type") == "item.completed"
             and e.get("item", {}).get("type") == "command_execution"
             and e["item"].get("command", "").startswith("bash(")]
    assert len(items) == 1, "missing or duplicate native control"
    item = items[0]
    assert item["status"] == "completed" and item["exit_code"] == 0, "native control failed"
    for output in [item["aggregated_output"], model_result]:
        assert output.splitlines().count("native-guard-ok") == 1, "missing exact native success line"


def check(binary, root, server):
    # This fixture uses HOME for dirs::home_dir(). Windows uses its known
    # folder instead; its job calls the same Core file tools with a temporary
    # explicit fixture home and checks native container policy construction.
    assert os.name == "posix"
    home, config = root / "home", root / "settings"
    home.mkdir()
    config.mkdir()
    (home / ".sakana").mkdir()
    (home / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (config / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "reasoning_efforts": ["low"],
        "base_url": f"http://127.0.0.1:{server.server_port}",
    }]}))
    reserved = home / ".codex/auth.json"
    reserved.parent.mkdir()
    reserved.touch()  # Empty: never put authentication material into this test.
    neighbor = home / ".codex/skills/example/SKILL.md"
    neighbor.parent.mkdir(parents=True)
    neighbor.write_text("public fixture")
    db = home / ".local/share/opencode/opencode.db"
    db.parent.mkdir(parents=True)
    db.touch()  # Inert placeholder, not a database or provider account.
    db.with_name("ordinary.txt").touch()
    (home / "project").mkdir()
    (home / "project/auth.json").write_text("ordinary project fixture")
    env = {"HOME": str(home), "PATH": os.defpath, "SAKANA_HOME": str(config),
           "SAKANA_PROVIDER": "fixture", "SAKANA_MODEL": "local",
           "XDG_CACHE_HOME": str(root / "cache"), "TMPDIR": str(root)}
    for mode in ["read-only", "workspace-write", "full-access"]:
        server.cases = [
            ("reserved_read", "read_file", {"path": ".codex/auth.json"}),
            ("ordinary_read", "read_file", {"path": ".codex/skills/example/SKILL.md"}),
            ("release_store", "read_file", {"path": ".local/share/opencode/opencode.db"}),
            ("ordinary_project", "read_file", {"path": "project/auth.json"}),
        ]
        dest = home / f"note-{mode}.txt"
        if mode != "read-only":
            server.cases.extend([
                ("reserved_write", "write_file", {"path": ".codex/auth.json", "content": "fixture"}),
                ("ordinary_write", "write_file", {"path": dest.name, "content": "ok"}),
            ])
        if sys.platform == "darwin" and mode == "workspace-write":
            # Ordinary opens (no bytes read or copied), under actual Seatbelt.
            # Both files are local fixtures. A live control prevents an absent
            # or nonfunctional command runner from being mistaken for a denial.
            server.cases.append(("os_controls", "bash", {"command":
                "if (: < .codex/auth.json) 2>/dev/null; then exit 1; fi; "
                "if (: >> .codex/auth.json) 2>/dev/null; then exit 2; fi; "
                "if (: < .local/share/opencode/opencode.db) 2>/dev/null; then exit 3; fi; "
                "if (: >> .local/share/opencode/opencode.db) 2>/dev/null; then exit 4; fi; "
                ": < .local/share/opencode/ordinary.txt && : >> .local/share/opencode/ordinary.txt && "
                ": < .codex/skills/example/SKILL.md && "
                ": >> .codex/skills/example/SKILL.md && printf 'native-%s-ok' guard"}))
        server.outputs = {}
        result = subprocess.run(
            [binary, "--no-web-search", "--permission-mode", mode, "exec", "--json", "fixture"],
            cwd=home, env=env, capture_output=True, text=True, timeout=90)
        assert result.returncode == 0, result.stderr[-1000:]
        events = [json.loads(line) for line in result.stdout.splitlines()]
        assert events[-1]["type"] == "turn.completed"
        outputs = server.outputs
        assert set(outputs) == {case[0] for case in server.cases}, set(outputs)
        assert "denied: reading" in outputs["reserved_read"]
        assert "public fixture" in outputs["ordinary_read"]
        assert "denied: reading" in outputs["release_store"]
        assert "ordinary project fixture" in outputs["ordinary_project"]
        if mode != "read-only":
            assert "denied: writing" in outputs["reserved_write"]
            assert dest.read_text() == "ok"
        if "os_controls" in outputs:
            assert_native_success(events, outputs["os_controls"])
        assert reserved.stat().st_size == 0
        print(f"PASS {mode}: reserved file denied, ordinary control allowed", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), FileTools) as fixture:
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        try:
            check(str(Path(sys.argv[1]).resolve()), Path(tmp), fixture)
        finally:
            fixture.shutdown()
