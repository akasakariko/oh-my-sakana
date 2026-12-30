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

from pty_cleanup import close_pty_child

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
        if self.path == "/models" and getattr(self.server, "discovery_barrier", None):
            self.server.discovery_barrier.wait(timeout=60)
        if self.path == "/models":
            data = {"data": getattr(self.server, "catalog_rows", [
                {"id": "vendor/shared", "context_window": self.server.window}
            ])}
        elif self.path == "/usage":
            data = {"billing_mode": "subscription", "window_usage": {"usage_percent": 15}}
        else:
            return self.send_error(404)
        self.send_body(json.dumps(data).encode())

    def do_POST(self):
        self.record(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        if getattr(self.server, "discovery_barrier", None):
            self.server.discovery_barrier.set()
        if self.path != "/responses":
            return self.send_error(404)
        text = "answer-from-" + self.server.label
        events = [
            {"type":"response.output_item.done","output_index":0,"item":{
             "type":"reasoning","id":"opaque-" + self.server.label,"encrypted_content":"fixture-only"}},
            {"type":"response.output_item.done","output_index":1,"item":{
             "type":"message","role":"assistant","id":"message-" + self.server.label,
             "content":[{"type":"output_text","text":text}]}},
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

    env["SAKANA_MODEL"] = "retired/atlas"
    assert b"b/vendor/shared" in headless(["--model", "b/vendor/shared", "doctor"])
    b.discovery_barrier = threading.Event()
    output = headless(["--model", "b/vendor/shared", "-p", "headless-marker"])
    b.discovery_barrier = None
    del env["SAKANA_MODEL"]
    assert b"answer-from-b" in output and not a.events
    assert next(e for e in reversed(b.events) if e[0] == "/responses")[3]["model"] == "vendor/shared"
    b.events.clear()
    headless(["--model", "a/vendor/shared", "-p", "unique-session-A"])
    old_id = next(e[2] for e in a.events if e[0] == "/responses")
    a.events.clear()

    pid, master = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary], env)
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

    def saved_model():
        states = list(config.glob("state*.json"))
        return [json.loads(p.read_text()).get("provider") for p in states]
    try:
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 128, 0, 0))
        wait(lambda: b"/login (ctrl+l) or /model" in screen and any(e[0] == "/models" for e in a.events)
             and any(e[0] == "/models" for e in b.events), "TUI and independent discovery")
        wait(lambda: b"Provider unavailable" in screen, "recoverable fresh ChatGPT login error")
        enter("/model")
        wait(lambda: b"b/vendor/shared" in screen, "provider-qualified picker")
        os.write(master, b"\x1b")
        time.sleep(0.22)
        enter("/model a/vendor/shared")
        wait(lambda: "a" in saved_model(), "switch away from unconfigured default")
        enter("first-turn-marker")
        wait(lambda: b"answer-from-a" in screen, "first TUI answer")
        wait(lambda: b"state=done:app=" in screen, "first turn completed")
        enter("/model b/vendor/shared")
        wait(lambda: "b" in saved_model(),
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
        assert "answer-from-a" in json.dumps(second[3]["input"])
        assert "opaque-a" not in json.dumps(second[3]["input"])
        assert "fixture-only" not in json.dumps(second[3]["input"])
        assert not any(e[0] == "/usage" for e in a.events)
        assert all(e[1] for e in a.events + b.events), "saw missing/wrong provider authorization"
        cache = json.loads((config / "models.json").read_text())
        windows = {p["id"]: p["models"][0]["context_window"] for p in cache["providers"]}
        assert windows["a"] == a.window and windows["b"] == b.window
        assert b"answer-from-b" in headless(["-p", "use-saved-selection"])
        log = (config / "cli-log.txt").read_text()
        assert "context_window: 16000" in log and "context_window: 64000" in log
        # The global default is B; the old independent session belongs to A.
        enter("/resume")
        wait(lambda: b"Find" in screen, "in-session resume selector")
        os.write(master, b"unique-session-A")
        time.sleep(0.45)
        os.write(master, b"\r")
        wait(lambda: b"Resumed" in screen or b"resumed" in screen, "old session replay")
        time.sleep(0.2)
        enter("old-A-follow-up")
        wait(lambda: any(e[0] == "/responses" and e[2] == old_id for e in a.events), "old A routing")
        follow = next(e[3] for e in a.events if e[0] == "/responses" and e[2] == old_id)
        assert "unique-session-A" in json.dumps(follow["input"])
        assert "opaque-a" in json.dumps(follow["input"]), "same-model replay lost reasoning"
        assert "second-turn-marker" not in json.dumps(follow["input"])
        assert not any(e[2] == old_id for e in b.events)
        for key in (a.key.encode(), b.key.encode()):
            assert key not in screen and key not in output
            for path in config.rglob("*"):
                if path.is_file():
                    assert key not in path.read_bytes(), "credential appeared in persisted state"
    finally:
        close_pty_child(pid, master)

    def resume_turn(args, expected, marker):
        # Check the CLI launch path independently of the live /resume picker.
        pid, master = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary, *args], env)
        history = bytearray()
        try:
            fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 128, 0, 0))
            sent = False
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                if any(e[0] == "/responses" and e[2] == old_id and
                       marker in json.dumps(e[3]["input"]) for e in expected.events):
                    return
                if select.select([master], [], [], 0.08)[0]:
                    history.extend(os.read(master, 65536))
                if not sent and b"Resumed" in history:
                    os.write(master, b"\x1b[200~" + marker.encode() + b"\x1b[201~")
                    time.sleep(0.3)
                    os.write(master, b"\r")
                    sent = True
            raise AssertionError("named resume did not reach the expected provider")
        finally:
            close_pty_child(pid, master)

    resume_turn(["resume", old_id], a, "confirmed-resumed-at-a")
    # A changed URL behind the same alias cannot silently receive the transcript.
    repointed = dict(a.config(), base_url=b.config()["base_url"])
    (config / "providers.json").write_text(json.dumps({"providers": [repointed, b.config()]}))
    denied = subprocess.run([binary, "resume", old_id], cwd=work, env=env,
                            capture_output=True, timeout=30)
    assert denied.returncode and b"unavailable provider" in denied.stderr
    assert not any(e[2] == old_id for e in b.events)

    scoped_rows = {"providers": [b.config()]}
    (config / "providers.json").write_text(json.dumps(scoped_rows))
    denied = subprocess.run([binary, "resume", old_id], cwd=work, env=env,
                            capture_output=True, timeout=30)
    assert denied.returncode and b"unavailable provider" in denied.stderr
    assert not any(e[2] == old_id for e in b.events)
    # The same URL with another key is a different account until explicit rebind.
    (config / "providers.json").write_text(json.dumps({"providers": [a.config(), b.config()]}))
    a.key = env["A_KEY"] = secrets.token_hex(16)
    prev = len(a.events)
    denied = subprocess.run([binary, "resume", old_id], cwd=work, env=env,
                            capture_output=True, timeout=30)
    assert denied.returncode and b"unavailable provider or different credentials" in denied.stderr
    assert b"--model provider/model resume" in denied.stderr
    assert not any(e[0] == "/responses" for e in a.events[prev:])
    resume_turn(["--model", "a/vendor/shared", "resume", old_id], a, "explicit-rebind")
    rebound = next(e for e in a.events[prev:] if e[0] == "/responses")
    assert rebound[1] and "unique-session-A" in json.dumps(rebound[3]["input"])
    assert "opaque-a" not in json.dumps(rebound[3]["input"])
    resume_turn(["resume", old_id], a, "resume-after-rebind")
    resume_turn(["--model", "b/vendor/shared", "resume", old_id], b, "explicit-new-destination")
    # Removing the selected gateway must not silently use another destination.
    (config / "providers.json").write_text(json.dumps({"providers": [a.config()]}))
    missing = subprocess.run([binary, "doctor"], cwd=work, env=env, capture_output=True, timeout=30)
    assert missing.returncode and b"saved provider is no longer configured" in missing.stderr
    assert a.config()["base_url"].encode() in headless(["--model", "a/vendor/shared", "doctor"])


