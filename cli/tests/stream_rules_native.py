"""Real TUI, resume picker and headless resume; native HTTPS on loopback only."""
import copy
import json
import os
import sqlite3
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import traceback
import unittest
from http.server import ThreadingHTTPServer

from anthropic_provider import COMPACT_INPUT, DIRECT, MODEL as CLAUDE, NATIVE_ALT, ROW, settled_turn_tail
from gemini_provider import HOST as STUDIO, MODEL as GEMINI
from login_picker import terminal
from provider_presets import Loopback, ModelAPI, ephemeral_tls

from stream_rules_fixture_auth import require_files_backend_flag

require_files_backend_flag(sys.argv)
BINARY = str(Path(sys.argv.pop(1)).resolve())
RULE, MATCH, CUE = "native-format", "MATCH-252", "Answer in one sentence."
FIRST, FOLLOW, AGAIN = "Write the fixture note.", "What did you write?", "Continue the same note."
FINAL, LIVE, RESUMED = "Corrected note is ready.", "First followup settled.", "Resume also settled."
SECOND_RULE, SECOND_MATCH = "native-second", "AGAIN-252"
SUMMARY = "The fixture note was already written. No further file changes are needed."
BUDGET_STOP = f"Stream rule '{SECOND_RULE}': stopped; the one correction for this turn was already used."
ID, VALUE, CONSUMED = "fixture-write-252", "written once", "independent later edit"
ARGS = {"path": "note.txt", "content": VALUE}
# Both private thoughts contain live rule literals. Only visible output may interrupt.
PRIVATE = (f"fixture-hidden-first/{MATCH}", f"fixture-hidden-correction/{SECOND_MATCH}")
SIGNATURE = ("ZmFrZS1zaWctb25l", "ZmFrZS1zaWctdHdv")
UNFINISHED, UNREQUESTED = "unfinished-note.txt", "unrequested-note.txt"
HOST_ORIGIN = "stream_rule_correction"
KEY = "synthetic-local-test-key"
LIMIT = 45


def think(i):
    return {"type": "thinking", "thinking": PRIVATE[i], "signature": SIGNATURE[i]}


def call_args(path):
    return {"path": path, "content": "should not be written"}


def a_call(ident, args):
    return {"type": "tool_use", "id": ident, "name": "write_file", "input": args}


def g_call(ident, args):
    return {"functionCall": {"name": "write_file", "args": args, "id": ident}}


def g_parts():
    return [{"thought": True, "text": PRIVATE[0]},
            {**g_call(ID, ARGS), "thoughtSignature": SIGNATURE[0]}]


def a_frames(index, *, blocks=(), hit=(), partial_call=False, tool=False):
    events = [{"type": "message_start", "message": {"type": "message", "role": "assistant",
               "id": f"fixture-native-{index}", "content": [], "usage": {"input_tokens": 10}}}]
    for i, block in enumerate(blocks):
        delta = []
        if block["type"] == "tool_use":
            delta = [{"type": "input_json_delta", "partial_json": json.dumps(block["input"])}]
            block = dict(block, input={})
        elif block["type"] == "thinking":
            delta = [{"type": "thinking_delta", "thinking": block["thinking"]},
                     {"type": "signature_delta", "signature": block["signature"]}]
            block = {"type": "thinking", "thinking": ""}
        elif block["type"] == "text":
            delta = [{"type": "text_delta", "text": block["text"]}]
            block = {"type": "text", "text": ""}
        events.append({"type": "content_block_start", "index": i, "content_block": block})
        events.extend({"type": "content_block_delta", "index": i, "delta": d} for d in delta)
        events.append({"type": "content_block_stop", "index": i})
    if hit:
        # No stop frame or EOF; the client must close. Only the original
        # stream contains unfinished tool input. The second hit is pure text.
        at = len(blocks)
        if partial_call:
            events.extend([
                {"type": "content_block_start", "index": at, "content_block": a_call("discarded", {})},
                {"type": "content_block_delta", "index": at, "delta": {"type": "input_json_delta",
                 "partial_json": '{"path":"' + UNFINISHED + '","content":'}},
            ])
            at += 1
        events.append({"type": "content_block_start", "index": at,
                       "content_block": {"type": "text", "text": ""}})
        events.extend({"type": "content_block_delta", "index": at,
                       "delta": {"type": "text_delta", "text": piece}} for piece in hit)
    else:
        events.extend([{"type": "message_delta", "delta": {"stop_reason": "tool_use" if tool else "end_turn"},
                        "usage": {"output_tokens": 3}}, {"type": "message_stop"}])
    return events


