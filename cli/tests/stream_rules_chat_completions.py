"""Real OMS TUI and exec, using the standard and GLM Chat Completions wire protocols."""
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import traceback
import unittest

from anthropic_provider import settled_turn_tail
from direct_providers import SERVICES
from glm_provider import REGIONS
from login_picker import terminal, visible
from provider_presets import Loopback, ModelAPI, ephemeral_tls

from stream_rules_fixture_auth import require_files_backend_flag

require_files_backend_flag(sys.argv)
BINARY = str(Path(sys.argv.pop(1)).resolve())
GROQ_HOST, GROQ_BASE, GROQ_ENV, GROQ_MODEL, _ = SERVICES["groq"]
GLM_HOST, GLM_ENV, _ = REGIONS["glm"]
PRESETS = {
    "groq": (GROQ_HOST, GROQ_BASE, GROQ_ENV, GROQ_MODEL),
    "glm": (GLM_HOST, "/api/paas/v4", GLM_ENV, "glm-5.4"),
}
KEY = "synthetic-252-loopback"
FIRST, NEXT = "Write the fixture receipt.", "Read back what we did."
FINAL, SECOND = "First note complete.", "Second note complete."
RULE, PATTERN, CUE = "chat-plain", "禁🐟STOP", "Answer directly."
OTHER, NEEDLE, OTHER_CUE = "chat-brief", "again!", "One sentence."
RULES = f"""[[runtime.stream_rules.rules]]
name = "{RULE}"
pattern = "{PATTERN}"
correction = "{CUE}"
[[runtime.stream_rules.rules]]
name = "{OTHER}"
pattern = "{NEEDLE}"
correction = "{OTHER_CUE}"
"""
CONFIG = "[runtime.stream_rules]\nenabled = true\n" + RULES
PRIVATE = "private-fixture-only: " + PATTERN
DRAFT, UNFINISHED, ID = "Discarded draft: ", "never-written.txt", "Write252A"
ARGS = {"path": "note.txt", "content": "written once"}
CONSUMED, LIMIT = "confirmed externally", 40


def chunk(reason=None, **delta):
    return {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}


def call(ident, arguments):
    return {"index": 0, "id": ident, "type": "function",
            "function": {"name": "write_file", "arguments": arguments}}


def text(value):
    return chunk("stop", content=value)


def write():
    # Even a complete literal in private reasoning must not consume the budget.
    return [chunk(reasoning_content=PRIVATE),
            chunk("tool_calls", tool_calls=[call(ID, json.dumps(ARGS))])]


def match():
    # An indexed, not-yet-complete call plus a literal split over visible deltas.
    return [chunk(tool_calls=[call("Pending1A", '{"path":"' + UNFINISHED + '","content":')]),
            chunk(content=DRAFT + "禁"), chunk(content="🐟ST"), chunk(content="OP")]


class Step:
    def __init__(self, *events, hold=False, before=None):
        self.events, self.hold, self.before = events, hold, before
        self.sent, self.closed = threading.Event(), threading.Event()


class Proxy(Loopback):
    def do_CONNECT(self):
        self.server.targets.append(self.path)
        super().do_CONNECT()  # pinned test host only; never forwards a connection


def peer_closed(connection):
    try:
        return connection.recv(1) == b""
    except ConnectionResetError:
        return True
    except BrokenPipeError:
        # A TLS read can itself write a final protocol record. EPIPE alone
        # isn't evidence of peer closure: peek the underlying TCP socket.
        with socket.socket(fileno=os.dup(connection.fileno())) as tcp:
            tcp.settimeout(connection.gettimeout())
            try:
                return tcp.recv(1, socket.MSG_PEEK) == b""
            except ConnectionResetError:
                return True


