"""Exercise the -o and JSONL contracts with the shipped CLI and a loopback provider."""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path

from headless_tool_status import Fixture

BINARY = str(Path(sys.argv.pop(1)).resolve())
PRIOR = "Before reading the fixture."
FINAL = "Final fixture answer."
PREVIEW_PATH = "資料 " + "x" * 105 + "🦀" * 3 + " after the cutoff.txt"
ORIGINAL = b"previous output\x00\xff\n"


class Provider(Fixture):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        results = [item for item in body["input"] if item.get("type") == "function_call_output"]
        if results:
            if results[0].get("output") != "fixture payload":
                return self.send_error(400, "unexpected read result")
            self.server.second.set()
            if self.server.scenario == "interrupt":
                # OMS is interrupted while waiting for a response, not signalled
                # before it installs its handler or after a successful turn.
                self.server.finished.wait(30)
                return
            if self.server.scenario == "fail":
                return self.send_error(400, "fixture second step failed")
        first = not results and self.server.scenario != "warnings"
        frames = [{"type": "response.output_text.delta", "delta": PRIOR if first else FINAL}]
        if first:
            path = PREVIEW_PATH if self.server.scenario == "preview" else "note.txt"
            frames.append({"type": "response.output_item.done", "output_index": 1, "item": {
                "type": "function_call", "name": "read_file", "call_id": "read_fixture",
                "arguments": json.dumps({"path": path}, ensure_ascii=False)}})
        frames.append({"type": "response.completed", "response": {}})
        self.reply("text/event-stream", "".join(f"data: {json.dumps(f)}\n\n" for f in frames).encode())


