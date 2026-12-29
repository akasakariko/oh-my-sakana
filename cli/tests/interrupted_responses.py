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
            send("response.output_item.done", output_index=0,
                 item=dict(type="reasoning", id=ORPHAN, summary=[]))
            for i, call_id in enumerate(DONE, 1):
                send("response.output_item.done", output_index=i,
                     item=dict(type="function_call", name="read_file", call_id=call_id, arguments=ARGS))
            send("response.output_item.added", output_index=4,
                 item=dict(type="function_call", name="read_file", call_id=PARTIAL, arguments=""))
            send("response.function_call_arguments.delta", output_index=4, delta='{"path":')
            # Observing this later delta on the screen proves the prior events were ingested.
            send("response.output_text.delta", output_index=3, delta=VISIBLE)
            self.server.release_tail.wait(90)  # no terminal event before Escape
        else:
            send("response.output_text.delta", delta="accepted-" + prompts[-1])
            send("response.completed", response=dict(usage=dict(input_tokens=8, output_tokens=2,
                                                                total_tokens=10)))


def clean_replay(req):
    items = req["input"]
    calls = [i for i in items if i.get("type") == "function_call"]
    outputs = [i for i in items if i.get("type") == "function_call_output"]
    return ({"role": "assistant", "content": VISIBLE} in items
            and [i.get("call_id") for i in calls] == DONE
            and all(i.get("arguments") == ARGS and i.get("name") == "read_file" for i in calls)
            and sorted((i.get("call_id"), i.get("output")) for i in outputs)
            == [(call_id, "tool call aborted") for call_id in DONE]
            and not any(i.get("type") == "reasoning" for i in items))


def exercise(binary):
    with fixture(handler=Interrupted) as (server, work, env):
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
            submit(ui, CUT)
            ui.wait(lambda s: has(s, VISIBLE), "partial call was streamed")
            ui.key(b"\x1b")
            idle(ui, "Interrupted")
            verify(ui, LIVE, [CUT, LIVE])
            ui.quit()

        [log] = (work / ".sakana" / "sessions").glob("*.jsonl")
        msgs = [r for r in map(json.loads, log.read_text().splitlines()) if r.get("type") == "message"]
        [cut] = [m for m in msgs if m.get("role") == "assistant" and m.get("content") == VISIBLE]
        assert [c["id"] for c in cut["tool_calls"]] == DONE, cut
        assert PARTIAL not in json.dumps(msgs) and ORPHAN not in json.dumps(msgs)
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