class ChatAPI(ModelAPI):
    protocol_version = "HTTP/1.1"  # chunked coding is not valid on HTTP/1.0

    def do_GET(self):
        self.server.errors.append("unexpected catalog request")
        self.send_error(404)

    def do_POST(self):
        s = self.server
        headers_sent = False
        try:
            host, base, _, model = PRESETS[s.provider]
            assert self.headers["Host"].removesuffix(":443") == host
            assert self.path == base + "/chat/completions"
            assert self.headers["Authorization"] == "Bearer " + KEY
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert body["model"] == model and body["stream"] is True
            with s.lock:
                index = len(s.posts)
                s.posts.append(body)
            assert index < len(s.steps), "unexpected extra inference"
            step = s.steps[index]
            if step.before:
                step.before(body)
            data = b"".join(("data: " + json.dumps(e, ensure_ascii=False) + "\n\n").encode()
                            for e in step.events)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            headers_sent = True
            if not step.hold:
                data += b"data: [DONE]\n\n"
            # Split the four-byte character within the HTTP body too.
            pos = data.find("🐟".encode())
            for part in ([data] if pos < 0 else [data[:pos + 2], data[pos + 2:]]):
                self.wfile.write(b"%x\r\n" % len(part) + part + b"\r\n")
            if not step.hold:
                self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
            step.sent.set()
            if step.hold:
                # No terminal frame or EOF. Wait for OMS to discard the stream.
                self.connection.settimeout(LIMIT)
                assert peer_closed(self.connection)
                step.closed.set()
        except Exception:
            s.errors.append(traceback.format_exc())
            if not headers_sent:
                self.send_error(400, "unexpected local fixture exchange")


