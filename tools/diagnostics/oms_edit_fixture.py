"""Real OMS editor + actual default-installed server fixture.

The loopback peer only chooses tool calls and records their real results: it
does not provide LSP messages, execute the edit, predict diagnostics or call a
model provider. No user configuration, execution override or API key is used.
"""
from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading


def tool_output_counts(text: str, name: str) -> tuple[int, int]:
    if ("diagnostics unavailable" in text.lower() or "timed out" in text.lower()
            or "truncated" in text.lower() or "not determined" in text.lower()):
        raise RuntimeError(f"{name}: expected a complete installed-server report, got: {text[:1800]}")
    pattern = r"\[LSP " + re.escape(name) + r": (\d+) new, (\d+) cleared\]"
    pairs = re.findall(pattern, text)
    if len(pairs) != 1:
        raise RuntimeError(f"{name}: missing/duplicate document-specific report in: {text[:1800]}")
    return tuple(map(int, pairs[0]))


def _under(work: Path, file: str) -> Path:
    path = Path(file)
    if path.is_absolute() or not path.parts or ".." in path.parts:
        raise ValueError(f"fixture file must be workspace-relative: {file!r}")
    return work / path


def run_scripted(binary: Path, calls: list[tuple[str, dict]],
                 initial: dict[str, str], final: dict[str, str], *, snapshots=None,
                 explicit_clangd_pin: Path | None = None) -> list[str]:
    """Return the actual model-visible output for each issued tool, in order."""
    binary = Path(binary).resolve(strict=True)
    traces = []
    snapshot_errors = []
    snapshots = snapshots or {}
    lock = threading.Lock()

    class LocalResponsesPeer(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def reply(self, mime, data):
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.reply("application/json", b'{"data":[{"id":"local-lsp-fixture"}]}')

        def do_POST(self):
            nbody = int(self.headers["Content-Length"])
            if not 0 < nbody <= 8 * 1024 * 1024:
                self.send_error(400)
                return
            req = json.loads(self.rfile.read(nbody))
            outputs = [x for x in req.get("input", [])
                       if isinstance(x,dict) and x.get("type")=="function_call_output"]
            with lock:
                n = len(traces)
                traces.append(outputs)
                # Check exact bytes after the commit and BEFORE telling the
                # model which next tool to invoke (including the repair).
                for file, value in snapshots.get(n-1, {}).items():
                    target = _under(work, file)
                    if not target.is_file() or target.read_bytes()!=value.encode():
                        snapshot_errors.append(f"edit {n-1}: unexpected bytes in {file}")
            if n < len(calls):
                tool, args = calls[n]
                event = {"type":"response.output_item.done", "output_index":0,
                         "item":{"type":"function_call", "call_id":f"lsp-edit-{n}",
                                 "name":tool, "arguments":json.dumps(args,ensure_ascii=False)}}
            else:
                event = {"type":"response.output_text.delta", "delta":"done"}
            frames = (event, {"type":"response.completed","response":{}})
            blob = "".join(f"data: {json.dumps(f)}\n\n" for f in frames).encode()
            self.reply("text/event-stream", blob)

    with tempfile.TemporaryDirectory(prefix="oms-installed-lsp-") as tmp:
        base = Path(tmp).resolve()
        work, home = base / "workspace", base / "home"
        work.mkdir(); home.mkdir()
        for file, content in initial.items():
            dst = _under(work, file)
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(content.encode())
        with ThreadingHTTPServer(("127.0.0.1", 0),LocalResponsesPeer) as server:
            env = {k:os.environ[k] for k in ("PATH","LANG","SYSTEMROOT","WINDIR") if k in os.environ}
            env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
                       XDG_CONFIG_HOME=str(home), XDG_CACHE_HOME=str(base/"cache"),
                       NO_PROXY="127.0.0.1", SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}",
                       SAKANA_MODEL="local-lsp-fixture")
            if explicit_clangd_pin is not None:
                env.update(OMS_LSP="1", OMS_LSP_C="1", OMS_LSP_CLANGD=str(explicit_clangd_pin))
            worker = threading.Thread(target=server.serve_forever,daemon=True)
            worker.start()
            try:
                result = subprocess.run([str(binary),"--deny-network","--no-web-search","exec",
                                         "--json","Apply the requested local test edits."],
                                        cwd=work,env=env,capture_output=True,text=True,
                                        check=False,timeout=180)
            finally:
                server.shutdown()
                worker.join(timeout=5)
        if result.returncode:
            raise RuntimeError(f"OMS exited {result.returncode}: {result.stderr[-1500:]}")
        if snapshot_errors:
            raise RuntimeError("; ".join(snapshot_errors))
        if len(traces)!=len(calls)+1:
            raise RuntimeError(f"expected {len(calls)} tool results, got {len(traces)-1}")
        for file,want in final.items():
            dst = _under(work,file)
            if not dst.is_file() or dst.read_bytes()!=want.encode():
                raise RuntimeError(f"OMS did not commit the expected final bytes to {file}")
        results=[]
        for i, payload in enumerate(traces[1:]):
            # In full-history mode earlier tool outputs can reappear. Do not
            # mistake one of those for evidence about the latest operation.
            here=[x.get("output") for x in payload if x.get("call_id")==f"lsp-edit-{i}"]
            if len(here)!=1 or not isinstance(here[0],str):
                raise RuntimeError(f"no unique model-visible result for edit {i}: {payload!r}")
            results.append(here[0])
        return results


def run_case(binary: Path, name: str, good: str, bad: str, extra_files=None, *,
             expected_location: tuple[int,int]|None=None, expected_message: str|None=None) -> int:
    """Exercise creation, introducing an error and restoring exact good bytes.

    expected_location is an optional 1-based (line, UTF-16 column) tuple, as
    rendered to the model (the native protocol uses 0-based coordinates).
    """
    if good==bad or not good or name in (extra_files or {}):
        raise ValueError("good and bad must differ and the target must be newly created")
    extras=dict(extra_files or {})
    calls=[
        ("write_file", {"path":name,"content":good}),
        ("read_file", {"path":name}),
        ("edit_file", {"file_path":name,"old_string":good,"new_string":bad}),
        ("write_file", {"path":name,"content":good}),
    ]
    created,_,broken,repaired = run_scripted(binary,calls,extras,{**extras,name:good},
                                            snapshots={0:{name:good},2:{name:bad}})
    clean=tool_output_counts(created,name)
    if clean!=(0,0):
        raise RuntimeError(f"{name}: valid new document must be clean: {created}")
    new,cleared=tool_output_counts(broken,name)
    if new<=0 or cleared!=0 or " error:" not in broken:
        raise RuntimeError(f"{name}: missing new error: {broken}")
    if expected_location is not None:
        line,column=expected_location
        if not re.search(r"(?m)^  "+re.escape(name)+f":{line}:{column}-[^\n]+ error:",broken):
            raise RuntimeError(f"{name}: missing exact error at {line}:{column}: {broken}")
    if expected_message is not None and expected_message not in broken:
        raise RuntimeError(f"{name}: expected message not found: {broken}")
    if tool_output_counts(repaired,name)!=(0,new):
        raise RuntimeError(f"{name}: not all {new} errors cleared: {repaired}")
    print(f"OMS {name}: 0 → {new} → 0; exact bytes restored",flush=True)
    return new
