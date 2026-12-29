"""Check the shipped -C entrypoint using only disposable directories and a loopback provider."""
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path

from headless_resume import Fixture as LoopbackFixture


BINARY = str(Path(sys.argv.pop(1)).resolve())


def directory_link(link, target):
    if os.name == "nt":
        # Local directory junctions do not require the Windows symlink privilege.
        subprocess.run(["cmd", "/d", "/c", "mklink", "/J", link.name, str(target)],
                       cwd=link.parent, check=True, capture_output=True)
    else:
        link.symlink_to(target, target_is_directory=True)


class Fixture(LoopbackFixture):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(body)
        if len(self.server.calls) == 1:
            # Both files are authored by this fixture. The relative read verifies
            # tool cwd; the ordinary project-root read verifies repo policy roots.
            events = [{"type": "response.output_item.done", "output_index": n, "item": {
                "type": "function_call", "call_id": key, "name": "read_file",
                "arguments": json.dumps({"path": path})}}
                for n, (key, path) in enumerate(self.server.reads)]
        else:
            events = [{"type": "response.output_text.delta", "delta": "done"}]
        events.append({"type": "response.completed", "response": {}})
        self.send_data("text/event-stream",
                       "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode())


class WorkspaceSelection(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.home = self.root / "isolated home"
        self.home.mkdir()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        self.server.gets, self.server.calls, self.server.reads = 0, [], []
        self.addCleanup(self.server.server_close)
        threading.Thread(target=self.server.serve_forever,
                         kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        (self.home / "providers.json").write_text(json.dumps({"providers": [
            {"id": "fixture", "base_url": f"http://127.0.0.1:{self.server.server_port}",
             "reasoning_efforts": ["low"], "env_keys": {"api_key": "FIXTURE_KEY"}}
        ]}))
        self.env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR") if k in os.environ}
        self.env.update(HOME=str(self.home), USERPROFILE=str(self.home), SAKANA_HOME=str(self.home),
                        APPDATA=str(self.home), LOCALAPPDATA=str(self.home), SAKANA_PROVIDER="fixture",
                        SAKANA_MODEL="local", FIXTURE_KEY="fixture-only", NO_PROXY="127.0.0.1")

    def invoke(self, selected, *args):
        return subprocess.run([BINARY, "--deny-network", "--no-web-search", "--permission-mode",
                               "read-only", "--json", "-C", str(selected), *args],
                              cwd=self.root, env=self.env, text=True, capture_output=True, timeout=90)

    def refused(self, selected, *args):
        result = self.invoke(selected, *args)
        lines = result.stdout.splitlines()
        self.assertEqual(result.returncode, 1, (lines, result.stderr))
        self.assertEqual(result.stderr, "")
        self.assertEqual(len(lines), 1, lines)
        event = json.loads(lines[0])
        self.assertEqual(event["type"], "turn.failed")
        self.assertIn(str(selected), event["error"]["message"])
        self.assertIn("workspace", event["error"]["message"])
        self.assertEqual((self.server.gets, self.server.calls), (0, []))
        self.assertFalse((self.home / "sessions.db").exists())
        self.assertFalse((self.root / ".sakana").exists())

    def test_missing_relative_workspace(self):
        self.refused("missing folder", "exec", "unused")
        self.assertFalse((self.root / "missing folder").exists())

    def test_file_is_not_a_workspace(self):
        regular = self.root / "regular file"
        regular.write_bytes(b"unchanged")
        self.refused(regular, "-p", "unused")
        self.assertEqual(regular.read_bytes(), b"unchanged")

    def test_broken_directory_link(self):
        target = self.root / "missing target"
        target.mkdir()
        link = self.root / "broken"
        directory_link(link, target)
        target.rmdir()
        self.refused(link, "exec", "unused")
        self.assertTrue(os.path.lexists(link))
        self.assertFalse(target.exists())

    def test_linked_workspace_uses_physical_root_for_session_and_file_tool(self):
        work = self.root / "real repo" / "work folder"
        work.mkdir(parents=True)
        (work.parent / ".git").mkdir()
        (work / ".sakana").mkdir()
        (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        (work / "note.txt").write_text("fixture contents in physical workspace")
        project_note = work.parent / "project note.txt"
        project_note.write_text("fixture contents in repository root")
        self.server.reads = [("child", "note.txt"), ("project", str(project_note))]
        alias = self.root / "workspace alias"
        directory_link(alias, work)
        result = self.invoke(alias.name, "exec", "Read note.txt once")
        self.assertEqual(result.returncode, 0, (result.stdout, result.stderr))
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(events[-1]["type"], "turn.completed")
        started = events[0]
        self.assertEqual(started["type"], "thread.started")
        # Compare the path as emitted, not via samefile/resolve: the alias
        # traverses to the same bytes but is the wrong root for ancestor discovery.
        expected = work / ".sakana/sessions" / (started["thread_id"] + ".jsonl")
        self.assertEqual(Path(started["transcript"]), expected)
        self.assertTrue(expected.is_file())
        self.assertEqual(len(self.server.calls), 2)
        outputs = {i["call_id"]: i["output"] for i in self.server.calls[1]["input"]
                   if i.get("type") == "function_call_output"}
        self.assertEqual(outputs, {"child": "fixture contents in physical workspace",
                                   "project": "fixture contents in repository root"})
        # doctor uses the same selected directory for repository discovery and
        # its workspace policy. The alias has no .git ancestor.
        report = self.invoke(alias, "doctor")
        self.assertEqual(report.returncode, 0, (report.stdout, report.stderr))
        self.assertIn(f"  cwd        {work}", report.stdout.splitlines())
        self.assertIn("  git repo   yes", report.stdout.splitlines())


if __name__ == "__main__":
    unittest.main()
