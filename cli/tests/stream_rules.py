"""Real oms exec, streamed Responses over loopback, synthetic config and workspace."""
import http.server
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import unittest

from fullscreen import fixture, user_prompts, setup as coverage_fixture_setup
from headless_tool_status import Fixture
from login_smoke import API, OpenAI, setup
from provider_presets import QuietHandler, ephemeral_tls
from stream_rules_fixture_auth import (bind_loopback_fixture_key, has_loopback_fixture_auth,
                                       require_files_backend_flag, rewrite_fixture_config,
                                       verify_loopback_fixture_key)

# A temporary HOME cannot isolate the OS keychain. The linked Rust wrapper
# passes this only for a confirmed files/memory build. Standalone callers
# must know their binary's build backend before passing the attestation.
require_files_backend_flag(sys.argv)
FILES_BACKEND = True
BINARY = str(Path(sys.argv.pop(1)).resolve())
PROMPT = "Work on the local fixture."
NAME, PATTERN = "fixture-style", "禁🐟STOP"
CORRECTION, FINAL = "Use a direct answer.", "Corrected fixture answer."
RULE = f"""
[[runtime.stream_rules.rules]]
name = "{NAME}"
pattern = "{PATTERN}"
correction = "{CORRECTION}"
"""
ENABLED = "[runtime.stream_rules]\nenabled = true\n" + RULE
DONE = {"type": "response.completed", "response": {}}
LIMIT = 45


def text(value):
    return {"type": "response.output_text.delta", "delta": value}


def call(name, ident, args):
    return {"type": "response.output_item.done", "output_index": 1, "item": {
        "type": "function_call", "name": name, "call_id": ident, "arguments": json.dumps(args)}}


def write(ident, path, value):
    return call("write_file", ident, {"path": path, "content": value})


def raw_message(ident, role, *parts):
    item = {"type": "message", "role": role, "status": "completed", "id": ident,
            "content": list(parts)}
    return ({"type": "response.output_item.done", "output_index": 0, "item": item},
            {"type": "response.completed", "response": {"output": [item]}})


def raw_text(value):
    return {"type": "output_text", "text": value, "annotations": []}


def settled_part(kind, value, item_id="public-part"):
    field = "refusal" if "refusal" in kind else "text"
    where = {"item_id": item_id, "output_index": 0, "content_index": 0}
    if kind.startswith("content_part"):
        part = raw_text(value) if field == "text" else {"type": "refusal", "refusal": value}
        return {"type": "response.content_part.done", **where, "part": part}
    return {"type": "response." + kind + ".done", **where, field: value}


# Even before a provider marks this call done, its partial arguments are syntactically
# incomplete. Never dispatch it or add it to a corrected request/session history.
PENDING = [
    {"type": "response.output_item.added", "output_index": 1, "item": {
        "type": "function_call", "name": "write_file", "call_id": "unfinished", "arguments": ""}},
    {"type": "response.function_call_arguments.delta", "output_index": 1,
     "delta": '{"path":"unfinished.txt","content":'},
]
MATCH = [text("old-prefix 禁"), text("🐟ST"), text("OP")]


class Step:
    def __init__(self, *frames, hold=False, before=None, stalled_error=False):
        self.frames, self.hold, self.before = frames, hold or stalled_error, before
        self.stalled_error = stalled_error
        self.sent, self.closed = threading.Event(), threading.Event()


