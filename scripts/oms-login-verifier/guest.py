"""Guest-only build and synthetic login oracle for the single OMS login recipe.

The two-PTY exercise, bounded fake service and UID separation below are from
the reviewed public control (c4766805, .github/validation/oms199_login_probe.py).
The host never imports or executes anything provided by the project.
"""
import ast
import hashlib
import http.client
import http.server
import inspect
import json
import os
from pathlib import Path
import re
import ssl
import stat
import subprocess
import sys
import tempfile
import threading
from types import SimpleNamespace
import urllib.parse

UID = 10001
MiB = 1024 * 1024
BIN_MAX = 256 * MiB
LOG_MAX = 4 * MiB
CAPTURE_MAX = 8192
STATE_MAX = BODY_MAX = 128 * 1024
HARNESS_SHA = "f760fddd5269f0f93b7e653ecc990622245a0a9cf729079bec23ed9f49db1caf"
EXPECTED_RED = "new bare OMS did not restore ChatGPT"
GRAPH = ("login_smoke.py", "inline_grid.py", "login_picker.py",
         "provider_presets.py", "provider_switch.py", "pty_cleanup.py")


def check(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def digest(data):
    return hashlib.sha256(data).hexdigest()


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


def full_identity_map(uid, gid):
    return all(x.split() == ["0", "0", "4294967295"] for x in (uid, gid))


def require_guest_policy(root):
    # A successful inspect alone cannot substitute for enforcement inside
    # the actual process. This recipe supports only this qualified profile.
    check(full_identity_map(Path("/proc/self/uid_map").read_text(),
                            Path("/proc/self/gid_map").read_text()),
          "guest user namespace not the enrolled identity mapping")
    status = Path("/proc/self/status").read_text()
    check(re.search(r"^Seccomp:\s+2$", status, re.M)
          and re.search(r"^NoNewPrivs:\s+1$", status, re.M)
          and Path("/proc/self/attr/current").read_text().strip() == "docker-default (enforce)",
          "guest confinement is not the enrolled profile")
    if root:
        check(os.getuid() == os.geteuid() == os.getgid() == os.getegid() == 0, "oracle UID")
        vals = {k: int(v, 16) for k, v in re.findall(r"^(Cap\w+):\s*([a-fA-F0-9]+)$", status, re.M)}
        need = (1 << 7) | (1 << 6) | (1 << 5) | (1 << 2)  # SETUID, SETGID, KILL, DAC_READ_SEARCH
        check(vals["CapPrm"] == vals["CapEff"] == vals["CapBnd"] == need
              and vals["CapInh"] == vals["CapAmb"] == 0, "oracle capability set differs")
    else:
        require_unprivileged(UID, UID)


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
    require_guest_policy(root=True)
    # Detect an engine mount namespace/configuration mismatch before exec.
    check(os.geteuid() == 0 and set(os.listdir("/sys/class/net")) == {"lo"},
          "oracle requires isolated loopback")
    # Host transport tmpfs is noexec. Copy only these bounded bytes into
    # a *new root-owned* guest directory before running as the app UID.
    frozen = Path("/scratch/oms195-bin/oms")
    frozen.parent.mkdir(mode=0o755)
    frozen.parent.chmod(0o755)
    h = hashlib.sha256()
    total = 0
    with open("/candidate/oms", "rb") as src, frozen.open("xb") as dst:
        while part := src.read(MiB):
            total += len(part)
            check(total <= BIN_MAX, "artifact cap")
            h.update(part)
            dst.write(part)
    check(total > 4 and h.hexdigest() == os.environ["OMS_ARTIFACT_SHA"], "artifact mount mismatch")
    frozen.chmod(0o555)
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
                scope["exercise"](str(frozen), Path("/scratch/signed-out"), fixture)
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


def selected_leaf_error(msg):
    if not (msg.get("reason") == "compiler-message"
            and msg.get("manifest_path") == "/source/cli/Cargo.toml"
            and msg.get("target", {}).get("name") == "oms"):
        return False
    diag = msg["message"]
    return diag.get("level") == "error" and any(
        span.get("is_primary") is True and span.get("file_name") in
        ("src/prefs.rs", "cli/src/prefs.rs", "/source/cli/src/prefs.rs")
        for span in diag.get("spans", [])
    )


def compile_candidate():
    require_guest_policy(root=False)
    # Docker mounts exactly ONE approved ordinary UTF-8 leaf over the verified
    # image source tree. The host and guest independently bind the same bytes.
    source = Path("/source/cli/src/prefs.rs").read_bytes()
    check(len(source) <= 128 * 1024 and digest(source) == os.environ["OMS_LEAF_SHA"],
          "frozen overlay mismatch")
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
    # An infra/build-script failure is not a failed candidate check. Only the
    # trusted Cargo/Rust compiler's error on the admitted leaf gets code 42.
    # This stream is never sent to the host. Runner deadlines still own the
    # whole PID namespace if compilation does not retire.
    proc = subprocess.Popen([*args, "--message-format=json"], cwd="/source",
                            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    leaf_error = finished_bad = False
    try:
        with proc.stdout:
            while line := proc.stdout.readline(2 * MiB + 1):
                check(len(line) <= 2 * MiB and line.endswith(b"\n"), "cargo message limit")
                msg = json.loads(line)
                if msg.get("reason") == "build-finished":
                    finished_bad = msg.get("success") is False
                elif selected_leaf_error(msg):
                    leaf_error = True
        proc.wait()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    if proc.returncode == 101 and leaf_error and finished_bad:
        raise SystemExit(42)
    check(proc.returncode == 0, "unclassified build failure")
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



if __name__ == "__main__":
    if len(sys.argv) == 2 and sys.argv[1] == "build":
        compile_candidate()
    elif len(sys.argv) == 2 and sys.argv[1] == "oracle":
        oracle()
    elif len(sys.argv) == 4 and sys.argv[1] == "setup-home":
        setup_home()
    else:
        raise SystemExit(2)
