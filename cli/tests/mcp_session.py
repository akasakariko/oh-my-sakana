"""Real OMS native MCP loop: two transports, two frontends, opaque server receipts.

Each command runs with a fresh synthetic home and read-only session policy. The
stdio fixture may only write its disposable protocol journal in the usual OS
temp directory. Both HTTP listeners bind exclusively to loopback.
"""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from urllib.request import Request, urlopen

from mcp_session_fixture import HttpMcp, NOTE

DONE = "MCP_fixture_turn_finished"
FIXTURE = Path(__file__).resolve().with_name("mcp_session_fixture.py")
PROMPT = "Use the local fixture now."


def journal_rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


class Model(BaseHTTPRequestHandler):
    """A deterministic Responses endpoint; it can only request offered MCP names."""
    def log_message(self, *_):
        pass

    def reply(self, mime, data):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/models":
            self.reply("application/json", b'{"data":[{"id":"local"}]}')
        else:
            self.send_error(404)

    def tool_output(self, item):
        self.server.receipts.update(re.findall(r"(?:stdio|http) says ping / ([a-f0-9]{24})",
                                               json.dumps(item.get("output", ""))))

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        model = self.server
        names = sorted(tool["name"] for tool in body.get("tools", [])
                       if tool.get("name", "").startswith("mcp_"))
        n = len(model.requests)
        model.requests.append(body)
        if n == 0:
            model.names = names
        # Only confirm receipts actually carried back as tool-result inputs. The
        # final message thereby proves it can convey each receipt to the user.
        for item in body.get("input", []):
            if item.get("type") == "function_call_output":
                self.tool_output(item)
        # Even on a wrong tool count, finish quickly; the harness checks the
        # count, the actual server receipts and every resulting model input.
        if n < len(model.names):
            event = {"type": "response.output_item.done", "output_index": 0,
                     "item": {"type": "function_call", "name": model.names[n],
                              "call_id": f"fixture-call-{n}",
                              "arguments": json.dumps({"text": model.argument})}}
        else:
            event = {"type": "response.output_text.delta",
                     "delta": DONE + " " + " ".join("confirmed_" + r for r in sorted(model.receipts))}
        events = [event, {"type": "response.completed", "response": {}}]
        self.reply("text/event-stream",
                   "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode())


@contextmanager
def listener(handler, tls=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as httpd:
        if tls is not None:
            httpd.socket = tls.wrap_socket(httpd.socket, server_side=True)
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            yield httpd
        finally:
            httpd.shutdown()
            thread.join()


def workspace(base, journal, model, server, allow, case, http_only=False):
    home, work = base / "home", base / "work"
    user = home / ".sakana"
    control = home / "operator"
    work_conf = work / ".sakana"
    for root in (work_conf, user, control):
        root.mkdir(parents=True, mode=0o700, exist_ok=True)
    profile = control / "mcp.toml"
    server_py = control / "echo.py"
    shutil.copyfile(FIXTURE, server_py)
    # Unlike running a shell or a system-specific CLI, this helper needs only
    # the interpreter with two exact constant arguments.
    python = str(Path(sys.executable).resolve())
    stdio = 'transport="stdio"\ncommand=' + json.dumps(python) + '\nargs=' + json.dumps(
        ["-I", "-B", str(server_py), str(journal)]) + "\n"
    uri = (f"https://localhost:{server.server_port}" if case == "scoped-auth"
           else f"http://127.0.0.1:{server.server_port}")
    http = f'transport="streamable-http"\nurl="{uri}/mcp"\n'
    down = f'transport="streamable-http"\nurl="{uri}/unavailable"\n'
    # Two independently scoped servers declare the same tool name. A third
    # ordinary unavailable server must not take either down.
    if not http_only:
        (user / "config.toml").write_text("[runtime.mcp.servers.river]\n" + stdio)
    (work_conf / "config.toml").write_text(
        "[runtime.mcp.servers.lake]\n" + (http.replace("/mcp", "/renamed") if case == "pin-mismatch" else http)
        + "[runtime.mcp.servers.outage]\n" + down)
    grants = []
    for name, scope, definition in (("river", "user", stdio), ("lake", "workspace", http),
                                    ("outage", "workspace", down)):
        if name == "river" and http_only:
            continue
        grant = f'[[server]]\nscope="{scope}"\nname="{name}"\ntools=["echo","bad_schema"]\n' + definition
        if case == "scoped-auth" and name == "lake":
            grant += 'bearer_env="OMS_MCP_LAKE_TOKEN"\n'
        if name in allow:
            grant += '[[server.allow]]\ntool="echo"\narguments={text="ping"}\n'
        grants.append(grant)
    profile.write_text("\n".join(grants))
    profile.chmod(0o600)
    (user / "providers.json").write_text(json.dumps({"providers": [{
        "id": "fixture", "base_url": f"http://127.0.0.1:{model.server_port}",
        "reasoning_efforts": ["low"], "env_keys": {"api_key": "MCP_MODEL_FIXTURE_KEY"}}]}))
    env = dict(HOME=str(home), SAKANA_HOME=str(user), PATH=os.defpath,
               TERM="xterm-256color", SAKANA_THEME="dark", SAKANA_PROVIDER="fixture",
               SAKANA_MODEL="local", MCP_MODEL_FIXTURE_KEY="local-model-token",
               MCP_TEST_AMBIENT="canary", NO_PROXY="127.0.0.1", RAYON_NUM_THREADS="1")
    if case == "scoped-auth":
        server.expected_token = "fixture-only-bearer-ack"
        env.update(SSL_CERT_FILE=str(base / "ca.pem"), OMS_MCP_LAKE_TOKEN=server.expected_token)
    return work, env, profile


def run(binary, case, base, journal, cache, http_only=False):
    interactive = case.startswith("tui-")
    selected = case != "no-profile"
    # In TUI cases, the stdio call always needs an explicit user decision.
    allow = {"river", "lake"} if not interactive else (set() if http_only else {"lake"})
    tls = None
    if case == "scoped-auth":
        from provider_presets import ephemeral_tls

        tls = ephemeral_tls(base, ("localhost",))
    with listener(HttpMcp, tls) as mcp, listener(Model) as model:
        mcp.journal = journal
        model.argument = "different" if case == "headless-mismatch" else "ping"
        model.names, model.requests, model.receipts = [], [], set()
        rendered = None
        work, env, profile = workspace(base, journal, model, mcp, allow, case, http_only)
        # Share only this test run's compiled Wasmtime components. Each case
        # still gets a fresh home, session, explicit grants and workspace.
        env["XDG_CACHE_HOME"] = str(cache)
        if sys.platform == "darwin":
            lib = Path(env["HOME"]) / "Library"
            lib.mkdir(exist_ok=True)
            (lib / "Caches").symlink_to(cache, target_is_directory=True)
        args = ["--permission-mode", "read-only", "--no-web-search"]
        if case == "network-denied":
            args.append("--deny-network")
        if selected:
            args += ["--mcp-profile", str(profile)]
        if interactive:
            from login_picker import terminal

            with terminal(binary, env, work, *args) as (send, see, _, submit, _):
                see("Ask OMS", timeout=60)
                # Neither alternate tool-detail view can hide the real
                # approval surface or advance a tool before the user's decision.
                detail = "detailed" if case == "tui-allow" else "compact"
                submit(f"/verbosity {detail}")
                see(f"Tool detail: {detail}", timeout=15)
                submit(PROMPT)
                see("MCP tool approval", timeout=60)
                see("lake" if http_only else "river", timeout=10)
                see("echo", timeout=10)
                see("Arguments:", timeout=10)
                see("ping", timeout=10)
                see("F8 allow once", timeout=10)
                assert not any(r.get("transport") == ("http" if http_only else "stdio") and r.get("method") == "tools/call"
                               for r in journal_rows(journal)), "call reached server before decision"
                # Enter is the safe default; permission requires an actual F8.
                send(b"\x1b[19~" if case == "tui-allow" else b"\r")
                see(DONE, timeout=60)
                for receipt in model.receipts:
                    see("confirmed_" + receipt, timeout=10)
                submit("/mcp")
                see("MCP session", timeout=15)
                if not http_only:
                    see("user/river: connected", timeout=15)
                see("workspace/lake: connected", timeout=15)
                see("workspace/outage: unavailable", timeout=15)
                see("echo", timeout=15)
                see("bad_schema (input schema unsupported", timeout=15)
        else:
            result = subprocess.run([binary, *args, "exec", "--json", PROMPT],
                                    cwd=work, env=env, text=True,
                                    capture_output=True, timeout=110, check=False)
            assert result.returncode == 0, (case, result.returncode, result.stderr, result.stdout[-850:])
            rendered = result.stdout
            events = [json.loads(l) for l in result.stdout.splitlines()]
            assert events[-1]["type"] == "turn.completed" and DONE in result.stdout, (case, events)
        rows = journal_rows(journal)
        offered = len(model.names)
        healthy = {"http"} if http_only else {"stdio", "http"}
        if case in ("pin-mismatch", "network-denied"):
            healthy.discard("http")
        expected = len(healthy) if selected else 0
        assert offered == expected and len(set(model.names)) == expected, (case, model.names, rows)
        assert len(model.requests) == expected + 1, (case, len(model.requests), model.names)
        assert all(NOTE not in json.dumps(body) for body in model.requests), case
        assert not any(r.get("ambient_marker") or r.get("provider_key")
                       or r.get("other_server_token") or r.get("unexpected_route") or r.get("unexpected_auth")
                       for r in rows), (case, rows)
        if case == "scoped-auth":
            assert any(r.get("saw_expected_auth") for r in rows), (case, rows)
            assert mcp.expected_token not in rendered and all(
                mcp.expected_token not in json.dumps(body) for body in model.requests), case
        if not selected:
            assert not rows, (case, rows)
            return
        live = {r["transport"] for r in rows if r.get("method") == "tools/list"}
        assert live == healthy, (case, rows)
        assert any(r.get("started") == "stdio" for r in rows) == (not http_only), (case, rows)
        if case == "network-denied":
            assert not any(r.get("transport") in {"http", "unavailable"} for r in rows), rows
        else:
            assert any(r.get("transport") == "unavailable" for r in rows), (case, rows)
        calls = [r for r in rows if r.get("method") == "tools/call"]
        success = set(healthy)
        if case == "headless-mismatch":
            success.clear()
        if case == "tui-deny":
            success.discard("http" if http_only else "stdio")
        assert len(calls) == len(success) and {r["transport"] for r in calls} == success, (case, calls)
        outputs = []
        for step, next_request in enumerate(model.requests[1:]):
            result_items = [i for i in next_request["input"] if i.get("type") == "function_call_output"
                            and i.get("call_id") == f"fixture-call-{step}"]
            assert len(result_items) == 1, (case, next_request["input"], step)
            outputs.append(json.dumps(result_items[0]["output"]))
        for call in calls:
            assert call["name"] == "echo" and call["args"] == {"text": "ping"}, (case, call)
            assert sum(call["receipt"] in s for s in outputs) == 1, (case, call, outputs)
        expected_receipts = {r["receipt"].rsplit(" / ", 1)[1] for r in calls}
        assert model.receipts == expected_receipts, (case, model.receipts, expected_receipts)
        if rendered is not None:
            for receipt in expected_receipts:
                assert "confirmed_" + receipt in rendered, (case, rendered)
        denied = [s for s in outputs if not any(c["receipt"] in s for c in calls)]
        assert len(denied) == expected - len(success), (case, denied)
        for message in denied:
            assert any(t in message.lower() for t in ("deni", "approv", "authoriz", "declin")), (case, message)


def self_test(base):
    """Smoke-test the fixture's two real wire paths before the OMS integration."""
    calls = [{"jsonrpc": "2.0", "id": 1, "method": "server/discover"},
             {"jsonrpc": "2.0", "id": 2, "method": "initialize"},
             {"jsonrpc": "2.0", "method": "notifications/initialized"},
             {"jsonrpc": "2.0", "id": 3, "method": "tools/list"},
             {"jsonrpc": "2.0", "id": 4, "method": "tools/call",
              "params": {"name": "echo", "arguments": {"text": "ping"}}}]
    journal = base / "journal"
    stdout = subprocess.run([sys.executable, "-I", "-B", str(FIXTURE), str(journal)],
                            input="".join(json.dumps(i) + "\n" for i in calls),
                            text=True, capture_output=True, check=True, timeout=5,
                            env={"PATH": os.defpath}).stdout
    stdio = {r["id"]: r for r in map(json.loads, stdout.splitlines())}
    assert stdio[1]["error"]["code"] == -32601
    assert stdio[2]["result"]["protocolVersion"] == "2025-11-25"
    assert stdio[3]["result"]["tools"][0]["name"] == "echo"
    with listener(HttpMcp) as httpd:
        httpd.journal = journal
        http = {}
        for call in (calls[0], calls[3], calls[4]):
            req = Request(f"http://127.0.0.1:{httpd.server_port}/mcp", data=json.dumps(call).encode(),
                          headers={"Content-Type": "application/json"})
            with urlopen(req, timeout=3) as response:
                reply = json.load(response)
                http[reply["id"]] = reply["result"]
        assert http[1]["supportedVersions"] == ["2026-07-28"]
        assert http[3]["tools"][0]["name"] == "echo"
    receipts = {r["transport"]: r["receipt"] for r in journal_rows(journal) if "receipt" in r}
    assert stdio[4]["result"]["content"][0]["text"] == receipts["stdio"]
    assert http[4]["content"][0]["text"] == receipts["http"]


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        with tempfile.TemporaryDirectory() as tmp:
            self_test(Path(tmp))
        print("MCP fixture wire self-test passed (does not test OMS)")
    else:
        binary = str(Path(sys.argv[1]).resolve(strict=True))
        # Optional developer-only subset if a host lacks a stdio sandbox.
        # Hosted CI always uses the full matrix; never automatically skip it.
        http_only = sys.argv[2:] == ["--http-only"]
        if sys.argv[2:] and not http_only:
            raise SystemExit("usage: mcp_session.py OMS [--http-only]")
        with tempfile.TemporaryDirectory(dir=Path.home(), prefix=".oms-mcp-test-") as tmp:
            root = Path(tmp)
            cache = root / "wasmtime-cache"
            cache.mkdir(mode=0o700)
            for name in ("no-profile", "headless-allow", "headless-mismatch",
                         "network-denied", "pin-mismatch", "scoped-auth", "tui-allow", "tui-deny"):
                base = root / name
                base.mkdir(mode=0o700)
                with tempfile.TemporaryDirectory(prefix="oms-mcp-journal-") as scratch:
                    run(binary, name, base, Path(scratch) / "journal", cache, http_only)
                print("native MCP session" + (" (HTTP only)" if http_only else "") + ":",
                      name, "passed", flush=True)