class ChatRules:
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        cls.ca_dir = Path(tmp.name)
        cls.tls = ephemeral_tls(cls.ca_dir, [PRESETS[cls.provider][0]])

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.work, cfg = root / "work", root / "config"
        (self.work / ".sakana").mkdir(parents=True)
        (self.work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        cfg.mkdir()
        self.cfg = cfg / "config.toml"
        self.cfg.write_text(CONFIG, encoding="utf-8")
        (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": self.provider}]}))
        self.s = s = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
        self.addCleanup(s.server_close)
        host, _, var, model = PRESETS[self.provider]
        s.hosts, s.provider, s.tls, s.model_api = {host}, self.provider, self.tls, ChatAPI
        s.lock, s.targets, s.errors, s.posts = threading.Lock(), [], [], []
        threading.Thread(target=s.serve_forever, kwargs={"poll_interval": .05}, daemon=True).start()
        self.addCleanup(s.shutdown)
        proxy = f"http://127.0.0.1:{s.server_port}"
        self.env = {"HOME": tmp.name, "SAKANA_HOME": str(cfg), "TERM": "xterm-256color",
                    "PATH": os.defpath, "SAKANA_THEME": "dark", "SAKANA_PROVIDER": self.provider,
                    "SAKANA_MAX_RETRIES": "0", "SSL_CERT_FILE": str(self.ca_dir / "ca.pem"),
                    "HTTPS_PROXY": proxy, "HTTP_PROXY": proxy, "ALL_PROXY": proxy, var: KEY}
        self.args = ["--no-web-search", "--deny-network", "--permission-mode", "workspace-write",
                     "--model", self.provider + "/" + model]
        if self.provider == "glm":
            self.args += ["--effort", "high"]
        self.target = self.work / ARGS["path"]

    def complete(self, diagnostic=None):
        self.assertFalse(self.s.errors, self.s.errors)
        self.assertEqual(len(self.s.steps), len(self.s.posts), diagnostic)
        self.assertEqual(set(self.s.targets), {PRESETS[self.provider][0] + ":443"})
        for st in self.s.steps:
            self.assertTrue(st.sent.is_set())
            if st.hold:
                self.assertTrue(st.closed.wait(LIMIT), "OMS left the unfinished response open")
        self.assertFalse((self.work / UNFINISHED).exists())

    def headless(self, *steps, code=0, cancel=None, resume=None, forbidden=None):
        self.s.posts, self.s.steps = [], steps
        prompt = ["--resume", resume, NEXT] if resume else [FIRST]
        with subprocess.Popen([BINARY, *self.args, "exec", "--json", *prompt],
                              cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as p:
            try:
                if cancel:
                    self.assertTrue(cancel.sent.wait(LIMIT), self.s.errors)
                    p.send_signal(signal.SIGINT)
                out, err = p.communicate(timeout=12 if cancel else LIMIT)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.communicate()
        diagnostic = (out[-1500:], err[-1000:])
        self.complete(diagnostic)
        self.assertEqual(p.returncode, code, diagnostic)
        self.assertNotIn(KEY, out + err)
        self.assertNotIn(PRIVATE, out + err)
        ev = [json.loads(line) for line in out.splitlines()]
        if forbidden:
            self.assertNotIn(forbidden, out + err)
            self.assertNotIn(forbidden, Path(ev[0]["events"]).read_text())
        self.assertEqual([e["type"] for e in ev if e["type"] in ("turn.failed", "turn.completed")],
                         ["turn.failed" if code else "turn.completed"])
        self.sid, self.archive = ev[0]["thread_id"], Path(ev[0]["transcript"])
        self.retries = [e["message"] for e in ev if e["type"] == "turn.retrying"]
        self.begins = [e for e in ev if e["type"] == "item.started"
                       and e["item"]["type"] == "command_execution"]
        self.answers = [e["item"]["text"] for e in ev if e["type"] == "item.completed"
                        and e["item"]["type"] == "agent_message"]
        return ev[-1]

    def normal(self, req):
        self.assertEqual(req["tools"], self.s.posts[0]["tools"])
        self.assertTrue(any(t["type"] == "function" and t["function"]["name"] == "write_file"
                            for t in req["tools"]))
        self.assertEqual(req.get("tool_stream"), True if self.provider == "glm" else None)

    def correction(self, previous, corrected, rule=RULE, cue=CUE):
        self.normal(previous)
        # Model, stream, effort and all other provider-specific settings stay bound.
        ignore = {"tools", "tool_stream", "messages"}
        self.assertEqual({k: v for k, v in corrected.items() if k not in ignore},
                         {k: v for k, v in previous.items() if k not in ignore})
        self.assertNotIn("tools", corrected)
        self.assertNotIn("tool_stream", corrected)
        *prior, control = corrected["messages"]
        self.assertEqual(prior, previous["messages"])
        self.assertEqual(control["role"], "user")
        self.assertIn(rule, control["content"])
        self.assertIn(cue, control["content"])
        self.assertNotIn(UNFINISHED, str(corrected))
        self.assertNotIn(DRAFT, str(corrected))

    def consumed(self, req):
        self.normal(req)
        self.assertEqual(self.target.read_text(), ARGS["content"])
        self.target.write_text(CONSUMED)  # a repeated idempotent write now becomes observable
        assistant, tool = req["messages"][-2:]
        self.assertEqual(assistant["role"], "assistant")
        if self.provider == "glm":
            self.assertEqual(assistant["reasoning_content"], PRIVATE)
        else:
            self.assertNotIn("reasoning_content", assistant)
        c, = assistant["tool_calls"]
        self.assertEqual((c["id"], c["function"]["name"]), (ID, "write_file"))
        self.assertEqual(json.loads(c["function"]["arguments"]), ARGS)
        self.assertEqual((tool["role"], tool["tool_call_id"]), ("tool", ID))
        self.assertIn("wrote", tool["content"])

    def test_live_turn_and_next_turn_get_separate_budgets(self):
        first = Step(*match(), hold=True, before=self.consumed)
        self.s.steps = [Step(*write()), first,
                        Step(chunk(reasoning_content=PRIVATE), text(FINAL),
                             before=lambda _: self.assertTrue(first.closed.wait(LIMIT))),
                        Step(chunk(content="ag"), text("ain!")),
                        Step(text(SECOND))]
        with terminal(BINARY, self.env, self.work, *self.args) as (_, see, _, submit, screen):
            see("Ask OMS", timeout=LIMIT)
            for prompt, answer, count in ((FIRST, FINAL, 3), (NEXT, SECOND, 5)):
                submit(prompt)

                def settled(_):
                    self.assertFalse(self.s.errors, self.s.errors)
                    paths = [p for p in (self.work / ".sakana/sessions").glob("*.jsonl")
                             if not p.name.endswith(".events.jsonl")]
                    self.assertLessEqual(len(paths), 1)
                    return paths and settled_turn_tail(paths[0].read_bytes(), answer)

                see("saved " + answer, timeout=LIMIT, matches=settled)
                see(answer, timeout=LIMIT)
                see("turn complete", timeout=LIMIT,
                    matches=lambda out: b"\x1b]7501;state=done:app=sakana-code\x1b\\" in out)
                self.assertEqual(len(self.s.posts), count)
                self.assertFalse(visible(screen, "private-fixture-only:"))
        self.complete()
        original, follow, corrected, new_turn, new_corrected = self.s.posts
        self.normal(original)
        self.assertEqual([r["content"] for r in original["messages"] if r["role"] == "user"], [FIRST])
        self.correction(follow, corrected)
        self.correction(new_turn, new_corrected, OTHER, OTHER_CUE)
        *previous, answer, user = new_turn["messages"]
        self.assertEqual(previous, follow["messages"])
        self.assertEqual((answer["role"], answer["content"]), ("assistant", FINAL))
        self.assertEqual(user, {"role": "user", "content": NEXT})
        self.assertNotIn(CUE, str(new_turn))
        self.assertEqual(self.target.read_text(), CONSUMED)

    def test_second_distinct_rule_stops_without_third_request(self):
        terminal_event = self.headless(Step(*match(), hold=True), Step(chunk(content="ag"), text("ain!")), code=1)
        self.correction(*self.s.posts)
        self.assertEqual(len(self.retries), 1)
        self.assertIn(RULE, self.retries[0])
        self.assertIn(OTHER, terminal_event["error"]["message"])
        self.assertIn("stopped", terminal_event["error"]["message"].lower())
        self.assertEqual((self.begins, self.answers), ([], []))

    def test_corrective_tool_never_replays_the_completed_write(self):
        bad = Step(chunk("tool_calls", tool_calls=[call(ID, json.dumps(ARGS))]))
        end = self.headless(Step(*write()), Step(*match(), before=self.consumed, hold=True), bad, code=1)
        self.correction(*self.s.posts[1:])
        self.assertIn("tool", end["error"]["message"].lower())
        self.assertEqual((len(self.retries), len(self.begins)), (1, 1))
        self.assertEqual(self.target.read_text(), CONSUMED)

    def test_cancel_a_still_open_generation_or_correction(self):
        for after in (False, True):
            with self.subTest(during_correction=after):
                # An incomplete original tool call or partial corrective text,
                # neither with a matching literal nor a terminal frame.
                pending = (Step(chunk(content="waiting"), hold=True) if after
                           else Step(*match()[:-1], hold=True))
                steps = [Step(*match(), hold=True), pending] if after else [pending]
                end = self.headless(*steps, code=130, cancel=pending)
                if after:
                    self.correction(*self.s.posts)
                self.assertEqual(end["error"]["message"], "interrupted")
                self.assertEqual((len(self.retries), self.begins, self.answers), (int(after), [], []))

    def test_guarded_correction_requires_assistant_role_and_no_legacy_call(self):
        # The legacy declaration is deliberately inert, not a registered tool.
        tag, rejected = "fixture_unregistered_label_252", "synthetic rejected text"
        legacy = {"name": tag, "arguments": "{}"}
        for shape in ({"role": "user"}, {"function_call": legacy}):
            with self.subTest(field=list(shape)):
                bad = Step(chunk(role="assistant"), chunk("stop", content=rejected, **shape))
                end = self.headless(Step(*match(), hold=True), bad, code=1)
                self.correction(*self.s.posts)
                self.assertIn(RULE, end["error"]["message"])
                self.assertIn("stopped", end["error"]["message"].lower())
                self.assertEqual((len(self.retries), self.begins, self.answers), (1, [], []))
                archived = self.archive.read_text()
                for marker in (tag, rejected, UNFINISHED, DRAFT, CUE):
                    self.assertNotIn(marker, archived)
                rows = [json.loads(line) for line in archived.splitlines()]
                self.assertFalse(any(r.get("role") in ("assistant", "tool") for r in rows))
                # A fresh process must not replay either the abandoned output
                # or an application-invented assistant reply on the next turn.
                old = self.sid
                self.headless(Step(chunk("stop", role="assistant", content=SECOND)), resume=old)
                self.assertEqual(self.sid, old)
                self.assertEqual((self.retries, self.begins, self.answers), ([], [], [SECOND]))
                replay = self.s.posts[0]["messages"]
                self.assertEqual([m["content"] for m in replay if m["role"] == "user"], [FIRST, NEXT])
                self.assertFalse(any(m["role"] in ("assistant", "tool") for m in replay))
                for marker in (tag, rejected, UNFINISHED, DRAFT, CUE):
                    self.assertNotIn(marker, str(replay))

    def test_explicit_assistant_role_and_ordinary_wire_compatibility(self):
        self.headless(Step(chunk(role="assistant"), *match(), hold=True),
                      Step(chunk(role="assistant"), chunk("stop", role="assistant", content=FINAL)))
        self.correction(*self.s.posts)
        self.assertEqual((len(self.retries), self.begins, self.answers), (1, [], [FINAL]))
        normal_tools = self.s.posts[0]["tools"]
        # Preserve the existing OFF decoder: ignored wire metadata on an
        # ordinary answer is not a tool. The opted-in validator is not global.
        for config in ("", "[runtime.stream_rules]\nenabled = false\n" + RULES):
            self.cfg.write_text(config, encoding="utf-8")
            self.headless(Step(chunk(role="user"),
                               chunk("stop", content=PATTERN, function_call={
                                   "name": "fixture_unregistered_label_252", "arguments": "{}"})))
            self.assertEqual((self.retries, self.begins, self.answers), ([], [], [PATTERN]))
            self.assertEqual(self.s.posts[0]["tools"], normal_tools)

    def assert_rejected_initial_archive(self, path, marker):
        archived = path.read_text()
        self.assertNotIn(marker, archived)
        self.assertNotIn(CUE, archived)
        records = [json.loads(line) for line in archived.splitlines()]
        self.assertEqual([r["content"] for r in records if r.get("role") == "user"], [FIRST])
        self.assertFalse(any(r.get("role") in ("assistant", "tool") for r in records))
        failed, = [r for r in records if r["type"] == "turn_failed"]
        self.assertIn("expected an assistant role", failed["message"].lower())
        self.assertFalse(self.target.exists())

    def test_initial_foreign_role_cannot_match_or_reach_history(self):
        marker = "FOREIGN-ROLE-252"
        for role in ("tool", "user", "developer"):
            with self.subTest(role=role):
                # An explicitly foreign delta cannot be converted into public
                # assistant text. Include a local test write in one variant to
                # prove rejection also precedes any function-call dispatch.
                fields = {"role": role, "content": marker + " " + PATTERN}
                if role == "tool":
                    fields["tool_calls"] = [call(ID, json.dumps(ARGS))]
                bad = Step(chunk(**fields), hold=True)
                end = self.headless(bad, code=1, forbidden=marker)
                self.normal(self.s.posts[0])
                self.assertIn("expected an assistant role", end["error"]["message"].lower())
                self.assertIn("stream rules", end["error"]["message"].lower())
                self.assertEqual((self.retries, self.begins, self.answers), ([], [], []))
                self.assert_rejected_initial_archive(self.archive, marker)
                old = self.sid
                # An omitted role is the ordinary sparse delta spelling.
                self.headless(Step(text(SECOND)), resume=old, forbidden=marker)
                self.assertEqual(self.sid, old)
                self.assertEqual((self.retries, self.begins, self.answers), ([], [], [SECOND]))
                replay = self.s.posts[0]["messages"]
                self.assertEqual([r["content"] for r in replay if r["role"] == "user"], [FIRST, NEXT])
                self.assertFalse(any(r["role"] in ("assistant", "tool") for r in replay))
                self.assertNotIn(marker, str(replay))
                self.assertFalse(self.target.exists())

        # Enabled ordinary turns accept real assistant roles and omitted roles
        # before and after the same split literal; only legitimate text matches.
        for explicit in (False, True):
            with self.subTest(explicit_assistant=explicit):
                prefix = {"role": "assistant"} if explicit else {}
                self.headless(
                    Step(chunk(content="禁", **prefix), chunk(content="🐟ST"),
                         chunk("stop", content="OP")),
                    Step(chunk("stop", content=FINAL, **prefix)))
                self.correction(*self.s.posts)
                self.assertEqual((len(self.retries), self.begins, self.answers), (1, [], [FINAL]))
        normal_tools = self.s.posts[0]["tools"]
        # Compatibility: the same unexpected role/content with rules OFF
        # retains the historical text-only decoder behavior, without a retry.
        for config in ("", "[runtime.stream_rules]\nenabled = false\n" + RULES):
            self.cfg.write_text(config, encoding="utf-8")
            self.headless(Step(chunk("stop", role="tool", content=marker + " " + PATTERN)))
            self.assertEqual((self.retries, self.begins, self.answers),
                             ([], [], [marker + " " + PATTERN]))
            self.assertEqual(self.s.posts[0]["tools"], normal_tools)

    def test_initial_foreign_role_never_paints_a_live_preview(self):
        marker = "FOREIGN-ROLE-252"
        self.s.steps = [Step(chunk(role="tool", content=marker + " " + PATTERN), hold=True)]
        with terminal(BINARY, self.env, self.work, *self.args) as (_, see, _, submit, screen):
            see("Ask OMS", timeout=LIMIT)
            submit(FIRST)
            see("failed or completed",
                matches=lambda data: b"state=error:app=sakana-code" in data or
                                     b"state=done:app=sakana-code" in data,
                timeout=LIMIT)
            self.complete()
            see("expected an assistant role", timeout=LIMIT)
            self.assertFalse(visible(screen, marker), "a foreign role painted an assistant preview")
            self.assertFalse(visible(screen, CUE), "an invalid delta started a correction")
            paths = [p for p in (self.work / ".sakana/sessions").glob("*.jsonl")
                     if not p.name.endswith(".events.jsonl")]
            self.assertEqual(len(paths), 1)
            self.assert_rejected_initial_archive(paths[0], marker)
        # The actual TUI-created conversation must remain safe to reopen.
        self.headless(Step(chunk("stop", role="assistant", content=SECOND)),
                      resume=paths[0].stem, forbidden=marker)
        self.assertEqual((self.retries, self.begins, self.answers), ([], [], [SECOND]))
        self.assertNotIn(marker, str(self.s.posts[0]))
        self.assertFalse(self.target.exists())

    def test_disabled_matches_ordinary_tool_turn(self):
        baseline = None
        for config in ("", "[runtime.stream_rules]\nenabled = false\n" + RULES):
            self.cfg.write_text(config, encoding="utf-8")
            events = [chunk(content=PATTERN), *write()]
            self.headless(Step(*events), Step(text(FINAL), before=self.consumed))
            self.normal(self.s.posts[0])
            self.assertEqual(self.retries, [])
            self.assertEqual(self.answers, [PATTERN, FINAL])
            self.assertEqual(len(self.begins), 1)
            self.assertEqual(self.target.read_text(), CONSUMED)
            observable = (self.s.posts[0]["tools"], self.s.posts[1]["messages"][-2:])
            if baseline is None:
                baseline = observable
            else:
                self.assertEqual(observable, baseline)


class Standard(ChatRules, unittest.TestCase):
    provider = "groq"


class Glm(ChatRules, unittest.TestCase):
    provider = "glm"


if __name__ == "__main__":
    unittest.main()
