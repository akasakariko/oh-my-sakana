#!/usr/bin/env python3
"""Exercise actual stdio language servers, not mocks or a simulated parser.

This fast check is complementary to, not a substitute for, OMS native
sandbox/edit/undo coverage. Supply verified local binaries; never installs.
"""
import argparse
from collections import deque
import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time

ROOT = "file:///__oms_c_lsp_buffers/"
INFO = {"php": ("mago-server", "1.74.0"), "shell": ("shuck", "0.2.13"),
        "ruby": ("oms-ruby-prism", "1.4.0")}
SHUCK = {"shuck": {"showSyntaxErrors": True, "lint": {"select": [], "lint-sources": False},
                   "server": {"workspaceDiagnostics": {"enabled": False}}}}
CASES = {
    "php": ("diagnostic.php", "php", ["--threads", "1", "--no-extensions", "language-server",
                                      "--no-analyzer", "--no-linter", "--no-guard", "--no-formatter"],
            {}, '<?php\nfunction greet(): int { $tag="🌊"; return 1; }\n', '<?php\nfunction greet(): int { $tag="🌊"; return (1; }\n'),
    "shell": ("diagnostic.sh", "shellscript", ["--isolated", "server"], SHUCK,
              '#!/bin/bash\nmsg="🌊"; if true; then echo ok; fi', '#!/bin/bash\nmsg="🌊"; if true; then echo ok\n'),
    "ruby": ("diagnostic.rb", "ruby", [], {},
             'raise "🌊"; puts("ok")\r\n', 'raise "🌊"; puts("ok") )\r\n'),
    "cpp": ("diagnostic.cpp", "cpp",
            ["--background-index=0", "--use-dirty-headers", "--compile-commands-dir=/", "--enable-config=0",
             "--clang-tidy=0", "--pch-storage=memory", "-j=1"],
            {"fallbackFlags": ["-x", "c++", "-std=c++17", "-fno-modules", "-fno-implicit-modules",
                               "-fno-implicit-module-maps"]},
            '#include <vector>\n#include "values.h"\nint main() { (void)u8"🌊"; std::vector<int> v; return identity(int(v.size())); }\n',
            '#include <vector>\n#include "values.h"\nint main() { (void)u8"🌊"; std::vector<int> v; return identity(absent_name); }\n'),
}

