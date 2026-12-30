"""Exercise real OMS exec, its three editor implementations and an installed clangd.
Uses only a disposable workspace/home and a scripted loopback Responses peer.
Usage: python3 scripts/lsp_smoke.py path/to/oms /absolute/path/to/clangd
No external model call, package installation, provider account or API key.
"""
import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


SDK_TOKEN = "oms_missing_sdk_value"


def sdk_source(linux):
    # Keep every header in use outside the expression we deliberately break.
    # Clang can drop a whole malformed expression from its AST; putting puts()
    # beside the unknown identifier then fabricates an unused-stdio warning.
    netdb = "#include <netdb.h>\n" if linux else ""
    # A complete type and one of its fields, not a pointer to a forward
    # declaration. glibc's netdb.h also needs the distro's rpc/netdb.h.
    use_netdb = ("    const struct addrinfo hints = {0};\n"
                 "    if (hints.ai_flags != 0) return EXIT_FAILURE;\n") if linux else ""
    return ("#include <stdio.h>\n#include <stdlib.h>\n" + netdb
            + "int sdk_example(void) {\n" + use_netdb
            + '    if (fputs("sdk", stdout) == EOF) return EXIT_FAILURE;\n'
            + "    return EXIT_SUCCESS;\n}\n")


def require_sdk_error(reply, source):
    # This ASCII fixture uses the same one-based UTF-16 range as the CLI.
    before, token, rest = source.partition(SDK_TOKEN)
    if not token or token in rest:
        raise ValueError("SDK fixture must contain exactly one diagnostic marker")
    line = before.count("\n") + 1
    column = len(before.rsplit("\n", 1)[-1]) + 1
    prefix = f"standard.c:{line}:{column}-{line}:{column + len(token)} error:"
    if not any(text.startswith(prefix) and token in text[len(prefix):]
               for text in map(str.strip, reply.splitlines())):
        raise RuntimeError(f"missing SDK compiler error at {prefix} {token}: {reply}")


