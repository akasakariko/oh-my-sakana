"""Presentation changes during an actual fullscreen tool turn must stay local."""
import json
from pathlib import Path
import sys

from fullscreen import Responses, caret_has, fixture, has, terminal, user_prompts


class Calls(Responses):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.put(body)
        calls = [(item["call_id"], item["output"]) for item in body["input"]
                 if item.get("type") == "function_call_output"]
        if not calls:
            events = [{"type": "response.output_item.done", "output_index": n, "item": {
                "type": "function_call", "call_id": ident, "name": name, "arguments": json.dumps(args)}}
                for n, (ident, name, args) in enumerate([
                    ("read", "read_file", {"path": "fixture.txt"}),
                    ("write", "write_file", {"path": "out.txt", "content": "done"}),
                    ("absent", "read_file", {"path": "absent.txt"}),
                ])]
        else:
            # Screen.wait bounds every terminal step. fixture() also releases
            # this gate in its finally block, including on an assertion failure.
            # Do not race a second, unrelated deadline against a slow runner.
            self.server.release_tail.wait()
            events = [{"type": "response.output_text.delta", "delta": "fixture finished"}]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        events.append({"type": "response.completed", "response": {}})
        self.wfile.write("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode())


def exercise(binary):
    prompt = "presentation fixture"
    marker = "FULL-RESULT-42"
    with fixture(handler=Calls) as (server, work, env), terminal(
        binary, work, env, 112, 46, (), None
    ) as ui:
        (work / "fixture.txt").write_text(marker + "\n")
        def submit(text):
            ui.paste(text)
            ui.wait(caret_has(text), f"ready to submit {text}")
            ui.key(b"\r")

        ui.wait(caret_has("Ask OMS"), "fullscreen ready")
        submit(prompt)
        ui.wait(lambda s: has(s, "Read  failed") and has(s, "wrote 4 bytes to out.txt"),
                "default view with an error and a successful tool body")
        first = server.requests.get(timeout=10)
        continuation = server.requests.get(timeout=15)
        outputs = {i["call_id"]: i["output"] for i in continuation["input"]
                   if i.get("type") == "function_call_output"}
        assert marker in outputs["read"] and outputs["write"] == "wrote 4 bytes to out.txt"
        assert list(user_prompts(first))[-1] == prompt
        submit("/verbosity compact")
        def compact(s):
            return (has(s, "Tool detail: compact") and has(s, "Read  failed")
                    and has(s, "Wrote") and not has(s, "wrote 4 bytes to out.txt")
                    and not has(s, marker))
        before = ui.wait(compact, "fullscreen /verbosity compact must hide successful bodies, not errors")
        ui.resize(96, 44)
        # Shrinking the emulator clips cells but does not move an in-range
        # cursor. Only OMS drawing its shorter bottom-anchored layout can
        # move both prompt and caret by the two removed rows.
        def resized(s):
            return (compact(s) and s["cursor"] == before["cursor"] - 2
                    and caret_has("Ask OMS")(s))
        ui.wait(resized, "compact after OMS redraws the resized composer")
        # The inspector is independent of chat density.
        ui.key(b"\x0f")
        ui.wait(lambda s: has(s, "Tool calls"), "open full tool inspection")
        ui.key(b"/" + marker.encode())
        ui.wait(lambda s: has(s, "fixture.txt") and has(s, marker), "find the complete read")
        ui.key(b"\r")
        ui.key(b"\x0f")
        ui.wait(lambda s: not has(s, "Tool calls") and has(s, "Read  failed"), "back to chat")
        submit("/verbosity detailed")
        ui.wait(lambda s: has(s, "Tool detail: detailed") and has(s, marker)
                and has(s, "wrote 4 bytes to out.txt") and has(s, "Read  failed"),
                "detailed setting and redraw during the same turn")
        submit("/verbosity default")
        ui.wait(lambda s: has(s, "Tool detail: default") and has(s, "wrote 4 bytes to out.txt")
                and not has(s, marker), "default restores the original fold")
        server.release_tail.set()
        ui.wait(lambda s: has(s, "fixture finished"), "original turn completes")
        ui.quit()
        assert server.requests.empty(), "view changes sent extra model requests"
        session, = (work / ".sakana/sessions").glob("*.jsonl")
        records = session.read_text()
        assert marker in records and "/verbosity" not in records


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
