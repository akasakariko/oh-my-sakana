"""Production OMS against synthetic HTTPS Messages endpoints. Never forwards traffic."""
import http.server
import json
import os
import sqlite3
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from provider_presets import Loopback, ModelAPI, ephemeral_tls

DIRECT = "api.anthropic.com"
GATE = "native-gateway.invalid"
ROUTER = "openrouter.ai"
LEGACY = "legacy-gateway.invalid"
ROUTER_KEY = "synthetic-router-key"
LEGACY_KEY = "synthetic-legacy-key"
BASE = f"https://{GATE}/tenant-a/v1"
MODEL = "claude-fixture"
NATIVE_ALT = "claude-fixture-alternate"
ALT = "anthropic/claude-fixture-alternate"
OFFICIAL_KEY = "synthetic-official-key"
GATE_KEY = "synthetic-gateway-key"
PRIVATE = "fixture-private-block"
SIG = "fixture-opaque-block"
TERMINAL_PRIVATE = "fixture-terminal-private"
COMPACT_INPUT = 1536
COMPACT_SUMMARY = "fixture-closed-round-summary"
ROW = {"type": "model", "id": MODEL, "display_name": "Native fixture", "line": "sonnet",
       "lifecycle": "active", "max_input_tokens": 32000, "max_tokens": 4096,
       "capabilities": {"thinking": {"supported": True, "types": {
           "adaptive": {"supported": True}, "disabled": {"supported": False}}}}}


# Each tool result must arrive exactly once and survive every subsequent
# request unchanged. Use both the wire history and real workspace effects:
# replaying an old write would destroy the independent edit below.
SWITCH = [
    (MODEL, "Read the sample note.", "original-read-settled",
     ("read-sample", "read_file", {"path": "switch-source.txt"}, "original-source-value")),
    (NATIVE_ALT, "Write the new note.", "new-write-settled",
     ("write-sample", "write_file", {"path": "switch-output.txt", "content": "created"},
      "wrote 7 bytes to switch-output.txt")),
    (MODEL, "Recall both earlier results.", "both-results-retained", None),
    (NATIVE_ALT, "Keep this conversation.", "final-model-retained", None),
    (NATIVE_ALT, "Continue after restart.", "restart-history-retained", None),
]


def switch_response(state, req):
    assert state.switch_step < len(state.switch_steps), "extra inference"
    model, prompt, output, tool = state.switch_steps[state.switch_step]
    assert req["model"] == model
    messages = req["messages"]
    n = len(state.switch_prefix)
    assert messages[:n] == state.switch_prefix, "settled conversation changed"
    tail = messages[n:]
    if not state.switch_pending:
        assert len(tail) == 1 and tail[0]["role"] == "user"
        assert any(b.get("type") == "text" and prompt in b["text"] for b in tail[0]["content"])
        if tool is not None:
            call_id, name, args, _ = tool
            assert any(t["name"] == name for t in req["tools"])
            state.switch_pending = True
            state.switch_prefix = messages
            return {"type": "tool_use", "id": call_id, "name": name, "input": args}
    else:
        call_id, name, args, result_text = tool
        assert [m["role"] for m in tail] == ["assistant", "user"]
        assert tail[0]["content"] == [{"type": "tool_use", "id": call_id, "name": name, "input": args}]
        [result] = tail[1]["content"]
        assert result["type"] == "tool_result" and result["tool_use_id"] == call_id
        assert not result.get("is_error") and result_text in result["content"]
    block = {"type": "text", "text": output}
    state.switch_prefix = messages + [{"role": "assistant", "content": [block]}]
    state.switch_pending = False
    state.switch_step += 1
    return block


