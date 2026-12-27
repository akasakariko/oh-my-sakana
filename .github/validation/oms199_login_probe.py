"""Synthetic #195 OCI validation, ONLY public BASE and one fixed negative leaf.

No general checkout/patch argument. No credentials, model calls, or CI receipt
issuer. Run self-test on a detached checkout, run only on reviewed ephemeral CI.
"""
import ast
import hashlib
import http.client
import http.server
import inspect
import io
import json
import os
from pathlib import Path
import re
import selectors
import signal
import ssl
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
from types import SimpleNamespace
import urllib.parse

BASE = "b1aded55c4a4c5844131ea8aecca6e2bb821983a"
LEAF = "cli/src/prefs.rs"
OLD = b"        providers::set_startup_preference(namespace);"
NEW = b"        drop(namespace); // #195 synthetic loss of startup preference"
HARNESS = "cli/tests/login_smoke.py"
HARNESS_SHA = "f760fddd5269f0f93b7e653ecc990622245a0a9cf729079bec23ed9f49db1caf"
MODULES = ("agents_md_loader", "apply_patch", "base_system_prompt", "edit_file",
           "output_limit", "read_before_write", "session_title", "skills_loader")
UID = 10001
MiB = 1024 * 1024
BIN_MAX = 256 * MiB
LOG_MAX = 4 * MiB
CAPTURE_MAX = 8192
STATE_MAX = 128 * 1024
BODY_MAX = 128 * 1024
SOURCE_MAX = 64 * MiB
FILE_MAX = 16 * MiB
VENDOR_MAX = 4 * 1024 * MiB
EXPECTED_RED = "new bare OMS did not restore ChatGPT"
SCRIPT = Path(__file__).resolve()
GRAPH = ("login_smoke.py", "inline_grid.py", "login_picker.py",
         "provider_presets.py", "provider_switch.py", "pty_cleanup.py")