class OutputContract(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.work = self.root / "workspace"
        (self.work / ".sakana").mkdir(parents=True)
        (self.work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        (self.work / "note.txt").write_text("fixture payload")
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        self.addCleanup(self.server.server_close)
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.addCleanup(self.server.shutdown)

    def invoke(self, scenario, *args, merged=False):
        # Isolate each invocation, particularly its log: a previous text run
        # must never satisfy an assertion about a subsequent JSON run.
        home = Path(tempfile.mkdtemp(dir=self.root))
        (home / "providers.json").write_text(json.dumps({"providers": [
            {"id": "fixture", "reasoning_efforts": ["low"],
             "base_url": f"http://127.0.0.1:{self.server.server_port}"}
        ]}))
        env = dict(PATH=os.defpath, HOME=str(home), SAKANA_HOME=str(home), SAKANA_PROVIDER="fixture",
                   SAKANA_MODEL="local", NO_PROXY="127.0.0.1", NO_COLOR="1")
        self.server.scenario = scenario
        self.server.second = threading.Event()
        self.server.finished = threading.Event()
        cmd = [BINARY, "--no-web-search", "--deny-network", "--permission-mode",
               "workspace-write" if scenario == "warnings" else "read-only", *args]
        with subprocess.Popen(cmd, cwd=self.work, env=env, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT if merged else subprocess.PIPE) as proc:
            try:
                if scenario == "interrupt":
                    self.assertTrue(self.server.second.wait(30), "never reached second provider step")
                    proc.send_signal(signal.SIGINT)
                out, err = proc.communicate(timeout=45)
            finally:
                self.server.finished.set()
                if proc.poll() is None:
                    proc.kill()
        if scenario != "warnings":
            self.assertTrue(self.server.second.is_set(), (out, err))
        return proc.returncode, out, err, (home / "cli-log.txt").read_text()

    def test_failed_or_interrupted_turn_never_publishes_earlier_text(self):
        for scenario, exit_code in [("fail", 1), ("interrupt", 130)]:
            for existing in (False, True):
                with self.subTest(scenario=scenario, existing=existing):
                    target = self.work / f"{scenario}-{existing}" / "answer"
                    if existing:
                        target.parent.mkdir()
                        target.write_bytes(ORIGINAL)
                    code, out, err, _ = self.invoke(scenario, "exec", "--json", "-o",
                                                     str(target), "read the note")
                    events = list(map(json.loads, out.splitlines()))
                    self.assertEqual(code, exit_code, (out, err))
                    self.assertEqual(events[-1]["type"], "turn.failed")
                    self.assertIn("interrupt" if scenario == "interrupt" else "400",
                                  events[-1]["error"]["message"].lower())
                    self.assertTrue(any(e.get("item", {}).get("text") == PRIOR for e in events))
                    if existing:
                        self.assertEqual(target.read_bytes(), ORIGINAL)
                    else:
                        self.assertFalse(target.exists(), f"unexpected publication: {target}")
                        self.assertFalse(target.parent.exists(), f"created {target.parent}")

    def test_success_and_write_error(self):
        target = self.work / "new" / "answer"
        code, out, err, _ = self.invoke("success", "-p", "read the note", "--json", "-o", "new/answer")
        self.assertEqual(code, 0, (out, err))
        self.assertEqual(list(map(json.loads, out.splitlines()))[-1]["type"], "turn.completed")
        self.assertEqual(target.read_bytes(), FINAL.encode())
        # A directory target fails even for privileged users.
        code, out, err, log = self.invoke("success", "exec", "--json", "-o", "new", "read the note")
        self.assertEqual(code, 1, (out, err))
        events = list(map(json.loads, out.splitlines()))
        self.assertEqual([e["type"] for e in events[-2:]], ["turn.completed", "error"])
        self.assertIn("writing last message to new", events[-1]["message"])
        self.assertIn("writing last message to new", log)
        self.assertEqual(target.read_bytes(), FINAL.encode())

    def test_long_tool_argument_preview(self):
        (self.work / PREVIEW_PATH).write_text("fixture payload")
        args = json.dumps({"path": PREVIEW_PATH}, ensure_ascii=False)
        label = f"read_file({args[:119]}…)"
        code, out, err, _ = self.invoke("preview", "exec", "read the note")
        self.assertEqual(code, 0, (out, err))
        self.assertEqual(out.splitlines(), [PRIOR, FINAL])
        self.assertIn("  · " + label, err.splitlines())

        code, out, err, _ = self.invoke("preview", "exec", "--json", "read the note")
        self.assertEqual(code, 0, (out, err))
        events = list(map(json.loads, out.splitlines()))
        labels = [(e["type"], e["item"]["command"]) for e in events
                  if e.get("item", {}).get("type") == "command_execution"]
        self.assertEqual(labels, [("item.started", label), ("item.completed", label)])
        self.assertEqual(events[-1]["type"], "turn.completed")

    def test_startup_warnings_do_not_break_merged_jsonl(self):
        for entry in (["exec", "reply"], ["-p", "reply"]):
            with self.subTest(entry=entry):
                flags = ["--effort", "not-supported", *entry]
                code, out, err, text_log = self.invoke("warnings", *flags)
                self.assertEqual((code, out.strip()), (0, FINAL), err)
                reason = next(line for line in err.splitlines() if line.startswith("oms: ")
                              and "reasoning effort not-supported" in line)
                # macOS has no sandbox warning. Compare with this host's own
                # unmodified backend instead of disabling a security feature.
                sandbox = [line for line in err.splitlines() if line.startswith("warning: ")]
                expected = os.environ.get("OMS_FIXTURE_SANDBOX_WARNING")
                if expected is not None:
                    self.assertEqual(sandbox, ["warning: " + expected] if expected else [])
                code, combined, _, json_log = self.invoke("warnings", *flags, "--json", merged=True)
                self.assertEqual(code, 0, combined)
                events = []
                for line in combined.splitlines():
                    try:
                        events.append(json.loads(line))
                    except ValueError:
                        self.fail(f"non-JSON line in merged stream: {line!r}")
                self.assertEqual((events[0]["type"], events[-1]["type"]),
                                 ("thread.started", "turn.completed"))
                self.assertTrue(any(e.get("item", {}).get("text") == FINAL for e in events))
                for warning in [reason, *sandbox]:
                    for log in (text_log, json_log):
                        self.assertIn(warning.split(": ", 1)[1], log)


if __name__ == "__main__":
    unittest.main()
