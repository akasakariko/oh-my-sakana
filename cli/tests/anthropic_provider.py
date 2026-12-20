"""Production OMS against synthetic HTTPS Messages endpoints. Never forwards traffic."""
import http.server
import json
import os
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
            if host == DIRECT and state.phase in ("text", "model-switch-continued"):
                rows.append(dict(current, id=NATIVE_ALT, display_name="Native alternate fixture"))
            return self.body(json.dumps({"data": rows, "has_more": False}).encode(), "application/json")
        assert self.path == base + "/messages"
        payload = self.rfile.read(int(self.headers["Content-Length"]))
        req = json.loads(payload)
        assert req["model"] == MODEL and req["stream"] and req["max_tokens"] == 4096
        assert {"responses", "input", "reasoning", "metadata", "previous_response_id"}.isdisjoint(req)
        if state.phase == "compact-private-end":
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
        fresh = signed_round and not results
        if signed_round:
            assert req.get("thinking") == {"type": "adaptive"}
        if phase in ("native-identity-resume", "model-switch-continued"):
            assert any(b.get("text") == "fixture-complete" for b in blocks)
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
        if fresh:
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
                "model-switch-continued": "fixture-original-chat-continued",
            }.get(phase, "fixture-complete")
            block(0, {"type": "text", "text": ""}, [{"type": "text_delta", "text": output}])
        events += [{"type": "message_delta", "delta": {"stop_reason": "tool_use" if fresh else "end_turn"},
                    "usage": {"output_tokens": 3}}, {"type": "message_stop"}]
        return self.body("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(),
                         "text/event-stream")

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
        events = [{"type":"response.output_text.delta","delta":"router-visible-first"},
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


def run_case(binary, root, server):
    from login_picker import terminal, visible
    home, work = root / "home", root / "project"
    home.mkdir()
    work.mkdir()
    for i in range(2):
        (work / f"part{i}.txt").write_text(f"fixture-value-{i}")
    env = {"HOME": str(home), "TERM": "xterm-256color", "PATH": os.defpath,
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1", "ANTHROPIC_API_KEY": OFFICIAL_KEY,
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem")}
    env["XDG_CACHE_HOME"] = str(root / "wasm-cache")

    def execute(e, args, ok=True):
        proc = subprocess.run([binary, "--json", *args], cwd=work, env=e, capture_output=True, timeout=60)
        assert (proc.returncode == 0) == ok, (proc.returncode, server.errors, server.posts)
        data = proc.stdout + proc.stderr
        for secret in [OFFICIAL_KEY, GATE_KEY, ROUTER_KEY, LEGACY_KEY, SIG, PRIVATE, TERMINAL_PRIVATE]:
            assert secret.encode() not in data
        return [json.loads(line) for line in proc.stdout.splitlines()] if ok else []

    def sid(events):
        return next(e["thread_id"] for e in events if e["type"] == "thread.started")

    with terminal(binary, env, work) as (send, see, _, submit, screen):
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

            def saved(_):
                try:
                    state = json.loads(state_path.read_text())
                except (FileNotFoundError, json.JSONDecodeError):
                    return False
                return state.get("provider") == "builtin/anthropic" and state.get("model") == model

            see("persisted native model " + model, timeout=15, matches=saved)

        # Fresh chats can change models before their first prompt.
        select_native(MODEL)
        select_native(NATIVE_ALT)
        select_native(MODEL)
        assert not server.posts
        submit("Give me a greeting.")
        see("fixture-complete")
        assert OFFICIAL_KEY.encode() not in screen

        # Even an ordinary visible conversation follows the documented native
        # UI restriction. Keep its selection, defaults and live history intact.
        before = state_path.read_bytes()
        submit("/model anthropic/" + NATIVE_ALT)
        see("This chat stays on its current Anthropic model.", timeout=10)
        assert state_path.read_bytes() == before and server.posts == [DIRECT]
        server.phase = "model-switch-continued"
        submit("Continue in this chat.")
        see("fixture-original-chat-continued", timeout=30)
    assert server.posts == [DIRECT, DIRECT]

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
    with terminal(binary, env, work, "--effort", "adaptive", "resume", interrupted) as (send, see, _, submit, _):
        see("composer", matches=lambda o: visible(o, "Ask OMS"))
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
        submit("Use the explicitly selected model.")
        see("router-visible-first",timeout=45)
    live = dict(router, FIXTURE_LEGACY_KEY=LEGACY_KEY)
    for sess, startup, expected_provider in [(rid,"legacy","builtin/openrouter"),(gid,"openrouter","legacy")]:
        with terminal(binary, dict(live,SAKANA_PROVIDER=startup), work, "resume",sess) as (send, see, _, submit, _):
            see("router-visible-first",timeout=45)
            change(send,see,submit,expected_provider,ALT,ALT)
            if sess == gid:
                change(send,see,submit,"builtin/openrouter",literal,"openrouter/" + literal)
    assert server.routes[baseline:] == [(ROUTER,ALT),(LEGACY,ALT),(ROUTER,literal)]
    for state_dir in (home / ".sakana", cfg, both):
        for path in state_dir.rglob("*"):
            if path.is_file():
                data = path.read_bytes()
                assert all(s.encode() not in data for s in (OFFICIAL_KEY, GATE_KEY, ROUTER_KEY, LEGACY_KEY, SIG, PRIVATE))
    assert not server.errors, server.errors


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
                else:
                    run_case(os.path.abspath(sys.argv[1]), root, server)
            finally:
                server.release.set()
                server.shutdown()
