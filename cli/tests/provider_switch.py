"""POSIX smoke test: two loopback Responses endpoints, one live oms session.

Run: python3 cli/tests/provider_switch.py /path/to/oms
Requires only Python's standard library. Never reads real credentials.
"""
import errno
import fcntl
import http.server
import json
import os
import pathlib
import pty
import secrets
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


class Endpoint(http.server.ThreadingHTTPServer):
    def __init__(self, label, window, effort):
        super().__init__(("127.0.0.1", 0), Handler)
        self.label, self.window, self.effort = label, window, effort
        self.key = secrets.token_hex(16)
        self.events = []
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def config(self):
        return dict(id=self.label, base_url=f"http://127.0.0.1:{self.server_port}",
                    env_keys={"api_key": self.label.upper() + "_KEY"},
                    reasoning_efforts=[self.effort], quota={"method": "sakana"})


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_body(self, body, mime="application/json"):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def record(self, body=None):
        server = self.server
        auth_ok = self.headers.get("Authorization") == "Bearer " + server.key
        server.events.append((self.path, auth_ok, self.headers.get("x-session-id"), body))

    def do_GET(self):
        self.record()
        if self.path == "/models":
            data = {"data": [{"id": "vendor/shared", "context_window": self.server.window}]}
        elif self.path == "/usage":
            data = {"billing_mode": "subscription", "window_usage": {"usage_percent": 15}}
        else:
            return self.send_error(404)
        self.send_body(json.dumps(data).encode())

    def do_POST(self):
        self.record(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        if self.path != "/responses":
            return self.send_error(404)
        text = "answer-from-" + self.server.label
        events = [
            {"type": "response.output_text.delta", "delta": text},
            {"type": "response.completed", "response": {"usage":
             {"input_tokens": 30, "output_tokens": 5, "total_tokens": 35}}},
        ]
        self.send_body("".join("data: " + json.dumps(x) + "\n\n" for x in events).encode(),
                       "text/event-stream")


def exercise(binary, a, b, root):
    config, work = root / "config", root / "project"
    config.mkdir()
    work.mkdir()
    # An unavailable default ChatGPT registration cannot block an explicitly
    # selected working endpoint. Its fixed transport has no gateway overrides.
    providers = [{"builtin": "chatgpt"}, a.config(), b.config()]
    (config / "providers.json").write_text(json.dumps({"providers": providers}))
    env = {"PATH": os.defpath, "TERM": "xterm-256color", "HOME": str(root),
           "SAKANA_HOME": str(config), "SAKANA_THEME": "dark",
           "A_KEY": a.key, "B_KEY": b.key}
    # Fail immediately if the selected provider relies on the other's ID or auth.
    def headless(args):
        proc = subprocess.run([binary, *args], cwd=work, env=env, capture_output=True, timeout=120)
        assert proc.returncode == 0, "headless command failed"
        return proc.stdout + proc.stderr

    output = headless(["--model", "b/vendor/shared", "-p", "headless-marker"])
    assert b"answer-from-b" in output and not a.events
    assert b.events[-1][3]["model"] == "vendor/shared"
    b.events.clear()

    pid, master = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--model", "a/vendor/shared"], env)
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 128, 0, 0))
    screen = bytearray()
    def wait(predicate, what):
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            if predicate():
                return
            if select.select([master], [], [], 0.04)[0]:
                try:
                    screen.extend(os.read(master, 65536))
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
                    break
        import re
        view = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", bytes(screen))
        view = view.replace(a.key.encode(), b"[redacted]").replace(b.key.encode(), b"[redacted]")
        raise AssertionError(f"timed out waiting for {what}; {view.decode(errors='replace')[-400:]}; "
                             f"paths: {[e[0] for e in a.events]}, {[e[0] for e in b.events]}")

    def enter(line):
        os.write(master, b"\x1b[200~" + line.encode() + b"\x1b[201~")
        time.sleep(0.3)  # a paste burst and a following Enter are separate input
        os.write(master, b"\r")

    try:
        wait(lambda: b"Ask Sakana Code" in screen and any(e[0] == "/models" for e in a.events)
             and any(e[0] == "/models" for e in b.events), "TUI and independent discovery")
        enter("/model")
        wait(lambda: b"b/vendor/shared" in screen, "provider-qualified picker")
        os.write(master, b"\x1b")
        time.sleep(0.22)
        enter("first-turn-marker")
        wait(lambda: b"answer-from-a" in screen, "first TUI answer")
        enter("/model b/vendor/shared")
        wait(lambda: (config / "state.json").exists() or list(config.glob("state-chatgpt*.json")),
             "persisted switch")
        time.sleep(0.2)
        enter("/usage")
        wait(lambda: any(e[0] == "/usage" for e in b.events), "selected provider quota")
        os.write(master, b"\x1b")
        time.sleep(0.22)
        enter("second-turn-marker")
        wait(lambda: b"answer-from-b" in screen, "second TUI answer")
        first = next(e for e in a.events if e[0] == "/responses")
        second = next(e for e in b.events if e[0] == "/responses")
        assert first[2] and first[2] == second[2], "session ID changed"
        assert first[3]["model"] == second[3]["model"] == "vendor/shared"
        assert first[3]["reasoning"]["effort"] == a.effort
        assert second[3]["reasoning"]["effort"] == b.effort
        assert "first-turn-marker" in json.dumps(second[3]["input"])
        assert not any(e[0] == "/usage" for e in a.events)
        assert all(e[1] for e in a.events + b.events), "saw missing/wrong provider authorization"
        cache = json.loads((config / "models.json").read_text())
        windows = {p["id"]: p["models"][0]["context_window"] for p in cache["providers"]}
        assert windows["a"] == a.window and windows["b"] == b.window
        assert b"answer-from-b" in headless(["-p", "use-saved-selection"])
        log = (config / "cli-log.txt").read_text()
        assert "context_window: 16000" in log and "context_window: 64000" in log
        for key in (a.key.encode(), b.key.encode()):
            assert key not in screen and key not in output
            for path in config.rglob("*"):
                if path.is_file():
                    assert key not in path.read_bytes(), "credential appeared in persisted state"
    finally:
        try:
            os.kill(pid, 9)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        os.close(master)


if __name__ == "__main__":
    with Endpoint("a", 16000, "low") as first, Endpoint("b", 64000, "high") as second:
        with tempfile.TemporaryDirectory() as tmp:
            exercise(os.path.abspath(sys.argv[1]), first, second, pathlib.Path(tmp))
    print("PASS: same-session provider switch, picker, qualified headless and saved selection, "
          "independent auth, history, effort, quota, and catalog windows")
