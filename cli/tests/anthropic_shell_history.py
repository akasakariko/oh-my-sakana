"""Native Messages loopback: settled shell output is history, not a build receipt."""
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

sys.dont_write_bytecode = True
from anthropic_provider import DIRECT, MODEL, NATIVE_ALT, OFFICIAL_KEY, ROW, Claude
from login_picker import _AltGrid, terminal, visible
from provider_presets import Loopback, ephemeral_tls

RUNS = {"good": 0, "bad": 7}
CONTINUE = {"continue on second": NATIVE_ALT, "continue on first": MODEL, "resume second": NATIVE_ALT}


class ShellHistory(Claude):
    def serve(self, method):
        assert self.headers["Host"].removesuffix(":443") == DIRECT
        assert self.headers["x-api-key"] == OFFICIAL_KEY
        if method == "GET":
            assert self.path.split("?")[0] == "/v1/models"
            return self.body(json.dumps({"data": [ROW, dict(ROW, id=NATIVE_ALT)], "has_more": False}).encode(),
                             "application/json")
        assert self.path == "/v1/messages"
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        blocks = [block for msg in req["messages"] for block in msg["content"]]
        asked = [b["text"] for b in blocks if b["type"] == "text" and b["text"] in RUNS.keys() | CONTINUE.keys()]
        prompt = asked[-1]
        results = {b["tool_use_id"]: b for b in blocks if b["type"] == "tool_result"}
        expected_count = {"good": 0, "bad": 1}.get(prompt, 2)
        self.server.posts.append((req["model"], prompt, len(results)))
        if prompt in CONTINUE:
            assert req["model"] == CONTINUE[prompt]
            assert len(results) == 2
            for name, code in RUNS.items():
                result = results[name]
                raw = self.server.original[name]
                if prompt == "continue on second":
                    note, diagnostic = result["content"]
                    assert note["type"] == "text" and f"status: {code}." in note["text"]
                    assert "does not verify build/test success" in note["text"]
                    assert diagnostic == {"type": "text", "text": raw}
                else:
                    assert result["content"] == raw
                assert result.get("is_error", False) == (code != 0)
        else:
            assert req["model"] == MODEL
            assert any(tool["name"] == "bash" for tool in req["tools"])
            assert len(results) in (expected_count, expected_count + 1)
        initial_run = prompt in RUNS and prompt not in results
        events = [{"type": "message_start", "message": {"type": "message",
                   "id": f"shell-history-{len(self.server.posts)}", "role": "assistant",
                   "content": [], "usage": {"input_tokens": 64}}}]
        if initial_run:
            code = RUNS[prompt]
            command = f"printf '%s\n' {prompt} >> runs.txt; printf '%s\n' diagnostic-{prompt}; exit {code}"
            block = {"type": "tool_use", "id": prompt, "name": "bash", "input": {}}
            delta = {"type": "input_json_delta", "partial_json": json.dumps({"command": command})}
        else:
            if prompt in RUNS:
                result = results[prompt]
                raw = result["content"]
                assert isinstance(raw, str) and "diagnostic-" + prompt in raw
                assert result.get("is_error", False) == (RUNS[prompt] != 0)
                self.server.original[prompt] = raw
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "observed-" + prompt.replace(" ", "-")}
        events.extend([{"type": "content_block_start", "index": 0, "content_block": block},
                       {"type": "content_block_delta", "index": 0, "delta": delta},
                       {"type": "content_block_stop", "index": 0},
                       {"type": "message_delta", "delta": {"stop_reason": "tool_use" if initial_run else "end_turn"},
                        "usage": {"output_tokens": 7}},
                       {"type": "message_stop"}])
        return self.body("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(),
                         "text/event-stream")


