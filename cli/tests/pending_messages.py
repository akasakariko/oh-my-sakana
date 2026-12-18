"""Drive the real queue/edit/withdraw key path while a local provider is gated."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time

from login_picker import terminal, visible


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"local"}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        first = len(self.server.requests) == 1
        if first:
            self.server.received.set()
            if not self.server.release.wait(90):
                return
        text = "fixture complete"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        events = [{"type": "response.output_text.delta", "delta": text},
                  {"type": "response.completed", "response": {}}]
        for event in events:
            try:
                self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            except BrokenPipeError:  # baseline closes while the first request is gated
                return


def run(binary, root, server, baseline):
    work, cfg = root / "work", root / "config"
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    cfg.mkdir()
    env = dict(PATH=os.defpath, HOME=str(root), SAKANA_HOME=str(cfg), TERM="xterm-256color",
               SAKANA_MODEL="local", SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}")
    with terminal(binary, env, work, "--no-web-search") as (send, see, paste, submit, stream):
        see("local")
        submit("begin-gated-turn")
        assert server.received.wait(60), "first request never reached the local fixture"
        submit("keep-ordered")
        if baseline:
            see("keep-ordered")
            assert not visible(stream, "Current turn · unread:")
            return
        see("Current turn · unread: keep-ordered")
        submit("do-not-send-this")
        see("Current turn · unread: do-not-send-this")
        paste("my-existing-draft")
        see("my-existing-draft")
        send(b"\x18")  # Ctrl+X withdraws the newest, without touching the draft
        see("Pending message withdrawn.")
        send(b"!")  # prove the existing draft was not replaced
        see("my-existing-draft!")
        send(b"\x13")  # Ctrl+S stashes it; empty composer can now recall the remaining row
        see("Draft saved")
        send(b"\x1b[A")
        see("keep-ordered")
        send(b"-edited")
        see("keep-ordered-edited")
        send(b"\r")
        see("Current turn · unread: keep-ordered-edited")
        server.release.set()
        see("fixture complete")
        # With an unread steering input the engine either calls again in this
        # turn or starts the next. The provider must see only the revised text.
        deadline = time.monotonic() + 60
        while len(server.requests) < 2 and time.monotonic() < deadline:
            time.sleep(.03)
        assert len(server.requests) >= 2
        prompts = [item["content"] for item in server.requests[1]["input"] if item.get("role") == "user"]
        assert prompts.count("keep-ordered-edited") == 1, prompts
        assert "keep-ordered" not in prompts and "do-not-send-this" not in prompts, prompts
        send(b"\x13")
        see("my-existing-draft!")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.received, server.release = threading.Event(), threading.Event()
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(str(Path(sys.argv[1]).resolve()), Path(temp), server, "--baseline" in sys.argv)
        finally:
            server.release.set()
            server.shutdown()
    print("PASS: pending message terminal fixture")
