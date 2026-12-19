"""Review real planning turns on a loopback OpenCode Go fixture. No live inference."""
import http.server
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
from unittest.mock import patch

from login_picker import terminal, visible
from provider_presets import Loopback, ModelAPI, SERVICES, ephemeral_tls

MODEL = "deepseek-v4.1-flash"
BODY = "1. Adjust the example heading.\n\nMakefile:\n\t@echo harmless-fixture\n\n2. Check the heading in the fixture."
TAGGED = "<proposed_plan>\n" + BODY + "\n</proposed_plan>"
PICKER = "Implement this plan?"


def respond(handler):
    if not handler.fixture(3):
        return
    payload = json.loads(handler.rfile.read(int(handler.headers["Content-Length"])))
    assert payload["model"] == MODEL
    handler.server.requests.append((handler.headers["x-opencode-session"], payload))
    answer = handler.server.answers.pop(0)
    if isinstance(answer, tuple):
        gate, answer = answer
        if not gate.wait(60):
            raise RuntimeError("live progress fixture did not advance")
    if isinstance(answer, dict):
        assert any(t.get("name") == "update_tasks" for t in payload["tools"])
        call = {"type": "function_call", "call_id": answer["id"], "name": "update_tasks",
                "arguments": json.dumps({"steps": answer["steps"]})}
        events = [{"type": "response.output_item.done", "output_index": 0, "item": call}]
    else:
        events = [{"type": "response.output_text.delta", "delta": chunk}
                  for chunk in (answer[:9], answer[9:])]
        events.append({"type": "response.output_item.done", "output_index": 0, "item": {
            "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": answer}]}})
    events.append({"type": "response.completed",
                   "response": {"usage": {"input_tokens": 12, "output_tokens": 6}}})
    handler.body("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode(),
                 "text/event-stream")