def legacy_slug(binary, server, root):
    """Cold legacy config, then a catalog with both slug interpretations."""
    config = root / "legacy"
    config.mkdir()
    provider = server.config()
    provider["id"] = "openrouter"
    (config / "providers.json").write_text(json.dumps({"providers": [provider]}))
    env = {"PATH": os.defpath, "HOME": str(root), "SAKANA_HOME": str(config),
           "B_KEY": server.key, "SAKANA_MODEL": "openrouter/free"}
    def run(*args):
        proc = subprocess.run([binary, *args], cwd=root / "project", env=env,
                              capture_output=True, timeout=120)
        assert proc.returncode == 0, "legacy provider command failed"
        return proc.stdout.decode()
    def cache(ids):
        data = {"providers": [{"id":"openrouter","models":[{"id":i} for i in ids]}]}
        (config / "models.json").write_text(json.dumps(data))

    run("-p", "legacy-cold-wire")
    assert next(e for e in reversed(server.events) if e[0] == "/responses")[3]["model"] == "openrouter/free"
    cache(["openrouter/free"])
    # The internal reference contains the provider and the complete literal ID.
    assert "openrouter/openrouter/free" in run("doctor")
    cache(["openrouter/free", "free"])
    # Exact qualified suffix wins the collision, like Pi. Both IDs are usable.
    assert "  model      free" in run("doctor")
    run("--model", "openrouter/openrouter/free", "-p", "qualified-literal")
    assert next(e for e in reversed(server.events) if e[0] == "/responses")[3]["model"] == "openrouter/free"


