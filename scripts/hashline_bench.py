"""Compare OMS editing tools with a scripted loopback Responses peer.

Run with uv run --with tiktoken scripts/hashline_bench.py path/to/oms
Each run uses the same workspace and tasks for both strategies. Count compact
JSON for instructions, tools and input on every request, and for each returned
function call or final text. These are o200k_base estimates for this script.
Temporary paths and snapshot values can change the counts between runs.
"""
import argparse
import json
import os
import re
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import tiktoken

ENCODING = tiktoken.get_encoding("o200k_base")
PATH = "example.txt"
# Original lines, zero-based slice to replace, replacement lines, external change.
TASKS = {
    "range": (["start"] + [f"    values.append(items[{i}].name.strip().lower())" for i in range(80)]
              + ["end"], 1, 81, ["    values.extend(names)"], None),
    "duplicate": (["one", "same", "two", "same"], 3, 4, ["updated"], None),
    "unicode-crlf": (["α", "寿司", "🐟"], 1, 2, ["魚"], None),
    "insert": (["one", "three"], 1, 1, ["two"], None),
    "delete": (["keep", "remove", "end"], 1, 2, [], None),
    "concurrent": (["a", "b", "c"], 1, 2, ["B"], 1),
    "other-line": (["a", "b", "c"], 1, 2, ["B"], 2),
}


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def tokens(value):
    return len(ENCODING.encode_ordinary(compact(value)))


def require(test, message):
    if not test:
        raise RuntimeError(message)


def edit_args(mode, observed, start, end, lines):
    if mode == "hashline":
        header, *rows = observed.splitlines()
        snapshot = re.match(r"\[snapshot ([0-9a-f]+),", header)[1]
        anchors = [row.split("|", 1)[0] for row in rows]
        edit = {"start": anchors[start], "lines": lines}
        if start == end:
            edit["op"] = "before"
        elif end > start + 1:
            edit["end"] = anchors[end - 1]
        return {"path": PATH, "snapshot": snapshot, "edits": [edit]}

    rows = observed.splitlines(keepends=True)
    replacement = "".join(line + ("\r\n" if "\r\n" in observed else "\n") for line in lines)
    # Give exact replacement enough preceding context to be unique, including
    # the neighboring line for an insertion. No deliberate failed first try.
    while observed.count("".join(rows[start:end])) != 1:
        require(start > 0, "cannot construct a unique exact replacement")
        start -= 1
        replacement = rows[start] + replacement
    return {"file_path": PATH, "old_string": "".join(rows[start:end]), "new_string": replacement}


def peer_env(root, home, port):
    env = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "SYSTEMROOT", "WINDIR", "LD_LIBRARY_PATH")}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home),
               SAKANA_BASE_URL=f"http://127.0.0.1:{port}", SAKANA_MODEL="local-test",
               XDG_CONFIG_HOME=str(home), XDG_CACHE_HOME=str(root / "cache"),
               RAYON_NUM_THREADS="2", NO_PROXY="127.0.0.1")
    return env


class ResponsesPeer(BaseHTTPRequestHandler):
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


def check_default_request(binary, root):
    """Disabled, absent, and enabled-minus-hashline must have identical prompts."""
    home, work = root / "home", root / "work"
    payloads = []
    class Peer(ResponsesPeer):
        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            payloads.append({k: req[k] for k in ("instructions", "tools", "input") if k in req})
            self.reply("text/event-stream", b'data: {"type":"response.output_text.delta","delta":"done"}\n\n'
                       b'data: {"type":"response.completed","response":{}}\n\n')

    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for enabled in (None, False, True):
                # Keep identical roots, executable, task, and local peer.
                config = ("" if enabled is None else
                          '[runtime.tool_activation.modules]\n"@std/hashline" = ' + str(enabled).lower() + "\n")
                (home / "config.toml").write_text(config)
                subprocess.run([binary, "--deny-network", "--no-web-search", "exec", "--json", "Reply done"],
                               cwd=work, env=peer_env(root, home, server.server_port),
                               capture_output=True, timeout=180, check=True)
        finally:
            server.shutdown()
    require(len(payloads) == 3, "expected one wire request per configuration")
    default, disabled, enabled = payloads
    extra = {"read_hashlines", "edit_hashlines"}
    require(all(t.get("name") not in extra for t in default["tools"])
            and {t.get("name") for t in enabled["tools"]} >= extra,
            "wrong default or opted-in tool list")
    enabled_count = len(enabled["tools"])
    enabled["tools"] = [t for t in enabled["tools"] if t.get("name") not in extra]
    require(default == disabled == enabled, "unused hashline changed the wire prompt")
    print(f"default/disabled: identical instructions, tool list and input "
          f"({len(default['tools'])} tools); opt-in: {enabled_count} tools", flush=True)