def check(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def sha_file(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        while data := f.read(MiB):
            h.update(data)
    return h.hexdigest()


def git(*args):
    return subprocess.check_output(["git", *args], timeout=30)


def blob(data):
    return hashlib.sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()


def overlay(data):
    check(data.count(OLD) == 1 and NEW not in data, "negative leaf differs from expected")
    return data.replace(OLD, NEW, 1)


def entries():
    out = {}
    for record in git("ls-tree", "-rlz", BASE).split(b"\0"):
        if not record:
            continue
        header, path = record.split(b"\t", 1)
        mode, kind, oid, size = header.decode("ascii").split()
        path = path.decode("utf-8")
        check(kind == "blob" and mode in ("100644", "100755", "120000")
              and not path.startswith("/") and all(p not in ("", ".", "..", ".git")
                                                       for p in path.split("/")),
              "unexpected public baseline entry")
        check(path not in out and int(size) <= FILE_MAX, "duplicate/oversized entry")
        out[path] = (mode, oid, int(size))
    check(0 < len(out) <= 2000 and sum(x[2] for x in out.values()) <= SOURCE_MAX,
          "baseline exceeds fixed limits")
    return out


def read_entry(root, name, mode):
    p = root / name
    st = p.lstat()
    if mode == "120000":
        check(stat.S_ISLNK(st.st_mode) and p.resolve(strict=True).is_relative_to(root),
              "unexpected source link")
        return os.fsencode(os.readlink(p))
    check(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_size <= FILE_MAX
          and bool(st.st_mode & 0o111) == (mode == "100755"), "unexpected source file")
    return p.read_bytes()


def verify(root, expected, negative=False):
    dirs = {p.as_posix() for n in expected for p in Path(n).parents}
    actual = set()
    proof = []
    for p in sorted(root.rglob("*")):
        name = p.relative_to(root).as_posix()
        if stat.S_ISDIR(p.lstat().st_mode):
            check(name in dirs, "unexpected directory")
            continue
        check(name in expected, "unexpected file")
        mode, oid, _ = expected[name]
        data = read_entry(root, name, mode)
        if negative and name == LEAF:
            check(data == overlay(git("show", f"{BASE}:{LEAF}")), "not fixed negative leaf")
        else:
            check(blob(data) == oid, f"source identity mismatch: {name}")
        actual.add(name)
        proof.append((name, mode, digest(data)))
    check(actual == expected.keys(), "incomplete source tree")
    check(digest((root / HARNESS).read_bytes()) == HARNESS_SHA, "oracle changed")
    hashes = {name: digest((root / f"std_modules/{name}/{name}.wasm").read_bytes())
              for name in MODULES}
    check(all((root / f"std_modules/{name}/{name}.wasm").read_bytes()
              .startswith(b"\0asm\x0d\0\x01\0") for name in MODULES), "wrong Wasm component")
    check(set(p.relative_to(root).as_posix() for p in (root / "std_modules").glob("*/*.wasm"))
          == {f"std_modules/{name}/{name}.wasm" for name in MODULES}, "Wasm scope changed")
    return {"tree_sha256": digest(json.dumps(proof, separators=(",", ":")).encode()),
            "leaf_sha256": digest((root / LEAF).read_bytes()), "wasm_sha256": hashes,
            "files": len(actual)}


def prepare(work):
    check(git("rev-parse", BASE).decode().strip() == BASE, "baseline not available")
    expected = entries()
    raw = git("archive", "--format=tar", BASE)
    check(len(raw) <= SOURCE_MAX + 4 * MiB, "archive too large")
    plus, minus = work / "restored", work / "negative"
    for root in (plus, minus):
        root.mkdir(mode=0o755)
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as tar:
            tar.extractall(root, filter="data")
        verify(root, expected)
    (minus / LEAF).write_bytes(overlay((plus / LEAF).read_bytes()))
    p, n = verify(plus, expected), verify(minus, expected, True)
    check(p["wasm_sha256"] == n["wasm_sha256"] and p["tree_sha256"] != n["tree_sha256"],
          "control identity mismatch")
    return plus, minus, expected, p, n


def verify_oracle_graph(root, expected):
    check({p.name for p in root.iterdir()} == set(GRAPH), "oracle import scope changed")
    graph = {}
    for name in GRAPH:
        path = root / name
        data = read_entry(root, name, "100644")
        check(blob(data) == expected[f"cli/tests/{name}"][1], "oracle module changed")
        graph[name] = digest(data)
    return graph


def copy_oracle_graph(source, root, expected):
    root.mkdir(mode=0o755)
    for name in GRAPH:
        data = (source / "cli/tests" / name).read_bytes()
        (root / name).write_bytes(data)
        (root / name).chmod(0o644)
    return verify_oracle_graph(root, expected)


def normalize_vendor_modes(work):
    """Only the freshly acquired public work/vendor copy; never a cache path.

    Open owned ordinary entries relative to held directory descriptors. Change
    read/traverse mode bits (not content, ownership or any write/exec bit on
    files). A linked/nonordinary/out-of-scope leaf fails closed, before either
    candidate can execute. This does not normalize the Rust installation.
    """
    owner = os.getuid()
    parent = os.open(work, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    visited, files, total, changed = 0, 0, 0, 0

    def same(a, b):
        return (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)

    def ordinary(st, is_dir, device):
        check(st.st_uid == owner and st.st_dev == device and not st.st_mode & 0o7022
              and (stat.S_ISDIR(st.st_mode) if is_dir
                   else stat.S_ISREG(st.st_mode) and st.st_nlink == 1),
              "vendor copy contains nonordinary, linked or non-owned entry")

    def widen(fd, before, bits):
        nonlocal changed
        mode = stat.S_IMODE(before.st_mode)
        after_mode = mode | bits
        if mode != after_mode:
            os.fchmod(fd, after_mode)
            changed += 1
        after = os.fstat(fd)
        check(same(before, after) and before.st_uid == after.st_uid
              and before.st_gid == after.st_gid and before.st_nlink == after.st_nlink
              and before.st_size == after.st_size and before.st_mtime_ns == after.st_mtime_ns
              and stat.S_IMODE(after.st_mode) == after_mode
              and after_mode & 0o222 == mode & 0o222,
              "vendor copy changed during mode normalization")
        return after

    def walk(fd, device, depth):
        nonlocal visited, files, total
        check(depth <= 64, "vendor directory depth exceeded")
        before = os.fstat(fd)
        ordinary(before, True, device)
        widen(fd, before, 0o555)
        names = os.listdir(fd)
        visited += len(names)
        check(visited <= 250000, "vendor entry cap exceeded")
        for name in sorted(names):
            st = os.stat(name, dir_fd=fd, follow_symlinks=False)
            is_dir = stat.S_ISDIR(st.st_mode)
            ordinary(st, is_dir, device)
            if not is_dir:
                files += 1
                total += st.st_size
                check(st.st_size <= 64 * MiB and total <= VENDOR_MAX,
                      "vendor byte cap exceeded")
            flags = os.O_RDONLY | os.O_NOFOLLOW | (os.O_DIRECTORY if is_dir else os.O_NONBLOCK)
            child = os.open(name, flags, dir_fd=fd)
            try:
                held = os.fstat(child)
                ordinary(held, is_dir, device)
                check(same(st, held), "vendor entry replaced before normalization")
                if is_dir:
                    walk(child, device, depth + 1)
                else:
                    widen(child, held, 0o444)
                named = os.stat(name, dir_fd=fd, follow_symlinks=False)
                ordinary(named, is_dir, device)
                check(same(held, named), "vendor entry replaced during normalization")
            finally:
                os.close(child)
        check(set(os.listdir(fd)) == set(names), "vendor directory entries changed")

    try:
        parent_st = os.fstat(parent)
        ordinary(parent_st, True, parent_st.st_dev)
        st = os.stat("vendor", dir_fd=parent, follow_symlinks=False)
        ordinary(st, True, parent_st.st_dev)
        fd = os.open("vendor", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
        try:
            held = os.fstat(fd)
            check(same(st, held), "vendor root replaced before normalization")
            walk(fd, parent_st.st_dev, 0)
            check(same(held, os.stat("vendor", dir_fd=parent, follow_symlinks=False)),
                  "vendor root replaced during normalization")
        finally:
            os.close(fd)
    finally:
        os.close(parent)
    check(files > 0, "empty vendor copy")
    return {"files": files, "bytes": total, "only_modes_changed": changed}


def verify_vendor_packages(vendor, lock_path, expected_count):
    """Bind the versioned directories to their public registry lock entries."""
    packages = tomllib.loads(lock_path.read_text())["package"]
    expected = {}
    for p in packages:
        source = p.get("source")
        if source is None:
            continue
        check(source == "registry+https://github.com/rust-lang/crates.io-index"
              and re.fullmatch(r"[0-9a-f]{64}", p.get("checksum", "")),
              "unexpected unlocked vendor source")
        name = f'{p["name"]}-{p["version"]}'
        check(name not in expected, "duplicate versioned vendor package")
        expected[name] = p["checksum"]
    check(len(expected) == expected_count and {x.name for x in vendor.iterdir()} == expected.keys(),
          "versioned vendor package set differs from lock")
    for name, checksum in expected.items():
        path = vendor / name / ".cargo-checksum.json"
        check(stat.S_ISREG(path.lstat().st_mode)
              and json.loads(path.read_bytes()).get("package") == checksum,
              "vendored package checksum differs from lock")
    return digest(json.dumps(expected, sort_keys=True, separators=(",", ":")).encode())


def dependency_seal(root, total_limit=VENDOR_MAX, file_limit=64 * MiB):
    """Bound and hash the downloaded ordinary toolchain/vendor inputs."""
    count, total = 0, 0
    h = hashlib.sha256()
    check(root.stat().st_mode & 0o001, "public dependency root not traversable by build UID")
    for p in sorted(root.rglob("*")):
        st = p.lstat()
        if stat.S_ISDIR(st.st_mode):
            check(st.st_mode & 0o001, "public dependency directory not traversable by build UID")
            continue
        check(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_mode & 0o004,
              "nonordinary or unreadable public dependency file")
        total += st.st_size
        count += 1
        check(count <= 250000 and total <= total_limit and st.st_size <= file_limit,
              "dependency bound exceeded")
        h.update(json.dumps([p.relative_to(root).as_posix(), st.st_mode & 0o777,
                             sha_file(p)], separators=(",", ":")).encode() + b"\n")
    check(count > 0, "missing dependency input")
    return {"files": count, "bytes": total, "sha256": h.hexdigest()}


def transformed_exercise(smoke):
    """Retain ORIGINAL login, browser, draft, dual-PTY assertions, not other cases."""
    source = inspect.getsource(smoke.exercise)
    needle = '            os.execve(binary, [binary, *args], child_env)'
    end = '        enter(master, "/effort high")'
    tail = '    finally:\n        stop(pid, master)'
    read = '                    screen.extend(os.read(master, 65536))'
    state = '        state = root / "cfg" / "state.json"'
    first = '        first_url = capture.read_text()\n'
    for s in (needle, end, tail, read, state):
        check(source.count(s) == 1, "oracle transcription mismatch")
    source = source[:source.index(end)] + tail + "\n"
    source = source.replace(needle, '            drop_to_fixture_user()\n' + needle)
    source = source.replace(read, '                    bounded_extend(screen, os.read(master, 65536))')
    source = source.replace(state, '        state = fixture_file("cfg/state.json", STATE_MAX)')
    # Register the first cancelled browser attempt before the second callback.
    check(source.count("\n" + first) == 1, "first attempt location changed")
    source = source.replace("\n" + first, "\n" + first + "        register_first(first_url, fixture)\n")
    second = '            assert second["model"] == "fixture-model" and DRAFT not in json.dumps(second["input"])'
    first_prompt = '        assert DRAFT in json.dumps(fixture.posts[0]["input"])'
    check(source.count(second) == source.count(first_prompt) == 1, "prompt oracle changed")
    source = source.replace(second, second + '\n            check_user_prompt(second, "second terminal only")')
    source = source.replace(first_prompt, first_prompt + '\n        check_user_prompt(fixture.posts[0], DRAFT)')
    tree = ast.parse(source)
    check("new bare OMS did not restore ChatGPT" in source and
          'restart reopened the browser' in source and
          'DRAFT not in json.dumps(second["input"])' in source and
          'manually submitted draft' in source, "required oracle omitted")
    return compile(tree, "<pinned-login-smoke-exercise>", "exec")


def smoke_module(test_dir):
    check(digest((test_dir / "login_smoke.py").read_bytes()) == HARNESS_SHA,
          "unexpected oracle source")
    sys.path.insert(0, str(test_dir))
    import login_smoke
    return login_smoke


def require_unprivileged(uid, gid):
    check(uid != 0 and gid != 0
          and os.getuid() == os.geteuid() == uid
          and os.getgid() == os.getegid() == gid,
          "fixture identity was not dropped")
    with open("/proc/self/status", encoding="ascii") as f:
        status = f.read()
    for name in ("CapInh", "CapPrm", "CapEff", "CapAmb"):
        check(re.search(rf"^{name}:\s+0+$", status, re.M),
              "fixture retained a usable capability")


def drop_to_fixture_user():
    os.setgroups([])
    os.setgid(UID)
    os.setuid(UID)
    require_unprivileged(UID, UID)


OPENER = """#!/usr/bin/python3 -I
import os, pathlib, sys, tempfile
if len(sys.argv) != 2:
    raise SystemExit(2)
data = sys.argv[1].encode("ascii") + b"\\n"
if len(data) > 8192 or b"\\n" in data[:-1] or b"\\r" in data:
    raise SystemExit(2)
dest = pathlib.Path(os.environ["OMS_TEST_BROWSER"])
parent = dest.parent
if not dest.is_absolute() or dest.name != "authorize" or parent.stat().st_uid != os.getuid():
    raise SystemExit(2)
with tempfile.NamedTemporaryFile(dir=parent, prefix=".authorize-", delete=False) as f:
    f.write(data)
    name = f.name
event = pathlib.Path(__file__).resolve().parent / "invocations"
fd = os.open(event, os.O_WRONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
try:
    if os.write(fd, b"+") != 1:
        raise SystemExit(2)
finally:
    os.close(fd)
os.replace(name, dest)
"""


def create_opener(folder):
    folder.mkdir(mode=0o755)
    folder.chmod(0o755)
    opener = folder / "xdg-open"
    opener.write_text(OPENER)
    opener.chmod(0o555)
    check(opener.stat().st_uid == os.geteuid(), "fixed opener owner")
    event = folder / "invocations"
    os.mkfifo(event, mode=0o622)
    event.chmod(0o622)
    return folder


class OpenerCounter:
    """Root-owned bounded marker pipe, independent of the capture string."""
    def __init__(self, folder):
        self.reader = os.open(folder / "invocations", os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        self.hold = os.open(folder / "invocations", os.O_WRONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        self.total = 0

    def count(self):
        while True:
            try:
                data = os.read(self.reader, 4)
            except BlockingIOError:
                return self.total
            check(data and data == b"+" * len(data) and self.total + len(data) <= 2,
                  "extra or invalid browser invocation")
            self.total += len(data)

    def close(self):
        os.close(self.hold)
        os.close(self.reader)


def check_user_prompt(request, expected):
    users = [item.get("content") for item in request["input"]
             if isinstance(item, dict) and item.get("role") == "user"]
    check(users == [expected], "fixture request did not contain its exact independent user prompt")


def check_directory(fd, uid, gid):
    st = os.fstat(fd)
    check(stat.S_ISDIR(st.st_mode) and st.st_uid == uid and st.st_gid == gid
          and st.st_mode & 0o022 == 0, "unexpected private fixture directory")


class FixtureFile:
    """Only ordinary, bounded app-UID capture/state via a pinned home dirfd."""
    def __init__(self, anchor, name, cap, uid=UID, gid=UID):
        check(name in ("authorize", "cfg/state.json"), "not a fixture file")
        self.anchor, self.name, self.cap = anchor, name, cap
        self.uid, self.gid = uid, gid

    def _read(self):
        fd = os.dup(self.anchor)
        try:
            parts = self.name.split("/")
            for part in parts[:-1]:
                child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                os.close(fd)
                fd = child
                check_directory(fd, self.uid, self.gid)
            raw = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            with os.fdopen(raw, "rb") as f:
                st = os.fstat(f.fileno())
                check(stat.S_ISREG(st.st_mode) and st.st_uid == self.uid and st.st_gid == self.gid
                      and st.st_nlink == 1 and not st.st_mode & 0o022
                      and st.st_size <= self.cap, "unexpected fixture file")
                data = f.read(self.cap + 1)
                after = os.fstat(f.fileno())
                check(len(data) == st.st_size == after.st_size
                      and st.st_mtime_ns == after.st_mtime_ns and len(data) <= self.cap,
                      "fixture file changed or exceeded bound")
                return data, st
        finally:
            os.close(fd)

    def read_bytes(self):
        return self._read()[0]

    def read_text(self):
        return self.read_bytes().decode("utf-8", "strict")

    def stat(self):
        return self._read()[1]

    def exists(self):
        try:
            self.stat()
            return True
        except FileNotFoundError:
            return False

    is_file = exists


def parse_attempt(raw, fixture_port):
    """A capture registers only a fresh actual fixture loopback callback."""
    check(0 < len(raw) <= CAPTURE_MAX and raw.endswith("\n")
          and not any(ord(c) < 32 or ord(c) > 126 for c in raw[:-1]),
          "invalid captured authorize URL")
    u = urllib.parse.urlsplit(raw[:-1])
    check((u.scheme, u.netloc, u.path, u.fragment)
          == ("https", "auth.openai.com", "/api/accounts/authorize", ""),
          "unexpected authorize destination")
    pairs = urllib.parse.parse_qs(u.query, keep_blank_values=True, strict_parsing=True,
                                  max_num_fields=24)
    check(all(len(v) == 1 and len(v[0]) <= 2048 for v in pairs.values()), "authorize fields")
    for key in ("state", "nonce", "code_challenge"):
        check(re.fullmatch(r"[A-Za-z0-9_-]{43}", pairs.get(key, [""])[0]),
              "invalid synthetic authorization field")
    check(pairs.get("response_type") == ["code"] and pairs.get("code_challenge_method") == ["S256"]
          and pairs.get("client_id") == ["dynamic_agent_client"], "unexpected authorization mode")
    target = urllib.parse.urlsplit(pairs.get("redirect_uri", [""])[0])
    check(target.scheme == "http" and target.hostname == "127.0.0.1"
          and target.path == "/auth/callback" and not target.query and not target.fragment
          and target.port is not None and target.netloc == f"127.0.0.1:{target.port}"
          and 1024 <= target.port <= 65535 and target.port != fixture_port,
          "unexpected callback destination")
    return target.port, pairs


def register_first(raw, fixture):
    check(not fixture.attempts and fixture.opener_counter.count() == 1,
          "first login attempt or opener count not exact")
    fixture.attempts.append(parse_attempt(raw, fixture.server_port))


def callback(capture, fixture, denied=False):
    check(not denied and len(fixture.attempts) == 1 and fixture.opener_counter.count() == 2,
          "unexpected second callback or opener count")
    port, pairs = parse_attempt(capture.read_text(), fixture.server_port)
    _, first = fixture.attempts[0]
    check(all(pairs[k] != first[k] for k in ("state", "nonce", "code_challenge")),
          "did not register a fresh second login attempt")
    fixture.attempts.append((port, pairs))
    fixture.challenge, fixture.nonce = pairs["code_challenge"][0], pairs["nonce"][0]
    query = urllib.parse.urlencode({"state": pairs["state"][0], "code": "fixture-grant",
                                    "client_id": "fixture-registered"})
    # Fixed captured loopback endpoint, direct HTTP, no proxies, no redirects.
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request("GET", "/auth/callback?" + query)
        response = conn.getresponse()
        check(response.status == 200 and response.getheader("Location") is None
              and response.read(4097) == b"Return to Oh My Sakana to check sign-in.",
              "unexpected loopback callback response")
    finally:
        conn.close()


def fixture_error_code(exc):
    # Only fixed public labels: exception messages can include request data.
    for cls, code in ((ssl.SSLEOFError, "tls-eof"), (ssl.SSLError, "tls-error"),
                      (BrokenPipeError, "broken-pipe"), (ConnectionResetError, "connection-reset"),
                      (TimeoutError, "timeout"), (OSError, "os-error"),
                      (RuntimeError, "fixture-check"), (AssertionError, "assertion")):
        if isinstance(exc, cls):
            return code
    return "other"


def inspect_fixture(fixture, counter, observed):
    # Snapshot after joining HTTP handlers. Always sample each independent gate.
    try:
        opened = counter.count()
    except (RuntimeError, OSError):
        opened = "invalid"
    return {"provisional_exercise": observed, "first_server_error": fixture.first_failure,
            "connections": min(fixture.connection_count, 65),
            "https_requests": min(fixture.request_count, 49),
            "registered_attempts": len(fixture.attempts), "browser_openings": opened}


def accept_fixture(state):
    check(state["first_server_error"] is None
          and state["registered_attempts"] == 2 and state["browser_openings"] == 2,
          "login fixture failed; see the bounded diagnostic")


def fixture_server(smoke):
    class BoundedOpenAI(smoke.OpenAI):
        def admit(self):
            with self.server.request_gate:
                self.server.request_count += 1
                check(self.server.request_count <= 48, "fixture request count exceeded")

        def do_GET(self):
            self.server.worker.stage = "get-admission"
            self.admit()
            self.server.worker.stage = "get-response"
            super().do_GET()

        def do_POST(self):
            self.server.worker.stage = "post-admission"
            self.admit()
            lengths = self.headers.get_all("Content-Length") or []
            check(len(lengths) == 1 and re.fullmatch(r"[0-9]{1,6}", lengths[0])
                  and int(lengths[0]) <= BODY_MAX and not self.headers.get("Transfer-Encoding"),
                  "fixture request body bound")
            self.server.worker.stage = "post-response"
            super().do_POST()

    class BoundedProxy(smoke.Proxy):
        def do_CONNECT(self):
            self.server.worker.stage = "proxy-connect"
            if self.path not in {smoke.AUTH + ":443", smoke.API + ":443"}:
                return self.send_error(403)
            self.send_response_only(200, "Connection Established")
            self.end_headers()
            self.server.worker.stage = "tls-handshake"
            with self.server.tls.wrap_socket(self.connection, server_side=True) as sock:
                self.server.worker.stage = "https-headers"
                BoundedOpenAI(sock, self.client_address, self.server)

    class BoundedServer(http.server.ThreadingHTTPServer):
        daemon_threads = False
        block_on_close = True

        def __init__(self):
            self.slots = threading.BoundedSemaphore(8)
            self.request_gate = threading.Lock()
            self.request_count = 0
            self.connection_count = 0
            self.first_failure = None
            self.worker = threading.local()
            super().__init__(("127.0.0.1", 0), BoundedProxy)

        def get_request(self):
            conn, addr = super().get_request()
            conn.settimeout(12)
            return conn, addr

        def process_request(self, request, addr):
            self.connection_count += 1
            over = self.connection_count > 64
            if over or not self.slots.acquire(blocking=False):
                self.note_failure("accept", "connection-limit" if over else "concurrency-limit")
                self.shutdown_request(request)
                return
            try:
                super().process_request(request, addr)
            except BaseException:
                self.slots.release()
                raise

        def process_request_thread(self, request, addr):
            try:
                super().process_request_thread(request, addr)
            finally:
                self.slots.release()

        def note_failure(self, stage, cause):
            # Never retain an exception object, traceback, address or request bytes.
            with self.request_gate:
                if self.first_failure is None:
                    self.first_failure = (stage, cause)

        def handle_error(self, request, addr):
            self.note_failure(getattr(self.worker, "stage", "proxy-read"),
                              fixture_error_code(sys.exc_info()[1]))

    return BoundedServer()


def initialize_fixture_home(smoke, root, port, public_ca, opener_dir, uid, gid):
    """Executed AS app UID, never create its files as root then chown them."""
    require_unprivileged(uid, gid)
    ca_mode = public_ca.stat()
    check(stat.S_ISREG(ca_mode.st_mode) and ca_mode.st_mode & 0o777 == 0o444,
          "expected only the read-only public CA")
    # A real certificate parse with the app's access, not a metadata proxy.
    ssl.create_default_context(cafile=str(public_ca))
    old_umask = os.umask(0o077)
    try:
        work, capture, env = smoke.setup(root, SimpleNamespace(server_port=port))
    finally:
        os.umask(old_umask)
    env["SSL_CERT_FILE"] = str(public_ca)
    env["PATH"] = str(opener_dir) + ":" + os.defpath
    check((opener_dir / "xdg-open").stat().st_mode & 0o777 == 0o555, "fixed opener mode")
    expected = {"PATH": str(opener_dir) + ":" + os.defpath, "HOME": str(root),
                "SAKANA_HOME": str(root / "cfg"), "SAKANA_THEME": "dark",
                "TERM": "xterm-256color", "OMS_TEST_BROWSER": str(root / "authorize"),
                "SSL_CERT_FILE": str(public_ca), "HTTPS_PROXY": f"http://127.0.0.1:{port}"}
    check(work == root / "work" and capture == root / "authorize"
          and env == expected and not capture.exists(), "oracle setup scope changed")
    for path in (root, work, root / "xdg-open"):
        st = path.lstat()
        check(st.st_uid == uid and st.st_gid == gid and st.st_mode & 0o777 == 0o700,
              "fixture setup failed to create app-owned private path")
    (root / "xdg-open").unlink()  # Only the separately owned fixed opener is used.
    return env


def setup_home():
    """Fixed helper invoked by trusted root oracle through setuid/setgid exec."""
    check(len(sys.argv) == 4, "setup-home scope")
    port = int(sys.argv[2])
    ca = Path(sys.argv[3])
    check(0 < port <= 65535 and ca.name == "ca.pem" and ca.parent.parent == Path("/scratch")
          and ca.parent.name.startswith("oms195-signer-") and ca.resolve(strict=True) == ca,
          "unexpected public fixture certificate")
    smoke = smoke_module(Path("/oracle"))
    env = initialize_fixture_home(smoke, Path("/scratch/signed-out"), port, ca,
                                  Path("/scratch/oms195-opener"), UID, UID)
    print(json.dumps(env), flush=True)


def bounded_extend(screen, data):
    check(len(screen) + len(data) <= LOG_MAX, "terminal output exceeded bound")
    screen.extend(data)


def oracle():
    check(os.geteuid() == 0 and set(os.listdir("/sys/class/net")) == {"lo"},
          "oracle requires isolated loopback")
    Path("/scratch/oracle-home").mkdir(mode=0o700)
    opener = create_opener(Path("/scratch/oms195-opener"))
    counter = OpenerCounter(opener)
    anchor = None
    smoke = smoke_module(Path("/oracle"))
    for name in GRAPH:
        check((Path("/oracle") / name).is_file(), "required oracle module missing")
    code = transformed_exercise(smoke)
    def setup(root, fixture):
        nonlocal anchor
        check(anchor is None and root == Path("/scratch/signed-out"), "unexpected app fixture home")
        ca = fixture.signing_key.parent / "ca.pem"
        # Separate process under the real app UID creates its own paths.
        # No CAP_CHOWN, no shared writable signer directory or signing key.
        result = subprocess.run(
            [sys.executable, "-I", "-B", "/probe.py", "setup-home", str(fixture.server_port), str(ca)],
            user=UID, group=UID, extra_groups=[], cwd="/scratch",
            env={"PATH": "/usr/bin:/bin", "HOME": "/scratch", "LANG": "C.UTF-8"},
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=True,
        )
        check(len(result.stdout) <= 4096, "fixture setup response bound exceeded")
        env = json.loads(result.stdout)
        check(env["HOME"] == str(root) and env["SSL_CERT_FILE"] == str(ca)
              and env["HTTPS_PROXY"] == f"http://127.0.0.1:{fixture.server_port}"
              and env["PATH"] == str(opener) + ":" + os.defpath, "unexpected app home or TLS scope")
        anchor = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        check_directory(anchor, UID, UID)
        return root / "work", FixtureFile(anchor, "authorize", CAPTURE_MAX), env

    def fixture_file(name, cap):
        check(anchor is not None, "app scope not initialized")
        return FixtureFile(anchor, name, cap)

    scope = dict(vars(smoke), setup=setup, drop_to_fixture_user=drop_to_fixture_user,
                 bounded_extend=bounded_extend, fixture_file=fixture_file, STATE_MAX=STATE_MAX,
                 register_first=register_first, callback=callback, check_user_prompt=check_user_prompt)
    exec(code, scope)
    with tempfile.TemporaryDirectory(prefix="oms195-signer-", dir="/scratch") as tmp:
        root = Path(tmp)
        root.chmod(0o711)
        with fixture_server(smoke) as fixture:
            fixture.tls = smoke.ephemeral_tls(root, [smoke.AUTH, smoke.API, "opencode.ai"])
            (root / "ca.pem").chmod(0o444)
            for name in ("ca.key", "leaf.key"):
                (root / name).chmod(0o600)
            fixture.go = SimpleNamespace(keys={"opencode.ai": "go-fixture-key"}, posts=[], release_catalog=None)
            fixture.signing_key = root / "leaf.key"
            modulus = subprocess.check_output(["openssl", "rsa", "-in", fixture.signing_key,
                                                "-modulus", "-noout"], text=True, timeout=10)
            fixture.jwk = {"kty": "RSA", "alg": "RS256", "kid": "fixture",
                           "n": smoke.b64(bytes.fromhex(modulus.strip().split("=")[1])),
                           "e": "AQAB"}
            fixture.posts, fixture.session_ids, fixture.attempts = [], [], []
            fixture.opener_counter = counter
            fixture.efforts, fixture.slugs = ["low", "medium", "high"], ["fixture-model"]
            server = threading.Thread(target=fixture.serve_forever, daemon=True)
            server.start()
            verdict = "incomplete"
            try:
                scope["exercise"]("/candidate/oms", Path("/scratch/signed-out"), fixture)
            except AssertionError as exc:
                # Only the exact new-terminal assertion counts as red;
                # timeout, build failure, or failure to sign in does not.
                if str(exc) != EXPECTED_RED:
                    raise
                verdict = "lost-startup-preference"
            else:
                verdict = "passed"
            finally:
                if anchor is not None:
                    os.close(anchor)
                fixture.shutdown()
                server.join(timeout=2)
                check(not server.is_alive(), "fixture listener did not join")
                fixture.server_close()  # joins non-daemon request handlers, unlike shutdown()
                try:
                    state = inspect_fixture(fixture, counter, verdict)
                finally:
                    counter.close()
                print("login-fixture: " + json.dumps(state), file=sys.stderr, flush=True)
            accept_fixture(state)  # a provisional result alone never counts as a control
            print(json.dumps({"verdict": verdict, "expected_red": EXPECTED_RED}),
                  flush=True)


def compile_candidate():
    check(os.geteuid() == UID and set(os.listdir("/sys/class/net")) == {"lo"},
          "build requires an isolated unprivileged container")
    for p in ("/scratch/build-home", "/scratch/cargo-home"):
        Path(p).mkdir()
    env = {"PATH": "/toolchain/bin:/usr/bin:/bin", "HOME": "/scratch/build-home",
           "CARGO_HOME": "/scratch/cargo-home", "RUSTC": "/toolchain/bin/rustc",
           "CARGO_TARGET_DIR": "/scratch/target", "CARGO_NET_OFFLINE": "true",
           "CARGO_INCREMENTAL": "0", "CARGO_PROFILE_RELEASE_DEBUG": "0",
           "CARGO_BUILD_JOBS": "2", "TMPDIR": "/tmp", "LANG": "C.UTF-8"}
    args = ["/toolchain/bin/cargo", "build", "--release", "--locked", "--offline",
            "--manifest-path", "/source/cli/Cargo.toml", "--bin", "oms",
            "--config", 'source.crates-io.replace-with="sealed-vendor"',
            "--config", 'source.sealed-vendor.directory="/vendor"']
    subprocess.run(args, cwd="/source", env=env, stdin=subprocess.DEVNULL,
                   stdout=sys.stderr, stderr=sys.stderr, check=True)
    binary = Path("/scratch/target/release/oms")
    with os.fdopen(os.open(binary, os.O_RDONLY | os.O_NOFOLLOW), "rb") as f:
        st = os.fstat(f.fileno())
        # Cargo can legitimately hard-link the fresh release artifact to its
        # same-target deps directory. Inputs are on separate RO mounts.
        check(stat.S_ISREG(st.st_mode) and st.st_nlink in (1, 2)
              and st.st_mode & stat.S_IXUSR and 0 < st.st_size <= BIN_MAX
              and f.read(4) == b"\x7fELF", "unexpected build product")
        f.seek(0)
        total = 0
        while data := f.read(MiB):
            total += len(data)
            check(total <= st.st_size, "binary grew")
            sys.stdout.buffer.write(data)
        after = os.fstat(f.fileno())
        check(total == st.st_size == after.st_size and st.st_mtime_ns == after.st_mtime_ns,
              "binary changed while streaming")
        sys.stdout.buffer.flush()


def bind(source, target):
    source = source.resolve(strict=True)
    check("," not in str(source), "invalid mount source")
    return ["--mount", f"type=bind,src={source},dst={target},readonly"]


def checked(args, timeout=30):
    return subprocess.check_output(args, timeout=timeout, stdin=subprocess.DEVNULL)


def container_exists(name):
    names = checked(["docker", "container", "ls", "-a", "--filter", f"name=^/{name}$",
                     "--format", "{{.Names}}"]).decode().splitlines()
    check(names in ([], [name]), "ambiguous named container")
    return bool(names)


def inspect_policy(name, flags, mode):
    details = json.loads(checked(["docker", "inspect", name]))[0]
    host = details["HostConfig"]
    check(host["NetworkMode"] == "none" and host["ReadonlyRootfs"] is True
          and not host["Privileged"] and host["PidsLimit"] == 256
          and host["Memory"] > 0 and host["Memory"] == host["MemorySwap"]
          and host["NanoCpus"] == 2000000000
          and "ALL" in host["CapDrop"] and "no-new-privileges=true" in host["SecurityOpt"],
          "container isolation policy mismatch")
    expected_caps = set() if mode == "build" else {"SETUID", "SETGID", "KILL", "DAC_READ_SEARCH"}
    check({x.removeprefix("CAP_") for x in host["CapAdd"] or []} == expected_caps,
          "extra runtime capability")
    mounts = {}
    all_flags = [*bind(SCRIPT, "/probe.py"), *flags]
    for idx, flag in enumerate(all_flags):
        if flag == "--mount":
            fields = dict(s.split("=", 1) for s in all_flags[idx + 1].split(",") if "=" in s)
            mounts[fields["dst"]] = fields["src"]
    found = {}
    for m in details["Mounts"]:
        if m["Type"] == "tmpfs":
            check(m["Destination"] in ("/scratch", "/tmp"), "extra tmpfs")
            continue
        check(m["Type"] == "bind" and not m["RW"], "unexpected writable mount")
        found[m["Destination"]] = m["Source"]
    check(found == mounts, "bind scope changed")
    tmpfs = host["Tmpfs"]
    check(set(tmpfs) == {"/tmp", "/scratch"}
          and "size=256m" in tmpfs["/tmp"]
          and ("size=10g" if mode == "build" else "size=512m") in tmpfs["/scratch"],
          "temporary filesystem limits changed")
    expected_memory = (13 * 1024 if mode == "build" else 1500) * MiB
    check(host["Memory"] == expected_memory, "container memory limit changed")
    check(not host.get("PidMode") and not host.get("IpcMode", "").startswith("host"),
          "container namespace changed")
    check(details["Config"]["User"] == (f"{UID}:{UID}" if mode == "build" else "0:0"),
          "container identity changed")
    return details


def bounded_container(name, flags, image, mode, artifact, timeout):
    """Host hard ceilings and Docker-owned PID namespace; only fixed recipes."""
    check(re.fullmatch(r"sha256:[0-9a-f]{64}", image), "image must be immutable local ID")
    args = ["docker", "create", "--name", name, "--pull", "never",
            "--read-only", "--network", "none", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges=true", "--pids-limit", "256",
            "--cpus", "2", "--ulimit", "core=0:0", "--ulimit", "nofile=2048:2048",
            "--tmpfs", "/tmp:rw,nosuid,nodev,size=256m,mode=1777",
            "--log-driver", "none", *bind(SCRIPT, "/probe.py"), *flags,
            image, "/usr/bin/python3", "-I", "-B", "/probe.py", mode]
    output_limit = BIN_MAX if mode == "build" else 64 * 1024
    started = time.monotonic()
    proc = None
    logs = bytearray()
    total = 0
    check(not container_exists(name), "container name already occupied")
    try:
        created = checked(args, timeout=30).decode().strip()
        check(re.fullmatch(r"[0-9a-f]{64}", created), "Docker returned no container ID")
        admitted = inspect_policy(name, flags, mode)
        check(admitted["Id"] == created and admitted["Image"] == image,
              "created container/image identity differs")
        with artifact.open("xb") as out:
            proc = subprocess.Popen(["docker", "start", "-a", name], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE, start_new_session=True)
            with selectors.DefaultSelector() as sel:
                sel.register(proc.stdout, selectors.EVENT_READ, "out")
                sel.register(proc.stderr, selectors.EVENT_READ, "err")
                while sel.get_map():
                    remain = timeout - (time.monotonic() - started)
                    check(remain > 0, "container deadline")
                    for key, _ in sel.select(min(1, remain)):
                        data = os.read(key.fd, 65536)
                        if not data:
                            sel.unregister(key.fileobj)
                        elif key.data == "out":
                            total += len(data)
                            check(total <= output_limit, "container result exceeded cap")
                            out.write(data)
                        else:
                            check(len(logs) + len(data) <= LOG_MAX, "container log exceeded cap")
                            logs.extend(data)
            code = proc.wait(timeout=max(1, timeout - (time.monotonic() - started)))
        state = inspect_policy(name, flags, mode)
        check(state["Id"] == created, "container ID changed")
        check(code == state["State"]["ExitCode"] == 0 and not state["State"]["Running"]
              and not state["State"]["OOMKilled"] and total > 0, "container did not join cleanly")
    except BaseException:
        if logs:
            # Only fixed public-build diagnostics; no secret inputs or raw
            # synthetic login transcript are ever part of this stream.
            print("Bounded container diagnostic:", logs[-4096:].decode("utf-8", "replace"),
                  file=sys.stderr, flush=True)
        raise
    finally:
        # Create + inspect happens before execution. Container cleanup arrests
        # and joins the entire Docker PID namespace even if its attached CLI
        # process has quit. Daemon failure is not interpreted as absence.
        try:
            if container_exists(name):
                checked(["docker", "rm", "-f", name], timeout=30)
            check(not container_exists(name), "container survived cleanup")
        finally:
            if proc is not None:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=10)
                proc.stdout.close()
                proc.stderr.close()
    print(json.dumps({"phase": mode, "seconds": round(time.monotonic() - started, 3),
                      "output_bytes": total, "log_sha256": digest(logs)}), flush=True)


def run():
    check(os.environ.get("GITHUB_ACTIONS") == "true", "only the reviewed ephemeral CI recipe")
    # Docker toolchain and immutable vendor preparation are trusted CI setup,
    # not a capability to execute selected project files on the runner.
    check(not os.environ.get("DOCKER_HOST") and not os.environ.get("DOCKER_CONTEXT")
          and checked(["docker", "context", "show"]).decode().strip() == "default",
          "require the runner's standard local Docker")
    context = json.loads(checked(["docker", "context", "inspect", "default"]))[0]
    check(context["Endpoints"]["docker"]["Host"] == "unix:///var/run/docker.sock",
          "unexpected Docker endpoint")
    image = os.environ["OMS195_IMAGE_ID"]
    toolchain = Path(os.environ["OMS195_TOOLCHAIN"]).resolve(strict=True)
    tool_hashes = {name: sha_file(toolchain / "bin" / name) for name in ("rustc", "cargo")}
    tool_seal = dependency_seal(toolchain, 2 * 1024 * MiB, 512 * MiB)
    print(json.dumps({"phase": "toolchain", "image_id": image, "tool_hashes": tool_hashes,
                      "toolchain": tool_seal}), flush=True)
    with tempfile.TemporaryDirectory(prefix="oms195-fixed-", dir=os.environ["RUNNER_TEMP"]) as tmp:
        work = Path(tmp).resolve()
        work.chmod(0o755)
        plus, minus, entries_, p, n = prepare(work)
        oracle_dir = work / "oracle"
        oracle_seal = copy_oracle_graph(plus, oracle_dir, entries_)
        vendor = work / "vendor"
        env = {"PATH": str(toolchain / "bin") + ":/usr/bin:/bin",
               "HOME": str(work / "vendor-home"), "CARGO_HOME": str(work / "vendor-cargo")}
        Path(env["HOME"]).mkdir()
        Path(env["CARGO_HOME"]).mkdir()
        # Performed only on the pinned public baseline; no candidate code is
        # executed by cargo vendor. Registry archives use Cargo.lock checksums.
        subprocess.run([str(toolchain / "bin/cargo"), "vendor", "--locked", "--versioned-dirs",
                        "--manifest-path", str(plus / "cli/Cargo.toml"), str(vendor)],
                       env=env, cwd=plus, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                       check=True, timeout=900)
        normalized_vendor = normalize_vendor_modes(work)
        package_seal = verify_vendor_packages(vendor, plus / "cli/Cargo.lock", 548)
        v = dependency_seal(vendor)
        check(normalized_vendor["files"] == v["files"] and normalized_vendor["bytes"] == v["bytes"],
              "vendor copy changed before sealing")
        print(json.dumps({"phase": "public-vendor-mode-normalization", **normalized_vendor,
                          "locked_packages": 548, "package_sha256": package_seal}), flush=True)
        print(json.dumps({"phase": "sealed", "base": BASE, "restored": p, "negative": n,
                          "vendor": v, "oracle_modules": oracle_seal}), flush=True)
        check(verify(plus, entries_) == p, "setup modified source")
        for label, source, expected, want in (("negative", minus, n, "lost-startup-preference"),
                                             ("restored", plus, p, "passed")):
            binary = work / f"{label}-oms"
            build_flags = ["--user", f"{UID}:{UID}", "--memory", "13g",
                           "--memory-swap", "13g", "--tmpfs",
                           "/scratch:rw,exec,nosuid,nodev,size=10g,mode=1777",
                           *bind(source, "/source"), *bind(vendor, "/vendor"),
                           *bind(toolchain, "/toolchain")]
            print(json.dumps({"phase": "starting-cold-build", "label": label}), flush=True)
            bounded_container(f"oms195-{label}-build", build_flags, image, "build", binary, 2400)
            check(verify(source, entries_, label == "negative") == expected
                  and dependency_seal(vendor) == v
                  and dependency_seal(toolchain, 2 * 1024 * MiB, 512 * MiB) == tool_seal,
                  "sealed input changed")
            binary.chmod(0o555)
            result = work / f"{label}-oracle.json"
            flags = ["--user", "0:0", "--env", "HOME=/scratch/oracle-home",
                     "--memory", "1500m", "--memory-swap", "1500m",
                     "--cap-add", "SETUID", "--cap-add", "SETGID", "--cap-add", "KILL",
                     "--cap-add", "DAC_READ_SEARCH", "--tmpfs",
                     "/scratch:rw,exec,nosuid,nodev,size=512m,mode=1777",
                     *bind(oracle_dir, "/oracle"), *bind(binary, "/candidate/oms")]
            print(json.dumps({"phase": "starting-login-oracle", "label": label}), flush=True)
            bounded_container(f"oms195-{label}-oracle", flags, image, "oracle", result, 480)
            answer = json.loads(result.read_bytes())
            check(answer == {"verdict": want, "expected_red": EXPECTED_RED},
                  f"CONTROL_MISMATCH: {label} did not produce its exact expected oracle")
            check(verify(source, entries_, label == "negative") == expected
                  and verify_oracle_graph(oracle_dir, entries_) == oracle_seal, "source/oracle changed")
            print(json.dumps({"phase": "control", "label": label, "source": expected["tree_sha256"],
                              "artifact_sha256": sha_file(binary), "oracle": answer}), flush=True)
        print("PASS: fixed public #195 control pair (not a runtime Swarm receipt)", flush=True)


def fixture_files_self_test(smoke, work):
    uid, gid = os.getuid(), os.getgid()
    require_unprivileged(uid, gid)
    signer = work / "synthetic-signer"
    signer.mkdir(mode=0o711)
    ca = signer / "ca.pem"
    smoke.ephemeral_tls(signer, [smoke.AUTH, smoke.API, "opencode.ai"])
    ca.chmod(0o444)
    for name in ("ca.key", "leaf.key"):
        (signer / name).chmod(0o600)
        st = (signer / name).stat()
        check(st.st_uid == uid and st.st_mode & 0o777 == 0o600, "fake signer permission")
    subprocess.run(["openssl", "verify", "-CAfile", ca, signer / "leaf.pem"], check=True,
                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, timeout=10)
    synthetic = b"oms195 fixed local fixture"
    signature = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", signer / "leaf.key"],
                                        input=synthetic, timeout=10)
    (signer / "synthetic.sig").write_bytes(signature)
    (signer / "public.pem").write_bytes(subprocess.check_output(
        ["openssl", "x509", "-in", signer / "leaf.pem", "-pubkey", "-noout"], timeout=10))
    subprocess.run(["openssl", "dgst", "-sha256", "-verify", signer / "public.pem",
                    "-signature", signer / "synthetic.sig"], input=synthetic,
                   stdout=subprocess.DEVNULL, check=True, timeout=10)
    app = work / "fixture-app"
    opener = create_opener(work / "fixture-opener")
    counts = OpenerCounter(opener)
    env = initialize_fixture_home(smoke, app, 12345, ca, opener, uid, gid)
    # Invoke only the repository's inert capture shim, never a browser or
    # service. Confirm the captured redirect is readable and cfg writable.
    redirect = "https://auth.openai.com/authorize?state=synthetic"
    subprocess.run([str(opener / "xdg-open"), redirect], env=env, cwd=app / "work",
                   stdin=subprocess.DEVNULL, timeout=5, check=True)
    check(counts.count() == 1, "fixed opener count was not recorded")
    counts.close()
    fd = os.open(app, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        check_directory(fd, uid, gid)
        check(FixtureFile(fd, "authorize", CAPTURE_MAX, uid, gid).read_text()
              == redirect + "\n", "capture shim failed")
    finally:
        os.close(fd)
    cfg = app / "cfg"
    cfg.mkdir(mode=0o700)
    state = cfg / "state.json"
    with os.fdopen(os.open(state, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
        json.dump({"provider": "fixture-only"}, f)
    fd = os.open(app, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        sf = FixtureFile(fd, "cfg/state.json", STATE_MAX, uid, gid)
        check(json.loads(sf.read_bytes()) == {"provider": "fixture-only"}
              and sf.stat().st_uid == uid and sf.stat().st_mode & 0o777 == 0o600,
              "synthetic login state file did not round-trip")
        check(FixtureFile(fd, "authorize", CAPTURE_MAX, uid, gid).exists(), "missing capture")
        try:
            FixtureFile(fd, "cfg/state.json", 1, uid, gid).read_bytes()
        except RuntimeError:
            pass
        else:
            raise RuntimeError("fixture ordinary file limit ignored")
        # Benign synthetic same-directory symlink; never open its target.
        capture = app / "authorize"
        capture.unlink()
        capture.symlink_to("cfg/state.json")
        try:
            FixtureFile(fd, "authorize", CAPTURE_MAX, uid, gid).read_bytes()
        except OSError:
            pass
        else:
            raise RuntimeError("fixture symlink was followed")
        capture.unlink()
    finally:
        os.close(fd)
    # Pure parser fixture only: no callback socket opened by this test.
    synthetic_query = urllib.parse.urlencode({"state": "a"*43, "nonce": "b"*43,
        "code_challenge": "c"*43, "code_challenge_method": "S256",
        "response_type": "code", "client_id": "dynamic_agent_client",
        "redirect_uri": "http://127.0.0.1:12346/auth/callback"})
    pub = "https://auth.openai.com/api/accounts/authorize?" + synthetic_query + "\n"
    check(parse_attempt(pub, 12345)[0] == 12346, "fixed callback registration failed")
    try:
        parse_attempt(pub, 12346)
    except RuntimeError:
        pass
    else:
        raise RuntimeError("fixture server port was treated as OAuth callback")
    check_user_prompt({"input": [{"role": "user", "content": "synthetic prompt"}]}, "synthetic prompt")
    try:
        check_user_prompt({"input": [{"role":"user", "content":"other draft"}]}, "synthetic prompt")
    except RuntimeError:
        pass
    else:
        raise RuntimeError("wrong fixture prompt was accepted")
    print(json.dumps({"scope": "unprivileged same-UID file/TLS equivalent only", "uid": uid,
                      "gid": gid, "capabilities": 0, "certificate_parse": "ok",
                      "synthetic_signature": "verified", "opener_capture_and_count": "ok", "state": "ok",
                      "exact_prompt_oracle": "ok"}),
          flush=True)


def fixture_diagnostic_self_test():
    # Failure is never downgraded into an expected red, even after two real markers.
    fixture = SimpleNamespace(first_failure=None, connection_count=6, request_count=4,
                              attempts=[None, None])
    healthy = inspect_fixture(fixture, SimpleNamespace(count=lambda: 2), "lost-startup-preference")
    accept_fixture(healthy)
    for bad in (dict(first_server_error=("tls-handshake", "tls-eof")),
                dict(first_server_error=("accept", "concurrency-limit")),
                dict(registered_attempts=1), dict(browser_openings=1), dict(browser_openings="invalid")):
        try:
            accept_fixture(dict(healthy, **bad))
        except RuntimeError:
            pass
        else:
            raise RuntimeError("invalid login control was accepted")
    check(fixture_error_code(ValueError("private fixture data")) == "other",
          "unrecognized exception must not disclose its class or text")


def vendor_modes_self_test(work):
    vendor_work = work / "vendor-test"
    vendor_work.mkdir(mode=0o700)
    vendor = vendor_work / "vendor"
    vendor.mkdir(mode=0o750)
    crate = vendor / "fixed-public-crate"
    crate.mkdir(mode=0o750)
    leaf = crate / "lib.rs"
    data = b"// fixed public permission fixture\n"
    leaf.write_bytes(data)
    leaf.chmod(0o640)
    launcher = crate / "example"
    launcher.write_bytes(b"inert fixture")
    launcher.chmod(0o750)
    try:
        dependency_seal(vendor)
    except RuntimeError:
        pass
    else:
        raise RuntimeError("red: unreadable public vendor copy unexpectedly sealed")
    info = normalize_vendor_modes(vendor_work)
    check(info["files"] == 2 and info["only_modes_changed"] == 4
          and stat.S_IMODE(vendor.stat().st_mode) == 0o755
          and stat.S_IMODE(crate.stat().st_mode) == 0o755
          and stat.S_IMODE(leaf.stat().st_mode) == 0o644
          and stat.S_IMODE(launcher.stat().st_mode) == 0o754
          and leaf.read_bytes() == data and launcher.read_bytes() == b"inert fixture",
          "green: only public read/traverse permissions may change")
    check(dependency_seal(vendor)["files"] == 2, "green: vendor seal still blocked")
    outside = vendor_work / "untouched"
    outside.write_bytes(b"synthetic non-vendor sibling")
    outside.chmod(0o640)
    for kind in ("symlink", "hardlink", "fifo"):
        path = crate / "refused"
        if kind == "symlink":
            path.symlink_to(outside)
        elif kind == "hardlink":
            os.link(outside, path)
        else:
            os.mkfifo(path, mode=0o640)
        try:
            normalize_vendor_modes(vendor_work)
        except RuntimeError:
            pass
        else:
            raise RuntimeError(f"vendor accepted {kind}")
        finally:
            path.unlink()
        check(outside.read_bytes() == b"synthetic non-vendor sibling"
              and stat.S_IMODE(outside.stat().st_mode) == 0o640,
              "non-vendor sibling changed")
    print(json.dumps({"scope": "public vendor permission red-green and link/nonordinary guards",
                      **info}), flush=True)


def self_test():
    with tempfile.TemporaryDirectory(prefix="oms195-static-") as tmp:
        fixture_diagnostic_self_test()
        vendor_modes_self_test(Path(tmp))
        plus, minus, expected, p, n = prepare(Path(tmp).resolve())
        assert verify(plus, expected) == p and verify(minus, expected, True) == n
        assert (plus / LEAF).read_bytes() == (minus / LEAF).read_bytes().replace(NEW, OLD)
        try:
            overlay(b"unrelated")
        except RuntimeError:
            pass
        else:
            raise RuntimeError("unauthorized overlay admitted")
        # Reject a changed non-slot source, rather than merely detect a changed
        # final tree digest or accepting any overlay in its place.
        unrelated = minus / HARNESS
        original = unrelated.read_bytes()
        unrelated.write_bytes(original + b"\n# unexpected change")
        try:
            verify(minus, expected, True)
        except RuntimeError:
            pass
        else:
            raise RuntimeError("unapproved file change admitted")
        unrelated.write_bytes(original)
        assert verify(minus, expected, True) == n
        graph_dir = Path(tmp) / "oracle"
        graph_seal = copy_oracle_graph(plus, graph_dir, expected)
        check(verify_oracle_graph(graph_dir, expected) == graph_seal, "oracle identity changed")
        smoke = smoke_module(graph_dir)
        transformed_exercise(smoke)
        # Functional no-capabilities equivalent on the current test UID.
        # This does NOT test root-to-app UID transitions or OCI confinement.
        # It runs no OMS candidate and performs no network access.
        fixture_files_self_test(smoke, Path(tmp))
        buf = bytearray(LOG_MAX)
        try:
            bounded_extend(buf, b"x")
        except RuntimeError:
            pass
        else:
            raise RuntimeError("terminal output budget ignored")
        print(json.dumps({"scope": "static source, two manifests and oracle transform only",
                          "base": BASE, "restored": p, "negative": n}), flush=True)


if __name__ == "__main__":
    check(len(sys.argv) == 2 or (len(sys.argv) == 4 and sys.argv[1] == "setup-home"),
          "fixed entry point")
    if sys.argv[1] == "run":
        # Convert runner cancellation into the bounded-container cleanup path.
        def cancelled(_signum, _frame):
            raise KeyboardInterrupt("CI cancellation")
        signal.signal(signal.SIGTERM, cancelled)
        run()
    elif sys.argv[1] == "build":
        compile_candidate()
    elif sys.argv[1] == "oracle":
        oracle()
    elif sys.argv[1] == "setup-home":
        setup_home()
    elif sys.argv[1] == "self-test":
        self_test()
    else:
        raise RuntimeError("unknown fixed mode")