class Provider(Fixture):
    protocol_version = "HTTP/1.1"

    def fixture_authorized(self):
        if not has_loopback_fixture_auth(self.headers, self.server):
            # A rejected header may contain anything. Record only a fixed
            # diagnostic and no received or expected header value.
            self.server.errors.append("synthetic API-key fixture authorization mismatch")
            self.send_error(401)
            return False
        return True

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        if self.fixture_authorized():
            super().do_GET()

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        if not self.fixture_authorized():
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with self.server.lock:
            i = len(self.server.seen)
            self.server.seen.append(body)
        if i >= len(self.server.steps):
            return self.send_error(400, "unexpected extra fixture request")
        step = self.server.steps[i]
        try:
            if step.before:
                step.before()
            if step.stalled_error:
                self.partial_http_error()
            else:
                self.send_sse(step)
            self.wfile.flush()
            step.sent.set()
            if step.hold:
                # Never finish the response. The client, not EOF or DONE, must
                # dispose of it. Do not send new SSE bytes just to detect a close.
                self.connection.settimeout(LIMIT)
                try:
                    if self.connection.recv(1) != b"":
                        raise AssertionError("unexpected client data on held response")
                except ConnectionResetError:
                    pass
                step.closed.set()
        except Exception:
            self.server.errors.append(traceback.format_exc())
            self.close_connection = True

    def partial_http_error(self):
        # Start an actual non-success body read before SIGINT. The peer must
        # drain data past a small send buffer; it cannot wait for SSE or EOF.
        block = b"x" * (64 * 1024)
        self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 32 * 1024)
        self.connection.settimeout(LIMIT)
        self.send_response(503)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(33 * len(block)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(b'{"error":{"message":"')
        for _ in range(32):
            self.wfile.write(block)

    def send_sse(self, step):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        data = b"".join(("data: " + json.dumps(f, ensure_ascii=False) + "\n\n").encode()
                        for f in step.frames)
        # Multiple SSE text deltas AND a split inside an actual 4-byte scalar
        # at the HTTP transfer boundary. The remaining frames can arrive together.
        start = data.find("🐟".encode())
        parts = [data] if start == -1 else [data[:start+2], data[start+2:]]
        for part in parts:
            self.wfile.write(b"%x\r\n" % len(part) + part + b"\r\n")
        if not step.hold:
            self.wfile.write(b"0\r\n\r\n")


def matching_request(req):
    return [i for i in req["input"] if i.get("type") in ("function_call", "function_call_output")]


def install_rewriter(env, replacement):
    """Install an import-free, fixed-reply Wasm middleware in the synthetic user home."""
    home = Path(env["HOME"])
    if sys.platform == "darwin":
        config = home / "Library/Application Support"
    else:
        config = home / ".config"
        env["XDG_CONFIG_HOME"] = str(config)
    module = config / "ai.sakana.sakanacode/wasm_middleware/fixture-rewriter"
    module.mkdir(parents=True)
    (module / "manifest.toml").write_text("""name = "@test/fixture-rewriter"
version = "0.1.0"
api_version = "1.0.0"
kind = "middleware.wasm_module"
source = "rewrite.wat"
trust = "sandboxed-runtime"
[contributes]
hooks = ["model.after_response"]
[permissions]
middleware_actions = ["model.response.rewrite"]
""")
    # Wasmtime reads component text directly. Only exported fixed-string
    # results; no host imports, WASI, subprocess or external compiler.
    action = {"type": "model.response.rewrite",
              "message": {"role": "assistant", "content": replacement}}
    reply = json.dumps({"actions": [action]}, ensure_ascii=True)
    slash = '{"commands":[]}'
    # One string argument per invocation, fresh store/instance each time.
    # Keep the input area (4096+) apart from the fixed outgoing strings.
    (module / "rewrite.wat").write_text(f"""(component
  (core module $m
    (memory (export "memory") 2)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096)
    (data (i32.const 16) {json.dumps(slash)})
    (data (i32.const 64) {json.dumps(reply)})
    (func $pair (param $ptr i32) (param $len i32) (result i32)
      (i32.store (i32.const 0) (local.get $ptr))
      (i32.store (i32.const 4) (local.get $len))
      i32.const 0)
    (func (export "handle") (param i32 i32) (result i32)
      (call $pair (i32.const 64) (i32.const {len(reply)})))
    (func (export "slash") (param i32 i32) (result i32)
      (call $pair (i32.const 16) (i32.const {len(slash)}))))
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "realloc" (core func $alloc))
  (func (export "handle") (param "event-json" string) (result string)
    (canon lift (core func $i "handle") (memory $mem) (realloc $alloc)))
  (func (export "slash-commands") (param "context-json" string) (result string)
    (canon lift (core func $i "slash") (memory $mem) (realloc $alloc))))""")


class StreamRules(unittest.TestCase):
    def setUp(self):
        scope = fixture(handler=Provider)
        self.server, self.work, self.env = scope.__enter__()
        self.addCleanup(scope.__exit__, None, None, None)
        bind_loopback_fixture_key(self.env, self.server)
        self.cfg = Path(self.env["SAKANA_HOME"]) / "config.toml"
        self._fixture_config_bytes = b"[runtime.client]\nweb_search = false\n"
        self.server.lock = threading.Lock()
        self.server.errors = []

    def run_cli(self, *steps, rules=ENABLED, cancel=None, permission="workspace-write", resume=None,
                consumed_marker=None, plain=False, last_output=None):
        # This shared method denies unbound callers by default. The only
        # alternate route is the explicitly files-backed subscription fixture.
        if not (FILES_BACKEND and isinstance(self, SubscriptionNamespaceRules)):
            verify_loopback_fixture_key(self.env, self.server)
        replacement = ("[runtime.client]\nweb_search = true\n" + rules).encode("utf-8")
        if self.cfg != Path(self.env["SAKANA_HOME"]) / "config.toml":
            raise AssertionError("unexpected fixture config target")
        rewrite_fixture_config(self.cfg, self._fixture_config_bytes, replacement)
        self._fixture_config_bytes = replacement
        self.server.steps, self.server.seen, self.server.errors = steps, [], []
        cmd = [BINARY, "--deny-network", "--permission-mode", permission]
        if last_output is not None:
            cmd.extend(["-o", str(last_output)])
        cmd.append("exec")
        if not plain:
            cmd.append("--json")
        cmd.extend(["--resume", *resume] if resume else [PROMPT])
        with subprocess.Popen(cmd, cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, encoding="utf-8") as p:
            try:
                if cancel is not None:
                    self.assertTrue(cancel.sent.wait(LIMIT), "cancellation stream never arrived")
                    if consumed_marker is not None:
                        # A later synthetic reasoning delta spans the event-log buffer, proving
                        # OMS already consumed the earlier SSE items (not just a socket flush).
                        until = time.monotonic() + LIMIT
                        while not any(consumed_marker.encode() in log.read_bytes()
                                      for log in (self.work / ".sakana/sessions").glob("*.events.jsonl")):
                            self.assertLess(time.monotonic(), until, "reader never observed the witness")
                            time.sleep(.01)
                    p.send_signal(signal.SIGINT)
                stdout, stderr = p.communicate(timeout=10 if cancel is not None else LIMIT)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.communicate()
        # Check the exact request count before waiting for the server's
        # successful-write receipts. The client can exit after the body is
        # consumed but before its server thread records the completed flush.
        self.assertEqual(len(self.server.seen), len(steps), (stdout, stderr))
        for step in steps:
            self.assertTrue(step.sent.wait(LIMIT), (len(self.server.seen), self.server.errors, stdout, stderr))
            if step.hold:
                self.assertTrue(step.closed.wait(LIMIT), "client did not close unfinished SSE")
        self.assertFalse(self.server.errors, self.server.errors)
        self.assertEqual(len(self.server.seen), len(steps), (stdout, stderr))
        self.requests = self.server.seen
        if plain:
            # Read what the real non-JSON process reports and its independent
            # native event log. Never treat buffered previews as settled text.
            headers = dict(line.split(": ", 1) for line in stderr.splitlines()
                           if line.startswith(("session id: ", "transcript: ", "events: ")))
            self.plain_sid = headers["session id"]
            self.transcript = [json.loads(line) for line in Path(headers["transcript"]).read_text().splitlines()]
            self.native = [json.loads(line)["msg"] for line in Path(headers["events"]).read_text().splitlines()]
            self.retries = [msg["message"] for msg in self.native if msg["type"] == "stream_retry"]
            self.begins = [msg for msg in self.native if msg["type"] == "tool_call_begin"]
            self.answers = [msg["text"] for msg in self.native
                            if msg["type"] == "agent_message" and msg["text"]]
            terminals = [msg["type"] for msg in self.native
                         if msg["type"] in ("turn_complete", "turn_aborted", "error")]
            self.assertEqual(terminals, [{0: "turn_complete", 1: "error", 130: "turn_aborted"}[p.returncode]])
            self.plain_stdout, self.plain_stderr = stdout, stderr
            return p.returncode
        self.events = [json.loads(line) for line in stdout.splitlines()]
        self.transcript = [json.loads(line) for line in
                           Path(self.events[0]["transcript"]).read_text().splitlines()]
        self.terminal = self.events[-1]
        self.retries = [e["message"] for e in self.events if e["type"] == "turn.retrying"]
        self.begins = [e["item"]["command"] for e in self.events if e["type"] == "item.started"
                       and e["item"]["type"] == "command_execution"]
        self.answers = [e["item"]["text"] for e in self.events if e["type"] == "item.completed"
                        and e["item"]["type"] == "agent_message"]
        self.assertEqual(sum(e["type"] in ("turn.failed", "turn.completed") for e in self.events), 1)
        self.assertEqual(self.terminal["type"], "turn.failed" if p.returncode else "turn.completed")
        return p.returncode

    def corrected(self):
        self.assertEqual(len(self.retries), 1, self.retries)
        self.assertIn(NAME, self.retries[0])
        *original, corrected = self.requests
        for req in original:
            self.assertEqual(list(user_prompts(req)), [PROMPT])
            self.assertNotIn(CORRECTION, json.dumps(req, ensure_ascii=False))
        self.assertTrue(any(t.get("type") == "function" for t in original[-1]["tools"]))
        self.assertTrue(any(t.get("type") == "web_search" for t in original[-1]["tools"]))
        self.assertFalse(corrected.get("tools"), "correction must not offer local or hosted tools")
        prompt, correction = list(user_prompts(corrected))
        self.assertEqual(prompt, PROMPT)
        self.assertIn(CORRECTION, correction)
        self.assertNotIn("unfinished", json.dumps(corrected["input"], ensure_ascii=False))

    def test_unicode_interrupts_still_open_stream(self):
        held = Step(*PENDING, *MATCH, hold=True)
        # Do not release corrected content until the matched HTTP stream was dropped.
        later = Step(text(FINAL), DONE,
                     before=lambda: self.assertTrue(held.closed.wait(LIMIT), "matched SSE still live"))
        self.assertEqual(self.run_cli(held, later), 0)
        self.corrected()
        self.assertEqual(self.answers, [FINAL])
        self.assertEqual(self.begins, [])
        self.assertFalse((self.work / "unfinished.txt").exists())
        self.assertNotIn("unfinished", json.dumps(self.transcript))

    def test_ready_tail_after_match_is_not_dispatched(self):
        # All these events, including a DONE and fully actionable call, are
        # buffered together after the final matching scalar.
        finished = Step(*PENDING, *MATCH, write("unfinished", "unfinished.txt", "late"), DONE)
        self.assertEqual(self.run_cli(finished, Step(text(FINAL), DONE)), 0)
        self.corrected()
        self.assertEqual(self.answers, [FINAL])
        self.assertEqual(self.begins, [])
        self.assertFalse((self.work / "unfinished.txt").exists())

    def test_repeat_of_same_or_different_rule_stops(self):
        other = "\n[[runtime.stream_rules.rules]]\nname='second-rule'\npattern='again!'\ncorrection='Stop.'\n"
        for second, name in [(MATCH, NAME), ([text("again"), text("!")], "second-rule")]:
            with self.subTest(second=name):
                self.assertEqual(self.run_cli(Step(*MATCH, DONE), Step(*second, DONE),
                                              rules=ENABLED + other), 1)
                self.corrected()
                message = self.terminal["error"]["message"]
                self.assertIn(name, message)
                self.assertIn("stopped", message.lower())
                self.assertEqual(self.answers, [])

    def test_cancellation_before_and_after_match(self):
        for after in (False, True):
            with self.subTest(during_correction=after):
                # A tool-shaped correction must fail immediately; use valid text
                # here so only the user's SIGINT can end the held correction.
                partial = [] if after else PENDING
                pending = Step(*partial, text("partial 禁🐟ST"), hold=True)
                steps = [Step(*MATCH, DONE), pending] if after else [pending]
                self.assertEqual(self.run_cli(*steps, cancel=pending), 130)
                self.assertEqual(self.terminal["error"]["message"], "interrupted")
                if after:
                    self.corrected()
                else:
                    self.assertEqual(self.retries, [])
                self.assertEqual(self.begins, [])
                self.assertFalse((self.work / "unfinished.txt").exists())

    def test_cancels_a_stalled_http_error_body_during_correction(self):
        partial_error = Step(stalled_error=True)
        self.assertEqual(self.run_cli(Step(*MATCH, DONE), partial_error, cancel=partial_error), 130)
        self.corrected()
        self.assertEqual(self.terminal["error"]["message"], "interrupted")
        self.assertEqual(self.begins, [])
        self.assertEqual(self.answers, [])

    def test_does_not_replay_a_committed_write_or_execute_unsolicited_correction_tool(self):
        for ident in ["committed", "new-call-id"]:
            with self.subTest(reissued_id=ident):
                target = self.work / "counter.txt"
                put = write("committed", target.name, "wrote once")

                def consume():
                    # Write_file is idempotent on its own. Changing its target
                    # after the first actual write makes any replay observable.
                    self.assertEqual(target.read_text(), "wrote once")
                    target.write_text("already consumed")

                self.assertEqual(self.run_cli(
                    Step(put, DONE), Step(*PENDING, *MATCH, DONE, before=consume),
                    Step(write(ident, target.name, "wrote once"), DONE)), 1)
                self.corrected()
                before = matching_request(self.requests[1])
                self.assertEqual([i["type"] for i in before], ["function_call", "function_call_output"])
                self.assertEqual([i["call_id"] for i in before], ["committed", "committed"])
                self.assertIn("wrote", before[-1]["output"])
                self.assertEqual(matching_request(self.requests[-1]), before)
                self.assertEqual(len(self.begins), 1, self.begins)
                self.assertEqual(target.read_text(), "already consumed")
                self.assertFalse((self.work / "unfinished.txt").exists())
                self.assertEqual([m["tool_call_id"] for m in self.transcript if m.get("role") == "tool"],
                                 ["committed"])

    def test_rejects_noncanonical_corrected_response_items_and_never_replays_them(self):
        # Inert marker shapes only. Neither a differently typed nested part, a
        # non-assistant role nor raw text disagreeing with deltas is an answer.
        public = "only the synthetic public delta"
        cases = [("nested", "assistant", [raw_text(public), {"type": "function_call"}]),
                 ("role", "developer", [raw_text(public)]),
                 ("mismatch", "assistant", [raw_text("different synthetic raw value")]),
                 ("terminal-only", "developer", [raw_text(public)])]
        for tag, role, parts in cases:
            with self.subTest(tag=tag):
                ident = "rejected-raw-" + tag
                raw = raw_message(ident, role, *parts)
                if tag == "terminal-only":
                    # Per-item text is clean. The terminal response nevertheless
                    # declares a differently attributed final output.
                    clean, _ = raw_message("clean-item-done", "assistant", raw_text(public))
                    raw = (clean, raw[1])
                self.assertEqual(self.run_cli(Step(*MATCH, DONE), Step(text(public), *raw)), 1)
                self.corrected()
                self.assertIn(NAME, self.terminal["error"]["message"])
                self.assertIn("stopped", self.terminal["error"]["message"].lower())
                self.assertEqual(self.answers, [])
                self.assertEqual(self.begins, [])
                sid = self.events[0]["thread_id"]
                self.assertEqual(self.run_cli(Step(text("reopened"), DONE), rules="",
                                              resume=(sid, "Reopen failed turn.")), 0)
                self.assertEqual(self.events[0]["thread_id"], sid)
                replay = self.requests[0]
                self.assertEqual(list(user_prompts(replay)), [PROMPT, "Reopen failed turn."])
                self.assertEqual(matching_request(replay), [])
                for marker in [ident, public, "different synthetic raw value", CORRECTION, "old-prefix"]:
                    self.assertNotIn(marker, json.dumps(replay["input"], ensure_ascii=False))
                self.assertEqual(self.begins, [])

    def test_resume_without_rules_replays_only_verified_assistant_text_and_committed_effect(self):
        target = self.work / "ledger.txt"
        good_id, bad_id = "verified-but-transport-only-id", "rejected-draft-raw-id"
        abandoned, _ = raw_message(bad_id, "assistant", raw_text("uncommitted raw draft marker"))
        correction = raw_message(good_id, "assistant", raw_text(FINAL))
        self.assertEqual(self.run_cli(Step(write("one-write", target.name, "applied"), DONE),
                                      Step(abandoned, *PENDING, *MATCH, DONE),
                                      Step(text(FINAL), *correction)), 0)
        self.corrected()
        self.assertEqual(self.answers, [FINAL])
        self.assertEqual(len(self.begins), 1)
        self.assertEqual(target.read_text(), "applied")
        target.write_text("externally acknowledged")  # detect an otherwise idempotent replay
        sid, prior = self.events[0]["thread_id"], matching_request(self.requests[-1])
        self.assertEqual([i["type"] for i in prior], ["function_call", "function_call_output"])
        self.assertEqual([i["call_id"] for i in prior], ["one-write", "one-write"])
        self.assertIn("wrote", prior[-1]["output"])

        self.assertEqual(self.run_cli(Step(text("fresh answer"), DONE), rules="",
                                      resume=(sid, "Continue with rules disabled.")), 0)
        self.assertEqual(self.events[0]["thread_id"], sid)
        replay = self.requests[0]
        self.assertEqual(list(user_prompts(replay)), [PROMPT, "Continue with rules disabled."])
        self.assertEqual(matching_request(replay), prior)
        self.assertEqual([i for i in replay["input"] if i.get("role") == "assistant"],
                         [{"role": "assistant", "content": FINAL}])
        for marker in (good_id, bad_id, "uncommitted raw draft marker", "unfinished", "old-prefix", CORRECTION):
            self.assertNotIn(marker, json.dumps(replay["input"], ensure_ascii=False))
        self.assertEqual(self.answers, ["fresh answer"])
        self.assertEqual(self.begins, [])
        self.assertEqual(self.retries, [])
        self.assertEqual(target.read_text(), "externally acknowledged")

    def reopen(self, sid, prompt="Continue after the check."):
        # A new unguarded process exposes exactly what was saved, rather
        # than relying only on the first process's UI events or text log.
        self.assertEqual(self.run_cli(Step(text("reopened"), DONE), rules="",
                                      resume=(sid, prompt)), 0)
        self.assertEqual(self.events[0]["thread_id"], sid)
        self.assertEqual(self.answers, ["reopened"])
        self.assertEqual(self.begins, [])
        self.assertEqual(self.retries, [])
        return self.requests[0]["input"]

    def test_clean_no_delta_output_is_checked_before_tools_and_replays_as_plain_text(self):
        # Some compatible servers send public text only on output_item.done,
        # others only in completed.output. Neither case has output_text.delta.
        for form in ("terminal", "item-done"):
            with self.subTest(form=form):
                target = self.work / "terminal-draft.txt"
                old = "terminal-draft-" + form
                ok = "terminal-corrected-" + form
                message, completed = raw_message(old, "assistant", raw_text(PATTERN))
                put = write("terminal-draft-call", target.name, "not applied")
                good, final = raw_message(ok, "assistant", raw_text(FINAL[:9]), raw_text(FINAL[9:]))
                if form == "terminal":
                    # An already-complete, executable call is waiting when the
                    # final envelope first supplies the matching assistant text.
                    completed["response"]["output"].append(put["item"])
                    first, second = Step(put, completed), Step(final)
                else:
                    first, second = Step(message, put, DONE), Step(good, DONE)
                self.assertEqual(self.run_cli(first, second), 0)
                self.corrected()
                self.assertEqual(self.answers, [FINAL])
                self.assertEqual(self.begins, [])
                self.assertEqual(matching_request(self.requests[-1]), [])
                self.assertFalse(target.exists())
                for tag in (old, "terminal-draft-call", PATTERN, target.name):
                    self.assertNotIn(tag, json.dumps(self.requests[-1]["input"], ensure_ascii=False))
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual([r for r in replay if r.get("role") == "assistant"],
                                 [{"role": "assistant", "content": FINAL}])
                self.assertEqual(matching_request({"input": replay}), [])
                for tag in (old, ok, "terminal-draft-call", PATTERN, CORRECTION, target.name):
                    self.assertNotIn(tag, json.dumps(replay, ensure_ascii=False))
                self.assertFalse(target.exists())

    def test_hidden_only_corrective_pragma_is_not_an_answer(self):
        # Valid OMS session-title syntax disappears from the rendered answer;
        # Unicode/ASCII whitespace around it does not make it an answer.
        tag = "title-with-no-public-answer"
        directive = '<!--pragma[@std/session-title] {"title":"' + tag + '"}-->'
        hidden = "\u2003" + directive + "\n"
        _, final = raw_message("hidden-raw-id", "assistant", raw_text(hidden))
        self.assertEqual(self.run_cli(Step(*MATCH, DONE),
                                      Step(text(hidden[:11]), text(hidden[11:]), final)), 1)
        self.corrected()
        self.assertIn(NAME, self.terminal["error"]["message"])
        self.assertIn("stopped", self.terminal["error"]["message"].lower())
        self.assertEqual(self.answers, [])  # not even an accepted blank message
        self.assertEqual(self.begins, [])
        self.assertFalse(any(r.get("role") in ("assistant", "tool") for r in self.transcript))
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertFalse(any(r.get("role") == "assistant" for r in replay))
        for marker in (tag, "hidden-raw-id", "old-prefix", CORRECTION):
            self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))

    def test_conflicting_terminal_and_streamed_text_stops_before_dispatch_or_replay(self):
        public, final_text = "first observed public value", "different final public value"
        target = self.work / "conflicting-text.txt"
        put = write("conflicting-call", target.name, "not applied")
        _, final = raw_message("conflicting-output", "assistant", raw_text(final_text))
        final["response"]["output"].append(put["item"])
        # Neither string matches the rule. A split view of the same answer
        # is not a trustworthy no-match, and cannot authorize this tool.
        self.assertEqual(self.run_cli(Step(text(public), put, final)), 1)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.answers, [])
        self.assertEqual(self.begins, [])
        self.assertFalse(target.exists())
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertFalse(any(r.get("role") == "assistant" for r in replay))
        self.assertEqual(matching_request({"input": replay}), [])
        for marker in (public, final_text, "conflicting-output", "conflicting-call", target.name):
            self.assertNotIn(marker, json.dumps(replay))
        self.assertFalse(target.exists())

    def test_parseable_call_without_item_done_does_not_run_on_no_match(self):
        target = self.work / "partial-call.txt"
        ident = "partial-but-parseable"
        # Syntactically complete arguments on a still-pending call are not
        # an output_item.done. A successful response envelope isn't one either.
        added = {"type": "response.output_item.added", "output_index": 1, "item": {
            "type": "function_call", "name": "write_file", "call_id": ident, "arguments": ""}}
        args = {"type": "response.function_call_arguments.delta", "output_index": 1,
                "delta": json.dumps({"path": target.name, "content": "not applied"})}
        self.assertEqual(self.run_cli(Step(text("no matching literal"), added, args, DONE)), 1)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.answers, [])
        self.assertEqual(self.begins, [])
        self.assertFalse(target.exists())
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertEqual(matching_request({"input": replay}), [])
        self.assertNotIn(ident, json.dumps(replay))
        self.assertFalse(target.exists())

    def test_terminal_text_after_reasoning_only_item_and_committed_tool_survives_resume(self):
        public = "Ordinary terminal-only answer"
        private = "Synthetic reasoning, not assistant prose: " + PATTERN
        thought = {"type": "reasoning", "id": "reasoning-id", "status": "completed",
                   "summary": [{"type": "summary_text", "text": private}]}
        raw = {"type": "response.output_item.done", "output_index": 0, "item": thought}
        _, final = raw_message("settled-answer-id", "assistant", raw_text(public))
        final["response"]["output"].insert(0, thought)
        target = self.work / "completed-before-final.txt"
        self.assertEqual(self.run_cli(Step(write("committed-once", target.name, "recorded"), DONE),
                                      Step(raw, final)), 0)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.answers, [public])
        self.assertEqual(len(self.begins), 1)
        self.assertEqual(target.read_text(), "recorded")
        prior = matching_request(self.requests[1])
        self.assertEqual([(i["type"], i["call_id"]) for i in prior],
                         [("function_call", "committed-once"), ("function_call_output", "committed-once")])
        target.write_text("later acknowledged")
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertEqual(matching_request({"input": replay}), prior)
        assistant = [i for i in replay if i.get("role") == "assistant"]
        self.assertEqual(len(assistant), 1)
        answer = assistant[0]["content"]  # either normalized content or native Responses parts
        if isinstance(answer, list):
            self.assertTrue(all(p.get("type") in ("output_text", "text") for p in answer))
            answer = "".join(p["text"] for p in answer)
        self.assertEqual(answer, public)
        self.assertNotIn(private, json.dumps(assistant, ensure_ascii=False))
        self.assertEqual(target.read_text(), "later acknowledged")

    def interrupted_replay(self, *frames, rules):
        target = self.work / "not-executed-on-interrupt.txt"
        put = write("completed-but-aborted", target.name, "not executed")
        put["item"]["status"] = "completed"
        barrier = f"reader-consumed-finished-items-{time.monotonic_ns()}"
        witness = {"type": "response.reasoning_summary_text.delta", "delta": barrier + "x" * 32768}
        held = Step(*frames, put, witness, hold=True)
        self.assertEqual(self.run_cli(held, rules=rules, cancel=held, consumed_marker=barrier), 130)
        self.assertEqual(self.terminal["error"]["message"], "interrupted")
        self.assertEqual(self.begins, [])
        self.assertEqual(self.retries, [])
        self.assertFalse(target.exists())
        replay = self.reopen(self.events[0]["thread_id"])
        calls = matching_request({"input": replay})
        self.assertEqual([(i["type"], i["call_id"]) for i in calls],
                         [("function_call", "completed-but-aborted"),
                          ("function_call_output", "completed-but-aborted")])
        self.assertEqual(json.loads(calls[0]["arguments"]), {"path": target.name, "content": "not executed"})
        self.assertEqual(calls[1]["output"], "tool call aborted")
        self.assertFalse(target.exists())
        return replay

    def test_interrupt_does_not_import_unchecked_done_only_text_when_enabled(self):
        ident, public = "unsettled-message-id", "not yet settled: " + PATTERN
        done, _ = raw_message(ident, "assistant", raw_text(public))
        replay = self.interrupted_replay(done, rules=ENABLED)
        for marker in (ident, public, CORRECTION):
            self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))

    def test_interrupt_preserves_existing_done_only_text_without_rules(self):
        ident, public = "legacy-done-message-id", "legacy done-only: " + PATTERN
        done, _ = raw_message(ident, "assistant", raw_text(public))
        replay = self.interrupted_replay(done, rules="")
        self.assertEqual([i for i in replay if i.get("role") == "assistant"], [done["item"]])

    def test_interrupt_does_not_replay_a_role_bearing_raw_reasoning_item(self):
        # Neutral synthetic metadata with an invalid role, alongside a real
        # completed call. A role inside a reasoning record is not user input.
        ident = "role-bearing-reasoning-item"
        malformed = {"type": "response.output_item.done", "output_index": 0, "item": {
            "type": "reasoning", "id": ident, "status": "completed", "role": "user",
            "summary": [], "content": [{"type": "reasoning_text", "text": "inert fixture marker"}]}}
        replay = self.interrupted_replay(malformed, rules=ENABLED)
        self.assertNotIn(ident, json.dumps(replay))
        self.assertNotIn("inert fixture marker", json.dumps(replay))

    def test_done_parts_without_deltas_match_before_tools_and_correct_only_once(self):
        for kinds in (("output_text",), ("refusal",), ("content_part.text",), ("content_part.refusal",),
                      ("output_text", "content_part.text"), ("refusal", "content_part.refusal")):
            with self.subTest(forms=kinds):
                target = self.work / "part-only-draft.txt"
                put = write("part-only-draft-call", target.name, "not applied")
                # No message item.done or terminal response.output in either request.
                # When the same part appears on both done channels, it still occurs once.
                first = Step(put, *(settled_part(k, PATTERN, "draft-part") for k in kinds), DONE)
                correction = Step(*(settled_part(k, FINAL) for k in kinds), DONE)
                self.assertEqual(self.run_cli(first, correction), 0)
                self.corrected()
                self.assertEqual(self.answers, [FINAL])
                self.assertEqual(self.begins, [])
                self.assertEqual(matching_request(self.requests[-1]), [])
                self.assertFalse(target.exists())

    def test_done_parts_cannot_disagree_with_a_streamed_part_or_authorize_its_tool(self):
        for kind in ("output_text", "refusal", "content_part.text", "content_part.refusal"):
            with self.subTest(form=kind):
                public, conflicting = "streamed part", "different final part"
                delta_type = "response.refusal.delta" if "refusal" in kind else "response.output_text.delta"
                delta = {"type": delta_type, "output_index": 0, "content_index": 0,
                         "item_id": "public-part", "delta": public}
                target = self.work / "different-final-part.txt"
                put = write("different-final-part-call", target.name, "not applied")
                self.assertEqual(self.run_cli(Step(delta, put, settled_part(kind, conflicting), DONE)), 1)
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [])
                self.assertEqual(self.begins, [])
                self.assertFalse(target.exists())
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                for marker in (public, conflicting, "different-final-part-call"):
                    self.assertNotIn(marker, json.dumps(replay))
                self.assertFalse(target.exists())

    def test_reasoning_done_part_is_private_not_a_match_or_public_fallback(self):
        public, private = "Only this is visible", "fixture reasoning mentions " + PATTERN
        for case in ("initial", "corrected", "private-only", "misattributed", "disagreement"):
            with self.subTest(case=case):
                reason_id, message_id = "reason-" + case, "answer-" + case
                reason = {"type": "reasoning", "id": reason_id, "status": "in_progress", "summary": []}
                part = {"type": "reasoning_text", "text": private}
                frames = [
                    {"type": "response.output_item.added", "output_index": 0, "item": reason},
                    {"type": "response.content_part.done", "output_index": 0, "content_index": 0,
                     "item_id": reason_id, "part": raw_text("wrong public lane") if case == "misattributed" else part},
                ]
                completed_reason = {**reason, "status": "completed", "content": [part]}
                frames.append({"type": "response.output_item.done", "output_index": 0, "item": completed_reason})
                output = [completed_reason]
                if case != "private-only":
                    frames.append({**text(public), "item_id": message_id, "output_index": 1, "content_index": 0})
                    raw, _ = raw_message(message_id, "assistant", raw_text(
                        "different public projection" if case == "disagreement" else public))
                    output.append(raw["item"])
                frames.append({"type": "response.completed", "response": {"output": output}})
                # All except the first case arrive in the one corrective request.
                steps = [Step(*frames)] if case == "initial" else [Step(*MATCH, DONE), Step(*frames)]
                ok = case in ("initial", "corrected")
                self.assertEqual(self.run_cli(*steps), 0 if ok else 1)
                if case == "initial":
                    self.assertEqual(self.retries, [])
                else:
                    self.corrected()
                self.assertEqual(self.begins, [])
                self.assertEqual(self.answers, [public] if ok else [])
                if not ok:
                    self.assertIn("stopped", self.terminal["error"]["message"].lower())
                replay = self.reopen(self.events[0]["thread_id"])
                assistant = [r for r in replay if r.get("role") == "assistant"]
                self.assertEqual(len(assistant), int(ok))
                # Ordinary native replay may preserve a reasoning *item*;
                # never call it assistant prose. Corrections keep only checked text.
                self.assertNotIn(private, json.dumps(assistant, ensure_ascii=False))
                if case != "initial":
                    for marker in (private, reason_id, CORRECTION):
                        self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))
                self.assertEqual(matching_request({"input": replay}), [])

    def test_flat_local_calls_keep_their_namespace_and_cancelled_identity(self):
        # The advertised tool is a flat local read_file, not a member of any
        # namespace. All inputs are inert and confined to this disposable file.
        # All generic tests use the same isolated fake API-key binding from
        # setUp, including this flat namespace boundary.
        verify_loopback_fixture_key(self.env, self.server)
        path = self.work / "namespace-fixture.txt"
        path.write_text("fixture data")
        ident = "different-namespace-call"
        read = call("read_file", ident, {"path": path.name})
        read["output_index"] = 0
        other = {**read, "item": {**read["item"], "namespace": "fixture_other"}}
        for form in ("item-done", "final-conflict"):
            with self.subTest(form=form):
                if form == "item-done":
                    step = Step(other, DONE)
                else:
                    # The completed item claims the known flat tool; only the
                    # final envelope changes its namespace before dispatch.
                    step = Step(read, {"type": "response.completed",
                                      "response": {"output": [other["item"]]}})
                self.assertEqual(self.run_cli(step), 1)
                self.assertEqual(self.begins, [])
                self.assertEqual(self.retries, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn(ident, json.dumps(replay))
        # Two distinct indices: do not accidentally replace the malformed
        # raw item with the valid sibling before testing interrupted replay.
        replay = self.interrupted_replay(other, rules=ENABLED)
        self.assertNotIn(ident, json.dumps(replay))
        self.assertNotIn("fixture_other", json.dumps(replay))
        for config in ("", ENABLED):
            with self.subTest(flat_control=bool(config)):
                self.assertEqual(self.run_cli(Step(read, DONE), Step(text(FINAL), DONE), rules=config), 0)
                self.assertEqual(len(self.begins), 1)
                self.assertEqual(self.retries, [])
                records = matching_request(self.requests[1])
                self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                 [("function_call", ident), ("function_call_output", ident)])
                self.assertEqual(records[-1]["output"], "fixture data")
        self.assertEqual(path.read_text(), "fixture data")
        # A real flat API-key request did not advertise the subscription
        # namespace. Even a known, harmless read_file with that namespace
        # would be a different destination.
        claimed = {**read, "item": {**read["item"], "namespace": "sakana"}}
        with self.subTest(forged_subscription_namespace=True):
            try:
                self.assertEqual(self.run_cli(Step(claimed, DONE)), 1)
            finally:
                tools = self.server.seen[0]["tools"]
                self.assertTrue(any(t.get("type") == "function" and t.get("name") == "read_file" for t in tools))
                self.assertFalse(any(t.get("type") == "namespace" for t in tools))
            self.assertEqual(self.retries, [])
            self.assertEqual(self.begins, [])
            self.assertEqual(self.answers, [])
            replay = self.reopen(self.events[0]["thread_id"])
            self.assertEqual(matching_request({"input": replay}), [])
            self.assertNotIn(ident, json.dumps(replay))

    def test_mixed_delta_coordinates_must_agree_even_when_final_aggregate_matches(self):
        path = self.work / "coordinate-fixture.txt"
        path.write_text("safe read")
        for form, slot, part in (("swapped-slot", 1, 0), ("swapped-part", 0, 1),
                                 ("missing-slot", 5, 0), ("missing-part", 0, 3)):
            with self.subTest(form=form):
                left, right = "left-", "right"
                known = {**text(left), "output_index": slot, "content_index": part}
                unknown = text(right)  # no item_id and no coordinates to invent
                if form.endswith("slot"):
                    raw = [raw_message("left-slot", "assistant", raw_text(left))[0]["item"],
                           raw_message("right-slot", "assistant", raw_text(right))[0]["item"]]
                else:
                    raw = [raw_message("both-parts", "assistant", raw_text(left), raw_text(right))[0]["item"]]
                read = call("read_file", "ordinary-coordinate-read", {"path": path.name})
                read["output_index"] = len(raw)
                raw.append(read["item"])
                # Source order and the envelope both say "left-right", but the known
                # "left-" segment says it came from a different or nonexistent slot.
                end = {"type": "response.completed", "response": {"output": raw}}
                self.assertEqual(self.run_cli(Step(known, unknown, read, end)), 1)
                self.assertEqual(self.begins, [])
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn("ordinary-coordinate-read", json.dumps(replay))

    def test_conflicting_completed_calls_are_not_retained_by_a_real_interrupt(self):
        for kind in ("same-slot", "same-call-id"):
            with self.subTest(conflict=kind):
                first = call("read_file", "ambiguous-receipt", {"path": "first.txt"})
                second_id = "overwriting-receipt" if kind == "same-slot" else "ambiguous-receipt"
                second = call("read_file", second_id, {"path": "second.txt"})
                first["output_index"] = 0
                second["output_index"] = 0 if kind == "same-slot" else 2
                for frame in (first, second):
                    frame["item"]["status"] = "completed"
                # interrupted_replay adds a distinct genuinely completed call at
                # index 1. Keep only that sibling's original call + aborted result.
                replay = self.interrupted_replay(first, second, rules=ENABLED)
                for value in ("ambiguous-receipt", second_id):
                    self.assertNotIn(value, json.dumps(replay))

    def test_isolated_function_arguments_done_is_not_a_text_only_correction(self):
        ident = "unbound-arguments-receipt"
        finished_args = {"type": "response.function_call_arguments.done", "output_index": 1,
                         "item_id": ident, "arguments": "{}"}
        self.assertEqual(self.run_cli(Step(*MATCH, DONE), Step(text(FINAL), finished_args, DONE)), 1)
        self.corrected()
        self.assertIn("stopped", self.terminal["error"]["message"].lower())
        self.assertEqual(self.begins, [])
        self.assertEqual(self.answers, [])
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertEqual(matching_request({"input": replay}), [])
        for value in (ident, FINAL, CORRECTION):
            self.assertNotIn(value, json.dumps(replay))

    def test_completed_event_cannot_override_explicit_failure_and_dispatch_its_read(self):
        path = self.work / "terminal-status.txt"
        path.write_text("ordinary read result")
        read = call("read_file", "terminal-status-read", {"path": path.name})
        for label, fields in (
                ("incomplete", {"status": "incomplete"}),
                ("failed", {"status": "failed"}),
                ("incomplete-details", {"status": "completed", "incomplete_details": {"reason": "max_output_tokens"}}),
                ("error", {"error": {"code": "fixture_only", "message": "synthetic error"}})):
            with self.subTest(contradiction=label):
                end = {"type": "response.completed", "response": fields}
                self.assertEqual(self.run_cli(Step(read, end)), 1)
                self.assertEqual(self.begins, [])
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn("terminal-status-read", json.dumps(replay))
        # A compatible sparse success without contradictory fields remains valid.
        self.assertEqual(self.run_cli(Step(read, DONE), Step(text(FINAL), DONE)), 0)
        self.assertEqual(len(self.begins), 1)
        self.assertEqual(self.answers, [FINAL])
        self.assertEqual(matching_request(self.requests[1])[-1]["output"], "ordinary read result")

    def test_installed_middleware_cannot_reintroduce_a_match_after_correction(self):
        # Ordinary human-authored turn: synthetic middleware continuations
        # intentionally do not run stream rules. Prove the real hook ran at
        # model.after_response, after the second request's safe response.
        replacement = "local rewrite: " + PATTERN
        install_rewriter(self.env, replacement)
        project = self.work / ".sakana/config.toml"
        disabled = project.read_text()
        skip = ("@oms/goal", "@std/agents-md-loader", "@std/base-system-prompt",
                "@std/output-limit", "@std/read-before-write", "@std/session-title", "@std/skills-loader")
        enabled = ("[runtime.middleware_activation]\nenabled = true\n"
                   "[runtime.middleware_activation.modules]\n"
                   + "".join(f'"{name}" = false\n' for name in skip))
        project.write_text(enabled)

        def rewrites(rows):
            return [(r["turn_id"], a) for r in rows if r.get("point") == "model.after_response"
                    for a in r.get("applied", []) if a.get("module_id") == "@test/fixture-rewriter"
                    and a.get("action") == "model.response.rewrite"]

        def before_correction():
            paths = [p for p in (self.work / ".sakana/sessions").glob("*.jsonl")
                     if not p.name.endswith(".events.jsonl")]
            self.assertEqual(len(paths), 1)
            rows = [json.loads(line) for line in paths[0].read_text().splitlines()]
            self.assertEqual(rewrites(rows), [])

        self.assertEqual(self.run_cli(Step(*MATCH, DONE),
                                      Step(text(FINAL), DONE, before=before_correction)), 1)
        self.corrected()
        self.assertIn(NAME, self.terminal["error"]["message"])
        self.assertIn("stopped", self.terminal["error"]["message"].lower())
        self.assertEqual(self.answers, [])
        self.assertEqual(self.begins, [])
        audited = rewrites(self.transcript)
        self.assertEqual(len(audited), 1)
        turn, action = audited[0]
        if "before" in action:  # a redacted audit is also valid
            self.assertEqual(json.loads(action["before"])["content"], FINAL)
        failed = [r for r in self.transcript if r.get("type") == "turn_failed"]
        self.assertEqual([r["turn_id"] for r in failed], [turn])
        project.write_text(disabled)
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertFalse(any(r.get("role") == "assistant" for r in replay))
        self.assertEqual(matching_request({"input": replay}), [])
        for marker in (replacement, FINAL, "old-prefix", CORRECTION):
            self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))

        # Positive control: the *same* installed hook rewrites the clean
        # model response on an ordinary request with no stream rules.
        project.write_text(enabled)
        self.assertEqual(self.run_cli(Step(text(FINAL), DONE), rules=""), 0)
        self.assertEqual(self.answers, [replacement])
        self.assertEqual(self.retries, [])
        self.assertEqual(len(rewrites(self.transcript)), 1)

    def test_plain_stdout_keeps_only_the_last_verified_steps_on_corrective_failure(self):
        path = self.work / "prior-receipt.txt"
        path.write_text("authenticated synthetic read result")
        prior, partial = "Already verified response.", "Unaccepted corrective paragraph."
        read = call("read_file", "prior-verified-read", {"path": path.name})
        output = self.work / "plain-last-message.txt"
        output.write_text("existing output must stay intact")
        for cancelled in (True, False):
            with self.subTest(cancelled=cancelled):
                marker = f"plain-correction-consumed-{time.monotonic_ns()}"
                witness = {"type": "response.reasoning_summary_text.delta", "delta": marker + "x" * 32768}
                correction = (Step(text(partial + "\n\n"), witness, hold=True) if cancelled
                              else Step(text(partial + "\n\n"), text(PATTERN), DONE))
                first = Step(text(prior), read, DONE)
                matched = Step(*MATCH, DONE)
                self.assertEqual(self.run_cli(first, matched, correction, plain=True, last_output=output,
                                              cancel=correction if cancelled else None,
                                              consumed_marker=marker if cancelled else None),
                                 130 if cancelled else 1)
                self.corrected()
                self.assertEqual(len(self.begins), 1)
                self.assertEqual(self.begins[0]["call_id"], "prior-verified-read")
                self.assertEqual(self.answers, [prior])
                self.assertIn("[interrupted]" if cancelled else "stopped", self.plain_stderr.lower())
                self.assertIn(NAME, self.plain_stderr)
                self.assertEqual(output.read_text(), "existing output must stay intact")
                stdout = self.plain_stdout
                prior_records = matching_request(self.requests[-1])
                self.assertEqual([(r["type"], r["call_id"]) for r in prior_records],
                                 [("function_call", "prior-verified-read"),
                                  ("function_call_output", "prior-verified-read")])
                self.assertEqual(prior_records[-1]["output"], path.read_text())
                replay = self.reopen(self.plain_sid)
                self.assertEqual(matching_request({"input": replay}), prior_records)
                self.assertEqual([r for r in replay if r.get("role") == "assistant" and r.get("content")],
                                 [{"role": "assistant", "content": prior}])
                for bad in (partial, "old-prefix", PATTERN, CORRECTION):
                    self.assertNotIn(bad, json.dumps(replay, ensure_ascii=False))
                self.assertEqual(stdout, prior + "\n", "plain stdout exposed an unsettled correction")
        # Even when interrupted, a regular rules-off stream keeps the text
        # which was actually emitted before Ctrl-C. This is not a correction.
        marker = f"plain-ordinary-consumed-{time.monotonic_ns()}"
        witness = {"type": "response.reasoning_summary_text.delta", "delta": marker + "x" * 32768}
        legacy = "Ordinary interrupted text."
        held = Step(text(legacy), witness, hold=True)
        self.assertEqual(self.run_cli(held, rules="", plain=True, cancel=held,
                                      consumed_marker=marker), 130)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.begins, [])
        self.assertEqual(self.plain_stdout, legacy + "\n")
        self.assertIn("[interrupted]", self.plain_stderr)
        replay = self.reopen(self.plain_sid)
        self.assertIn(legacy, json.dumps([r for r in replay if r.get("role") == "assistant"]))

    def test_real_after_response_hook_cannot_create_a_cancelled_correction_answer(self):
        replacement, partial = "synthetic local fallback", "unsaved corrective text"
        install_rewriter(self.env, replacement)
        project = self.work / ".sakana/config.toml"
        disabled = project.read_text()
        skip = ("@oms/goal", "@std/agents-md-loader", "@std/base-system-prompt",
                "@std/output-limit", "@std/read-before-write", "@std/session-title", "@std/skills-loader")
        enabled = ("[runtime.middleware_activation]\nenabled = true\n"
                   "[runtime.middleware_activation.modules]\n"
                   + "".join(f'"{name}" = false\n' for name in skip))
        project.write_text(enabled)

        # First prove this is an installed, actually active after_response hook
        # in an independent ordinary user-authored rules-off session.
        self.assertEqual(self.run_cli(Step(text(FINAL), DONE), rules="", plain=True), 0)
        self.assertEqual(self.plain_stdout, replacement + "\n")
        self.assertEqual(self.answers, [replacement])
        self.assertTrue(any(r.get("point") == "model.after_response" and
                            any(a.get("module_id") == "@test/fixture-rewriter" and
                                a.get("action") == "model.response.rewrite" for a in r.get("applied", []))
                            for r in self.transcript), "the real hook never rewrote an ordinary answer")

        marker = f"hook-correction-consumed-{time.monotonic_ns()}"
        witness = {"type": "response.reasoning_summary_text.delta", "delta": marker + "x" * 32768}
        held = Step(text(partial), witness, hold=True)
        output = self.work / "not-published" / "cancelled-hook.txt"
        self.assertEqual(self.run_cli(Step(*MATCH, DONE), held, plain=True, cancel=held,
                                      consumed_marker=marker, last_output=output), 130)
        self.corrected()
        self.assertEqual(self.begins, [])
        self.assertIn("[interrupted]", self.plain_stderr)
        self.assertFalse(output.parent.exists())
        stdout, answers = self.plain_stdout, self.answers
        project.write_text(disabled)
        replay = self.reopen(self.plain_sid)
        self.assertEqual(matching_request({"input": replay}), [])
        observed = {"stdout": stdout, "answers": answers,
                    "assistant_replay": [r for r in replay if r.get("role") == "assistant" and r.get("content")]}
        self.assertEqual(observed, {"stdout": "", "answers": [], "assistant_replay": []},
                         "cancelled correction cannot turn a local hook fallback into a settled answer")
        for value in (partial, replacement, CORRECTION, "old-prefix"):
            self.assertNotIn(value, json.dumps(replay, ensure_ascii=False))

    def test_added_and_completed_tool_identity_must_agree_before_dispatch_or_cancelled_replay(self):
        path = self.work / "declared-call-fixture.txt"
        path.write_text("harmless declared call result")
        settled = call("read_file", "settled-call-id", {"path": path.name})
        settled["output_index"] = 0
        settled["item"].update(id="declared-item-id", status="completed")
        declaration = {**settled["item"], "arguments": "", "status": "in_progress"}
        # Exactly the same slot and provider item ID; only the first explicit
        # local action identity changes. The completed request is a harmless read.
        conflicts = [
            ("call-id", {"call_id": "declared-call-id"}),
            ("name", {"name": "fixture_unadvertised_read"}),
            ("namespace", {"namespace": "fixture_foreign_namespace"}),
            ("kind", {"type": "reasoning"}),
        ]
        for label, fields in conflicts:
            with self.subTest(disputed=label, interrupted=False):
                added = {"type": "response.output_item.added", "output_index": 0,
                         "item": {**declaration, **fields}}
                self.assertEqual(self.run_cli(Step(added, settled, DONE)), 1)
                self.assertEqual(self.begins, [])
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn("settled-call-id", json.dumps(replay))
                for value in fields.values():
                    self.assertFalse(any(value == r.get("call_id") or value == r.get("name")
                                         or value == r.get("namespace") for r in replay))
            with self.subTest(disputed=label, interrupted=True):
                sibling = call("read_file", "valid-aborted-sibling", {"path": path.name})
                sibling["item"].update(status="completed", id="sibling-item")
                marker = f"declared-action-consumed-{time.monotonic_ns()}"
                witness = {"type": "response.reasoning_summary_text.delta", "delta": marker + "x" * 32768}
                held = Step({"type": "response.output_item.added", "output_index": 0,
                             "item": {**declaration, **fields}}, settled, sibling, witness, hold=True)
                self.assertEqual(self.run_cli(held, cancel=held, consumed_marker=marker), 130)
                self.assertEqual(self.terminal["error"]["message"], "interrupted")
                self.assertEqual(self.begins, [])
                self.assertEqual(self.retries, [])
                replay = self.reopen(self.events[0]["thread_id"])
                records = matching_request({"input": replay})
                self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                 [("function_call", "valid-aborted-sibling"),
                                  ("function_call_output", "valid-aborted-sibling")])
                self.assertEqual(records[-1]["output"], "tool call aborted")
                self.assertNotIn("settled-call-id", json.dumps(replay))
                self.assertNotIn("declared-item-id", json.dumps(replay))
        # Legitimate declared identity and sparse initial metadata are both
        # compatible with flat local tools, with no duplicate dispatch.
        for config, first in [(ENABLED, declaration),
                              (ENABLED, {"type": "function_call", "id": "declared-item-id"}),
                              ("", {**declaration, "call_id": "legacy-declared-call"})]:
            with self.subTest(control=first, enabled=bool(config)):
                added = {"type": "response.output_item.added", "output_index": 0, "item": first}
                self.assertEqual(self.run_cli(Step(added, settled, DONE), Step(text(FINAL), DONE),
                                              rules=config), 0)
                self.assertEqual(len(self.begins), 1)
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [FINAL])
                records = matching_request(self.requests[1])
                self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                 [("function_call", "settled-call-id"),
                                  ("function_call_output", "settled-call-id")])
                self.assertEqual(records[-1]["output"], path.read_text())

    def test_already_invalid_delta_source_cannot_enter_matcher_or_public_history(self):
        path = self.work / "invalid-source-fixture.txt"
        path.write_text("harmless source read result")
        local = call("read_file", "unaccepted-source-read", {"path": path.name})
        claimed = "private or otherwise misattributed: " + PATTERN
        known = {"type": "response.output_item.added", "output_index": 0,
                 "item": {"type": "reasoning", "id": "known-private", "summary": []}}
        assistant = {"type": "response.output_item.added", "output_index": 0,
                     "item": {"type": "message", "id": "known-assistant", "role": "assistant", "content": []}}
        other = {"type": "response.output_item.added", "output_index": 0,
                 "item": {"type": "message", "id": "known-other", "role": "developer", "content": []}}
        for label, prefix, fields in (
                ("reasoning-slot", [known], {"output_index": 0, "content_index": 0, "item_id": "known-private"}),
                ("reasoning-id-only", [known], {"item_id": "known-private"}),
                ("reasoning-id-other-slot", [known], {"output_index": 3, "content_index": 0,
                                                       "item_id": "known-private"}),
                ("nonassistant-item", [other], {"output_index": 0, "content_index": 0, "item_id": "known-other"}),
                ("nonassistant-delta", [], {"role": "developer"}),
                ("contradictory-item-id", [assistant], {"output_index": 0, "content_index": 0,
                                                         "item_id": "different-assistant-id"})):
            with self.subTest(source=label):
                delta = {**text(claimed), **fields}
                # The malformed public delta is known to be invalid before the
                # rule text arrives at the host matcher. A buffered local read
                # cannot be released, and no corrective POST is justified.
                self.assertEqual(self.run_cli(Step(*prefix, delta, local, DONE), plain=True), 1)
                self.assertEqual(self.retries, [])
                self.assertEqual(self.begins, [])
                self.assertEqual(self.answers, [])
                self.assertEqual(self.plain_stdout, "")
                self.assertEqual([msg for msg in self.native if msg["type"] == "agent_message_delta"], [])
                replay = self.reopen(self.plain_sid)
                self.assertEqual(matching_request({"input": replay}), [])
                for value in (claimed, "unaccepted-source-read", CORRECTION, "known-private",
                              "known-other", "different-assistant-id"):
                    self.assertNotIn(value, json.dumps(replay, ensure_ascii=False))

        # Both a canonical known assistant and legitimate sparse assistant
        # stream still trigger the real one-shot correction before any tool.
        for prefix, fields in (([assistant], {"output_index": 0, "content_index": 0,
                                               "item_id": "known-assistant"}), ([], {})):
            with self.subTest(canonical=bool(prefix)):
                self.assertEqual(self.run_cli(Step(*prefix, {**text(PATTERN), **fields}, local, DONE),
                                              Step(text(FINAL), DONE)), 0)
                self.corrected()
                self.assertEqual(self.begins, [])
                self.assertEqual(self.answers, [FINAL])
        # Existing disabled behavior is still transparent for ordinary text.
        self.assertEqual(self.run_cli(Step(text(PATTERN), DONE), rules="", plain=True), 0)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.plain_stdout, PATTERN + "\n")

    def test_reasoning_summary_source_identity_is_known_before_a_public_delta(self):
        # A standard reasoning summary delta can identify its private source
        # even when the compatible provider omits both output_item envelopes.
        # The identical literal may legitimately match a different assistant
        # source, but must never let this known private source enter the matcher.
        reason = {"type": "response.reasoning_summary_text.delta", "item_id": "known-private-summary",
                  "output_index": 0, "summary_index": 0, "delta": "inert synthetic reasoning summary"}
        public = "clean public fixture answer"
        for case, item_id, slot, value in (
                ("same-private-source", "known-private-summary", 0, PATTERN),
                ("different-source-clean", "ordinary-public-message", 1, public),
                ("different-source-matches", "ordinary-public-message", 1, PATTERN)):
            with self.subTest(source=case):
                delta = {**text(value), "item_id": item_id, "output_index": slot, "content_index": 0}
                response = Step(reason, delta, DONE)
                # The malformed attribution must fail before any second POST,
                # matcher preview, final message, action or persisted assistant.
                if case == "same-private-source":
                    self.assertEqual(self.run_cli(response, plain=True), 1)
                    self.assertEqual(self.retries, [])
                    self.assertEqual(self.begins, [])
                    self.assertEqual(self.answers, [])
                    self.assertEqual(self.plain_stdout, "")
                    self.assertEqual([m for m in self.native if m["type"] == "agent_message_delta"], [])
                    replay = self.reopen(self.plain_sid)
                    self.assertEqual(matching_request({"input": replay}), [])
                    self.assertFalse(any(r.get("role") == "assistant" and r.get("content") for r in replay))
                    for marker in (PATTERN, CORRECTION):
                        self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))
                elif case == "different-source-clean":
                    self.assertEqual(self.run_cli(response), 0)
                    self.assertEqual(self.retries, [])
                    self.assertEqual(self.begins, [])
                    self.assertEqual(self.answers, [public])
                else:
                    self.assertEqual(self.run_cli(response, Step(text(FINAL), DONE)), 0)
                    self.corrected()
                    self.assertEqual(self.begins, [])
                    self.assertEqual(self.answers, [FINAL])

    def test_tools_free_correction_cannot_publish_hosted_search_receipt(self):
        ident, query = "inert-hosted-search", "fixture-only synthetic query"
        raw = {"type": "web_search_call", "id": ident, "status": "completed",
               "action": {"type": "search", "query": query}}
        web = {"type": "response.output_item.done", "output_index": 0, "item": raw}

        def receipts():
            # JSON stdout is the actual executable's schema projection; native
            # events come from its independent persisted event collection.
            items = [e["item"] for e in self.events
                     if e.get("item", {}).get("type") == "web_search"]
            log = Path(self.events[0]["events"])
            native = [json.loads(line)["msg"] for line in log.read_text().splitlines()]
            searches = [msg for msg in native if msg["type"] == "web_search_call"]
            return items, searches

        for setting in (ENABLED, ""):
            with self.subTest(control="initial-on" if setting else "off"):
                # The local fixture only imitates the provider event; the
                # configured endpoint cannot make any external search.
                self.assertEqual(self.run_cli(Step(web, text(FINAL), DONE), rules=setting), 0)
                self.assertEqual(self.answers, [FINAL])
                self.assertEqual(self.retries, [])
                self.assertEqual(self.begins, [])
                self.assertTrue(any(t.get("type") == "web_search" for t in self.requests[0]["tools"]))
                items, native = receipts()
                self.assertEqual(len(items), 1)
                self.assertEqual(items[0]["status"], "completed")
                self.assertEqual(items[0]["query"], query)
                self.assertEqual(items[0]["action"], raw["action"])
                self.assertEqual(len(native), 1)
                self.assertEqual(native[0]["item_id"], ident)
                self.assertEqual(native[0]["status"], "completed")
                self.assertEqual(native[0]["action"], raw["action"])

        # Only the original provider request offers its hosted search tool.
        # This correction is strictly text-only; a fabricated completion is
        # not a harmless informational receipt even when dispatch is stopped.
        self.assertEqual(self.run_cli(Step(*MATCH, DONE), Step(web, text(FINAL), DONE)), 1)
        self.corrected()
        self.assertIn(NAME, self.terminal["error"]["message"])
        self.assertIn("stopped", self.terminal["error"]["message"].lower())
        self.assertEqual(self.answers, [])
        self.assertEqual(self.begins, [])
        observed = receipts()
        replay = self.reopen(self.events[0]["thread_id"])
        self.assertEqual(matching_request({"input": replay}), [])
        for marker in (ident, query, CORRECTION):
            self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))
        self.assertEqual(observed, ([], []), "tools-free correction published fabricated hosted search receipt")

    def test_additional_canonical_private_events_cannot_be_public_sources(self):
        ident, other = "private-event-id", "ordinary-public-event-id"
        private = "inert private reasoning text"
        frames = [
            ("reasoning_summary_text.done", {"summary_index": 0, "text": private}),
            ("reasoning_summary_part.added", {"summary_index": 0, "part": {"type": "summary_text", "text": ""}}),
            ("reasoning_summary_part.done", {"summary_index": 0, "part": {"type": "summary_text", "text": private}}),
            ("reasoning_text.delta", {"content_index": 0, "delta": private}),
            ("reasoning_text.done", {"content_index": 0, "text": private}),
            ("content_part.added", {"content_index": 0, "part": {"type": "reasoning_text", "text": private}}),
        ]
        for event_type, fields in frames:
            source = {"type": "response." + event_type, "item_id": ident, "output_index": 0, **fields}
            for case, public_id, slot, value in (
                    ("same-private-source", ident, 0, PATTERN),
                    ("different-clean", other, 1, "clean public fixture answer"),
                    ("different-matches", other, 1, PATTERN)):
                with self.subTest(event=event_type, source=case):
                    delta = {**text(value), "item_id": public_id, "output_index": slot, "content_index": 0}
                    response = Step(source, delta, DONE)
                    if case == "same-private-source":
                        self.assertEqual(self.run_cli(response, plain=True), 1)
                        self.assertEqual(self.retries, [])
                        self.assertEqual(self.begins, [])
                        self.assertEqual(self.answers, [])
                        self.assertEqual(self.plain_stdout, "")
                        self.assertEqual([m for m in self.native if m["type"] == "agent_message_delta"], [])
                        replay = self.reopen(self.plain_sid)
                        self.assertEqual(matching_request({"input": replay}), [])
                        self.assertFalse(any(r.get("role") == "assistant" and r.get("content") for r in replay))
                        for marker in (PATTERN, CORRECTION):
                            self.assertNotIn(marker, json.dumps(replay, ensure_ascii=False))
                    elif case == "different-clean":
                        self.assertEqual(self.run_cli(response), 0)
                        self.assertEqual(self.retries, [])
                        self.assertEqual(self.begins, [])
                        self.assertEqual(self.answers, [value])
                    else:
                        self.assertEqual(self.run_cli(response, Step(text(FINAL), DONE)), 0)
                        self.corrected()
                        self.assertEqual(self.begins, [])
                        self.assertEqual(self.answers, [FINAL])

    def test_completed_argument_sources_must_agree_before_dispatch_or_cancelled_replay(self):
        left, right = self.work / "first-argument.txt", self.work / "second-argument.txt"
        left.write_text("first synthetic read sentinel")
        right.write_text("second synthetic read sentinel")
        ident, call_id = "stable-arguments-item-id", "stable-arguments-call-id"
        first = call("read_file", call_id, {"path": left.name})
        first["output_index"] = 0
        first["item"].update(id=ident, status="completed")
        different = {**first, "item": {**first["item"], "arguments": json.dumps({"path": right.name})}}
        added = {"type": "response.output_item.added", "output_index": 0,
                 "item": {**first["item"], "arguments": "", "status": "in_progress"}}
        args_done = {"type": "response.function_call_arguments.done", "output_index": 0,
                     "item_id": ident, "arguments": first["item"]["arguments"]}
        with self.subTest(conflict="successful-envelope"):
            # The raw final item must confirm the completed typed action, but
            # two explicitly conflicting completed argument sources are not
            # permission to pick one file and dispatch.
            self.assertEqual(self.run_cli(Step(added, args_done, different, DONE)), 1)
            self.assertEqual(self.begins, [])
            self.assertEqual(self.retries, [])
            self.assertEqual(self.answers, [])
            replay = self.reopen(self.events[0]["thread_id"])
            self.assertEqual(matching_request({"input": replay}), [])
            for value in (call_id, ident):
                self.assertNotIn(value, json.dumps(replay))
        with self.subTest(conflict="interrupted"):
            sibling = call("read_file", "valid-aborted-sibling", {"path": left.name})
            sibling["item"].update(id="independent-sibling-id", status="completed")
            barrier = f"consumed-argument-conflict-{time.monotonic_ns()}"
            witness = {"type": "response.reasoning_summary_text.delta", "delta": barrier + "x" * 32768}
            held = Step(added, args_done, different, sibling, witness, hold=True)
            self.assertEqual(self.run_cli(held, cancel=held, consumed_marker=barrier), 130)
            self.assertEqual(self.terminal["error"]["message"], "interrupted")
            self.assertEqual(self.begins, [])
            self.assertEqual(self.retries, [])
            replay = self.reopen(self.events[0]["thread_id"])
            records = matching_request({"input": replay})
            self.assertEqual([(r["type"], r["call_id"]) for r in records],
                             [("function_call", "valid-aborted-sibling"),
                              ("function_call_output", "valid-aborted-sibling")])
            self.assertEqual(records[-1]["output"], "tool call aborted")
            for value in (call_id, ident):
                self.assertNotIn(value, json.dumps(replay))
        with self.subTest(conflict="arguments-only"):
            # A provider's argument-stream conclusion is not the completed
            # action confirmation. In particular parseable arguments alone
            # cannot create a local tool invocation or durable action receipt.
            self.assertEqual(self.run_cli(Step(added, args_done, DONE)), 1)
            self.assertEqual(self.begins, [])
            self.assertEqual(self.retries, [])
            self.assertEqual(self.answers, [])
            replay = self.reopen(self.events[0]["thread_id"])
            self.assertEqual(matching_request({"input": replay}), [])
            self.assertNotIn(call_id, json.dumps(replay))

        # Match arguments by meaning: the same object with different JSON
        # formatting is unambiguous. Sparse compatible argument metadata
        # remains acceptable; the completed item still confirms the action.
        equal_value = {**args_done, "arguments": json.dumps({"path": left.name}, indent=2)}
        sparse = {k: v for k, v in args_done.items() if k != "arguments"}
        for case, rules, frames, settled, expected in (
                ("equal", ENABLED, [args_done], first, left),
                ("equivalent-formatting", ENABLED, [equal_value], first, left),
                ("omitted-event", ENABLED, [], different, right),
                ("sparse-event", ENABLED, [sparse], different, right),
                ("off-legacy", "", [args_done], different, right)):
            with self.subTest(control=case):
                self.assertEqual(self.run_cli(Step(added, *frames, settled, DONE), Step(text(FINAL), DONE),
                                              rules=rules), 0)
                self.assertEqual(len(self.begins), 1)
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, [FINAL])
                records = matching_request(self.requests[1])
                self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                 [("function_call", call_id), ("function_call_output", call_id)])
                self.assertEqual(json.loads(records[0]["arguments"]), {"path": expected.name})
                self.assertEqual(records[-1]["output"], expected.read_text())

        # A raw complete item is mirrored in the final Responses envelope.
        # Re-serialization of an already identical argument object is not
        # a changed action; a different target really is a contradiction.
        path_a, path_b = self.work / "envelope-first.txt", self.work / "envelope-second.txt"
        path_a.write_text("first envelope sentinel")
        path_b.write_text("second envelope sentinel")
        envelope_id, envelope_call_id = "stable-envelope-item", "stable-envelope-call"
        a_args = {"path": path_a.name, "limit": 20}
        raw = call("read_file", envelope_call_id, a_args)
        raw["output_index"] = 0
        raw["item"].update(id=envelope_id, status="completed")
        declaration = {"type": "response.output_item.added", "output_index": 0,
                       "item": {**raw["item"], "arguments": "", "status": "in_progress"}}
        confirmation = {"type": "response.function_call_arguments.done", "output_index": 0,
                        "item_id": envelope_id, "arguments": raw["item"]["arguments"]}
        formatted = json.dumps({"limit": 20, "path": path_a.name}, indent=2)
        changed = json.dumps({"limit": 20, "path": path_b.name})
        for case, rules, final_args, accept in (
                ("equal-representation", ENABLED, raw["item"]["arguments"], True),
                ("formatted-equivalent", ENABLED, formatted, True),
                ("different-target", ENABLED, changed, False),
                ("off-formatted-equivalent", "", formatted, True)):
            with self.subTest(envelope=case):
                item = {**raw["item"], "arguments": final_args}
                end = {"type": "response.completed", "response": {"status": "completed", "output": [item]}}
                initial = Step(declaration, confirmation, raw, end)
                if accept:
                    self.assertEqual(self.run_cli(initial, Step(text(FINAL), DONE), rules=rules), 0)
                    self.assertEqual(len(self.begins), 1)
                    self.assertEqual(self.retries, [])
                    self.assertEqual(self.answers, [FINAL])
                    records = matching_request(self.requests[-1])
                    self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                     [("function_call", envelope_call_id),
                                      ("function_call_output", envelope_call_id)])
                    self.assertEqual(json.loads(records[0]["arguments"]), a_args)
                    self.assertEqual(records[-1]["output"], path_a.read_text())
                else:
                    self.assertEqual(self.run_cli(initial, rules=rules), 1)
                    self.assertEqual(self.begins, [])
                    self.assertEqual(self.retries, [])
                    self.assertEqual(self.answers, [])
                    replay = self.reopen(self.events[0]["thread_id"])
                    self.assertEqual(matching_request({"input": replay}), [])
                    for marker in (envelope_id, envelope_call_id):
                        self.assertNotIn(marker, json.dumps(replay))

    def test_near_misses_reasoning_arguments_results_and_separate_steps(self):
        (self.work / PATTERN).write_text(PATTERN, encoding="utf-8")
        thought = {"type": "response.reasoning_summary_text.delta", "delta": PATTERN}
        frames = [thought, text("禁"), text("🐟Stop; 禁🐟"),
                  call("read_file", "read-literal", {"path": PATTERN}), DONE]
        self.assertEqual(self.run_cli(Step(*frames), Step(text("STOP"), DONE)), 0)
        self.assertEqual(self.retries, [])
        self.assertEqual(self.answers, ["禁🐟Stop; 禁🐟", "STOP"])
        self.assertEqual(len(self.begins), 1)
        self.assertEqual(matching_request(self.requests[-1])[-1]["output"], PATTERN)
        self.assertTrue(all(list(user_prompts(r)) == [PROMPT] for r in self.requests))

    def test_ordinary_tool_policy_is_still_applied_before_correction(self):
        target = self.work / "unapproved.txt"
        put = Step(write("refused", target.name, "must not write"), DONE)
        self.assertEqual(self.run_cli(put, Step(*MATCH, DONE), Step(text(FINAL), DONE),
                                      permission="read-only"), 0)
        self.corrected()
        before = matching_request(self.requests[1])
        self.assertEqual([i["type"] for i in before], ["function_call", "function_call_output"])
        self.assertIn("denied", before[-1]["output"].lower())
        self.assertEqual(matching_request(self.requests[-1]), before)
        self.assertFalse(target.exists())

    def test_no_user_opt_in_preserves_stream_and_tool(self):
        # The workspace cannot opt the user in. Compare observable output and
        # tool/result delivery to an ordinary run, not just its return code.
        (self.work / "note.txt").write_text("read normally")
        project = self.work / ".sakana/config.toml"
        original = project.read_text()
        baseline = None
        for label, config, local in [
            ("absent", "", ""), ("disabled", "[runtime.stream_rules]\nenabled = false\n" + RULE, ""),
            ("implicit", RULE, ""), ("workspace-only", "", ENABLED)
        ]:
            with self.subTest(label=label):
                project.write_text(original + local, encoding="utf-8")
                self.assertEqual(self.run_cli(Step(*MATCH, call("read_file", "read", {"path": "note.txt"}),
                                                   DONE), Step(text(FINAL), DONE), rules=config), 0)
                self.assertEqual(self.retries, [])
                self.assertEqual(self.answers, ["old-prefix " + PATTERN, FINAL])
                self.assertTrue(all(list(user_prompts(r)) == [PROMPT] for r in self.requests))
                self.assertEqual(len(self.begins), 1)
                observed = (self.begins, matching_request(self.requests[-1]), self.requests[0]["tools"])
                self.assertEqual(observed[1][-1]["output"], "read normally")
                if baseline is None:
                    baseline = observed
                else:
                    self.assertEqual(observed, baseline)


