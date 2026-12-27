"""Temporary native Windows test for OMS #277 (never merge)."""
from functools import partial
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
from threading import Thread
import time

ROOT = Path(__file__).resolve().parents[2]
BASE = "c5f4f88066ae36d99f4dcb74e13d2c2133fe9eaa"
FIX = "da95597e5e886a1fdd9b20dcde8a7a0da5abe945"
FILES = ("cli/src/cli.rs", "cli/src/update.rs", "cli/src/update/startup.rs",
         "cli/src/update/releases.rs")
DIAG = {".github/workflows/install_script.yml", "cli/tests/windows_nightly_guard.py"}
STAMP = "0.0.11-nightly.20261226.1"
NEXT = "0.0.11-nightly.20261226.2"
STABLE = "0.0.11"
PAGE = "/releases?per_page=20&page=1"
SUM = "/download/v0.0.11/oms-windows-x86_64.zip.sha256"
OLD_HELP = "Show installed and latest versions without downloading or installing an archive"
NEW_HELP = "Nightly-stamped builds require --channel to query metadata"
STAMP_NOTE = "Nightly-stamped OMS cannot self-update until channel tracking is supported."
GLOBAL_END = time.monotonic() + 660

def need(ok, msg):
    if not ok:
        raise RuntimeError(msg)

def budget(limit):
    left = GLOBAL_END - time.monotonic()
    need(left > 1, "diagnostic time exhausted; no acceptance")
    return min(left, limit)

def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True,
                          check=True, timeout=budget(15)).stdout

def preflight():
    need(os.name == "nt" and os.environ.get("RUNNER_OS") == "Windows"
         and os.environ.get("GITHUB_ACTIONS") == "true"
         and os.environ.get("GITHUB_EVENT_NAME") == "pull_request"
         and os.environ.get("GITHUB_REF", "").startswith("refs/pull/")
         and ROOT == Path(os.environ["GITHUB_WORKSPACE"]).resolve(), "not native PR CI")
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf8"))
    pr = event["pull_request"]
    repo = "akasakariko/oh-my-sakana"
    need(pr["head"]["repo"]["full_name"] == repo and pr["base"]["repo"]["full_name"] == repo
         and pr["head"]["ref"] == "dot/277-native-windows-nightly-guard-do-not-merge"
         and pr["base"]["ref"] == "main"
         and git("rev-parse", "HEAD^2").decode().strip() == pr["head"]["sha"],
         "wrong diagnostic repository, branch or PR head")
    need(git("rev-parse", FIX + "^").decode().strip() == BASE, "unexpected parent")
    git("merge-base", "--is-ancestor", FIX, "HEAD")
    for old, new, names in [(BASE, FIX, set(FILES[:3])), (FIX, "HEAD", DIAG)]:
        need(set(git("diff", "--name-only", old, new).decode().splitlines()) == names,
             "unexpected compared tree")
    git("diff", "--exit-code", "HEAD", "--", *FILES, "cli/build.rs", "cli/Cargo.toml",
        "cli/Cargo.lock", *DIAG)
    print("SOURCE_PREFLIGHT exact old, fix and two diagnostic-only files", flush=True)

def digest(path):
    with path.open("rb") as f:
        h = sha256()
        for chunk in iter(partial(f.read, 1024 * 1024), b""):
            h.update(chunk)
        return h.hexdigest()

def sub(data, before, after):
    need(data.count(before) == 1, f"endpoint fixture substitution not unique: {before!r}")
    return data.replace(before, after, 1)

def build(ref, output, url):
    # Only this disposable checkout is modified, exact restoration per build.
    inputs = {p: git("show", f"{ref}:{p}") for p in FILES}
    original = {p: (ROOT / p).read_bytes() for p in FILES}
    for before, after in [
        (b"https://api.github.com/repos/akasakariko/oh-my-sakana/releases/latest",
         url + b"/latest"),
        (b"https://github.com/akasakariko/oh-my-sakana/releases/download",
         url + b"/download"),
        (b".https_only(true)", b".https_only(false)"),
    ]:
        inputs[FILES[1]] = sub(inputs[FILES[1]], before, after)
    inputs[FILES[3]] = sub(inputs[FILES[3]],
        b"https://api.github.com/repos/akasakariko/oh-my-sakana/releases", url + b"/releases")
    env = dict(os.environ, OMS_RELEASE_TAG="v" + STAMP, CARGO_NET_OFFLINE="true")
    for k in list(env):
        if k.startswith("SCCACHE_") or k in {"CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "ACTIONS_CACHE_URL",
            "ACTIONS_RUNTIME_URL", "ACTIONS_RESULTS_URL", "ACTIONS_RUNTIME_TOKEN",
            "RUSTC", "CARGO_BUILD_RUSTC"}:
            env.pop(k)
    env.update(RUSTC_WRAPPER="", RUSTC_WORKSPACE_WRAPPER="")
    try:
        for path, data in inputs.items():
            (ROOT / path).write_bytes(data)
        subprocess.run(["cargo", "build", "--release", "--locked", "--offline",
                        "--manifest-path", "cli/Cargo.toml"],
                       cwd=ROOT, env=env, check=True, timeout=budget(330))
        shutil.copyfile(ROOT / "cli/target/release/oms.exe", output)
    finally:
        errors = []
        for path, data in original.items():
            try:
                (ROOT / path).write_bytes(data)
                need((ROOT / path).read_bytes() == data, "byte mismatch")
            except Exception as error:
                errors.append((path, str(error)))
        need(not errors, f"restore errors: {errors}")
    preflight()
    print("BUILD", ref, STAMP, digest(output), flush=True)