def g_frames(parts, *, hit=(), partial_call=False):
    # A complete call-shaped part is NOT a completed model response until STOP.
    chunks = [[p] for p in parts]
    if partial_call:
        chunks.append([g_call("discarded", call_args(UNFINISHED))])
    chunks.extend([{"text": piece}] for piece in hit)
    events = [{"candidates": [{"index": 0, "content": {"role": "model", "parts": chunk}}]}
              for chunk in chunks]
    if not hit:
        events.append({"candidates": [{"index": 0, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3,
                                         "totalTokenCount": 13}})
    return events


class NativeAPI(ModelAPI):
    def do_GET(self):
        host = self.headers.get("Host", "").removesuffix(":443")
        if host == DIRECT and self.path.split("?")[0] == "/v1/models":
            return self.body(json.dumps({"data": [ROW, dict(ROW, id=NATIVE_ALT)],
                                         "has_more": False}).encode(), "application/json")
        self.send_error(404)

    def do_POST(self):
        s = self.server
        idx = len(s.posts)
        headers_sent = False
        try:
            host = self.headers.get("Host", "").removesuffix(":443")
            assert host == (DIRECT if s.claude else STUDIO), "inference left the bound native route"
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            s.posts.append(req)
            if s.claude:
                assert self.path == "/v1/messages" and req["model"] == CLAUDE
                assert self.headers.get("x-api-key") == KEY and req["thinking"] == {"type": "adaptive"}
                assert self.headers.get("anthropic-version") == "2023-06-01"
            else:
                assert self.path == f"/v1beta/models/{GEMINI}:streamGenerateContent?alt=sse"
                assert self.headers.get("x-goog-api-key") == KEY
                assert req["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "HIGH"
            assert self.headers.get("Authorization") is None
            self.check_request(idx, req)
            events = self.frames(idx)
            if s.outcome == "compact":
                # Actual provider-reported context above the TUI's /compact
                # threshold; do not seed its state or fabricate a transcript.
                events[0]["message"]["usage"]["input_tokens"] = COMPACT_INPUT
            payload = "".join((f'event: {e["type"]}\n' if s.claude else "") +
                              "data: " + json.dumps(e) + "\n\n" for e in events).encode()
            if idx not in s.held:
                return self.body(payload, "text/event-stream")
            # No final HTTP chunk, no SSE terminator. A genuine interruption must
            # close even when the provider sends nothing else.
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            headers_sent = True
            self.wfile.write(payload)
            self.wfile.flush()
            self.connection.settimeout(LIMIT)
            try:
                assert self.connection.recv(1) == b"", "unexpected data on matched stream"
            except ConnectionResetError:
                pass
            s.held[idx].set()
        except Exception:
            s.errors.append(traceback.format_exc())
            if not headers_sent:
                try:
                    self.send_error(400, "unexpected native fixture exchange")
                except OSError:
                    pass

    def frames(self, i):
        s = self.server
        if i == 0:
            return a_frames(i, blocks=[think(0), a_call(ID, ARGS)], tool=True) if s.claude else g_frames(g_parts())
        if i in s.held:
            hit = ("MAT", "CH-252") if i == 1 else ("AG", "AIN-252")
            return (a_frames(i, hit=hit, partial_call=i == 1) if s.claude
                    else g_frames([], hit=hit, partial_call=i == 1))
        if i == 2 and s.outcome == "tool":
            args = call_args(UNREQUESTED)
            return (a_frames(i, blocks=[a_call("not-authorized", args)], tool=True) if s.claude
                    else g_frames([g_call("not-authorized", args)]))
        if s.outcome == "compact" and i == 3:
            return a_frames(i, blocks=[{"type": "text", "text": SUMMARY}])
        answer = [FINAL, LIVE, RESUMED][i - 2]
        if s.claude:
            return a_frames(i, blocks=([think(1)] if i == 2 else []) + [{"type": "text", "text": answer}])
        private = [{"thought": True, "text": PRIVATE[1], "thoughtSignature": SIGNATURE[1]}] if i == 2 else []
        return g_frames(private + [{"text": answer}])

    def check_request(self, i, req):
        s, claude = self.server, self.server.claude
        rows_key, parts = ("messages", "content") if claude else ("contents", "parts")
        rows = req[rows_key]
        started_in_tui = s.outcome in ("tui", "headless", "compact")
        assert i <= (4 if started_in_tui else 2), "unexpected extra inference"
        assert "host_origin" not in str(rows) and "input_origin" not in str(rows)
        normal_tools = s.posts[0]["tools"]
        decls = normal_tools if claude else normal_tools[0]["functionDeclarations"]
        names = [t["name"] for t in decls]
        assert len(names) == (14 if started_in_tui else 13) and len(set(names)) == len(names)
        assert ("update_tasks" in names) == started_in_tui and "write_file" in names
        summarizing = s.outcome == "compact" and i == 3
        if summarizing:
            assert claude and "tools" not in req, "summarization must not permit tools"
        elif i == 2 and not claude:
            assert not req.get("tools"), "Gemini correction still offers tools"
        elif i == 4 and s.outcome == "headless":
            # This settled session has now crossed entry points: only the TUI
            # task board is absent. Compare complete *ordered* schemas, not names.
            headless = [tool for tool in decls if tool["name"] != "update_tasks"]
            expected_tools = headless if claude else [dict(normal_tools[0], functionDeclarations=headless)]
            assert req["tools"] == expected_tools and len(headless) == 13
        else:
            assert req["tools"] == normal_tools, "native tool registry changed within the same entry point"
        if claude:
            if not summarizing:
                assert req["system"] == s.posts[0]["system"]
            if i == 2:
                assert req.get("tool_choice") == {"type": "none"}, "Anthropic correction still permits tools"
            else:
                assert req.get("tool_choice", {"type": "auto"})["type"] == "auto"
        if i == 0:
            assert len(rows) == 1 and rows[0]["role"] == "user" and FIRST in str(rows[0][parts])
            assert CUE not in str(req)
            return
        if i == 1:
            assert rows[:1] == s.posts[0][rows_key] and len(rows) == 3
            if claude:
                assert rows[1] == {"role": "assistant", "content": [think(0), a_call(ID, ARGS)]}
                [r] = rows[2][parts]
                assert r["type"] == "tool_result" and r["tool_use_id"] == ID
                assert not r.get("is_error") and "wrote" in r["content"]
            else:
                assert rows[1] == {"role": "model", "parts": g_parts()}
                [p] = rows[2][parts]
                r = p["functionResponse"]
                assert (r["name"], r["id"]) == ("write_file", ID) and "wrote" in r["response"]["output"]
            assert rows[2]["role"] == "user" and CUE not in str(req)
            target = s.work / ARGS["path"]
            assert target.read_text() == VALUE, "the original write did not actually execute"
            target.write_text(CONSUMED)
            return
        assert UNFINISHED not in str(req) and not (s.work / UNFINISHED).exists()
        assert (s.work / ARGS["path"]).read_text() == CONSUMED, "completed write replayed"
        if i == 2:
            assert s.held[1].wait(LIMIT), "correction started before the matched stream was dropped"
            prior = copy.deepcopy(rows)
            assert prior[-1]["role"] == "user"
            control = prior[-1][parts].pop()
            assert CUE in control["text"] and RULE in control["text"]
            if not prior[-1][parts]:
                prior.pop()
            assert prior == s.posts[1][rows_key], "active native signature, ordering or result changed"
            return
        if s.outcome == "compact":
            assert all(v not in str(req) for v in PRIVATE + SIGNATURE)
            if summarizing:
                # The summary may consume the historical control in place, but
                # the settled tool ID, argument, result and answer must stay
                # exact, without native private thinking or another tool call.
                public = copy.deepcopy(s.posts[2]["messages"])
                for row in public:
                    row["content"] = [b for b in row["content"] if b["type"] != "thinking"]
                without_cue = copy.deepcopy(public)
                assert CUE in without_cue[-1]["content"].pop()["text"]
                if not without_cue[-1]["content"]:
                    without_cue.pop()
                assert rows[:-2] in (public, without_cue)
                assert rows[-2] == {"role": "assistant", "content": [{"type": "text", "text": FINAL}]}
                assert rows[-1]["role"] == "user" and len(rows[-1]["content"]) == 1
                assert "CONTEXT CHECKPOINT COMPACTION" in rows[-1]["content"][0]["text"]
            else:
                assert i == 4 and s.recap, "missing durable manual compaction"
                # Native Messages coalesces adjacent user texts. They must
                # contain exactly the real prompt, the recap, and the new human
                # request; not the old tool exchange or a reattributed cue.
                assert rows == [{"role": "user", "content": [
                    {"type": "text", "text": t} for t in (FIRST, s.recap, AGAIN)]}], "wrong cold compact history"
            return
        assert rows[-1]["role"] == "user" and (FOLLOW if i == 3 else AGAIN) in str(rows[-1][parts])
        assert CUE not in str(rows[-1][parts])
        if i == 3:
            if claude:
                assert rows[:-2] == s.posts[2][rows_key], "signed correction prefix changed"
                assert rows[-2] == {"role": "assistant", "content":
                                   [think(1), {"type": "text", "text": FINAL}]}
            else:
                # A *real human* turn really does close the signed native call.
                expected = copy.deepcopy(s.posts[1][rows_key])
                expected[1]["parts"] = [g_call(ID, ARGS)]
                assert rows[:-2] == expected and rows[-2] == {"role": "model", "parts": [{"text": FINAL}]}
                assert CUE not in str(req)
        else:
            # A process restart must keep the settled public call ID/result, but
            # never send the live-only signature or private thought again.
            expected = copy.deepcopy(s.posts[3][rows_key])
            if claude:
                for row in expected:
                    row[parts] = [b for b in row[parts] if b.get("type") != "thinking"]
            assert rows[:-2] == expected
            assert rows[-2] == ({"role": "assistant", "content": [{"type": "text", "text": LIVE}]}
                                if claude else {"role": "model", "parts": [{"text": LIVE}]})
            assert all(value not in str(req) for value in SIGNATURE + PRIVATE)


def transcript(work):
    paths = [p for p in (work / ".sakana/sessions").glob("*.jsonl")
             if not p.name.endswith(".events.jsonl")]
    assert len(paths) <= 1, "opened an unrelated session"
    return paths[0] if paths else None


def check_archive(path, cfg, claude, prompts, *, failed=False):
    data = path.read_text()
    assert all(v not in data for v in SIGNATURE + PRIVATE + (KEY, UNFINISHED, UNREQUESTED, MATCH, SECOND_MATCH))
    rows = [json.loads(line) for line in data.splitlines()]
    [result] = [r for r in rows if r.get("role") == "tool"]
    [call] = [c for r in rows for c in r.get("tool_calls", [])]
    assert call["id"] == result["tool_call_id"] and call["function"]["name"] == "write_file"
    assert json.loads(call["function"]["arguments"]) == ARGS and "wrote" in result["content"]
    assert all("input_origin" not in r for r in rows), "host control serialized as middleware input"
    control = [r for r in rows if "host_origin" in r]
    human = [r["content"] for r in rows if r.get("role") == "user" and "host_origin" not in r]
    assert human == prompts
    with sqlite3.connect(f"file:{cfg / 'sessions.db'}?mode=ro", uri=True) as db:
        assert db.execute("SELECT turns,title FROM sessions WHERE id=?", (path.stem,)).fetchone() == (
            len(prompts), prompts[0]), "session index counted a non-human prompt"
    if claude and not failed:
        [r] = control
        assert (r["type"], r["role"], r["host_origin"]) == ("message", "user", HOST_ORIGIN)
        assert CUE in r["content"] and RULE in r["content"]
        index = rows.index(r)
        assert rows[index+1].get("role") == "assistant" and rows[index+1]["content"] == FINAL
    else:
        assert not control and CUE not in data
    if failed:
        assert not any(r.get("role") == "assistant" and r.get("content") for r in rows)
        assert sum(r.get("type") == "turn_failed" for r in rows) == 1


def compact_in_tui(server, path, submit, see):
    offset = path.stat().st_size
    submit("/compact")

    def durable(_):
        assert not server.errors, server.errors
        tail = path.read_bytes()[offset:]
        if not tail.endswith(b"\n"):
            return False
        rows = [json.loads(line) for line in tail.splitlines()]
        failures = [r.get("message") for r in rows if r.get("type") == "turn_failed"]
        assert not failures, f"manual native compaction refused: {failures}"
        records = [r for r in rows if r["type"] == "compaction"]
        if not records:
            return False
        [r] = records
        assert r["reason"] == "manual" and r["summary"] == SUMMARY and len(server.posts) == 4
        users = [m for m in r["replacement"] if m["role"] != "system"]
        assert len(users) == 2 and all(m["role"] == "user" for m in users), (
            "compaction promoted non-human material to verbatim user intent", len(users))
        assert users[0]["content"] == FIRST
        server.recap = users[1]["content"]
        assert server.recap.startswith("Context was compacted") and server.recap.endswith("\n" + SUMMARY)
        assert all(v not in str(r["replacement"]) for v in PRIVATE + SIGNATURE + (CUE, RULE, ID))
        return True

    see("committed manual compaction", timeout=LIMIT, matches=durable)
    see("Compacted", timeout=LIMIT)


def wait_for_turn(server, see, answer, count):
    def settled(_):
        assert not server.errors, server.errors
        path = transcript(server.work)
        if path:
            data = path.read_bytes()
            if data.endswith(b"\n"):
                failed = [r.get("message") for r in map(json.loads, data.splitlines())
                          if r.get("type") == "turn_failed"]
                assert not failed, (len(server.posts), failed)
                return settled_turn_tail(data, answer)
        return False

    see("committed " + answer, timeout=LIMIT, matches=settled)
    # Committed usage can precede the GUI consuming TurnComplete. Never send
    # the next prompt or an idle-only model command based on the log alone.
    see("current turn done", timeout=LIMIT,
        matches=lambda out: b"\x1b]7501;state=done:app=sakana-code\x1b\\" in out)
    assert len(server.posts) == count


class NativeStreamRules(unittest.TestCase):
    def exercise(self, claude, outcome="tui"):
        with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as s:
            root = Path(tmp)
            provider, model, effort = ("anthropic", CLAUDE, "adaptive") if claude else ("gemini", GEMINI, "high")
            cfg, work = root / "cfg", root / "work"
            cfg.mkdir()
            (work / ".sakana").mkdir(parents=True)
            (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
            (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "anthropic"}, {"builtin": "gemini"}]}))
            (cfg / "config.toml").write_text(
                "[runtime.stream_rules]\nenabled = true\n[[runtime.stream_rules.rules]]\n"
                f"name='{RULE}'\npattern='{MATCH}'\ncorrection='{CUE}'\n"
                "[[runtime.stream_rules.rules]]\n"
                f"name='{SECOND_RULE}'\npattern='{SECOND_MATCH}'\ncorrection='Do not retry.'\n")
            s.hosts, s.model_api, s.claude = {DIRECT, STUDIO}, NativeAPI, claude
            s.work, s.outcome = work, outcome
            s.held = {i: threading.Event() for i in ((1, 2) if outcome == "repeat" else (1,))}
            s.tls, s.errors, s.posts = ephemeral_tls(root, s.hosts), [], []
            proxy = f"http://127.0.0.1:{s.server_port}"
            env = {"HOME": tmp, "SAKANA_HOME": str(cfg), "TERM": "xterm-256color", "PATH": os.defpath,
                   "SAKANA_PROVIDER": provider, "SAKANA_MAX_RETRIES": "0",
                   "HTTPS_PROXY": proxy, "HTTP_PROXY": proxy, "ALL_PROXY": proxy,
                   "SSL_CERT_FILE": str(root / "ca.pem"),
                   "ANTHROPIC_API_KEY": KEY, "GOOGLE_API_KEY": KEY}
            args = ["--no-web-search", "--deny-network", "--permission-mode", "workspace-write"]
            fresh = [*args, "--model", provider + "/" + model, "--effort", effort]
            threading.Thread(target=s.serve_forever, daemon=True).start()
            try:
                if outcome in ("tool", "repeat"):
                    p = subprocess.run([BINARY, *fresh, "--json", "exec", FIRST], cwd=work, env=env,
                                       capture_output=True, text=True, timeout=LIMIT + 10)
                    ev = [json.loads(line) for line in p.stdout.splitlines()]
                    assert not s.errors, s.errors
                    assert len(s.posts) == 3 and p.returncode == 1, (len(s.posts), ev[-1:])
                    assert all(closed.wait(LIMIT) for closed in s.held.values()), "matched native stream not closed"
                    assert [e for e in ev if e["type"] in ("turn.completed", "turn.failed")] == [ev[-1]]
                    assert ev[-1]["type"] == "turn.failed"
                    error = ev[-1]["error"]["message"]
                    if outcome == "repeat":
                        assert error == BUDGET_STOP, error
                    else:
                        assert RULE in error and "tool" in error.lower(), error
                    [retry] = [e for e in ev if e["type"] == "turn.retrying"]
                    assert (retry["attempt"], retry["max_attempts"]) == (1, 1) and RULE in retry["message"]
                    assert not any(e.get("item", {}).get("type") == "agent_message" for e in ev)
                    assert not (work / UNREQUESTED).exists()
                    path = transcript(work)
                    check_archive(path, cfg, claude, [FIRST], failed=True)
                    if claude:
                        # Unlike a settled signed exchange, this failed one has
                        # no terminal reply. Restart lost the live private parts.
                        # Fail before another POST; do not reconstruct or redo it.
                        refused = subprocess.run([BINARY, *args, "--effort", effort, "--json", "exec",
                                                  "--resume", path.stem, AGAIN], cwd=work, env=env,
                                                 capture_output=True, text=True, timeout=LIMIT)
                        assert refused.returncode != 0 and len(s.posts) == 3 and not s.errors
                        assert "private replay" in refused.stdout + refused.stderr
                else:
                    with terminal(BINARY, env, work, *fresh) as (_, see, _, submit, _):
                        see("Ask OMS", timeout=LIMIT)
                        turns = [(FIRST, FINAL, 3)]
                        if outcome != "compact":
                            turns.append((FOLLOW, LIVE, 4))
                        for prompt, answer, count in turns:
                            submit(prompt)
                            wait_for_turn(s, see, answer, count)
                            if claude and count == 3 and outcome != "compact":
                                # The private tool exchange belongs to this account.
                                # Explicitly selecting another configured provider must
                                # not transfer the history (or alter the next answer).
                                submit("/model gemini/" + GEMINI)
                                see("This Anthropic conversation stays on its saved API configuration.",
                                    timeout=LIMIT)
                                assert len(s.posts) == count
                        path = transcript(work)
                        prompts = [turn[0] for turn in turns]
                        check_archive(path, cfg, claude, prompts)
                        if outcome == "compact":
                            compact_in_tui(s, path, submit, see)
                            check_archive(path, cfg, claude, prompts)
                    resume_env = dict(env, SAKANA_PROVIDER="gemini") if claude else env
                    if outcome in ("tui", "compact"):
                        # Cold *same-entry-point* resume: verify the picker's actual
                        # counts + searchable preview, then resume that selection.
                        with terminal(BINARY, resume_env, work, *args, "--effort", effort, "resume") as (
                                send, see, _, submit, _):
                            count_label = "1 prompt" if outcome == "compact" else "2 prompts"
                            last_answer = FINAL if outcome == "compact" else LIVE
                            see(count_label, timeout=LIMIT)
                            if outcome == "compact":
                                see("context compacted", timeout=LIMIT)
                            see(last_answer, timeout=LIMIT)
                            send(RULE.encode())
                            see(f'Nothing matches "{RULE}"', timeout=LIMIT)
                            send(b"\x7f" * len(RULE))
                            see(count_label, timeout=LIMIT)
                            send(b"\r")
                            see(last_answer, timeout=LIMIT)
                            if claude:
                                see("Automatic correction:", timeout=LIMIT)
                            submit(AGAIN)
                            wait_for_turn(s, see, RESUMED, 5)
                    else:
                        # The settled conversation is also portable to headless;
                        # this intentionally changes entry-point capabilities.
                        p = subprocess.run([BINARY, *args, "--effort", effort, "--json", "exec",
                                            "--resume", path.stem, AGAIN], cwd=work, env=resume_env,
                                           capture_output=True, text=True, timeout=LIMIT)
                        ev = [json.loads(line) for line in p.stdout.splitlines()]
                        assert not s.errors, s.errors
                        assert p.returncode == 0 and ev[0].get("thread_id") == path.stem, (len(s.posts), ev[-1:])
                        assert ev[-1]["type"] == "turn.completed" and RESUMED in p.stdout and len(s.posts) == 5
                    check_archive(path, cfg, claude, [*prompts, AGAIN])
                assert (work / ARGS["path"]).read_text() == CONSUMED
                assert not (work / UNFINISHED).exists()
            finally:
                s.shutdown()

    def test_anthropic_signed_prefix_and_resume(self):
        self.exercise(True)

    def test_gemini_active_signature_and_resume(self):
        self.exercise(False)

    def test_anthropic_settled_tui_to_headless_uses_headless_tools(self):
        self.exercise(True, "headless")

    def test_gemini_settled_tui_to_headless_uses_headless_tools(self):
        self.exercise(False, "headless")

    def test_anthropic_manual_compaction_does_not_promote_host_correction_on_resume(self):
        self.exercise(True, "compact")

    def test_anthropic_corrective_tool_is_not_executed(self):
        self.exercise(True, "tool")

    def test_gemini_corrective_tool_is_not_executed(self):
        self.exercise(False, "tool")

    def test_anthropic_distinct_rule_in_correction_stops_on_shared_budget(self):
        self.exercise(True, "repeat")

    def test_gemini_distinct_rule_in_correction_stops_on_shared_budget(self):
        self.exercise(False, "repeat")


if __name__ == "__main__":
    unittest.main()