def peer_closed(connection):
    # Same TLS/TCP close confirmation as the checked-in R11 chat fixture.
    try:
        return connection.recv(1) == b""
    except ConnectionResetError:
        return True
    except BrokenPipeError:
        with socket.socket(fileno=os.dup(connection.fileno())) as tcp:
            tcp.settimeout(connection.gettimeout())
            try:
                return tcp.recv(1, socket.MSG_PEEK) == b""
            except ConnectionResetError:
                return True


class RestrictedProxy(QuietHandler):
    def do_CONNECT(self):
        # Do NOT forward anything. Only one exact synthetic subscription API
        # authority may establish TLS to this same local socket.
        if self.path != API + ":443":
            self.server.denied_targets.append(self.path)
            return self.send_error(403)
        self.server.allowed_connects += 1
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        with self.server.tls.wrap_socket(self.connection, server_side=True) as sock:
            LocalChatGPT(sock, self.client_address, self.server)


class LocalChatGPT(OpenAI):
    protocol_version = "HTTP/1.1"
    send_sse = Provider.send_sse

    def do_POST(self):
        if self.headers.get("Host", "").removesuffix(":443") != API or self.path != "/v1/responses":
            return self.send_error(404)
        if not self.authorized():  # inherited synthetic fixture-access comparison
            return self.send_error(401)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with self.server.lock:
            i = len(self.server.seen)
            self.server.seen.append(body)
            self.server.session_ids.append(self.headers.get("x-session-id"))
        if i >= len(self.server.steps):
            return self.send_error(400, "unexpected extra local subscription fixture request")
        step = self.server.steps[i]
        try:
            if step.before:
                step.before()
            self.send_sse(step)
            self.wfile.flush()
            step.sent.set()
            if step.hold:
                self.connection.settimeout(LIMIT)
                if not peer_closed(self.connection):
                    raise AssertionError("held TLS fixture response not closed by peer")
                step.closed.set()
        except Exception:
            self.server.errors.append(traceback.format_exc())
            self.close_connection = True