def run(binary, root, server):
    home, work = root / "home", root / "workspace"
    home.mkdir()
    work.mkdir()
    env = {"HOME": str(home), "TERM": "xterm-256color", "PATH": os.defpath,
           "SAKANA_BASE_URL": f"http://127.0.0.1:{server.server_port}/unused/v1",
           "ANTHROPIC_API_KEY": OFFICIAL_KEY, "SSL_CERT_FILE": str(root / "ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "cache"))}
    state_path = home / ".sakana/state.json"

    def model():
        try:
            return json.loads(state_path.read_text())["model"]
        except (FileNotFoundError, json.JSONDecodeError, KeyError):
            return None

    def select(submit, see, target):
        submit("/model anthropic/" + target)
        see("selected " + target, timeout=20, matches=lambda _: model() == target)

    def turn(submit, see, prompt):
        submit(prompt)
        try:
            see("observed-" + prompt.replace(" ", "-"), timeout=55)
        except AssertionError as exc:
            # This fixture owns its temp workspace and uses only synthetic
            # files, commands and responses. Distinguish setup refusals from
            # an actual post-shell model-switch regression.
            outcomes = []
            for log in (work / ".sakana/sessions").glob("*.jsonl"):
                for line in log.read_text().splitlines():
                    row = json.loads(line)
                    if row.get("role") == "tool":
                        outcomes.append((row.get("exit_code"), row.get("content", "")[:300]))
            raise AssertionError((str(exc), server.posts, server.errors, outcomes)) from exc
        assert not server.errors, server.errors

    opts = ("--permission-mode", "workspace-write")
    with terminal(binary, env, work, *opts) as (send, see, _, submit, _):
        see("composer", matches=lambda o: visible(o, "Use /login") or visible(o, "Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B")
        time.sleep(.1)
        send(b"\r")
        see("Anthropic API")
        for _ in range(12):
            send(b"\x1b[B")
            time.sleep(.06)
        send(b"\r")
        see("Use the configured environment key")
        send(b"\r")
        see("Use /model to select a model.")
        select(submit, see, NATIVE_ALT)
        select(submit, see, MODEL)
        turn(submit, see, "good")
        turn(submit, see, "bad")
        select(submit, see, NATIVE_ALT)
        turn(submit, see, "continue on second")
        select(submit, see, MODEL)
        turn(submit, see, "continue on first")
        select(submit, see, NATIVE_ALT)

    logs = [p for p in (work / ".sakana/sessions").glob("*.jsonl")
            if b"observed-continue-on-first" in p.read_bytes()]
    [session] = logs
    before = len(server.posts)
    with terminal(binary, env, work, *opts, "resume", session.stem) as (_, see, _, submit, stream):
        see("observed-continue-on-first")
        turn(submit, see, "resume second")
        submit("/model anthropic/" + MODEL)
        before_enter = see._mark_grid()
        try:
            see("the history is not a closed public text or supported tool exchange")
        except AssertionError as exc:
            # This exact resumed PTY uses only synthetic prompts and data.
            # Observe the existing interaction; don't wait longer or send
            # the command again. Distinguish busy/refused/switched and a
            # frame matcher miss; don't dump inputs, raw wire or credentials.
            after = _AltGrid()
            after.feed(bytes(stream))
            def status_rows(grid):
                return [text[:220] for row in sorted(grid.rows)
                        if (text := grid.row_bytes(row).decode(errors="replace").strip())
                        and text.startswith(("· ", "Working", "Finished", "Interrupted", "› ",
                                             "Error", "Failed", "Thinking", "Busy"))]
            details = {"before_enter": status_rows(before_enter), "after_timeout": status_rows(after),
                       "alternate": after.active, "saved_model": model(),
                       "fixture_requests_before": before, "fixture_requests_now": len(server.posts),
                       "fixture_error_count": len(server.errors)}
            raise AssertionError(("expected closed-history refusal", str(exc), details)) from exc
        assert model() == NATIVE_ALT
    assert len(server.posts) == before + 1
    assert [p[0] for p in server.posts] == [MODEL] * 4 + [NATIVE_ALT, MODEL, NATIVE_ALT]
    assert (work / "runs.txt").read_text() == "good\nbad\n"
    rows = [json.loads(line) for line in session.read_text().splitlines()]
    results = [row for row in rows if row.get("role") == "tool"]
    assert {row["tool_call_id"]: row["content"] for row in results} == server.original
    assert len(results) == 2 and all("historical_shell_return" not in row for row in results)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as server:
        root = Path(tmp)
        server.hosts, server.model_api = {DIRECT}, ShellHistory
        server.tls = ephemeral_tls(root, server.hosts)
        server.errors, server.posts, server.original = [], [], {}
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(os.path.abspath(sys.argv[1]), root, server)
        finally:
            server.shutdown()