class Claude(ModelAPI):
    def serve(self, method):
        state = self.server
        host = self.headers["Host"].removesuffix(":443")
        if host in (ROUTER, LEGACY):
            return self.responses_host(method, host)
        base = "/v1" if host == DIRECT else "/tenant-a/v1"
        key = OFFICIAL_KEY if host == DIRECT else GATE_KEY
        state.traffic.append((method, host, self.path.split("?")[0]))
        assert self.headers.get("x-api-key") == key
        assert self.headers.get("Authorization") is None
        assert self.headers.get("anthropic-version") == "2023-06-01"
        if method == "GET":
            assert self.path.split("?")[0] == base + "/models"
            if state.phase == "refresh":
                state.refresh_gets += 1
                idx = state.refresh_gets
                if idx == 2:
                    # With no per-account guard this slow successful response
                    # arrives after GET 3 has already denied the same account.
                    state.concurrent_denial.wait(.6)
                if idx in (3, 4):
                    self.send_error(403, "catalog access withdrawn")
                    state.concurrent_denial.set()
                    return
            current = dict(ROW, capabilities=dict(ROW["capabilities"]))
            if host == GATE and state.gateway_tools != "absent":
                current["capabilities"]["tools"] = {"supported": state.gateway_tools}
            rows = [dict(current, id="retired", lifecycle="retired"), current]
            if host == DIRECT and state.phase in ("text", "portable", "stale-seed"):
                rows.append(dict(current, id=NATIVE_ALT, display_name="Native alternate fixture"))
            return self.body(json.dumps({"data": rows, "has_more": False}).encode(), "application/json")
        assert self.path == base + "/messages"
        payload = self.rfile.read(int(self.headers["Content-Length"]))
        req = json.loads(payload)
        assert state.phase == "portable" or req["model"] == MODEL
        assert req["stream"] and req["max_tokens"] == 4096
        assert {"responses", "input", "reasoning", "metadata", "previous_response_id"}.isdisjoint(req)
        if state.phase == "steered-summary":
            assert "tools" not in req and req["model"] == MODEL
            assert "Keep the later exchange." in payload.decode()
            first = state.summary_attempts == 0
            for marker in ("Read the examples.", "Include both notes.", "fixture-value-0", "fixture-value-1"):
                assert (marker in payload.decode()) == first
            state.summary_attempts += 1
            if first:
                data = json.dumps({"type": "error", "error": {"type": "invalid_request_error",
                                                              "message": "prompt is too long"}}).encode()
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
        elif state.phase == "compact-private-end":
            assert "tools" not in req
            assert all(secret.encode() not in payload for secret in (
                PRIVATE, SIG, TERMINAL_PRIVATE, OFFICIAL_KEY, GATE_KEY, ROUTER_KEY, LEGACY_KEY))
        elif state.phase != "refresh":
            assert any(tool["name"] == "read_file" and "input_schema" in tool for tool in req["tools"])
        blocks = [b for msg in req["messages"] for b in msg["content"]]
        results = {b["tool_use_id"]: b["content"] for b in blocks if b["type"] == "tool_result"}
        state.posts.append(host)
        state.routes.append((host,req["model"]))
        phase = state.phase
        if phase in (401, 429, 307):
            self.send_response(phase)
            self.send_header("Location", f"https://{GATE}/tenant-b/v1/messages")
            self.end_headers()
            self.wfile.write(key.encode())
            return
        signed_round = phase in ("tools", "tools-private-end", "interrupt")
        fresh = (signed_round or phase == "stale-seed") and not results
        if fresh and phase == "tools-private-end" and getattr(state, "steer_gate", None):
            ready, release = state.steer_gate
            ready.set()
            assert release.wait(30)
        if signed_round:
            assert req.get("thinking") == {"type": "adaptive"}
        if phase == "native-identity-resume":
            assert any(b.get("text") == "fixture-complete" for b in blocks)
        if phase == "stale-continue":
            assert "fixture-value-0" in results["ordered-read"]
            assert any(b.get("text") == "fixture-complete" for b in blocks)
            assert any("Keep the same sample session." in b.get("text", "") for b in blocks)
        if phase == "resume":
            assert len(results) == 2 and any(b.get("text") == "fixture-complete" for b in blocks)
            assert not any(b["type"] in ("thinking", "redacted_thinking") for b in blocks)
        if phase in ("resume-private-end", "compact-private-end"):
            assert [b["id"] for b in blocks if b["type"] == "tool_use"] == ["call-0", "call-1"]
            assert list(results) == state.original_result_order
            assert all("fixture-value-" + str(i) in results["call-" + str(i)] for i in range(2))
            assert all(m["content"] for m in req["messages"])
            assert not any(b["type"] in ("thinking", "redacted_thinking") for b in blocks)
            # Do not append generated summary text to the preceding tool result message.
            assert all(b["type"] == "text" for b in req["messages"][-1]["content"])
        if not fresh and signed_round:
            assert {b.get("signature") for b in blocks if b["type"] == "thinking"} == {SIG}
            assert all("fixture-value-" + str(i) in results["call-" + str(i)] for i in range(2))
            if phase == "tools-private-end":
                state.original_result_order = list(results)
            if phase == "interrupt":
                state.parked.set()
                state.release.wait(30)
                return
        # /compact needs a real settled context count of at least 1,024.
        # Leave the separate, small usage-accounting fixture unchanged.
        input_tokens = COMPACT_INPUT if phase in ("tools-private-end", "compact-seed") else 4
        start = {"type": "message", "id": f"fixture-{len(state.posts)}", "role": "assistant", "content": [],
                 "usage": {"input_tokens": input_tokens, "cache_read_input_tokens": 2}}
        events = [{"type": "message_start", "message": start}]

        def block(index, content, deltas=()):
            events.append({"type": "content_block_start", "index": index, "content_block": content})
            events.extend({"type": "content_block_delta", "index": index, "delta": d} for d in deltas)
            events.append({"type": "content_block_stop", "index": index})
        if phase == "portable":
            native = switch_response(state, req)
            fresh = native["type"] == "tool_use"
            if fresh:
                # Match the real streaming Messages shape: the input is
                # assembled from deltas, not a complete initial block.
                block(0, dict(native, input={}), [{"type": "input_json_delta",
                                                   "partial_json": json.dumps(native["input"])}])
            else:
                block(0, {"type": "text", "text": ""}, [{"type": "text_delta", "text": native["text"]}])
        elif fresh and phase == "stale-seed":
            # A legal, all-public native shape whose interleaved block order is
            # not preserved by OMS's text + function-calls projection.
            block(0, {"type": "text", "text": "Before the read."})
            block(1, {"type": "tool_use", "id": "ordered-read", "name": "read_file", "input": {}},
                  [{"type": "input_json_delta", "partial_json": '{"path":"part0.txt"}'}])
            block(2, {"type": "text", "text": "After the read."})
        elif fresh:
            block(0, {"type": "thinking", "thinking": PRIVATE, "signature": SIG})
            for i in range(2):
                block(i + 1, {"type": "tool_use", "id": "call-" + str(i), "name": "read_file", "input": {}},
                      [{"type": "input_json_delta", "partial_json": p} for p in
                       ('{"path":', f'"part{i}.txt"'+ '}')])
        elif phase == "tools-private-end":
            block(0, {"type": "redacted_thinking", "data": TERMINAL_PRIVATE})
        else:
            output = {
                "compact-private-end": COMPACT_SUMMARY,
                "steered-summary": COMPACT_SUMMARY,
                "stale-continue": "original-sample-session-continued",
            }.get(phase, "fixture-complete")
            block(0, {"type": "text", "text": ""}, [{"type": "text_delta", "text": output}])
        events += [{"type": "message_delta", "delta": {"stop_reason": "tool_use" if fresh else "end_turn"},
                    "usage": {"output_tokens": 3}}, {"type": "message_stop"}]
        payload = "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode()
        tail_gate = getattr(state, "switch_tail_gate", None)
        if phase == "portable" and not fresh and tail_gate is not None:
            # Delay only the terminal message_delta/message_stop events.
            # The native TUI must render the actual preceding SSE text.
            release, terminal_closed = tail_gate
            prefix = "".join("data: " + json.dumps(e) + "\n\n" for e in events[:-2]).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(prefix)
            self.wfile.flush()
            assert release.wait(45), "portable terminal event gate timed out"
            if not terminal_closed.is_set():
                self.wfile.write(payload[len(prefix):])
            return
        return self.body(payload, "text/event-stream")

    def responses_host(self, method, host):
        state = self.server
        state.traffic.append((method, host, self.path))
        assert self.headers.get("Authorization") == "Bearer " + (ROUTER_KEY if host == ROUTER else LEGACY_KEY)
        assert self.headers.get("x-api-key") is None and self.headers.get("anthropic-version") is None
        model = "anthropic/" + MODEL
        if method == "GET":
            assert self.path == ("/api/v1/models/user" if host == ROUTER else "/v1/models")
            offered = [model,ALT] if host == ROUTER else state.legacy_offered
            rows = [{"id": wire, "architecture":{"input_modalities":["text"], "output_modalities":["text"]},
                     "endpoints":["/api/v1/responses"], "supported_parameters":["tools"]} for wire in offered]
            return self.body(json.dumps({"data":rows}).encode(),"application/json")
        assert self.path == ("/api/v1/responses" if host == ROUTER else "/v1/responses")
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert req["model"] in (model, ALT, "legacy/" + model) and "messages" not in req
        state.routes.append((host,req["model"]))
        if state.phase == "router-resume":
            assert "router-visible-first" in json.dumps(req["input"])
        state.posts.append(host)
        answer = (f"router-switch-finished-{len(state.routes)}" if state.phase == "binding-switch-check"
                  else "router-visible-first")
        events = [{"type":"response.output_text.delta","delta":answer},
                  {"type":"response.completed","response":{}}]
        self.body("".join("data: "+json.dumps(e)+"\n\n" for e in events).encode(),"text/event-stream")

    def checked(self, method):
        try:
            self.serve(method)
        except (AssertionError, KeyError, ValueError, TypeError) as error:
            tb = error.__traceback__
            while tb.tb_next:
                tb = tb.tb_next
            self.server.errors.append((method, tb.tb_lineno))
            self.send_error(400, "unexpected wire record")

    def do_GET(self):
        self.checked("GET")

    def do_POST(self):
        self.checked("POST")