def removed_provider_cold_cache(binary, server, root):
    """An explicit provider still works when the only remaining gateway is cold."""
    config = root / "cold-replacement"
    config.mkdir()
    replacement = dict(server.config(), id="local")
    (config / "providers.json").write_text(json.dumps({"providers": [replacement]}))
    state = config / "state.json"
    original = json.dumps({"provider": "removed", "model": "old-model", "active": True})
    state.write_text(original)
    env = {"PATH": os.defpath, "HOME": str(root), "SAKANA_HOME": str(config),
           "B_KEY": server.key}

    def run(*args, **overrides):
        return subprocess.run([binary, *args], cwd=root / "project", env=dict(env, **overrides),
                              capture_output=True, timeout=60)

    for args in (["doctor"], ["--model", "atlas", "doctor"],
                 ["--model", "unknown/atlas", "doctor"]):
        rejected = run(*args)
        assert rejected.returncode and b"saved provider is no longer configured" in rejected.stderr
    for accepted in (run("--model", "local/atlas", "doctor"),
                     run("doctor", SAKANA_MODEL="local/atlas")):
        assert accepted.returncode == 0, "explicit replacement rejected on a cold cache"
        assert b"  model      atlas" in accepted.stdout
    accepted = run("--model", "local/atlas", "-p", "cold-replacement")
    assert accepted.returncode == 0 and b"answer-from-b" in accepted.stdout
    assert next(e for e in reversed(server.events) if e[0] == "/responses")[3]["model"] == "atlas"
    assert state.read_text() == original, "one-shot override rewrote the default"