def snapshot(root):
    result = {}
    for p in [root, *sorted(root.rglob("*"))]:
        key = p.relative_to(root).as_posix()
        s = p.lstat()
        need(not (s.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
             and s.st_ino != 0, "unsupported file identity: " + key)
        common = (s.st_dev, s.st_ino, s.st_mode)
        if stat.S_ISDIR(s.st_mode):
            result[key] = ("dir", *common)
        else:
            need(stat.S_ISREG(s.st_mode), "nonregular fixture file: " + key)
            result[key] = ("file", *common, s.st_size, s.st_mtime_ns, digest(p))
    return result

class Metadata(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.hits.append(self.path)
        if self.path == "/latest":
            value = {"tag_name": "v" + STABLE, "draft": False, "prerelease": False}
        elif self.path == PAGE:
            value = [{"tag_name": "v" + NEXT, "draft": False, "prerelease": True}]
        else:
            self.send_error(503)  # Never serve a checksum, archive or redirect.
            return
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *_):
        pass

def exercise(exe, fixture, server, old):
    home = fixture / "home"
    cwd = fixture / "workspace"
    install = fixture / "custom bin"
    for p in (home / ".sakana", home / "app", home / "local", home / "tmp", cwd, install):
        p.mkdir(parents=True)
    (home / ".sakana/config.toml").write_bytes(b"# unchanged fixture\n")
    (cwd / "note.txt").write_bytes(b"unrelated fixture\n")
    target = install / "oms.exe"
    shutil.copyfile(exe, target)
    need(digest(exe) == digest(target), "copy digest mismatch")
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE",
           "COMSPEC", "PATH", "PATHEXT") if k in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(home / ".sakana"),
               APPDATA=str(home / "app"), LOCALAPPDATA=str(home / "local"),
               TMP=str(home / "tmp"), TEMP=str(home / "tmp"), NO_PROXY="127.0.0.1",
               NO_COLOR="1")
    def run(args, code, hits, expected_out=(), expected_err=(), lock=False):
        before = snapshot(fixture)
        need(not server.hits, "unexpected prior request")
        p = subprocess.run([target, *args], env=env, cwd=cwd, stdin=subprocess.DEVNULL,
                           capture_output=True, encoding="utf8", errors="replace",
                           timeout=budget(22))
        after = snapshot(fixture)
        if lock:
            key = "custom bin/oms.exe.lock"
            entry = after.pop(key, None)
            need(key not in before and entry is not None and entry[0] == "file"
                 and entry[-3] == 0 and entry[-1] == sha256(b"").hexdigest(),
                 "old Windows update did not leave only the expected empty lock")
        need(before == after, "fixture executable, config, workspace or inventory changed")
        observed = server.hits.copy()
        server.hits.clear()
        print("old" if old else "fixed", args, p.returncode, observed,
              "binary unchanged", flush=True)
        need(p.returncode == code and observed == hits, f"wrong behavior: {p.stderr}")
        need(all(v in p.stdout for v in expected_out) and
             all(v in p.stderr for v in expected_err), f"wrong text: {p.stdout} {p.stderr}")
        return p
    need(run(["--version"], 0, []).stdout.strip() == "oms " + STAMP, "wrong build stamp")
    for channel, hits, version in [("stable", ["/latest"], STABLE), ("nightly", [PAGE], NEXT)]:
        run(["update", "--check", "--channel", channel], 0, hits,
            ["Installed build: OMS " + STAMP, "Requested channel:  " + channel,
             "Latest:    OMS " + version, "Installed channel: not verified.",
             "Query only; no channel or installation was changed."])
    help_text = " ".join(run(["update", "--help"], 0, []).stdout.split())
    need((OLD_HELP if old else NEW_HELP) in help_text, "help text inconsistent with image")
    if old:
        run(["update", "--check"], 0, ["/latest"], ["Installed: OMS " + STAMP,
            "Latest:    OMS " + STABLE, "Run " + chr(96) + "oms update" + chr(96) +
            " to install " + STABLE + "."])
        run(["update"], 1, ["/latest", SUM], ["Latest:    OMS " + STABLE],
            ["503", "/oms-windows-x86_64.zip.sha256"], lock=True)
        print("BASELINE_EXPECTED_RED attempted Stable checksum, no payload supplied", flush=True)
    else:
        p = run(["update", "--check"], 0, [], ["Installed build: OMS " + STAMP,
                STAMP_NOTE, "oms update --check --channel nightly"])
        need("Latest:" not in p.stdout and "to install " not in p.stdout, "misleading advice")
        p = run(["update"], 1, [], expected_err=[STAMP_NOTE, "oms update --check --channel nightly"])
        need("Updated " not in p.stdout, "false update success")
        print("CANDIDATE_EXPECTED_GREEN no implicit manual requests, upgrade advice or lock", flush=True)

def main():
    preflight()
    with tempfile.TemporaryDirectory(prefix="oms-ng-", dir=os.environ["RUNNER_TEMP"]) as tmp:
        root = Path(tmp)
        with ThreadingHTTPServer(("127.0.0.1", 0), Metadata) as server:
            url = f"http://127.0.0.1:{server.server_port}".encode("ascii")
            server.hits = []
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                old, fix = root / "old.exe", root / "fixed.exe"
                build(BASE, old, url)
                exercise(old, root / "red", server, True)
                build(FIX, fix, url)
                need(digest(old) != digest(fix), "baseline and fixed images identical")
                exercise(fix, root / "green", server, False)
            finally:
                server.shutdown()
                thread.join(timeout=5)
                need(not thread.is_alive(), "server did not stop")
    preflight()
    print("NATIVE_WINDOWS_NIGHTLY_MANUAL_PAIRED_PASS", flush=True)

if __name__ == "__main__":
    main()