def settled_turn_tail(data, answer):
    # Streaming text can be visible before the final usage append. Both
    # complete rows must belong to this exact turn, not an earlier tool round.
    if not data.endswith(b"\n"):
        return False
    tail = data.splitlines()[-2:]
    if len(tail) != 2:
        return False
    message, usage = map(json.loads, tail)
    return (message.get("type") == "message" and message.get("role") == "assistant"
            and message.get("content") == answer and usage.get("type") == "token_usage")


def check_settled_turn_tail():
    message = b'{"type":"message","role":"assistant","content":"final"}\n'
    usage = b'{"type":"token_usage"}\n'
    pending = usage + message  # the previous round's usage is already there
    assert not settled_turn_tail(pending, "final")
    assert not settled_turn_tail(pending + usage[:-1], "final")
    assert not settled_turn_tail(pending + usage, "different turn")
    assert settled_turn_tail(pending + usage, "final")


def run_case(binary, root, server, switch_only=False, volatile=False):
    from login_picker import terminal, visible
    home, work = ((root / "volatile-home", root / "volatile-project") if volatile else
                  (root / "home", root / "project"))
    home.mkdir()
    work.mkdir()
    if volatile:
        # SQLite cannot open a directory as a DB, so startup uses its
        # in-memory fallback. A normal turn still works; an indexed destination
        # change cannot survive restart and must not be reported as saved.
        (home / ".sakana/sessions.db").mkdir(parents=True)
        server.posts.clear()
        server.traffic.clear()
        server.routes.clear()
    for i in range(2):
        (work / f"part{i}.txt").write_text(f"fixture-value-{i}")
    env = {"HOME": str(home), "TERM": "xterm-256color", "PATH": os.defpath,
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1", "ANTHROPIC_API_KEY": OFFICIAL_KEY,
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem")}
    env["XDG_CACHE_HOME"] = os.environ.get("OMS_TEST_WASM_CACHE", str(root / "wasm-cache"))

    def execute(e, args, ok=True):
        proc = subprocess.run([binary, "--json", *args], cwd=work, env=e, capture_output=True, timeout=60)
        assert (proc.returncode == 0) == ok, (proc.returncode, server.errors, server.posts)
        data = proc.stdout + proc.stderr
        for secret in [OFFICIAL_KEY, GATE_KEY, ROUTER_KEY, LEGACY_KEY, SIG, PRIVATE, TERMINAL_PRIVATE]:
            assert secret.encode() not in data
        return [json.loads(line) for line in proc.stdout.splitlines()] if ok else []

    def sid(events):
        return next(e["thread_id"] for e in events if e["type"] == "thread.started")

    server.phase = "portable"
    draft = "Continue on the original model."
    server.switch_steps = [SWITCH[0], (MODEL, draft, "continued-on-original", None)] if volatile else SWITCH
    server.switch_prefix, server.switch_step, server.switch_pending = [], 0, False
    source, destination = work / "switch-source.txt", work / "switch-output.txt"
    source.write_text("original-source-value")
    sessions = work / ".sakana/sessions"

    def logs():
        return [p for p in sessions.glob("*.jsonl") if not p.name.endswith(".events.jsonl")]

    def do_turn(submit, see, i, expected_log=None, release=None):
        _, prompt, output, _ = server.switch_steps[i]
        submit(prompt)
        deadline = time.monotonic() + 45
        try:
            see(output, timeout=deadline - time.monotonic())
        except AssertionError as err:
            raise AssertionError(f"{err}; mock routes={server.routes}, errors={server.errors}") from None
        assert not server.errors and server.switch_step == i + 1
        if release is not None:
            # The original display-only acceptance would return here. The
            # gate makes the incomplete transcript at that boundary observable.
            assert not settled_turn_tail(expected_log.read_bytes(), output)
            print("portable resume: displayed reply before committed assistant and usage", flush=True)
            release.set()
        # Keep the existing per-turn deadline; the display is not durability.
        while time.monotonic() < deadline:
            snapshots = [(p, data) for p in logs()
                         if settled_turn_tail(data := p.read_bytes(), output)]
            if snapshots:
                [snapshot] = snapshots
                assert expected_log is None or snapshot[0] == expected_log, (
                    "portable reply committed to a different transcript")
                return snapshot
            time.sleep(min(0.05, max(0, deadline - time.monotonic())))
        raise AssertionError("final assistant and committed usage missing before turn deadline")

    with terminal(binary, env, work, "--permission-mode", "workspace-write") as (send, see, paste, submit, screen):
        see("composer", matches=lambda o: visible(o, "Use /login") or visible(o, "Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("Anthropic API")
        # This row follows OpenRouter, without changing previous menu ordering.
        for _ in range(12):
            send(b"\x1b[B")
            time.sleep(.06)
        send(b"\r")
        see("Use the configured environment key")
        send(b"\r")
        see("Use /model to select a model.")
        submit("/model")
        see(MODEL)
        send(b"\x1b")  # exercise discovery; select by the exact provider/ID
        time.sleep(.25)
        state_path = home / ".sakana/state.json"

        def select_native(model):
            submit("/model anthropic/" + model)

            def saved(out):
                grid = see._mark_grid()
                grid.touched.clear()
                grid.feed(out)
                refusal = "This chat stays on its current Anthropic model."
                assert not (visible(out, refusal) or grid.visible_touched(refusal)), (
                    f"native /model refused {model} after {server.switch_step} settled turns")
                try:
                    state = json.loads(state_path.read_text())
                except (FileNotFoundError, json.JSONDecodeError):
                    return False
                return state.get("provider") == "builtin/anthropic" and state.get("model") == model

            see("persisted native model " + model, timeout=15, matches=saved)

        # Fresh chats can change models before their first prompt.
        select_native(MODEL)
        if not volatile:
            select_native(NATIVE_ALT)
            select_native(MODEL)
        assert not server.posts
        original_log, original_bytes = do_turn(submit, see, 0)
        source.write_text("independent source change")

        if volatile:
            saved = state_path.read_bytes()
            paste(draft)
            see(draft, timeout=10)
            send(b"\x13")
            submit("/model anthropic/" + NATIVE_ALT)

            def refused(out):
                assert json.loads(state_path.read_text())["model"] == MODEL, (
                    "model B incorrectly saved with an in-memory-only session index")
                message = "the session index is not persistently backed"
                grid = see._mark_grid()
                grid.touched.clear()
                grid.feed(out)
                return visible(out, message) or grid.visible_touched(message)

            see("refusal for non-persistent session index", timeout=15, matches=refused)
            assert saved == state_path.read_bytes() and original_log.read_bytes() == original_bytes
            assert server.routes == [(DIRECT, MODEL)] * 2 and not destination.exists()
            send(b"\x13")
            see(draft, timeout=10)
            send(b"\r")
            see(server.switch_steps[1][2], timeout=30)
            assert server.routes == [(DIRECT, MODEL)] * 3 and not server.errors
            assert draft.encode() in original_log.read_bytes()
            assert source.read_text() == "independent source change"
            return

        select_native(NATIVE_ALT)
        do_turn(submit, see, 1, expected_log=original_log)
        assert destination.read_text() == "created"
        destination.write_text("independent output change")

        select_native(MODEL)
        do_turn(submit, see, 2, expected_log=original_log)
        select_native(NATIVE_ALT)
        do_turn(submit, see, 3, expected_log=original_log)
        assert OFFICIAL_KEY.encode() not in screen
    assert server.routes == [(DIRECT, model) for model in (MODEL, MODEL, NATIVE_ALT, NATIVE_ALT, MODEL, NATIVE_ALT)]
    # A conflicting default for NEW chats cannot change this saved session.
    # Reset the fixture default separately for the remaining original cases.
    defaults = json.loads(state_path.read_text())
    assert defaults["model"] == NATIVE_ALT
    state_path.write_text(json.dumps(dict(defaults, model=MODEL)))
    release, terminal_closed = threading.Event(), threading.Event()
    server.switch_tail_gate = release, terminal_closed
    try:
        with terminal(binary, env, work, "resume", original_log.stem) as (_, see, _, submit, _):
            see(SWITCH[3][2], timeout=30)
            do_turn(submit, see, 4, expected_log=original_log, release=release)
    finally:
        terminal_closed.set()
        release.set()
        server.switch_tail_gate = None

    assert server.routes[-1] == (DIRECT, NATIVE_ALT) and len(server.routes) == 7
    assert all(host == DIRECT for _, host, _ in server.traffic)
    assert source.read_text() == "independent source change"
    assert destination.read_text() == "independent output change"
    assert original_log.read_bytes().startswith(original_bytes)
    # Preserve the original uniqueness gate and identify missing vs duplicate
    # synthetic reply markers without printing transcript contents.
    occurrences = [[p for p in logs() if turn[2].encode() in p.read_bytes()] for turn in SWITCH]
    assert all(paths == [original_log] for paths in occurrences), (
        "portable reply transcript match counts", [len(paths) for paths in occurrences])
    assert settled_turn_tail(original_log.read_bytes(), SWITCH[4][2]), (
        "resumed reply not committed before terminal teardown")
    records = [json.loads(line) for line in original_log.read_bytes().splitlines()]
    assert [row["tool_call_id"] for row in records if row.get("role") == "tool"] == ["read-sample", "write-sample"]
    # With no turns yet, verify the durable local index, not just global
    # preferences. Empty transcripts are intentionally hidden from resume;
    # separately prove a new startup uses B for its first prompt.
    state_path.write_text(json.dumps(dict(defaults, model=MODEL)))
    prior_logs = set(logs())
    mark = len(server.routes)
    server.switch_steps = [(NATIVE_ALT, "First prompt on B.", "pristine-choice-retained", None)]
    server.switch_prefix, server.switch_step, server.switch_pending = [], 0, False
    with terminal(binary, env, work) as (send, see, _, submit, _):
        see("Ask OMS", timeout=30)
        submit("/model")
        see(NATIVE_ALT, timeout=20)
        send(b"\x1b")
        time.sleep(.25)
        select_native(NATIVE_ALT)
        assert len(server.routes) == mark
        [pristine] = set(logs()) - prior_logs
        assert not any(json.loads(line).get("role") == "user" for line in pristine.read_bytes().splitlines())
        with sqlite3.connect(home / ".sakana/sessions.db") as db:
            row = db.execute("SELECT model, turns FROM sessions WHERE id=?", (pristine.stem,)).fetchone()
            assert row == (NATIVE_ALT, 0), "pristine model choice was not durably indexed"
    with terminal(binary, env, work) as (_, see, _, submit, _):
        see("Ask OMS", timeout=30)
        do_turn(submit, see, 0)
    assert server.routes[mark:] == [(DIRECT, NATIVE_ALT)] and not server.errors
    state_path.write_text(json.dumps(dict(defaults, model=MODEL)))
    if switch_only:
        return

    server.posts.clear()
    server.phase = "tools"
    events = execute(env, ["--effort", "adaptive", "exec", "Read both example files."])
    original = sid(events)
    assert server.posts == [DIRECT, DIRECT]
    usage = next(e["usage"] for e in events if e["type"] == "turn.completed")
    assert (usage["input_tokens"], usage["cached_input_tokens"], usage["output_tokens"]) == (12, 4, 6)
    server.phase = "resume"
    execute(env, ["exec", "--resume", original, "What did those files say?"])
    assert server.posts == [DIRECT] * 3

    def compact_context(archive):
        data = archive.read_bytes()
        assert all(secret.encode() not in data for secret in (PRIVATE, SIG, TERMINAL_PRIVATE))
        records = [json.loads(line) for line in data.splitlines()]
        usage = [row for row in records if row.get("type") == "token_usage"][-1]
        expected = COMPACT_INPUT + 2
        assert usage["context_tokens"] == expected
        assert usage["measurement"]["tokens"] == expected
        return records

    def completed_private_round():
        server.phase = "tools-private-end"
        mark = len(server.posts)
        rows = execute(env, ["--effort", "adaptive", "exec", "Read both files before completing privately."])
        assert server.posts[mark:] == [DIRECT, DIRECT]
        usage = next(e["usage"] for e in rows if e["type"] == "turn.completed")
        assert (usage["input_tokens"], usage["cached_input_tokens"], usage["output_tokens"]) == (
            2 * (COMPACT_INPUT + 2), 4, 6)
        started = next(e for e in rows if e["type"] == "thread.started")
        path = Path(started["transcript"])
        compact_context(path)
        assert b"empty_end" in path.read_bytes()
        return started["thread_id"], path

    closed, _ = completed_private_round()
    server.phase = "resume-private-end"
    before = len(server.posts)
    execute(env, ["exec", "--resume", closed, "Continue the verified closed exchange."])
    assert server.posts[before:] == [DIRECT]

    closed, archive = completed_private_round()
    def posts_since(mark):
        return [entry for entry in server.traffic[mark:] if entry[0] == "POST"]

    def appended_rows(path, offset):
        with path.open("rb") as log:
            log.seek(offset)
            return [json.loads(line) for line in log]

    def compact_result(see, label, committed, mark, errors):
        observed = {"record": False, "tui": False}

        def attempted(output):
            grid = see._mark_grid()
            grid.touched.clear()
            grid.feed(output)

            def on_screen(text):
                return visible(output, text) or grid.visible_touched(text)

            for refusal in ("Nothing to compact yet", "context is too small to compact"):
                assert not on_screen(refusal), f"/compact refused at the size gate: {refusal}"
            assert len(server.errors) == errors, f"mock rejected /compact: {server.errors[errors:]}"
            observed["tui"] = on_screen(label)
            try:
                observed["record"] = committed()
            except (FileNotFoundError, json.JSONDecodeError):
                observed["record"] = False
            return all(observed.values())

        try:
            see(f"{label} with matching new transcript record", timeout=45, matches=attempted)
        except AssertionError as error:
            assert all(secret not in str(error) for secret in (PRIVATE, SIG, TERMINAL_PRIVATE, OFFICIAL_KEY))
            raise AssertionError(f"{error}; observed {observed}; mock POSTs: {posts_since(mark)}") from None

    server.phase = "compact-private-end"
    before = len(server.posts)
    mark, errors = len(server.traffic), len(server.errors)
    with terminal(binary, env, work, "resume", closed) as (send, see, _, submit, _):
        see("composer", matches=lambda o: visible(o, "Ask OMS"))
        summary_start = archive.stat().st_size
        submit("/compact")

        def summaries():
            return [row["summary"] for row in appended_rows(archive, summary_start)
                    if row.get("type") == "compaction"]

        def durable_compaction():
            found = summaries()
            assert not found or found == [COMPACT_SUMMARY], "unexpected summary or duplicate compaction records"
            return bool(found)

        compact_result(see, "Compacted", durable_compaction, mark, errors)
    assert summaries() == [COMPACT_SUMMARY]
    assert server.posts[before:] == [DIRECT]
    assert posts_since(mark) == [("POST", DIRECT, "/v1/messages")]

    # Keep an actual settled context count on the session before abruptly
    # stopping the later signed continuation. Replay restores the gate count,
    # not the private thinking. This makes /compact reach the intended guard.
    server.phase = "compact-seed"
    before = len(server.posts)
    rows = execute(env, ["--effort", "adaptive", "exec", "Settle a turn before the interrupted tool round."])
    assert server.posts[before:] == [DIRECT]
    started = next(e for e in rows if e["type"] == "thread.started")
    interrupted, interrupted_archive = started["thread_id"], Path(started["transcript"])
    compact_context(interrupted_archive)

    server.phase = "interrupt"
    before = len(server.posts)
    with subprocess.Popen([binary, "--json", "--effort", "adaptive", "exec", "--resume",
                           interrupted, "Read both files again."],
                          cwd=work, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            assert server.parked.wait(45), "did not reach the private continuation"
        finally:
            child.kill()
            partial, _ = child.communicate(timeout=10)
            server.release.set()
    assert sid([json.loads(line) for line in partial.splitlines()]) == interrupted
    assert server.posts[before:] == [DIRECT, DIRECT]
    records = compact_context(interrupted_archive)
    assert {row["tool_call_id"] for row in records if row.get("role") == "tool"} == {"call-0", "call-1"}

    prior = len(server.posts)
    mark, errors = len(server.traffic), len(server.errors)
    server.phase = "text"

    def durable_refusal():
        for row in appended_rows(interrupted_archive, refusal_start):
            if row.get("type") == "turn_failed":
                message = row["message"]
                assert "compaction failed" in message and "private replay" in message, (
                    "compaction failed for an unexpected reason")
                return True
        return False

    # Match the archived tool batch's effort. A mode mismatch is a different
    # local error and does not demonstrate that missing private replay is safe.
    with terminal(binary, env, work, "--effort", "adaptive", "resume", interrupted) as (send, see, paste, submit, _):
        see("composer", matches=lambda o: visible(o, "Ask OMS"))
        # A refused model change must leave the original binding, archive
        # and unsent draft alone. Restore the stash through the real UI.
        draft = "unsent interrupted session draft"
        saved_state = state_path.read_bytes()
        saved_archive = interrupted_archive.read_bytes()
        paste(draft)
        see(draft, timeout=10)
        send(b"\x13")  # Ctrl+S: stash
        submit("/model anthropic/" + NATIVE_ALT)
        see("This chat stays on its current Anthropic model.", timeout=15)
        send(b"\x13")  # restore without submitting
        see(draft, timeout=10)
        assert state_path.read_bytes() == saved_state
        assert interrupted_archive.read_bytes() == saved_archive
        assert len(server.posts) == prior and not posts_since(mark)
        send(b"\x13")  # leave an empty composer for /compact
        refusal_start = interrupted_archive.stat().st_size
        submit("/compact")
        compact_result(see, "private replay", durable_refusal, mark, errors)
    assert not posts_since(mark) and len(server.posts) == prior
    result = subprocess.run([binary, "--json", "--effort", "adaptive", "exec", "--resume",
                             interrupted, "Continue the unfinished round."],
                            cwd=work, env=env, capture_output=True, timeout=60)
    assert result.returncode != 0 and len(server.posts) == prior and not posts_since(mark)
    assert b"private replay" in result.stdout + result.stderr
    for status in (401, 429, 307):
        server.phase = status
        prior = len(server.posts)
        execute(env, ["exec", "Reject safely"], False)
        assert len(server.posts) == prior + 1
    before = len(server.posts)
    execute(env, ["--model", "anthropic/retired", "exec", "No inference"], False)
    assert len(server.posts) == before

    cfg = root / "gateway-home"
    cfg.mkdir()
    def configure(base):
        (cfg / "providers.json").write_text(json.dumps({"providers": [
            {"builtin": "anthropic-gateway", "base_url": base}]}))
    configure(BASE)
    gw = dict(env, SAKANA_HOME=str(cfg), SAKANA_PROVIDER="anthropic-gateway")
    args = ["--model", MODEL, "exec", "Check gateway"]
    n = len(server.traffic)
    execute(gw, args, False)
    assert len(server.traffic) == n  # no official fallback
    gw.update(OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT=BASE, OMS_ANTHROPIC_GATEWAY_API_KEY=GATE_KEY)
    server.phase = "text"
    for tools in ("absent", None, False, "true"):
        server.gateway_tools = tools
        count = len(server.posts)
        execute(gw, args, False)
        assert len(server.posts) == count, "an unconfirmed gateway advertised client tools"
    server.gateway_tools = True
    execute(gw, args)
    assert server.posts[-1] == GATE
    n = len(server.traffic)
    configure(BASE.replace("tenant-a", "tenant-b"))
    execute(gw, args, False)
    assert len(server.traffic) == n
    # A bare vendor/model is an established literal OpenRouter wire ID
    # only when that router owns the destination. Adding a competing native
    # profile and switching defaults must never migrate either saved session.
    both = root / "provider-identity"
    both.mkdir()
    config = both / "providers.json"
    config.write_text(json.dumps({"providers":[{"builtin":"openrouter"}]}))
    router = dict(env, SAKANA_HOME=str(both), SAKANA_PROVIDER="openrouter", OPENROUTER_API_KEY=ROUTER_KEY)
    literal = "anthropic/" + MODEL
    count = len(server.posts)
    server.phase = "text"
    rid = sid(execute(router, ["--model", literal, "exec", "Router binding first"]))
    config.write_text(json.dumps({"providers":[{"builtin":"openrouter"},{"builtin":"anthropic"}]}))
    opposite = dict(router, SAKANA_PROVIDER="anthropic")
    server.phase = "router-resume"
    assert sid(execute(opposite, ["exec","--resume",rid,"Preserve the original gateway"])) == rid
    server.phase = "text"
    nid = sid(execute(router, ["--model", literal, "exec", "Explicit native selection"]))
    server.phase = "native-identity-resume"
    assert sid(execute(router, ["exec","--resume",nid,"Preserve the native binding"])) == nid
    server.phase = "text"
    execute(opposite, ["--model","openrouter/" + literal,"exec","Explicit gateway selection"])
    assert server.posts[count:] == [ROUTER, ROUTER, DIRECT, DIRECT, ROUTER]
    generic = {"id":"legacy","base_url":f"https://{LEGACY}/v1","reasoning_efforts":[],
               "env_keys":{"api_key":"FIXTURE_LEGACY_KEY"}}
    config.write_text(json.dumps({"providers":[generic]}))
    explicit = dict(env, SAKANA_HOME=str(both), SAKANA_PROVIDER="legacy", FIXTURE_LEGACY_KEY=LEGACY_KEY)
    count = len(server.posts)
    execute(explicit, ["--model",literal,"exec","No unrelated fallback"],False)
    assert len(server.posts) == count
    generic["model_override"] = {literal:{}}
    config.write_text(json.dumps({"providers":[generic]}))
    gid = sid(execute(explicit, ["--model",literal,"exec","Explicit legacy literal"]))
    assert server.posts[count:] == [LEGACY]
    # An explicitly qualified gateway still uses base resolution precedence:
    # exact suffix first, otherwise exact full legacy literal, otherwise the
    # deliberate provider/author/model qualification (no guessed prefix).
    full = "legacy/" + literal
    for case, declared, expected in [("full-only",[full],full),
                                     ("both",[full,literal],literal),("qualified",[],literal)]:
        sandbox = root / case
        sandbox.mkdir()
        server.legacy_offered = declared
        active = dict(explicit,SAKANA_HOME=str(sandbox))
        (sandbox / "providers.json").write_text(json.dumps({"providers":[dict(generic,
                                                      model_override={m:{} for m in declared})]}))
        before = len(server.routes)
        execute(active, ["--model",full,"exec","Keep the selected exact wire ID"])
        assert server.routes[before:] == [(LEGACY,expected)]

    # Restore one paid account with the other as the startup default. The
    # same ambiguous bare author must remain on the current session, not
    # cause an account switch. A fully qualified switch still works.
    server.legacy_offered = [literal, ALT]
    generic["model_override"] = {literal:{},ALT:{}}
    config.write_text(json.dumps({"providers":[{"builtin":"openrouter"},generic]}))
    baseline = len(server.routes)
    server.phase = "binding-switch-check"
    def change(send, see, submit, destination, wire, command):
        submit("/model " + command)
        def selected(_):
            path = both / "state.json"
            if not path.is_file():
                return False
            try:
                state = json.loads(path.read_text())
            except (FileNotFoundError, json.JSONDecodeError):
                return False
            return (state.get("provider"),state.get("model")) == (destination,wire)
        see("bound model selection",timeout=30,matches=selected)
        # The replay already paints router-visible-first. Wait for the new
        # server reply, not a repaint of the previous answer, before teardown.
        expected = f"router-switch-finished-{len(server.routes) + 1}"
        submit("Use the explicitly selected model.")
        see(expected,timeout=45)
    live = dict(router, FIXTURE_LEGACY_KEY=LEGACY_KEY)
    for sess, startup, expected_provider in [(rid,"legacy","builtin/openrouter"),(gid,"openrouter","legacy")]:
        with terminal(binary, dict(live,SAKANA_PROVIDER=startup), work, "resume",sess) as (send, see, _, submit, _):
            see("router-visible-first",timeout=45)
            change(send,see,submit,expected_provider,ALT,ALT)
            if sess == gid:
                change(send,see,submit,"builtin/openrouter",literal,"openrouter/" + literal)
    assert server.routes[baseline:] == [(ROUTER,ALT),(LEGACY,ALT),(ROUTER,literal)], server.routes[baseline:]
    for state_dir in (home / ".sakana", cfg, both):
        for path in state_dir.rglob("*"):
            if path.is_file():
                data = path.read_bytes()
                assert all(s.encode() not in data for s in (OFFICIAL_KEY, GATE_KEY, ROUTER_KEY, LEGACY_KEY, SIG, PRIVATE))
    assert not server.errors, server.errors


def steered_summary_case(binary, root, server):
    from login_picker import terminal
    home, work = root / "steered-home", root / "steered-project"
    home.mkdir()
    work.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [{"builtin": "anthropic"}]}))
    for i in range(2):
        (work / f"part{i}.txt").write_text(f"fixture-value-{i}")
    env = {"HOME": str(home), "SAKANA_HOME": str(home), "TERM": "xterm-256color",
           "PATH": os.defpath, "SAKANA_PROVIDER": "anthropic", "ANTHROPIC_API_KEY": OFFICIAL_KEY,
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1",
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "wasm-cache"))}
    server.phase = "tools-private-end"
    ready, release = server.steer_gate = threading.Event(), threading.Event()
    try:
        with terminal(binary, env, work, "--model", "anthropic/" + MODEL, "--effort", "adaptive") as (_, see, _, submit, _):
            see("Ask OMS")
            submit("Read the examples.")
            assert ready.wait(45), server.errors
            submit("Include both notes.")
            see("Current turn · unread", timeout=15)
            release.set()
            [log] = [p for p in (work / ".sakana/sessions").glob("*.jsonl") if not p.name.endswith(".events.jsonl")]
            see("settled steered read", timeout=45, matches=lambda _:
                b'"empty_end"' in (data := log.read_bytes()) and settled_turn_tail(data, ""))
            server.phase = "compact-seed"
            submit("Keep the later exchange.")
            see("settled later reply", timeout=30, matches=lambda _: settled_turn_tail(log.read_bytes(), "fixture-complete"))
            server.phase = "steered-summary"
            server.summary_attempts = 0
            submit("/compact")
            def committed(_):
                data = log.read_bytes()
                assert not server.errors, server.errors
                if data.endswith(b"\n"):
                    for row in map(json.loads, data.splitlines()):
                        assert row.get("type") != "turn_failed", row.get("message")
                        if row.get("type") == "compaction":
                            return row["summary"] == COMPACT_SUMMARY
                return False
            see("compaction after steering", timeout=30, matches=committed)
            assert server.summary_attempts == 2
    finally:
        release.set()
        server.steer_gate = None