def test(case, exe, root=ROOT, additional_flags=()):
    name, language, args, init, good, bad = CASES[case]
    uri = root + name
    encoding = "utf-32" if case == "shell" else "utf-16"
    if case == "cpp":
        init = {"fallbackFlags": init["fallbackFlags"] + list(additional_flags)}
    with tempfile.TemporaryDirectory(prefix="oms-real-lsp-") as work:
        # No project settings, model or network API. Nothing supplied in the
        # document is evaluated by this fixture. The native sandbox is tested
        # separately through OMS.
        env = {"PATH": "", "LANG": "C", "HOME": work, "RAYON_NUM_THREADS": "1"}
        with subprocess.Popen([str(exe), *args], cwd=work, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as proc:
            q = queue.Queue(maxsize=256)
            def feed():
                try:
                    while True:
                        headers = {}
                        for _ in range(32):
                            line = proc.stdout.readline(4097)
                            if line == b"\r\n":
                                break
                            if not line or len(line) > 4096:
                                raise ValueError("missing or oversized protocol header")
                            k, v = line.rstrip(b"\r\n").split(b":", 1)
                            headers[k.lower()] = v.strip()
                        n = int(headers[b"content-length"])
                        if not 0 < n <= 2 * 1024 * 1024:
                            raise ValueError("invalid frame size")
                        q.put(json.loads(proc.stdout.read(n)), timeout=1)
                except Exception as err:
                    try:
                        q.put(err, timeout=1)
                    except queue.Full:
                        pass
            threading.Thread(target=feed, daemon=True).start()
            def send(method, p=None, id=None):
                msg = {"jsonrpc":"2.0", "method":method}
                if p is not None: msg["params"] = p
                if id is not None: msg["id"] = id
                write(msg)
            def write(msg):
                b = json.dumps(msg, ensure_ascii=False).encode()
                proc.stdin.write(f"Content-Length: {len(b)}\r\n\r\n".encode() + b)
                proc.stdin.flush()
            def expect(match):
                end = time.monotonic() + 8
                seen = deque(maxlen=5)
                for _ in range(128):
                    left = end - time.monotonic()
                    if left <= 0: break
                    try: msg = q.get(timeout=left)
                    except queue.Empty: break
                    if isinstance(msg, Exception): raise msg
                    seen.append((msg.get("method"),msg.get("id")))
                    if "method" in msg and "id" in msg:
                        write({"jsonrpc":"2.0", "id":msg["id"], "error":{"code":-32601,"message":"Unsupported"}})
                    elif match(msg):
                        return msg
                raise RuntimeError(f"{case}: missing reply or exact-version diagnostics; last envelopes: {list(seen)}")
            try:
                send("initialize", {"rootUri":root, "processId":None, "initializationOptions":init,
                     "capabilities":{"general":{"positionEncodings":[encoding]},
                                     "textDocument":{"publishDiagnostics":{"versionSupport":True}}}}, 1)
                result = expect(lambda m: m.get("id")==1)["result"]
                print(f"{case} serverInfo={result.get('serverInfo')}", flush=True)
                info = result.get("serverInfo", {})
                pin = (info.get("name"), info.get("version"))
                if (case in INFO and pin != INFO[case]) or (case == "cpp" and
                        (pin[0] != "clangd" or not str(pin[1] or "").strip())):
                    raise RuntimeError(f"unexpected {case} package: {pin}")
                caps = result["capabilities"]
                if caps.get("positionEncoding", "utf-16") != encoding:
                    raise RuntimeError(f"server did not negotiate {encoding}")
                sync = caps["textDocumentSync"]
                print(f"{case} sync={sync!r} position={caps.get('positionEncoding','utf-16')}", flush=True)
                send("initialized", {})
                if case == "cpp":
                    # This ambiguous .h contains a C++ template, supplied
                    # only via the editor overlay, never a physical file.
                    header = root + "values.h"
                    send("textDocument/didOpen", {"textDocument":{"uri":header,
                         "languageId":"cpp","version":90,
                         "text":"#pragma once\ntemplate<class T> T identity(T value) { return value; }\n"}})
                    diag = expect(lambda m: m.get("method") == "textDocument/publishDiagnostics" and
                                  m.get("params",{}).get("uri") == header and m["params"].get("version") == 90)
                    if diag["params"]["diagnostics"]:
                        raise RuntimeError(f"could not parse C++ .h overlay: {diag}")
                previous = ""
                for v, text in enumerate([good, bad, good], 1):
                    if v == 1:
                        send("textDocument/didOpen", {"textDocument":{"uri":uri,"languageId":language,"version":v,"text":text}})
                    else:
                        change = {"text":text}
                        if (sync.get("change") if isinstance(sync,dict) else sync) == 2:
                            rows = previous.split("\n")
                            change["range"] = {"start":{"line":0,"character":0},
                                               "end":{"line":len(rows)-1,"character":(len(rows[-1]) if encoding == "utf-32" else len(rows[-1].encode("utf-16-le"))//2)}}
                        send("textDocument/didChange", {"textDocument":{"uri":uri,"version":v},"contentChanges":[change]})
                    msg = expect(lambda m: m.get("method")=="textDocument/publishDiagnostics" and
                                 m.get("params",{}).get("uri")==uri and m["params"].get("version")==v)
                    issues = msg["params"]["diagnostics"]
                    if v == 2:
                        # Each error occurs after a supplementary-plane
                        # character. A byte or Unicode-scalar column is wrong.
                        lines = text.splitlines()
                        row, mark = {"cpp": (2, "absent_name"), "ruby": (0, " )"),
                                     "php": (1, "; }"), "shell": (1, None)}[case]
                        prefix = lines[row] if mark is None else lines[row][:lines[row].rindex(mark)]
                        if case == "ruby": prefix += " "
                        col = len(prefix.encode("utf-16-le")) // 2
                        def canonical_start(d):
                            pos = d["range"]["start"]
                            if encoding != "utf-32":
                                return pos
                            line, scalar = pos["line"], pos["character"]
                            if not 0 <= line < len(lines) or not 0 <= scalar <= len(lines[line]):
                                raise RuntimeError(("invalid UTF-32 coordinate", pos))
                            return {"line":line, "character":len(lines[line][:scalar].encode("utf-16-le"))//2}
                        if not any(d.get("severity") == 1 and canonical_start(d) ==
                                   {"line":row, "character":col} for d in issues):
                            raise RuntimeError((case,v,"no error at exact UTF-16 location",row,col,issues))
                    else:
                        if issues:
                            raise RuntimeError((case,v,"unexpected diagnostic in valid program",issues))
                    print(f"{case} v{v}: {len(issues)} diagnostics",flush=True)
                    previous = text
                send("shutdown", id=2)
                expect(lambda m: m.get("id")==2)
                send("exit")
                proc.wait(timeout=3)
                if proc.returncode != 0:
                    raise RuntimeError((case,proc.returncode))
            finally:
                if proc.poll() is None: proc.kill()

if __name__=="__main__":
    a = argparse.ArgumentParser(description=__doc__)
    a.add_argument("case", choices=CASES)
    a.add_argument("executable", type=Path)
    a.add_argument("--root", default=ROOT)
    a.add_argument("--cpp-flag", action="append", default=[])
    opt = a.parse_args()
    test(opt.case, opt.executable.resolve(strict=True), opt.root, opt.cpp_flag)