def large_catalog_filtering(binary, server, root):
    """Discover a large listing in OMS, then use its published order offline."""
    home = root / "large-catalog-home"
    work = root / "large-catalog-work"
    home.mkdir()
    (work / ".sakana").mkdir(parents=True)
    (work / ".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
    (home / "providers.json").write_text(json.dumps({"providers": [server.config()]}))
    env = {"PATH": os.defpath, "TERM": "xterm-256color", "HOME": str(home),
           "SAKANA_HOME": str(home), "SAKANA_PROVIDER": server.label,
           "SAKANA_THEME": "dark", "CATALOG_KEY": server.key, "NO_PROXY": "127.0.0.1"}

    expected = [(f"catalog-model-{i:04}", 16_000 + i) for i in range(1024)]
    rows = [{"id": "disabled-only", "disabled": True}, {"id": " "}]
    for i, (mid, window) in enumerate(expected):
        if i % 17 == 0:
            rows.append({"id": mid, "disabled": True})
        rows.append({"id": " " + mid + " ", "context_window": window})
        if i % 7 == 0:
            rows.append({"id": mid, "context_window": 999_999})
    rows.append({"id": expected[0][0], "context_window": 999_999})
    server.catalog_rows = rows

    # The real fullscreen startup publishes the discovery result. No prompt
    # is entered; this verifies the actual catalog/cache path, not inference.
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--no-web-search", "--deny-network", "--permission-mode", "read-only"],
                  dict(env, SAKANA_MODEL=expected[0][0]))
    try:
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 128, 0, 0))
        deadline = time.monotonic() + 45
        cache_path = home / "models.json"
        published = None
        while time.monotonic() < deadline:
            try:
                cache = json.loads(cache_path.read_text())
            except (FileNotFoundError, json.JSONDecodeError):
                cache = {"providers": []}
            found = [p["models"] for p in cache["providers"] if p["id"] == server.label]
            if found:
                assert len(found) == 1
                published = found[0]
                break
            if select.select([master], [], [], 0.05)[0]:
                try:
                    os.read(master, 65536)
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
                    break
        assert published is not None, "OMS did not publish the loopback catalog"
        actual = [(m["id"], m["context_window"]) for m in published]
        assert actual == expected, "catalog order, duplicate filtering, or first metadata changed"
        assert not any(m.get("disabled", False) for m in published)
    finally:
        close_pty_child(pid, master)
    assert any(e[0] == "/models" for e in server.events)
    assert all(e[1] and e[0] in ("/models", "/usage") for e in server.events), (
        "unexpected/auth-mismatched loopback request during discovery")

    # Copy the actual published cache to an isolated fresh home without a
    # saved selection or SAKANA_MODEL. Doctor uses the first listed model
    # without a provider request; disabled-only/duplicate rows cannot win.
    cold = root / "large-catalog-cold-home"
    cold.mkdir()
    for name in ("providers.json", "models.json"):
        (cold / name).write_bytes((home / name).read_bytes())
    before = len(server.events)
    result = subprocess.run([binary, "--no-web-search", "--deny-network", "doctor"], cwd=work,
                            env=dict(env, HOME=str(cold), SAKANA_HOME=str(cold)),
                            capture_output=True, timeout=30)
    assert result.returncode == 0, "offline catalog-based doctor failed"
    assert b"  model      catalog-model-0000" in result.stdout, "wrong cold catalog selection"
    assert len(server.events) == before, "offline doctor unexpectedly made a provider request"
    print("large catalog: exact ordered metadata, disabled and duplicate exclusion, cold selection passed")


if __name__ == "__main__":
    with Endpoint("a", 16000, "low") as first, Endpoint("b", 64000, "high") as second:
        with tempfile.TemporaryDirectory() as tmp:
            binary = os.path.abspath(sys.argv[1])
            exercise(binary, first, second, pathlib.Path(tmp))
            legacy_slug(binary, second, pathlib.Path(tmp))
            removed_provider_cold_cache(binary, second, pathlib.Path(tmp))
            with Endpoint("catalog", 16000, "low") as catalog:
                large_catalog_filtering(binary, catalog, pathlib.Path(tmp))
    print("PASS: same-session provider switch, picker, qualified headless and saved selection, "
          "independent auth, history, effort, quota, and catalog windows")
