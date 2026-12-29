"""A real write preview shows the replaced file, never its preimage on the wire."""
import json
from pathlib import Path
import sys

from fullscreen import Responses, caret_has, fixture, has, terminal

OLD = "original-only-lilac"
NEW = "replacement-fern"
KEEP = "my-unsaved-in-git-edit"


class Writer(Responses):
    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.put(request)
        output = [item for item in request["input"] if item.get("type") == "function_call_output"]
        if not output:
            args = json.dumps({"path": "sample.txt", "content": KEEP + "\n" + NEW + "\n"})
            events = [{"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "call_id": "write", "name": "write_file", "arguments": args}}]
        else:
            events = [{"type": "response.output_text.delta", "delta": "turn settled"}]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        events.append({"type": "response.completed", "response": {}})
        self.wfile.write("".join("data: " + json.dumps(e) + "\n\n" for e in events).encode())


def exercise(binary):
    with fixture(handler=Writer) as (server, work, env):
        dest = work / "sample.txt"
        dest.write_text(KEEP + "\n" + OLD + "\n")
        with terminal(binary, work, env, 112, 46, (), None) as ui:
            ui.wait(caret_has("Ask OMS"), "native fullscreen ready")
            ui.paste("write fixture")
            ui.wait(caret_has("write fixture"), "composer ready")
            ui.key(b"\r")
            screen = ui.wait(lambda s: has(s, "turn settled"), "successful tool continuation")
            expected = KEEP + "\n" + NEW + "\n"
            assert dest.read_text() == expected
            report = f"wrote {len(expected.encode())} bytes to sample.txt"
            first = server.requests.get(timeout=5)
            again = server.requests.get(timeout=5)
            outputs = [(i["call_id"], i["output"]) for i in again["input"]
                       if i.get("type") == "function_call_output"]
            assert outputs == [("write", report)] and server.requests.empty()
            assert OLD not in json.dumps([first, again])
            assert has(screen, report), screen["live"]
            assert has(screen, OLD) and has(screen, NEW), (
                "native write succeeded, but no inline before/after preview", screen["live"])
            ui.quit()
        session, = (work / ".sakana/sessions").glob("*.jsonl")
        assert OLD not in session.read_text()


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