def stale_index_case(binary, root, server):
    from login_picker import terminal, visible
    home, work = root / "stale-home", root / "stale-project"
    home.mkdir()
    work.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [{"builtin": "anthropic"}]}))
    for i in range(2):
        (work / f"part{i}.txt").write_text(f"fixture-value-{i}")
    env = {"HOME": str(home), "SAKANA_HOME": str(home), "TERM": "xterm-256color",
           "PATH": os.defpath, "SAKANA_PROVIDER": "anthropic", "ANTHROPIC_API_KEY": OFFICIAL_KEY,
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1",
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "wasm-cache"))}
    # All blocks are ordinary visible text/file IO, but their original order
    # cannot be represented by the portable projection.
    # Only the optional index hint is changed; do not fabricate a transcript.
    server.phase = "stale-seed"
    mark = len(server.routes)
    result = subprocess.run([binary, "--json", "--model", "anthropic/" + MODEL,
                             "exec", "Read the first sample."], cwd=work, env=env, capture_output=True, timeout=60)
    assert result.returncode == 0, (result.returncode, server.errors, server.routes[mark:])
    rows = [json.loads(line) for line in result.stdout.splitlines()]
    started = next(r for r in rows if r["type"] == "thread.started")
    session, archive = started["thread_id"], Path(started["transcript"])
    original = archive.read_bytes()
    assert server.routes[mark:] == [(DIRECT, MODEL)] * 2
    assert b"fixture-complete" in original and b"fixture-value-0" in original
    with sqlite3.connect(home / "sessions.db") as db:
        count, = db.execute("SELECT turns FROM sessions WHERE id=?", (session,)).fetchone()
        assert count > 0
        db.execute("UPDATE sessions SET turns=0 WHERE id=?", (session,))
    prefs = home / "state.json"
    def saved():
        return prefs.read_bytes() if prefs.exists() else None

    server.phase = "text"
    with terminal(binary, env, work, "resume", session) as (send, see, paste, submit, _):
        see("fixture-complete", timeout=30)
        submit("/model")
        see(NATIVE_ALT, timeout=20)  # B is really offered, not excluded at discovery
        send(b"\x1b")
        time.sleep(.25)
        before = saved()
        draft = "Keep the same sample session."
        paste(draft)
        see(draft, timeout=10)
        send(b"\x13")
        submit("/model anthropic/" + NATIVE_ALT)

        def refused(out):
            assert saved() == before, "stale zero-turn index bypassed the model-switch guard"
            msg = "This chat stays on its current Anthropic model."
            grid = see._mark_grid()
            grid.touched.clear()
            grid.feed(out)
            return visible(out, msg) or grid.visible_touched(msg)

        see("refusal using actual history, not stale zero-turn index", timeout=15, matches=refused)
        assert archive.read_bytes() == original and server.routes[mark:] == [(DIRECT, MODEL)] * 2
        send(b"\x13")
        see(draft, timeout=10)
        server.phase = "stale-continue"
        send(b"\r")
        see("original-sample-session-continued", timeout=45)
    assert draft.encode() in archive.read_bytes() and archive.read_bytes().startswith(original)
    assert server.routes[mark:] == [(DIRECT, MODEL)] * 3 and not server.errors


