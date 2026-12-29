"""Actual same-provider transport, negative paths and call cap; no real model."""
from http.server import BaseHTTPRequestHandler
import json
from pathlib import Path
import sys

from fullscreen import caret_has, fixture, has, terminal, user_prompts


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local"},{"id":"peer"}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.put((self.path, request))
        if request.get("model") == "unavailable":
            return self.send_error(503, "private-provider-diagnostic-do-not-print")
        assert request.get("model") == "peer" and not request.get("tools"), request.get("model")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        packet = json.loads(next(user_prompts(request)))
        if packet["task"] == "held":
            if not self.server.release_tail.wait(30):
                return
            event = {"type":"response.output_text.delta","delta":"LATE_CANCELLED_REVIEW"}
        elif packet["task"].startswith("raw-tool"):
            item = {"type":"code_interpreter_call","id":"tool-item","status":"completed"}
            event = {"type": "response.output_item.added" if packet["task"] == "raw-tool-added" else "response.output_item.done",
                     "output_index":0, "item":item}
        elif packet["task"] == "first":
            item = {"type":"function_call","call_id":"made-up","name":"fixture_review_again","arguments":"{}"}
            event = {"type":"response.output_item.done","output_index":0,"item":item}
        else:
            event = {"type":"response.output_text.delta","delta":"Run the isolated regression; no result is verified."}
        usage = {"input_tokens":7,"output_tokens":3,"total_tokens":10}
        try:
            events = []
            terminal = {"usage":usage}
            if packet["task"] == "raw-tool-terminal":
                terminal["output"] = [item]
            else:
                events.append(event)
            if packet["task"].startswith("raw-tool"):
                events.append({"type":"response.output_text.delta","output_index":1,"delta":"FAKE_TOOL_RESULT"})
            events.append({"type":"response.completed", "response":terminal})
            for payload in events:
                self.wfile.write(("data: " + json.dumps(payload) + "\n\n").encode())
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass  # The user stopped waiting for the held response.


def exercise(binary):
    with fixture(handler=Mock) as (server, work, env), terminal(
            binary, work, env, 120, 32, (), None, shell=True) as ui:
        ui.wait(caret_has("Ask OMS"), "fresh composer")

        def cmd(line, marker):
            ui.paste("/advisor " + line)
            ui.wait(caret_has("/advisor " + line), "composer: " + line)
            ui.key(b"\r")
            return ui.wait(lambda s: has(s, marker) and caret_has("Ask OMS")(s), marker)

        def received(model):
            path, request = server.requests.get(timeout=3)
            assert path == "/responses" and request["model"] == model and not request.get("tools")
            [packet] = list(user_prompts(request))
            return json.loads(packet)

        cmd("off", "Advisor disabled")
        cmd("review", "use /advisor on")
        cmd("on", "Advisor enabled.")
        cmd("task first", "Task staged")
        cmd("model fixture/peer", "Reviewer: fixture/peer")
        assert server.requests.empty()
        cmd("review", "No text-only side answer was returned.")
        assert received("peer")["task"] == "first"
        assert server.requests.empty(), "tool-shaped advisor output caused recursion"
        cmd("model fixture/unavailable", "Reviewer: fixture/unavailable")
        cmd("review", "The side request did not finish.")
        received("unavailable")
        assert server.requests.empty(), "unavailable reviewer silently retried"
        cmd("task final", "Task staged")
        cmd("model fixture/peer", "Reviewer: fixture/peer")
        cmd("review", "Run the isolated regression; no result is verified.")
        assert received("peer")["task"] == "final"
        cmd("off", "Advisor disabled")
        cmd("on", "Advisor enabled.")
        cmd("review", "budget exhausted")
        assert server.requests.empty(), "budget reset by toggle"
        ui.quit()


def in_flight(binary):
    with fixture(handler=Mock) as (server, work, env), terminal(
            binary, work, env, 120, 32, (), None, shell=True) as ui:
        ui.wait(caret_has("Ask OMS"), "fresh composer")

        def cmd(line, marker):
            ui.paste("/advisor " + line)
            ui.wait(caret_has("/advisor " + line), "composer: " + line)
            ui.key(b"\r")
            return ui.wait(lambda s: has(s, marker) and caret_has("Ask OMS")(s), marker)

        cmd("task held", "Task staged")
        cmd("model fixture/peer", "Reviewer: fixture/peer")
        cmd("review", "Advisor reviewing")
        _, request = server.requests.get(timeout=3)
        assert json.loads(next(user_prompts(request)))["task"] == "held"
        for command in ("deny", "unwatch"):
            state = cmd(command, "Advisor is reviewing")
            assert not has(state, "Nothing shared")
        cmd("off", "Data already sent cannot be recalled")
        server.release_tail.set()
        cmd("on", "Advisor enabled.")
        state = cmd("status", "attempts 1/3")
        assert not has(state, "LATE_CANCELLED_REVIEW")
        assert server.requests.empty()
        ui.quit()


def raw_tool(binary, task):
    with fixture(handler=Mock) as (server, work, env), terminal(
            binary, work, env, 120, 32, (), None, shell=True) as ui:
        ui.wait(caret_has("Ask OMS"), "fresh composer")

        def cmd(line, marker):
            ui.paste("/advisor " + line)
            ui.wait(caret_has("/advisor " + line), "composer: " + line)
            ui.key(b"\r")
            return ui.wait(lambda s: has(s, marker) and caret_has("Ask OMS")(s), marker)

        cmd("model fixture/peer", "Reviewer: fixture/peer")
        cmd("task " + task, "Task staged")
        ui.paste("/advisor review")
        ui.wait(caret_has("/advisor review"), "review composer")
        ui.key(b"\r")
        def rejected(s):
            assert not has(s, "FAKE_TOOL_RESULT"), "hosted tool item was misclassified as ordinary feedback"
            # Use cumulative attempts in the status after receiving the
            # actual request; each rejection must settle independently.
            return has(s, "No text-only side answer was returned.") and caret_has("Ask OMS")(s)
        _, request = server.requests.get(timeout=3)
        assert json.loads(next(user_prompts(request)))["task"] == task
        assert not request.get("tools")
        ui.wait(rejected, task + " refused")
        cmd("status", "Advisor: enabled; idle")
        assert server.requests.empty()
        ui.quit()


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
    in_flight(str(Path(sys.argv[1]).resolve()))
    for task in ("raw-tool", "raw-tool-added", "raw-tool-terminal"):
        raw_tool(str(Path(sys.argv[1]).resolve()), task)
