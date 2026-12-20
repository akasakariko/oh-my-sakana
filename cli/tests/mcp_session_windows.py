"""Run native OMS + MXC stdio through a local, deterministic Responses turn."""
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

from mcp_session import DONE, FIXTURE, Model, NOTE, PROMPT, listener


class PeerLifetime:
    """Observe only the synthetic process, keeping its identity past PID reuse."""

    def __init__(self):
        self.kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        self.kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        self.kernel.OpenProcess.restype = wintypes.HANDLE
        self.kernel.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
        self.kernel.WaitForSingleObject.restype = wintypes.DWORD
        self.kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        self.kernel.CloseHandle.restype = wintypes.BOOL
        self.handle = None
        self.receipt = None
        self.error = None

    def observe(self, item):
        # Called while the fake model processes the tool result, before it
        # emits the assistant's final response and OMS shuts down.
        output = json.dumps(item.get("output", ""))
        match = re.search(r"stdio says ping / ([a-f0-9]{24}) / fixture-pid=(\d+)\b", output)
        assert match and item["call_id"] == "fixture-call-0", output
        assert self.handle is None, "duplicate tool result"
        self.receipt = match[1]
        self.handle = self.kernel.OpenProcess(0x00100000, False, int(match[2]))  # SYNCHRONIZE
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        assert self.kernel.WaitForSingleObject(self.handle, 0) == 0x102, "fixture was not live"

    def expect_stopped(self):
        assert self.error is None, self.error
        assert self.handle, "no process handle captured"
        assert self.kernel.WaitForSingleObject(self.handle, 10_000) == 0, "fixture outlived OMS"

    def close(self):
        if self.handle:
            self.kernel.CloseHandle(self.handle)


class WindowsModel(Model):
    def tool_output(self, item):
        super().tool_output(item)
        try:
            self.server.peer.observe(item)
        except (AssertionError, OSError) as exc:
            self.server.peer.error = exc


def run(binary, base):
    user, work, control, temp = (base / name for name in ("user", "work", "operator", "os-temp"))
    config = work / ".sakana"
    for path in (user, config, control, temp):
        path.mkdir(parents=True)
    server = work / "local fixture.py"
    shutil.copyfile(FIXTURE, server)
    command = json.dumps(str(Path(sys.executable).resolve(strict=True)), ensure_ascii=False)
    args = json.dumps(["-I", "-B", str(server), "--read-only-fixture"], ensure_ascii=False)
    definition = f'transport="stdio"\ncommand={command}\nargs={args}\n'
    (config / "config.toml").write_text("[runtime.mcp.servers.river]\n" + definition, encoding="utf-8")
    profile = control / "mcp.toml"
    grant = ('[[server]]\nscope="workspace"\nname="river"\ntools=["echo","bad_schema"]\n'
             + definition + '[[server.allow]]\ntool="echo"\narguments={text="ping"}\n').encode()
    profile.write_bytes(grant)
    digest = hashlib.sha256(grant).hexdigest()
    # Only OS paths and synthetic provider inputs belong in the app's env.
    keep = ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "USERPROFILE", "HOMEDRIVE",
            "HOMEPATH", "LOCALAPPDATA", "APPDATA")
    env = {key: os.environ[key] for key in keep if key in os.environ}
    env.update(PATH=str(Path(env["SYSTEMROOT"]) / "System32"), HOME=str(user),
               SAKANA_HOME=str(user), TEMP=str(temp), TMP=str(temp), NO_PROXY="127.0.0.1",
               SAKANA_PROVIDER="fixture", SAKANA_MODEL="local", MCP_MODEL_FIXTURE_KEY="model-only",
               MCP_TEST_AMBIENT="fixture-only", RAYON_NUM_THREADS="1")

    peer = PeerLifetime()
    try:
        with listener(WindowsModel) as model:
            model.argument, model.peer = "ping", peer
            model.names, model.requests, model.receipts = [], [], set()
            (user / "providers.json").write_text(json.dumps({"providers": [{
                "id": "fixture", "base_url": f"http://127.0.0.1:{model.server_port}",
                "reasoning_efforts": ["low"], "env_keys": {"api_key": "MCP_MODEL_FIXTURE_KEY"},
            }]}), encoding="utf-8")
            result = subprocess.run(
                [binary, "--permission-mode", "read-only", "--deny-network", "--no-web-search",
                 "--mcp-profile", str(profile), "--mcp-profile-sha256", digest,
                 "exec", "--json", PROMPT],
                cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                encoding="utf-8", timeout=110, check=False)
            assert result.returncode == 0, (result.returncode, result.stderr, result.stdout[-1200:])
            events = [json.loads(line) for line in result.stdout.splitlines()]
            assert events[-1]["type"] == "turn.completed", events
            assert len(model.names) == 1 and len(model.requests) == 2, (model.names, events)
            assert all(NOTE not in json.dumps(body) for body in model.requests)
            assert peer.error is None, peer.error
            assert peer.receipt and model.receipts == {peer.receipt}, (model.receipts, events)
            message = DONE + " confirmed_" + peer.receipt
            replies = [e["item"]["text"] for e in events
                       if e.get("item", {}).get("type") == "agent_message"]
            assert replies == [message], events
            peer.expect_stopped()
    finally:
        peer.close()


if __name__ == "__main__":
    if sys.platform != "win32" or len(sys.argv) != 2:
        raise SystemExit("usage on Windows: mcp_session_windows.py OMS.EXE")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory(dir=Path.home(), prefix="oms-mcp-mxc-") as tmp:
        run(binary, Path(tmp))
    print("Windows MXC native MCP initialize/list/call, model reply and owned exit passed")