ROUTE_CASES = {
    "gateway": ("anthropic-gateway/" + MODEL, False),
    "responses": ("openrouter/anthropic/" + MODEL, False),
    "cold-model": ("anthropic/" + NATIVE_ALT, True),
    "cold-gateway": ("anthropic-gateway/" + MODEL, True),
}


def unsupported_route_case(binary, root, server, case):
    from login_picker import terminal, visible
    target, cold = ROUTE_CASES[case]
    home, work = root / ("route-home-" + case), root / ("route-project-" + case)
    home.mkdir()
    work.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers": [
        {"builtin": "anthropic"}, {"builtin": "anthropic-gateway", "base_url": BASE},
        {"builtin": "openrouter"}]}))
    env = {"HOME": str(home), "SAKANA_HOME": str(home), "TERM": "xterm-256color",
           "PATH": os.defpath, "SAKANA_PROVIDER": "anthropic", "ANTHROPIC_API_KEY": OFFICIAL_KEY,
           "OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT": BASE, "OMS_ANTHROPIC_GATEWAY_API_KEY": GATE_KEY,
           "OPENROUTER_API_KEY": ROUTER_KEY, "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
           "SSL_CERT_FILE": str(root / "ca.pem"),
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1",
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "wasm-cache"))}
    message = "This Anthropic conversation stays on its saved API configuration."
    draft = "Keep this draft on the original model."
    server.phase = "portable"
    server.switch_steps = [(MODEL, "Start this ordinary conversation.", "original-route-settled", None)]
    if not cold:
        server.switch_steps.append((MODEL, draft, "original-route-draft-kept", None))
    server.switch_steps.append((MODEL, "Continue on the saved route.", "original-route-restarted", None))
    server.switch_prefix, server.switch_step, server.switch_pending = [], 0, False
    start = len(server.routes)
    discovery_start = len(server.traffic)
    status = home / "state.json"
    sessions = work / ".sakana/sessions"

    def settled(needle):
        # A streamed line can arrive before its final transcript usage record.
        # Wait for committed completion so that it cannot appear mid-refusal.
        for log in sessions.glob("*.jsonl"):
            if log.name.endswith(".events.jsonl"):
                continue
            data = log.read_bytes()
            if needle.encode() not in data or not data.endswith(b"\n"):
                continue
            try:
                if json.loads(data.splitlines()[-1]).get("type") == "token_usage":
                    return log
            except json.JSONDecodeError:
                pass
        return None

    def prefs():
        return status.read_bytes() if status.exists() else None

    def binding(log):
        with sqlite3.connect(home / "sessions.db") as db:
            return db.execute("SELECT provider, model FROM sessions WHERE id=?", (log.stem,)).fetchone()

    def require_original(log, initial_binding, initial_prefs):
        assert binding(log) == initial_binding, f"{case}: selected unsupported session binding"
        assert prefs() == initial_prefs, f"{case}: selected unsupported default preference"

    with terminal(binary, env, work, "--model", "anthropic/" + MODEL) as (send, see, paste, submit, _):
        see("Ask OMS", timeout=30)

        def catalog_ready(_):
            # Populate the ordinary provider list before measuring the user
            # action. Any new remote destination request after this point fails.
            catalog = set(server.traffic[discovery_start:])
            return {("GET", GATE, "/tenant-a/v1/models"), ("GET", ROUTER, "/api/v1/models/user"),
                    ("GET", DIRECT, "/v1/models")} <= catalog

        see("three configured model catalogs", timeout=30, matches=catalog_ready)
        submit("/model anthropic/" + MODEL)
        see("explicit saved default A", timeout=10,
            matches=lambda _: prefs() is not None and json.loads(prefs()).get("model") == MODEL)
        submit(server.switch_steps[0][1])
        see(server.switch_steps[0][2], timeout=45)
        assert server.routes[start:] == [(DIRECT, MODEL)] and not server.errors
        see("settled original transcript", timeout=15, matches=lambda _: settled("original-route-settled"))
        log = settled("original-route-settled")
        saved_binding, saved_prefs = binding(log), prefs()
        saved_archive = log.read_bytes()
        assert saved_binding[0] and saved_binding[1] == MODEL
        if not cold:
            paste(draft)
            see(draft, timeout=10)
            send(b"\x13")
            mark = len(server.traffic)
            submit("/model " + target)

            def refused(output):
                require_original(log, saved_binding, saved_prefs)
                grid = see._mark_grid()
                grid.touched.clear()
                grid.feed(output)
                return visible(output, message) or grid.visible_touched(message)

            see("refusal of " + target, timeout=15, matches=refused)
            assert not server.traffic[mark:], f"{case}: request made during refusal"
            assert log.read_bytes() == saved_archive
            send(b"\x13")
            see(draft, timeout=10)
            send(b"\r")
            see("original-route-draft-kept", timeout=45)
            see("committed draft continuation", timeout=15,
                matches=lambda _: settled("original-route-draft-kept") == log)
    if cold:
        mark = len(server.traffic)
        with terminal(binary, env, work, "--model", target, "resume", log.stem) as (_, see, _, _, _):
            def rejected(output):
                require_original(log, saved_binding, saved_prefs)
                return visible(output, message)

            see("refusal of explicit cold model " + target, timeout=15, matches=rejected)
        assert not server.traffic[mark:], f"{case}: request made before explicit resume refusal"
        assert log.read_bytes() == saved_archive

    previous = "original-route-settled" if cold else "original-route-draft-kept"
    with terminal(binary, env, work, "--model", "anthropic/" + MODEL, "resume", log.stem) as (_, see, _, submit, _):
        see(previous, timeout=30)
        submit("Continue on the saved route.")
        see("original-route-restarted", timeout=45)
        see("committed resumed continuation", timeout=15,
            matches=lambda _: settled("original-route-restarted") == log)
    require_original(log, saved_binding, saved_prefs)
    assert log.read_bytes().startswith(saved_archive)
    assert b"original-route-restarted" in log.read_bytes()
    assert server.routes[start:] == [(DIRECT, MODEL)] * len(server.switch_steps) and not server.errors


