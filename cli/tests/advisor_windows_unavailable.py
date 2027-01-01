"""Windows 11 product gate: normal Console refuses automatic advisor in every mode.

The exact native unit gate proves no automatic dispatch. This screen exercise
must see no confirmation, native checker receipt, sampled checker lifetime or
unexpected provider POST. An independent process sample can miss short lives.
Only explicit main prompts and manual review may send to the loopback provider.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import traceback
import uuid

from windows_console_driver import Console, ProcessProbe


MODES = ("read-only", "workspace-write", "full-access")
MAIN = "Private main note 249"
AFTER = "Continue ordinary work 249"
REFUSAL = "Nothing armed, run or sent"
STATUS = "verified automatic review unavailable on Windows"
ARMED_STATUS = "attempts 0/3; local reminder armed; " + STATUS
PACKET = dict(task="Inspect our synthetic fixture", selected_diff="+ selected hunk",
              evidence="Expected value differs")


def user_prompts(body):
    for msg in body["input"]:
        if msg.get("role") == "user":
            value = msg["content"]
            yield value if isinstance(value, str) else "".join(p.get("text", "") for p in value)


def ordinary_tools(body):
    tools = body.get("tools")
    assert isinstance(tools, list) and tools, "ordinary main request lost its tools"
    assert all(isinstance(tool, dict) and tool.get("type") for tool in tools), "invalid tool declaration"
    return tools


def assert_no_check_offer(frame):
    visible = " ".join(" ".join(frame.rows).split())
    for cue in ("Local verification #", "Only this command runs.", "wait to run this local check",
                "Ready: run this local check", "Queued F8 ignored.", "Retry F8."):
        assert cue not in visible, f"Windows displayed a local check cue: {cue}"
    # A single labeled key on a cropped row is still an approval cue.
    assert not re.search(r"\bF8\b", visible), "Windows displayed an F8 approval hint"


class LocalServer(ThreadingHTTPServer):
    def handle_error(self, request, address):
        # Catalog discovery can be cancelled on exit. Never print a traceback
        # onto the shared private console (it would corrupt the screen).
        failure = sys.exc_info()[1]
        if not isinstance(failure, (ConnectionResetError, ConnectionAbortedError, BrokenPipeError)):
            self.unexpected.append(type(failure).__name__)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != "/models":
            return self.send_error(404)
        data = b'{"data":[{"id":"local"},{"id":"peer"}]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        n = int(self.headers["Content-Length"])
        if self.path != "/responses" or not (0 < n <= 4 * 1024 * 1024):
            self.server.unexpected.append(self.path)
            return self.send_error(400)
        body = json.loads(self.rfile.read(n))
        self.server.posts.append(body)
        prompts = list(user_prompts(body))
        if body.get("model") == "peer":
            reply = "Private manual-review result"
        elif body.get("model") == "local" and prompts == [MAIN]:
            reply = "OMS249-MAIN-BEFORE"
        elif body.get("model") == "local" and prompts == [MAIN, AFTER]:
            reply = "OMS249-MAIN-AFTER"
        else:
            self.server.unexpected.append("unexpected synthetic route or packet")
            return self.send_error(400)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in (dict(type="response.output_text.delta", delta=reply),
                      dict(type="response.completed", response={
                          "usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10}})):
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            self.wfile.flush()


def product_env(root, server):
    cfg, tmp, work = (root / p for p in ("profile", "scratch", "work"))
    for path in (cfg, tmp, work / ".sakana"):
        path.mkdir(parents=True)
    url = f"http://127.0.0.1:{server.server_port}"
    (cfg / "config.toml").write_text("[runtime.client]\nweb_search = false\n", encoding="utf-8")
    (work / ".sakana" / "config.toml").write_text(
        "[runtime.middleware_activation]\nenabled = false\n", encoding="utf-8")
    (cfg / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "reasoning_efforts": ["low"], "base_url": url,
        "env_keys": {"api_key": "OMS249_SYNTHETIC_MODEL_KEY"},
    }]}), encoding="utf-8")
    # No inherited GitHub token, provider key, credential or saved profile.
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE") if k in os.environ}
    env.update(PATH=str(Path(env["SYSTEMROOT"]) / "System32"), HOME=str(cfg), USERPROFILE=str(cfg),
               SAKANA_HOME=str(cfg), SAKANA_PROVIDER="fixture", SAKANA_MODEL="local",
               OMS249_SYNTHETIC_MODEL_KEY="loopback-only", NO_PROXY="127.0.0.1",
               HTTPS_PROXY=url, HTTP_PROXY=url, ALL_PROXY=url, TERM="xterm-256color",
               APPDATA=str(tmp), LOCALAPPDATA=str(tmp), TEMP=str(tmp), TMP=str(tmp))
    return work, env


def exercise(console, app, server, work, mode, image, probe):
    marker = work / "verifier-was-run"
    allowed_models = []
    command = "./" + image + " receipt"

    def bounded(frame):
        probe.check()
        assert not marker.exists(), "unexpected native verifier receipt"
        assert not frame.has("Automatic review armed for"), "Windows unexpectedly armed automatic review"
        assert_no_check_offer(frame)
        observed = [p.get("model") for p in server.posts]
        assert not server.unexpected and observed == allowed_models[:len(observed)], "unrequested provider call"
        return True

    def wait(test, label, **kw):
        return console.wait(app, lambda f: bounded(f) and test(f), label, **kw)

    def stage(text):
        console.text(text)
        wait(lambda f: f.at_composer(text), "ordinary composer: " + text, stable=0.20)

    def note(command, text, *, after=None, also=()):
        stage("/advisor " + command)
        console.send(console.key(0x0d, 13))
        def new_note(f):
            if not f.at_composer("Ask OMS"):
                return False
            # Check the latest *visible* response in transcript order, not
            # a stale refusal/status already on screen from another command.
            words = " ".join(" ".join(f.rows).split())
            pos = words.rfind(text)
            return pos >= 0 and (after is None or pos > words.rfind(after)) and all(x in words for x in also)
        return wait(new_note, command + ": " + text)

    def main_turn(prompt, reply):
        stage(prompt)
        allowed_models.append("local")
        console.send(console.key(0x0d, 13))
        wait(lambda f: f.at_composer("Ask OMS") and f.has(reply), "main turn")
        assert [p.get("model") for p in server.posts] == allowed_models

    wait(lambda f: f.at_composer("Ask OMS") and f.has(mode), "fresh native " + mode)
    main_turn(MAIN, "OMS249-MAIN-BEFORE")
    assert list(user_prompts(server.posts[0])) == [MAIN]
    main_tools = ordinary_tools(server.posts[0])
    note("task " + PACKET["task"], "Task staged")
    note("diff " + PACKET["selected_diff"], "Diff staged")
    note("evidence " + PACKET["evidence"], "Evidence staged")
    note("model fixture/peer", "Reviewer: fixture/peer")
    note("watch " + command, "Watching locally")
    note("auto " + command, REFUSAL, after="Watching locally",
         also=("Automatic verification is unavailable on Windows",))
    note("status", ARMED_STATUS, after=REFUSAL)
    note("check", REFUSAL, after=STATUS, also=("Automatic verification is unavailable on Windows",))
    note("status", ARMED_STATUS, after=REFUSAL)
    assert len(server.posts) == 1 and not marker.exists()
    # Grant exactly one explicit ordinary side request. No F8, hidden
    # approval or checker is sent in any permission mode.
    stage("/advisor review")
    assert len(server.posts) == 1
    allowed_models.append("peer")
    console.send(console.key(0x0d, 13))
    wait(lambda f: f.at_composer("Ask OMS") and f.has("Advisor tokens: 7 in / 3 out"),
         "separately requested manual advisor")
    assert len(server.posts) == 2
    call = server.posts[1]
    assert call.get("model") == "peer" and not call.get("tools")
    [packet] = list(user_prompts(call))
    assert json.loads(packet) == PACKET
    wire = json.dumps(call)
    assert image not in wire and MAIN not in wire and work.parent.parent.name not in wire
    note("status", "attempts 1/3", after="Advisor tokens")
    main_turn(AFTER, "OMS249-MAIN-AFTER")
    assert list(user_prompts(server.posts[-1])) == [MAIN, AFTER]
    assert ordinary_tools(server.posts[-1]) == main_tools, "manual review changed the main tool schema"
    assert PACKET["selected_diff"] not in json.dumps(server.posts[-1])
    stage("/exit")
    console.send(console.key(0x0d, 13))
    assert app.wait(timeout=20) == 0
    assert not marker.exists() and len(server.posts) == 3 and not server.unexpected


def worker(binary, root, mode, image):
    console = Console()  # checks this is exclusively our new console
    console.verify_visible_reader()  # passive comparison; no OMS running
    with LocalServer(("127.0.0.1", 0), Provider) as s:
        s.posts, s.unexpected = [], []
        serving = threading.Thread(target=s.serve_forever, daemon=True)
        serving.start()
        try:
            work, env = product_env(root, s)
            shutil.copyfile(root.parent / image, work / image)
            probe = ProcessProbe(image)
            probe.start()
            try:
                with console.stream("CONIN$", "rb") as cin, console.stream("CONOUT$", "wb") as cout:
                    # True, separately requested Full Access includes the
                    # network bit; inference and proxies stay on loopback.
                    network = [] if mode == "full-access" else ["--deny-network"]
                    app = subprocess.Popen([binary, "--permission-mode", mode, *network, "--no-web-search"],
                                           cwd=work, env=env, stdin=cin, stdout=cout, stderr=cout)
                watchdog = threading.Timer(120, app.kill)
                watchdog.start()
                try:
                    exercise(console, app, s, work, mode, image, probe)
                finally:
                    watchdog.cancel()
                    watchdog.join()
                    if app.poll() is None:
                        app.kill()
                        app.wait(timeout=10)
            finally:
                probe.finish()
                (root / "samples").write_text(str(probe.samples), encoding="ascii")
        finally:
            s.shutdown()
            serving.join(5)


def main():
    if sys.platform != "win32" or not __debug__:
        raise SystemExit("This gate requires genuine Windows and enabled assertions.")
    if len(sys.argv) == 6 and sys.argv[1] == "--private-console":
        mode = sys.argv[4]
        if mode not in MODES:
            raise SystemExit("invalid synthetic permission-mode case")
        root = Path(sys.argv[3])
        try:
            image = sys.argv[5]
            if not image.startswith("oms249-check-") or not image.endswith(".exe") or Path(image).name != image:
                raise ValueError("invalid private fixture name")
            worker(sys.argv[2], root, mode, image)
        except BaseException:
            (root / "outcome").write_text(traceback.format_exc(), encoding="utf-8")
            raise SystemExit(1) from None
        (root / "outcome").write_text("NATIVE-REFUSAL-PASS", encoding="ascii")
        return
    if len(sys.argv) != 2:
        raise SystemExit("usage: advisor_windows_unavailable.py OMS.EXE")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory(dir=Path.home(), prefix="oms249-refusal-") as directory:
        root = Path(directory)
        image = f"oms249-check-{uuid.uuid4().hex[:12]}.exe"
        exe = root / image
        checker = Path(__file__).resolve().parent / "advisor_windows_checker" / "verify.rs"
        subprocess.run(["rustc", "--edition=2021", "-Ctarget-feature=+crt-static", str(checker),
                        "-o", str(exe)], cwd=root, check=True, timeout=90)
        # Positive control of the independent local receipt, outside OMS.
        control = root / "control"
        control.mkdir()
        direct = subprocess.Popen([exe, "receipt", "hold"], cwd=control,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL)
        try:
            observed = ProcessProbe(image).matching_pids()
            assert direct.pid in observed and direct.poll() is None, "native sampler failed its live control"
            assert direct.wait(timeout=10) == 17
            assert (control / "verifier-was-run").read_bytes() == b"native checker ran"
        finally:
            if direct.poll() is None:
                direct.kill()
                direct.wait(timeout=10)
        for mode in MODES:
            case = root / mode
            case.mkdir()
            proc = subprocess.run([sys.executable, "-B", str(Path(__file__).resolve()),
                                   "--private-console", binary, str(case), mode, image],
                                  creationflags=subprocess.CREATE_NEW_CONSOLE, check=False)
            outcome = case / "outcome"
            result = outcome.read_text(encoding="utf-8") if outcome.exists() else "missing test receipt"
            if proc.returncode or result != "NATIVE-REFUSAL-PASS":
                raise SystemExit(mode + ": " + result)
            samples = int((case / "samples").read_text(encoding="ascii"))
            assert samples >= 2
            print(f"PASS Windows {mode}: auto/check refused; watch armed; no verifier receipt or "
                  f"matching process in {samples} snapshots; expected model routes local -> peer -> local. "
                  "Sampling is bounded, not absolute launch absence.", flush=True)


if __name__ == "__main__":
    main()