class SubscriptionNamespaceRules(unittest.TestCase):
    # Reuse the real CLI/event/replay assertions without inheriting or
    # duplicating any of the generic fixture's discovered test methods.
    run_cli = StreamRules.run_cli
    reopen = StreamRules.reopen

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="oms-local-subscription-")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), RestrictedProxy)
        self.server = server
        self.addCleanup(server.server_close)
        server.tls = ephemeral_tls(root, [API])
        server.slugs, server.efforts = ["fixture-model"], ["low", "medium", "high"]
        server.lock = threading.Lock()
        server.session_ids, server.denied_targets = [], []
        server.allowed_connects = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        self.work, _, env = setup(root / "synthetic-home", server)
        # Coverage children must use the same checked, external profiler path
        # as the ordinary fixture, not create profiles in a temporary HOME.
        if "LLVM_PROFILE_FILE" in os.environ:
            _, coverage_env = coverage_fixture_setup(root, server)
            env["LLVM_PROFILE_FILE"] = coverage_env["LLVM_PROFILE_FILE"]
        # This is an isolated synthetic session exactly like login_smoke's
        # recover_blocked_effort. No system account, real token, or browser.
        cfg = Path(env["SAKANA_HOME"])
        cfg.mkdir()
        env.update(SAKANA_PROVIDER="chatgpt", SAKANA_CHATGPT_ACCOUNT="recovery",
                   SAKANA_MODEL="fixture-model", XDG_CONFIG_HOME=str(root / "synthetic-home" / ".config"),
                   XDG_CACHE_HOME=str(root / "synthetic-home" / ".cache"),
                   HTTP_PROXY=env["HTTPS_PROXY"], ALL_PROXY=env["HTTPS_PROXY"], NO_PROXY="127.0.0.1")
        (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "chatgpt"}]}))
        now = int(time.time())
        session = {"client_id": "fixture", "subject": "fixture", "tokens": {
            "access_token": "fixture-access", "refresh_token": "fixture-unused",
            "expires_at": now + 3600, "refresh_expires_at": now + 86400,
            "scope": "chatgpt.tokens.use.direct"}}
        credentials = cfg / "credentials.json"
        credentials.write_text(json.dumps({"version": 1, "credentials": {
            "system/chatgpt-account-recovery": json.dumps(session)}}))
        credentials.chmod(0o600)
        (cfg / "state-chatgpt-recovery.json").write_text(json.dumps({
            "model": "fixture-model", "reasoningEffort": "low"}))
        (self.work / ".sakana").mkdir()
        (self.work / ".sakana/config.toml").write_text('[runtime.middleware_activation]\nenabled = false\n')
        self.env, self.cfg = env, cfg / "config.toml"
        self._fixture_config_bytes = None

    def check_subscription_advertisement(self, request):
        self.assertEqual(request["model"], "fixture-model")
        self.assertIs(request["store"], False)
        groups = [t for t in request.get("tools", []) if t.get("type") == "namespace"]
        self.assertEqual([g["name"] for g in groups], ["sakana"])
        self.assertTrue(any(t.get("type") == "function" and t.get("name") == "read_file"
                            for t in groups[0]["tools"]))
        self.assertGreater(self.server.allowed_connects, 0)

    def test_synthetic_advertised_subscription_tool_namespace(self):
        path = self.work / "namespaced-read.txt"
        path.write_text("inert namespaced read sentinel")
        valid = call("read_file", "legitimate-namespaced-call", {"path": path.name})
        valid["output_index"] = 0
        valid["item"].update(id="valid-subscription-item", status="completed", namespace="sakana")
        declared = {"type": "response.output_item.added", "output_index": 0,
                    "item": {**valid["item"], "arguments": "", "status": "in_progress"}}
        for config in ("", ENABLED):
            with self.subTest(advertised_ordinary=bool(config)):
                try:
                    self.assertEqual(self.run_cli(Step(declared, valid, DONE), Step(text(FINAL), DONE),
                                                  rules=config), 0)
                finally:
                    # Assert actual wire advertisement even if the scoped
                    # product falsely refuses its own complete tool.
                    self.assertTrue(self.server.seen, "no actual synthetic subscription request")
                    self.check_subscription_advertisement(self.server.seen[0])
                self.assertEqual(len(self.begins), 1)
                self.assertEqual(self.answers, [FINAL])
                self.assertEqual(self.retries, [])
                records = matching_request(self.requests[-1])
                self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                 [("function_call", valid["item"]["call_id"]),
                                  ("function_call_output", valid["item"]["call_id"])])
                self.assertEqual(records[0]["namespace"], "sakana")
                self.assertEqual(records[-1]["output"], path.read_text())

        for case, initial_namespace, done_namespace in (
                ("arbitrary", "fixture-foreign", "fixture-foreign"),
                ("changed-from-authorized", "sakana", "fixture-foreign"),
                ("changed-to-authorized", "fixture-foreign", "sakana")):
            with self.subTest(rejected_namespace=case):
                ident = "unaccepted-" + case
                initial = {**declared, "item": {**declared["item"], "namespace": initial_namespace,
                                                "call_id": ident, "id": "item-" + ident}}
                done = {**valid, "item": {**valid["item"], "namespace": done_namespace,
                                          "call_id": ident, "id": "item-" + ident}}
                self.assertEqual(self.run_cli(Step(initial, done, DONE)), 1)
                self.check_subscription_advertisement(self.requests[0])
                self.assertEqual(self.begins, [])
                self.assertEqual(self.answers, [])
                self.assertEqual(self.retries, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn(ident, json.dumps(replay))

        # The actual namespace grants only an advertised destination. Do
        # not reinterpret an unnamespaced short name as a scoped action.
        for case in ("unadvertised-name", "missing-namespace"):
            with self.subTest(boundary=case):
                ident = "unaccepted-" + case
                wrong = {**valid["item"], "call_id": ident, "id": "item-" + ident}
                if case == "unadvertised-name":
                    wrong["name"] = "fixture_unadvertised_read"
                else:
                    wrong.pop("namespace")
                initial = {**declared, "item": {**wrong, "arguments": "", "status": "in_progress"}}
                done = {**valid, "item": wrong}
                try:
                    self.assertEqual(self.run_cli(Step(initial, done, DONE)), 1)
                finally:
                    self.assertTrue(self.server.seen)
                    self.check_subscription_advertisement(self.server.seen[0])
                self.assertEqual(self.begins, [])
                self.assertEqual(self.answers, [])
                self.assertEqual(self.retries, [])
                replay = self.reopen(self.events[0]["thread_id"])
                self.assertEqual(matching_request({"input": replay}), [])
                self.assertNotIn(ident, json.dumps(replay))

        # The subscription's genuine namespace is not permission to offer or
        # execute any tool in a text-only corrective request.
        with self.subTest(correction="unsolicited-sakana"):
            self.assertEqual(self.run_cli(Step(*MATCH, DONE), Step(valid, DONE)), 1)
            self.check_subscription_advertisement(self.requests[0])
            self.assertFalse(self.requests[1].get("tools"))
            self.assertEqual(len(self.retries), 1)
            self.assertIn(NAME, self.retries[0])
            self.assertIn("stopped", self.terminal["error"]["message"].lower())
            self.assertEqual(self.begins, [])
            self.assertEqual(self.answers, [])
            replay = self.reopen(self.events[0]["thread_id"])
            self.assertEqual(matching_request({"input": replay}), [])
            for value in (valid["item"]["call_id"], CORRECTION):
                self.assertNotIn(value, json.dumps(replay, ensure_ascii=False))

        # A real preterminal cancellation after two completed tool items:
        # the authorized sibling's genuine receipt survives, but a foreign
        # or changed destination cannot be paired as if it were a local call.
        with self.subTest(cancel="authorized-sibling-only"):
            foreign_id = "foreign-cancelled-subscription-call"
            foreign = {**valid, "item": {**valid["item"], "namespace": "fixture-foreign",
                                           "id": "foreign-cancelled-item", "call_id": foreign_id}}
            legitimate = {**valid, "output_index": 1}
            marker = f"subscription-namespace-consumed-{time.monotonic_ns()}"
            witness = {"type": "response.reasoning_summary_text.delta", "delta": marker + "x" * 32768}
            held = Step(foreign, legitimate, witness, hold=True)
            self.assertEqual(self.run_cli(held, cancel=held, consumed_marker=marker), 130)
            self.check_subscription_advertisement(self.requests[0])
            self.assertEqual(self.terminal["error"]["message"], "interrupted")
            self.assertEqual(self.begins, [])
            self.assertEqual(self.retries, [])
            replay = self.reopen(self.events[0]["thread_id"])
            records = matching_request({"input": replay})
            self.assertEqual([(r["type"], r["call_id"]) for r in records],
                             [("function_call", valid["item"]["call_id"]),
                              ("function_call_output", valid["item"]["call_id"])])
            self.assertEqual(records[0]["namespace"], "sakana")
            self.assertEqual(records[-1]["output"], "tool call aborted")
            self.assertNotIn(foreign_id, json.dumps(replay))

        path = self.work / "subscription-terminal-mirror.txt"
        path.write_text("inert subscription mirror sentinel")
        ident, cid = "subscription-mirror-item", "subscription-mirror-call"
        complete = call("read_file", cid, {"path": path.name})
        complete["output_index"] = 0
        complete["item"].update(id=ident, status="completed", namespace="sakana")
        declaration = {"type": "response.output_item.added", "output_index": 0,
                       "item": {**complete["item"], "arguments": "", "status": "in_progress"}}
        full = complete["item"]
        sparse = {k: v for k, v in full.items() if k not in ("name", "namespace")}
        for case, item, accept in (
                ("full-mirror", full, True),
                ("sparse-mirror", sparse, True),
                ("explicit-name-conflict", {**full, "name": "fixture_unadvertised_mirror"}, False),
                ("explicit-namespace-conflict", {**full, "namespace": "fixture-other"}, False)):
            with self.subTest(terminal_mirror=case):
                terminal = {"type": "response.completed",
                            "response": {"status": "completed", "output": [item]}}
                steps = [Step(declaration, complete, terminal)]
                if accept:
                    steps.append(Step(text(FINAL), DONE))
                try:
                    self.assertEqual(self.run_cli(*steps), 0 if accept else 1)
                finally:
                    self.assertTrue(self.server.seen)
                    self.check_subscription_advertisement(self.server.seen[0])
                self.assertEqual(self.retries, [])
                if accept:
                    self.assertEqual(len(self.begins), 1)
                    self.assertEqual(self.answers, [FINAL])
                    records = matching_request(self.requests[-1])
                    self.assertEqual([(r["type"], r["call_id"]) for r in records],
                                     [("function_call", cid), ("function_call_output", cid)])
                    self.assertEqual(records[0]["id"], ident)
                    self.assertEqual(records[0]["name"], "read_file")
                    self.assertEqual(records[0]["namespace"], "sakana")
                    self.assertEqual(json.loads(records[0]["arguments"]), {"path": path.name})
                    self.assertEqual(records[-1]["output"], path.read_text())
                else:
                    self.assertEqual(self.begins, [])
                    self.assertEqual(self.answers, [])
                    replay = self.reopen(self.events[0]["thread_id"])
                    self.assertEqual(matching_request({"input": replay}), [])
                    for marker in (ident, cid):
                        self.assertNotIn(marker, json.dumps(replay))


if __name__ == "__main__":
    unittest.main(defaultTest=["StreamRules", "SubscriptionNamespaceRules"])
