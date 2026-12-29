"""Escape while arguments are streaming; inspect the live and resumed requests."""
import json
from pathlib import Path
import signal
import sys

from fullscreen import Responses, caret_has, fixture, has, suite_timeout, terminal, user_prompts

CUT, LIVE, REOPEN = "cut-this-turn", "continue-live", "continue-after-reopen"
VISIBLE = "Visible before Escape."
PARTIAL, ORPHAN = "partial-read-id", "orphan-reasoning-id"
DONE = ["finished-left", "finished-right"]
ARGS = json.dumps({"path": "not-read.txt"})
ASSOCIATED = dict(type="reasoning", id="reason-before-completed-calls", summary=[],
                  encrypted_content="synthetic-test-only", status="completed")
WEB_REASON = dict(type="reasoning", id="reason-before-hosted-search", summary=[],
                  encrypted_content="synthetic-hosted", status="completed")
WEB = dict(type="web_search_call", id="completed-hosted-search", status="completed",
           action=dict(type="search", query="local fixture"))
PARALLEL_PARTIAL = "unfinished-parallel-sibling"
CALLS = [dict(type="function_call", id="item-" + call_id, call_id=call_id,
              namespace="sakana", name="read_file", arguments=ARGS, status="completed")
         for call_id in DONE]


class Interrupted(Responses):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompts = list(user_prompts(request))
        self.server.requests.put(request)
        if prompts[-1] not in (CUT, LIVE, REOPEN):
            return self.send_error(400)
        if prompts[-1] != CUT and not clean_replay(request):
            return self.send_error(400, "incomplete Responses history")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(kind, **fields):
            event = json.dumps(dict(type=kind, **fields))
            self.wfile.write(f"data: {event}\n\n".encode())
            self.wfile.flush()

        if prompts[-1] == CUT:
            send("response.output_item.done", output_index=0, item=WEB_REASON)
            send("response.output_item.done", output_index=1, item=WEB)
            send("response.output_item.done", output_index=2, item=ASSOCIATED)
            # The first local parallel call started but a later sibling finished first.
            send("response.output_item.added", output_index=3,
                 item=dict(type="function_call", name="read_file", call_id=PARALLEL_PARTIAL))
            send("response.function_call_arguments.delta", output_index=3, delta='{"path":')
            for i, call in enumerate(CALLS, 4):
                send("response.output_item.done", output_index=i, item=call)
            send("response.output_item.done", output_index=7,
                 item=dict(type="reasoning", id=ORPHAN, summary=[], status="completed",
                           encrypted_content="unrelated-test-only"))
            send("response.output_item.added", output_index=8,
                 item=dict(type="function_call", name="read_file", call_id=PARTIAL, arguments=""))
            send("response.function_call_arguments.delta", output_index=8, delta='{"path":')
            # A late visible delta at index 6 proves the partial arguments arrived.
            send("response.output_text.delta", output_index=6, delta=VISIBLE)
            self.server.release_tail.wait(90)  # no terminal event before Escape
        else:
            send("response.output_text.delta", delta="accepted-" + prompts[-1])
            send("response.completed", response=dict(usage=dict(input_tokens=8, output_tokens=2,
                                                                total_tokens=10)))


def clean_replay(req):
    items = req["input"]
    try:
        start = items.index(WEB_REASON)
    except ValueError:
        return False
    expected = [WEB_REASON, WEB, ASSOCIATED, *CALLS, {"role": "assistant", "content": VISIBLE}]
    outputs = [i for i in items if i.get("type") == "function_call_output"]
    return (items[start:start+len(expected)] == expected
            and [i for i in items if i.get("type") in ("reasoning", "web_search_call", "function_call")]
            == [WEB_REASON, WEB, ASSOCIATED, *CALLS]
            and items[start+len(expected):start+len(expected)+len(outputs)] == outputs
            and sorted((i.get("call_id"), i.get("output")) for i in outputs)
            == [(call_id, "tool call aborted") for call_id in DONE])


def exercise(binary):
    with fixture(handler=Interrupted) as (server, work, env):
        cfg = Path(env["SAKANA_HOME"]) / "config.toml"
        cfg.write_text("[runtime.client]\nweb_search = true\n")
        mode = ("--permission-mode", "read-only")

        def idle(ui, marker):
            ui.wait(lambda s: s["type"] == "alternate" and has(s, marker)
                    and caret_has("Ask OMS")(s) and has(s, "enter send"), "idle: " + marker)

        def submit(ui, prompt):
            ui.paste(prompt)
            ui.wait(caret_has(prompt), "composer: " + prompt)
            ui.key(b"\r")
            req = server.requests.get(timeout=10)
            assert req["model"] == "local" and list(user_prompts(req))[-1] == prompt
            return req

        def verify(ui, prompt, expected_prompts):
            req = submit(ui, prompt)
            items = req["input"]
            assert list(user_prompts(req)) == expected_prompts
            assert clean_replay(req), ("provider rejected interrupted history", [
                i for i in items if i.get("role") == "assistant" or i.get("type")])
            idle(ui, "accepted-" + prompt)
            return req

        with terminal(binary, work, env, 110, 32, mode, None) as ui:
            idle(ui, "read-only")
            first = submit(ui, CUT)
            assert any(t.get("type") == "web_search" for t in first["tools"])
            assert any(t.get("type") == "function" for t in first["tools"])
            ui.wait(lambda s: has(s, VISIBLE), "partial call was streamed")
            ui.key(b"\x1b")
            idle(ui, "Interrupted")
            verify(ui, LIVE, [CUT, LIVE])
            ui.quit()

        [log] = (work / ".sakana" / "sessions").glob("*.jsonl")
        msgs = [r for r in map(json.loads, log.read_text().splitlines()) if r.get("type") == "message"]
        [cut] = [m for m in msgs if m.get("role") == "assistant" and m.get("content") == VISIBLE]
        assert [c["id"] for c in cut["tool_calls"]] == DONE, cut
        assert cut["response_items"] == [WEB_REASON, WEB, ASSOCIATED, *CALLS, {"role": "assistant", "content": VISIBLE}]
        assert all(value not in json.dumps(msgs) for value in (PARTIAL, PARALLEL_PARTIAL, ORPHAN))
        assert sorted(m["tool_call_id"] for m in msgs if m.get("role") == "tool") == DONE
        with terminal(binary, work, env, 110, 32, ("resume", log.stem, *mode), None) as ui:
            idle(ui, "accepted-" + LIVE)
            req = verify(ui, REOPEN, [CUT, LIVE, REOPEN])
            assert {"role": "assistant", "content": "accepted-" + LIVE} in req["input"]
            ui.quit()
        assert server.requests.empty(), "unexpected extra model request"


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, suite_timeout)
    signal.alarm(120)
    exercise(str(Path(sys.argv[1]).resolve()))
    print("PASS: real Escape preserved visible text in live and resumed Responses requests")
