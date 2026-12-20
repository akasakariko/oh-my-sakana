"""A local-only MCP echo fixture. No real services, credentials or tool side effects."""
import json
import os
from http.server import BaseHTTPRequestHandler
from pathlib import Path
import secrets
import sys
import time

DESCRIPTION = "echo for the test"
NOTE = "SYNTHETIC_MCP_SERVER_NOTE"
SCHEMA = {"type": "object", "properties": {"text": {"type": "string", "description": "text"}},
          "required": ["text"], "additionalProperties": False}


def record(path, entry):
    if path is None:
        return
    # Separate processes (test/stdio) can write this disposable fixture journal.
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\n")


def answer(body, transport, journal):
    method = body["method"]
    info = {"method": method, "transport": transport}
    result, error = None, None
    if transport == "unavailable":
        error = {"code": -32000, "message": "local fixture unavailable"}
    elif method == "server/discover":
        if transport == "stdio":
            # Common original protocol servers only understand initialize.
            error = {"code": -32601, "message": "method not found"}
        else:
            result = {"resultType": "complete", "supportedVersions": ["2026-07-28"],
                      "capabilities": {"tools": {}}, "instructions": NOTE,
                      "ttlMs": 0, "cacheScope": "private"}
    elif method == "initialize":
        result = {"protocolVersion": "2025-11-25", "serverInfo": {"name": "fixture", "version": "1"},
                  "capabilities": {"tools": {}}, "instructions": NOTE}
    elif method.startswith("notifications/"):
        pass
    elif method == "tools/list":
        # A malformed tool's schema must not spoil this server's healthy echo.
        result = {"tools": [
            {"name": "echo", "description": DESCRIPTION, "inputSchema": SCHEMA},
            {"name": "bad_schema", "inputSchema": {"type": "object", "properties": {
                "score": {"type": "number", "multipleOf": 0}}}},
        ]}
    elif method == "tools/call":
        name, args = body["params"]["name"], body["params"].get("arguments", {})
        info.update(name=name, args=args)
        if name != "echo" or set(args) != {"text"} or not isinstance(args["text"], str):
            error = {"code": -32602, "message": "expected echo(text)"}
        else:
            # Only the actual server knows this receipt before the call returns.
            receipt = f"{transport} says {args['text']} / {secrets.token_hex(12)}"
            info["receipt"] = receipt
            result = {"content": [{"type": "text", "text": receipt}], "isError": False}
    else:
        error = {"code": -32601, "message": "method not found"}
    record(journal, info)
    if "id" not in body:
        return None
    if transport == "http" and result is not None:
        result["resultType"] = "complete"
    reply = {"jsonrpc": "2.0", "id": body["id"]}
    if error:
        reply["error"] = error
    else:
        reply["result"] = result
    return reply


class HttpMcp(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        if self.path not in ("/mcp", "/unavailable"):
            record(self.server.journal, {"unexpected_route": True})
            return self.send_error(404)
        # Check origin/tool-specific auth with fixed synthetic values. The
        # otherwise identical outage endpoint must get no credentials.
        token = getattr(self.server, "expected_token", None) if self.path == "/mcp" else None
        expected = "Bearer " + token if token else None
        if self.headers.get("Authorization") != expected:
            record(self.server.journal, {"unexpected_auth": True})
            return self.send_error(401)
        if expected is not None:
            record(self.server.journal, {"saw_expected_auth": True})
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        reply = answer(req, "http" if self.path == "/mcp" else "unavailable", self.server.journal)
        data = json.dumps(reply).encode() if reply is not None else b""
        self.send_response(200 if data else 202)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def do_GET(self):
        # Stateless; no standalone server-initiated stream.
        self.send_response(405)
        self.send_header("Allow", "POST")
        self.end_headers()

    do_DELETE = do_GET


def stdio(journal):
    record(journal, {"started": "stdio", "ambient_marker": "MCP_TEST_AMBIENT" in os.environ,
                     "provider_key": "MCP_MODEL_FIXTURE_KEY" in os.environ,
                     "other_server_token": "OMS_MCP_LAKE_TOKEN" in os.environ})
    for line in sys.stdin:
        response = answer(json.loads(line), "stdio", journal)
        if response is not None:
            print(json.dumps(response), flush=True)


def readonly_stdio():
    """A normal stdio peer for MXC: stdout replies, no filesystem writes."""
    for key in ("MCP_TEST_AMBIENT", "MCP_MODEL_FIXTURE_KEY", "OMS_MCP_LAKE_TOKEN"):
        assert key not in os.environ, "stdio inherited an unrelated environment variable"
    initialized = listed = called = False
    for line in sys.stdin:
        req = json.loads(line)
        method = req["method"]
        if method == "initialize":
            initialized = True
        elif method == "tools/list":
            assert initialized, "catalog requested before initialization"
            listed = True
        elif method == "tools/call":
            assert listed and not called, "expected one call after discovery"
            assert req["params"]["name"] == "echo"
            assert req["params"]["arguments"] == {"text": "ping"}
        response = answer(req, "stdio", None)
        if method == "tools/call":
            called = True
            response["result"]["content"][0]["text"] += f" / fixture-pid={os.getpid()}"
        if response is not None:
            print(json.dumps(response), flush=True)
    if called:
        # Stand in for bounded server cleanup. Closing the pipe alone is not
        # sufficient for the parent test's ten-second process ownership check.
        time.sleep(20)


if __name__ == "__main__":
    if sys.argv[1:] == ["--read-only-fixture"]:
        readonly_stdio()
    else:
        stdio(Path(sys.argv[1]))