def run(binary, clangd, default_discovery=False):
    clean = '#include "api.h"\nint main(void) { return answer(); }\n'
    bad = clean.replace("answer()", "miss_one")
    final = clean.replace("answer()", "miss_two")
    shifted = "// Only a line number changed.\n" + final
    def mixed_call(before, after, mark):
        patch = (f"*** Begin Patch\n*** Update File: api.h\n@@\n-int {before}(void);\n+int {after}(void);\n"
                 f"*** Update File: demo.c\n@@\n-int main(void) {{ return answer(); }}\n"
                 f"+// {mark}\n+int main(void) {{ return answer(); }}\n*** End Patch")
        return ("apply_patch", {"input": patch})

    calls = [
        ("read_file", {"path": "demo.c"}),
        ("write_file", {"path": "demo.c", "content": bad}),
        ("edit_file", {"file_path": "demo.c", "old_string": "miss_one", "new_string": "answer()"}),
        ("apply_patch", {"input": "*** Begin Patch\n*** Update File: demo.c\n@@\n-int main(void) { return answer(); }\n+int main(void) { return miss_two; }\n*** End Patch"}),
        ("write_file", {"path": "demo.c", "content": shifted}),
        ("write_file", {"path": "demo.c", "content": clean}),
        mixed_call("answer", "alternative", "rename declaration"),
        mixed_call("alternative", "answer", "restore declaration"),
    ]
    # Creating a fresh C file is a positive SDK check: a missing standard
    # header is then a NEW diagnostic, not a pre-existing invisible error.
    sdk_c = sdk_source(sys.platform == "linux")
    if sys.platform in ("darwin", "linux"):
        calls.extend([
            ("write_file", {"path": "standard.c", "content": sdk_c}),
            ("edit_file", {"file_path": "standard.c", "old_string": "EXIT_SUCCESS",
                           "new_string": SDK_TOKEN}),
            ("edit_file", {"file_path": "standard.c", "old_string": SDK_TOKEN,
                           "new_string": "EXIT_SUCCESS"}),
        ])
    uapi_c = ('#include <linux/time.h>\n'
              'long long ticks(struct __kernel_timespec t) { return t.tv_sec; }\n')
    if sys.platform == "linux":
        calls.extend([
            ("write_file", {"path": "uapi.c", "content": uapi_c}),
            ("edit_file", {"file_path": "uapi.c", "old_string": "tv_sec",
                           "new_string": "oms_missing_time_field"}),
            ("edit_file", {"file_path": "uapi.c", "old_string": "oms_missing_time_field",
                           "new_string": "tv_sec"}),
        ])
    replies = []

    class Peer(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def reply(self, mime, data):
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.reply("application/json", b'{"data":[{"id":"local-test"}]}')

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            n = len(replies)
            replies.append([m["output"] for m in req.get("input", [])
                            if m.get("type") == "function_call_output"])
            if n < len(calls):
                name, args = calls[n]
                item = {"type": "function_call", "call_id": f"edit-{n}", "name": name,
                        "arguments": json.dumps(args)}
                event = {"type": "response.output_item.done", "output_index": 0, "item": item}
            else:
                event = {"type": "response.output_text.delta", "delta": "done"}
            frames = [event, {"type": "response.completed", "response": {}}]
            self.reply("text/event-stream", "".join(f"data: {json.dumps(e)}\n\n" for e in frames).encode())

    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Peer) as server:
        root = Path(tmp).resolve()
        work, home = root / "work", root / "home"
        work.mkdir()
        home.mkdir()
        (work / "api.h").write_text("int answer(void);\n")
        (work / "demo.c").write_text(clean)
        env = {k: os.environ[k] for k in ("PATH", "LANG", "SYSTEMROOT", "WINDIR") if k in os.environ}
        env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
                   XDG_CONFIG_HOME=str(home), XDG_CACHE_HOME=str(root / "cache"), NO_PROXY="127.0.0.1",
                   SAKANA_BASE_URL=f"http://127.0.0.1:{server.server_port}", SAKANA_MODEL="local-test")
        if not default_discovery:
            env.update(OMS_LSP_C_WORKSPACE=str(work), OMS_LSP_CLANGD=str(clangd))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            proc = subprocess.run([str(binary), "--deny-network", "--no-web-search", "exec", "--json", "Edit demo.c"],
                                  cwd=work, env=env, capture_output=True, text=True, timeout=150, check=False)
        finally:
            server.shutdown()
        if proc.returncode != 0:
            raise RuntimeError(f"CLI exited {proc.returncode}: {proc.stderr[-1000:]}")
        completed = clean.replace("int main", "// rename declaration\n// restore declaration\nint main")
        if (len(replies) != len(calls) + 1 or (work / "demo.c").read_text() != completed
                or (work / "api.h").read_text() != "int answer(void);\n"):
            raise RuntimeError(f"did not complete all three edits: {replies!r}")
        observations = [r[-1] for r in replies[2:]]
        expected = [
            ("[LSP demo.c: 1 new, 0 cleared]", "error:", "miss_one"),
            ("[LSP demo.c: 0 new, 1 cleared]",),
            ("[LSP demo.c: 1 new, 0 cleared]", "error:", "miss_two"),
            ("[LSP demo.c: 0 new, 0 cleared]",),
            ("[LSP demo.c: 0 new, 1 cleared]",),
            ("[LSP demo.c: 1 new, 0 cleared]", "[LSP api.h: 0 new, 0 cleared]", "answer"),
            ("[LSP demo.c: 0 new, 1 cleared]", "[LSP api.h: 0 new, 0 cleared]"),
        ]
        if sys.platform in ("darwin", "linux"):
            if (work / "standard.c").read_text() != sdk_c:
                raise RuntimeError("did not restore the standard-header fixture")
            expected.extend([
                ("[LSP standard.c: 0 new, 0 cleared]",),
                ("[LSP standard.c: 1 new, 0 cleared]",),
                ("[LSP standard.c: 0 new, 1 cleared]",),
            ])
        if sys.platform == "linux":
            if (work / "uapi.c").read_text() != uapi_c:
                raise RuntimeError("did not restore the native UAPI header fixture")
            expected.extend([
                ("[LSP uapi.c: 0 new, 0 cleared]",),
                ("[LSP uapi.c: 1 new, 0 cleared]", "oms_missing_time_field"),
                ("[LSP uapi.c: 0 new, 1 cleared]",),
            ])
        if len(observations) != len(expected) or len(calls) != len(expected) + 1:
            raise RuntimeError("incomplete installed-header smoke responses")
        for (name, args), reply, terms in zip(calls[1:], observations, expected):
            if "diagnostics unavailable" in reply or not all(term in reply for term in terms):
                raise RuntimeError(f"{name}: {reply}")
            if name == "edit_file" and args.get("new_string") == SDK_TOKEN:
                require_sdk_error(reply, sdk_c.replace("EXIT_SUCCESS", SDK_TOKEN))
            print(f"{name}: {reply.strip()}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oms", type=Path)
    parser.add_argument("clangd", type=Path)
    parser.add_argument("--default-discovery", action="store_true")
    options = parser.parse_args()
    run(options.oms.resolve(strict=True), options.clangd.resolve(strict=True), options.default_discovery)