def run(binary, root, task, mode):
    source, start, end, lines, changed = TASKS[task]
    eol = "\r\n" if task == "unicode-crlf" else "\n"

    def content(rows):
        return (eol.join(rows) + eol).encode()

    latest = list(source)
    if changed is not None:
        latest[changed] = "external"
    expected = content(latest[:start] + lines + latest[end:])
    work = root / "work"
    file = work / PATH
    file.write_bytes(content(source))
    home = root / "home"
    hashed = mode == "hashline"
    read, edit = ("read_hashlines", "edit_hashlines") if hashed else ("read_file", "edit_file")
    (home / "config.toml").write_text(
        '[runtime.tool_activation.modules]\n"@std/apply-patch" = false\n'
        f'"@std/edit-file" = {str(not hashed).lower()}\n"@std/hashline" = {str(hashed).lower()}\n'
    )
    inputs, outputs = [], []
    attempts = 0

    class Peer(ResponsesPeer):
        def do_POST(self):
            nonlocal attempts
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            inputs.append(tokens({k: request[k] for k in ("instructions", "tools", "input") if k in request}))
            n = len(inputs)
            if n == 1:
                offered.update(t.get("name") for t in request["tools"])
            if n == 3 and changed is not None and hashed:
                # The first edit raced an external writer. Retrying must not
                # hide a lost update or a missing refresh instruction.
                result = [m["output"] for m in request["input"]
                          if m.get("type") == "function_call_output"][-1]
                stale_checks.append(file.read_bytes() == content(latest)
                                    and "refresh with read_hashlines" in result)
            # Score expected bytes only after the run. The scripted peer, like a
            # model, must decide whether to retry from the tool's visible reply.
            acknowledged = False
            if n > 1 and n % 2 == 1:
                previous = [m["output"] for m in request["input"]
                            if m.get("type") == "function_call_output"][-1]
                acknowledged = (previous.strip() == "Updated file" if hashed else
                                previous.startswith(f"The file {PATH} has been updated."))
            if n % 2 == 1 and (acknowledged or attempts == 2):
                event = {"type": "response.output_text.delta", "delta": "done"}
                outputs.append(tokens("done"))
            else:
                name, args = read, {"path": PATH}
                if n % 2 == 0:
                    observed = [m["output"] for m in request["input"]
                                if m.get("type") == "function_call_output"][-1]
                    name, args = edit, edit_args(mode, observed, start, end, lines)
                    if attempts == 0 and changed is not None:
                        file.write_bytes(content(latest))
                    attempts += 1
                item = {"type": "function_call", "call_id": f"call{n}",
                        "name": name, "arguments": compact(args)}
                outputs.append(tokens(item))
                event = {"type": "response.output_item.done", "output_index": 0, "item": item}
            frames = [event, {"type": "response.completed", "response": {}}]
            self.reply("text/event-stream", "".join(f"data: {compact(e)}\n\n" for e in frames).encode())

    offered, stale_checks = set(), []
    with ThreadingHTTPServer(("127.0.0.1", 0), Peer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = peer_env(root, home, server.server_port)
        prompt = f"Edit {PATH}, replace zero-based lines [{start},{end}) with {compact(lines)}"
        try:
            proc = subprocess.run([binary, "--deny-network", "--no-web-search", "exec", "--json", prompt],
                                  cwd=work, env=env, capture_output=True, timeout=180, check=True)
        finally:
            server.shutdown()
    events = [json.loads(row) for row in proc.stdout.splitlines()]
    require(events and events[-1]["type"] == "turn.completed"
            and attempts > 0 and len(inputs) == 2 * attempts + 1,
            f"{mode}/{task}: incomplete tool run")
    require({read, edit} <= offered and "apply_patch" not in offered
            and ("edit_file" in offered) == (not hashed)
            and ("edit_hashlines" in offered) == ("read_hashlines" in offered) == hashed,
            f"{mode}/{task}: editing tools were not isolated as expected")
    if hashed and changed is not None:
        require(stale_checks == [True], f"{task} did not reject the stale edit safely")
    return int(file.read_bytes() == expected), attempts - 1, sum(inputs), sum(outputs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the built oms CLI")
    binary = parser.parse_args().binary.resolve()
    print("task mode successes retries input_tokens output_tokens")
    failed = []
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "home").mkdir()
        (root / "work").mkdir()
        check_default_request(binary, root)
        for mode in ("exact", "hashline"):
            results = []
            for task in TASKS:
                result = run(binary, root, task, mode)
                results.append(result)
                if not result[0]:
                    failed.append(f"{mode}/{task}")
                print(task, mode, *result, flush=True)
            success, retries, inputs, outputs = map(sum, zip(*results))
            print("total", mode, f"{success}/{len(results)}", retries, inputs, outputs, flush=True)
    if failed:
        raise SystemExit("Wrong final bytes: " + ", ".join(failed))


if __name__ == "__main__":
    main()