def run(binary, root, fixture, fresh, baseline):
    work = root / ("fresh" if fresh else "same")
    cfg = work / "config"
    cfg.mkdir(parents=True)
    (cfg / "providers.json").write_text(json.dumps({"providers": [{"builtin": "opencode-go"}]}))
    env = {"HOME": str(work), "PATH": os.defpath, "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "SSL_CERT_FILE": str(root / "ca.pem"), "SAKANA_HOME": str(cfg),
           "OPENCODE_API_KEY": "fixture-only", "HTTPS_PROXY": f"http://127.0.0.1:{fixture.server_port}"}
    if cache := os.environ.get("OMS_TEST_WASM_CACHE"):
        env["XDG_CACHE_HOME"] = cache
    unframed = BODY if fresh else "Here is the proposal:\n" + TAGGED + "\nPlease review."
    fixture.answers = ["<proposed_plan>Original proposal for review.</proposed_plan>", unframed, "implementation response"]
    fixture.requests = []
    with terminal(binary, env, work, "--model", "opencode-go/" + MODEL) as (send, see, paste, submit, stream):
        see("enter send")
        submit("/plan Discuss sentinel-79")
        see(PICKER)
        for text in ("Implement in this session", "Clear context and implement", "Stay in Plan mode"):
            see(text)
        if not baseline:
            # The review owns input, not the composer, reverse history, or
            # the model filter. None of this may be included in a prompt.
            send(b"\x12\x15isolated-plan-keys")
            paste("isolated-plan-paste")
        send(b"\r")  # Stay (the default)
        time.sleep(.25)
        submit("Refine the fixture plan")
        # The same visible response can be a proper proposal OR unframed prose.
        if baseline:
            see("Check the heading")
            time.sleep(.4)
            submit("/plan")
            see("Still planning")
            assert len(fixture.requests) == 2
            return
        see("Use /plan to review")
        assert len(fixture.requests) == 2
        submit("/plan")
        see(PICKER)
        send(b"\x1b[A" if fresh else b"\x1b[B")
        time.sleep(.15)
        send(b"\r")
        see("implementation response")
        header = "Tasks 0/2"
        if "--before-checklist" not in sys.argv:
            see(header)
        paste("unsent-checklist-draft")
        see("unsent-checklist-draft")
        send(b"\x14")  # hide; the composer retains the draft
        time.sleep(.15)
        send(b"!")
        see("unsent-checklist-draft!")
        send(b"\x14")  # show: the same explicit two steps, neither inferred done
        if "--before-checklist" in sys.argv:
            send(b"?")
            see("unsent-checklist-draft!?")
            assert not visible(stream, header), "expected pre-feature binary"
        else:
            see(header)
            see("Check the heading in the fixture.")
        plan_requests = fixture.requests[:]
        if fresh and "--before-checklist" not in sys.argv:
            # Start an ordinary turn without /plan. Hold the next provider replies
            # until the PTY has actually drawn each report during the active turn.
            fix, test, finish = threading.Event(), threading.Event(), threading.Event()
            order = ["Reproduce fixture", "Fix fixture", "Test fixture"]
            def snapshot(call_id, states):
                return {"id": call_id, "steps": [
                    {"label": label, "status": state} for label, state in zip(order, states)]}
            fixture.answers.extend([snapshot("tasks1", ["active", "pending", "pending"]),
                                    (fix, snapshot("tasks2", ["completed", "active", "pending"])),
                                    (test, snapshot("tasks3", ["completed", "completed", "active"])),
                                    (finish, "Live checklist fixture finished.")])
            try:
                send(b"\x15")  # discard only the fixture's unsent draft
                submit("Reproduce the issue, fix it, and run the tests.")
                see("Tasks 0/3")
                see("[>] Reproduce fixture")
                fix.set()
                see("Tasks 1/3")
                see("[>] Fix fixture")
                send(b"\x14")
                see("Tasks 1/3 · collapsed")
                test.set()
                see("Tasks 2/3 · collapsed")
                send(b"\x14")
                see("[x] Reproduce fixture")
                see("[x] Fix fixture")
                see("[>] Test fixture")
                finish.set()
                see("Live checklist fixture finished.")
            finally:
                fix.set()
                test.set()
                finish.set()
            assert len(fixture.requests) == 7
            # Check the actual provider-visible guidance, not just a local template.
            tools = fixture.requests[3][1]["tools"]
            guide = next(t["description"] for t in tools if t.get("name") == "update_tasks")
            assert "before starting work" in guide and "one-step edits" in guide
            # Each successful native dispatch, not merely proposed JSON, fed its
            # confirmation back to the model in the subsequent request.
            for index, call_id in [(4, "tasks1"), (5, "tasks2"), (6, "tasks3")]:
                assert any(i.get("type") == "function_call_output" and i.get("call_id") == call_id
                           and "Updated the task checklist." in str(i.get("output"))
                           for i in fixture.requests[index][1]["input"])
    assert len(plan_requests) == 3 and not fixture.answers
    old_id = plan_requests[0][0]
    new_id, implementation = plan_requests[-1]
    assert old_id and new_id and (old_id != new_id) == fresh
    for _, planning in plan_requests[:2]:
        assert {tool.get("name") for tool in planning["tools"]} <= {"search_repo", "read_file"}
        assert "isolated-plan-" not in json.dumps(planning["input"])
    inputs = implementation["input"]
    implementation_text = "Implement the approved plan:\n\n" + BODY
    user_content = [item["content"] for item in inputs if item.get("role") == "user"]
    assert user_content[-1] == implementation_text, "submitted text differs from reviewed candidate"
    if fresh:
        assert not any(x in json.dumps(inputs) for x in ("sentinel-79", "Refine the fixture", "Please review."))
    else:
        assert "sentinel-79" in json.dumps(inputs)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, patch.object(ModelAPI, "do_POST", respond):
        root = Path(tmp)
        SERVICES["opencode.ai"][4][0] = dict(SERVICES["opencode.ai"][4][0], id=MODEL)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as fixture:
            fixture.keys = {"opencode.ai": "fixture-only"}
            fixture.tls = ephemeral_tls(root, ["opencode.ai"])
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                for fresh in (True, False):
                    run(os.path.abspath(sys.argv[1]), root, fixture, fresh, "--baseline" in sys.argv[2:])
            finally:
                fixture.shutdown()
    print("PASS: strict picker and unframed/wrapped plan review paths")