def core_refresh(binary, root, server):
    home = root / "core-home"
    home.mkdir()
    (home / "providers.json").write_text(json.dumps({"providers":[{"builtin":"anthropic-gateway","base_url":BASE}]}))
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(home), "SAKANA_PROVIDER":"anthropic-gateway",
           "OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT":BASE,"OMS_ANTHROPIC_GATEWAY_API_KEY":GATE_KEY,
           "OMS_NATIVE_CORE_REFRESH_FIXTURE":"1","SSL_CERT_FILE":str(root / "ca.pem"),
           "HTTPS_PROXY":f"http://127.0.0.1:{server.server_port}"}
    server.phase = "refresh"
    server.refresh_gets = 0
    server.concurrent_denial = threading.Event()
    result = subprocess.run([binary, "anthropic_observed_catalog_denial_revokes_inference", "--nocapture"],
                            env=env,capture_output=True,timeout=30)
    assert result.returncode == 0 and b"1 passed" in result.stdout, (result.returncode, server.traffic, result.stderr[-600:])
    assert [method for method, _, _ in server.traffic] == ["GET","POST","GET","GET","GET","GET","POST"]
    assert server.posts == [GATE, GATE] and not server.errors


if __name__ == "__main__":
    check_settled_turn_tail()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as server:
            server.hosts, server.model_api = {DIRECT, GATE, ROUTER, LEGACY}, Claude
            server.tls = ephemeral_tls(root, server.hosts)
            server.errors, server.posts, server.traffic, server.routes = [], [], [], []
            server.legacy_offered = ["anthropic/" + MODEL, ALT]
            server.phase = "text"
            server.gateway_tools = True
            server.parked, server.release = threading.Event(), threading.Event()
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                if sys.argv[1] == "--core-refresh":
                    core_refresh(os.path.abspath(sys.argv[2]), root, server)
                elif sys.argv[1] == "--unsupported-route":
                    cases = sys.argv[3:] or ROUTE_CASES
                    for case in cases:
                        unsupported_route_case(os.path.abspath(sys.argv[2]), root, server, case)
                elif sys.argv[1] == "--steered-summary":
                    steered_summary_case(os.path.abspath(sys.argv[2]), root, server)
                elif sys.argv[1] == "--stale-index":
                    stale_index_case(os.path.abspath(sys.argv[2]), root, server)
                elif sys.argv[1] == "--volatile-index":
                    run_case(os.path.abspath(sys.argv[2]), root, server, volatile=True)
                elif sys.argv[1] == "--portable-switch":
                    run_case(os.path.abspath(sys.argv[2]), root, server, switch_only=True)
                else:
                    run_case(os.path.abspath(sys.argv[1]), root, server)
                    run_case(os.path.abspath(sys.argv[1]), root, server, volatile=True)
                    steered_summary_case(os.path.abspath(sys.argv[1]), root, server)
                    stale_index_case(os.path.abspath(sys.argv[1]), root, server)
                    for case in ROUTE_CASES:
                        unsupported_route_case(os.path.abspath(sys.argv[1]), root, server, case)
            finally:
                server.release.set()
                server.shutdown()
