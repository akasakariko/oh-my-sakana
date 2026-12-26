"""Temporary native Windows paired CLI witness. Never merge this file/workflow.

Runs only in an isolated GitHub Actions Windows PR checkout. No install or
update mutation is performed by this witness. All metadata is synthetic and
served on 127.0.0.1. The normal Windows installer E2E runs unchanged first.
"""
from functools import partial
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
from threading import Thread
import time

ROOT = Path(__file__).resolve().parents[2]
BASE = "b1aded55c4a4c5844131ea8aecca6e2bb821983a"
CANDIDATE = "b7d76daf54877936d0d2117dcccd8b9ca9386b3f"
URL = "http://127.0.0.1:8765"
OLD = "0.0.10"
NEW = "0.0.11"
NIGHTLY = "0.0.12-nightly.20261226.10"
NIGHTLY_PATH = "/releases?per_page=20&page=1"
RUST = ("cli/src/cli.rs", "cli/src/main.rs", "cli/src/update.rs")
RELEASES = "cli/src/update/releases.rs"
EXPECTED_DIFF = {*RUST, RELEASES, "cli/update_e2e.py"}
DIAGNOSTIC_DIFF = {
    ".github/workflows/install_script.yml",
    "cli/tests/windows_channel_query_witness.py",
}
LATEST = {
    "tag_name": f"v{NEW}", "draft": False, "prerelease": False,
}
NIGHTLIES = [
    dict(tag_name="v99.0.0", draft=False, prerelease=False),
    dict(tag_name="v99.0.0-nightly.20261226.1", draft=True, prerelease=True),
    dict(tag_name="v0.0.12-nightly.20261226.9", draft=False, prerelease=True),
    dict(tag_name=f"v{NIGHTLY}", draft=False, prerelease=True),
]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def git(*args):
    # All required commits are included by the bounded existing checkout.
    return subprocess.run(
        ["git", *args], cwd=ROOT, check=True, capture_output=True, timeout=15
    ).stdout


def digest(path):
    with path.open("rb") as stream:
        result = sha256()
        for chunk in iter(partial(stream.read, 1024 * 1024), b""):
            result.update(chunk)
        return result.hexdigest()


def preflight():
    require(os.name == "nt" and os.environ.get("RUNNER_OS") == "Windows"
            and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("GITHUB_EVENT_NAME") == "pull_request",
            "diagnostic is restricted to a native Windows Actions PR checkout")
    require(ROOT == Path(os.environ["GITHUB_WORKSPACE"]).resolve(),
            "not the isolated Actions checkout")
    require(os.environ.get("GITHUB_REF", "").startswith("refs/pull/"),
            "not a diagnostic PR merge ref")
    require(git("rev-parse", CANDIDATE + "^").decode().strip() == BASE,
            "pinned candidate parent does not match")
    git("merge-base", "--is-ancestor", CANDIDATE, "HEAD")
    require(set(git("diff", "--name-only", BASE, CANDIDATE).decode().splitlines())
            == EXPECTED_DIFF, "base/candidate changes differ from reviewed set")
    require(set(git("diff", "--name-only", CANDIDATE, "HEAD").decode().splitlines())
            == DIAGNOSTIC_DIFF, "checkout includes other changes than witness")
    git("diff", "--exit-code", "HEAD", "--", *RUST, RELEASES,
        "cli/Cargo.toml", "cli/Cargo.lock")
    # Baseline rebuild uses the very same checkout and target that completed
    # the ordinary E2E. No extra clone or long worktree/target path.
    print("SOURCE_PREFLIGHT pinned candidate/base and diagnostic-only tree", flush=True)


def replace_once(data, before, after):
    require(data.count(before) == 1, f"fixture replacement not unique: {before!r}")
    return data.replace(before, after, 1)


def local_update(data):
    for before, after in (
        (b"https://api.github.com/repos/akasakariko/oh-my-sakana/releases/latest",
         (URL + "/latest").encode()),
        (b"https://github.com/akasakariko/oh-my-sakana/releases/download",
         (URL + "/download").encode()),
        (b".https_only(true)", b".https_only(false)"),
    ):
        data = replace_once(data, before, after)
    return data


def build_baseline(exe, output, target_env):
    """Swap only the exact three differing Rust files on this disposable runner.

    The candidate-only module is absent in BASE. The other changed file is
    the Unix-only fixture, not build input. Restore original source bytes even
    on build failure; no source change is committed or uploaded.
    """
    deadline = int(os.environ["OMS_WITNESS_STARTED"]) + 27 * 60
    # Ordinary E2E starts after setup. Reserve at least eight minutes of the
    # existing 35-minute job for setup/cleanup variance, plus 120s within this
    # budget for queries. Never extend the workflow's job timeout.
    seconds = min(480, int(deadline - time.time() - 120))
    require(seconds >= 60, "insufficient time remains for paired witness")
    print(f"BASELINE_BUILD offline budget {seconds}s", flush=True)
    paths = (*RUST, RELEASES)
    before = {p: (ROOT / p).read_bytes() for p in paths}
    # Materialize, validate and transform all input bytes before altering any.
    replacement = {p: git("show", f"{BASE}:{p}") for p in RUST}
    replacement[RUST[-1]] = local_update(replacement[RUST[-1]])
    env = dict(os.environ, OMS_RELEASE_TAG=f"v{OLD}", CARGO_NET_OFFLINE="true")
    # The existing candidate build uses GHA sccache; that is not an offline
    # compiler. Do not give the extra baseline process a wrapper or cache
    # service connection even though Cargo is already --offline. Empty direct
    # Cargo wrapper variables explicitly override any wrapper in Cargo config.
    for key in list(env):
        if key.startswith("SCCACHE_") or key in {
            "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "RUSTC", "CARGO_BUILD_RUSTC",
            "ACTIONS_CACHE_URL", "ACTIONS_RUNTIME_URL",
            "ACTIONS_RESULTS_URL", "ACTIONS_RUNTIME_TOKEN",
        }:
            env.pop(key)
    env["RUSTC_WRAPPER"] = ""
    env["RUSTC_WORKSPACE_WRAPPER"] = ""
    # Reuse only the regular job's local target/path and downloaded dependencies.
    # Any local miss, rebuild, or timeout that prevents completion is a failure
    # to establish the paired witness, never a qualifying baseline rejection.
    try:
        for path, data in replacement.items():
            (ROOT / path).write_bytes(data)
        (ROOT / RELEASES).unlink()
        # A genuine old executable must be rebuilt, not an accidentally stale
        # old fixture copy after a failed/no-op build.
        subprocess.run(
            ["cargo", "build", "--release", "--locked", "--offline",
             "--manifest-path", "cli/Cargo.toml"],
            cwd=ROOT, env=env, check=True, timeout=seconds,
        )
        require(exe.is_file(), "baseline executable missing")
        shutil.copyfile(exe, output)
        require(digest(output) != os.environ["OMS_WITNESS_CANDIDATE_SHA"],
                "baseline executable equals candidate")
        require(subprocess.run([output, "--version"], env=target_env,
                               capture_output=True, text=True, timeout=15,
                               check=True).stdout.strip() == f"oms {OLD}",
                "baseline release stamp mismatch")
    finally:
        # This runner is disposable; no tracked product tree changes escape.
        # A cancelled job or timed-out build is inconclusive, never a receipt.
        for path, original in before.items():
            (ROOT / path).write_bytes(original)
        for path, original in before.items():
            require((ROOT / path).read_bytes() == original,
                    f"original source not restored: {path}")
    print("BASELINE_BUILD copied distinct release-stamped executable", flush=True)


def snapshot(home):
    # Windows st_ino identifies the directory/file within its device. The
    # precondition requires a nonzero inode; equality cannot be replaced by
    # just comparing --version. Hash synthetic files and directory inventory.
    entries = {}
    for path in sorted(home.rglob("*")):
        info = path.stat(follow_symlinks=False)
        require(not path.is_symlink() and info.st_ino != 0,
                f"unsupported file identity at {path.relative_to(home)}")
        relative = str(path.relative_to(home))
        if stat.S_ISDIR(info.st_mode):
            entries[relative] = ("dir", info.st_dev, info.st_ino)
        else:
            require(stat.S_ISREG(info.st_mode), f"nonregular fixture entry: {relative}")
            entries[relative] = ("file", info.st_dev, info.st_ino, info.st_size,
                                 info.st_mtime_ns, digest(path))
    return entries


def witness():
    preflight()
    exe = ROOT / "cli/target/release/oms.exe"
    require(exe.is_file() and digest(exe) == os.environ["OMS_WITNESS_CANDIDATE_SHA"],
            "ordinary E2E old candidate binary missing or replaced")
    deadline = int(os.environ["OMS_WITNESS_STARTED"]) + 27 * 60
    requests = []
    redirects = [False]

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if self.path == NIGHTLY_PATH and redirects[0]:
                self.send_response(302)
                self.send_header("Location", "/channel-query-redirect-target")
                data = b""
            elif self.path == "/latest":
                self.send_response(200)
                data = json.dumps(LATEST).encode()
            elif self.path in (NIGHTLY_PATH, "/channel-query-redirect-target"):
                self.send_response(200)
                data = json.dumps(NIGHTLIES).encode()
            else:
                self.send_response(404)
                data = b""
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        def log_message(self, *_):
            pass

    with tempfile.TemporaryDirectory(prefix="oms-q-", dir=os.environ["RUNNER_TEMP"]) as tmp:
        work = Path(tmp)
        candidate, baseline = work / "candidate.exe", work / "base.exe"
        shutil.copyfile(exe, candidate)
        require(digest(candidate) == os.environ["OMS_WITNESS_CANDIDATE_SHA"],
                "candidate staging digest differs")
        home = work / "h"
        bin_dir = home / "custom bin"
        config = home / ".sakana" / "config.toml"
        installed = bin_dir / "oms.exe"
        for directory in (bin_dir, config.parent, home / "app", home / "local", home / "tmp"):
            directory.mkdir(parents=True, exist_ok=True)
        config.write_bytes(b"# isolated, valid TOML fixture; do not modify\n")
        (bin_dir / "sentinel.txt").write_bytes(b"unrelated existing file\n")
        # No user/global configuration, proxies, credentials, or external
        # provider endpoints inherited by the test processes.
        env = {name: os.environ[name] for name in
               ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "PATH", "PATHEXT")
               if name in os.environ}
        env.update(HOME=str(home), USERPROFILE=str(home),
                   SAKANA_HOME=str(config.parent), APPDATA=str(home / "app"),
                   LOCALAPPDATA=str(home / "local"), TEMP=str(home / "tmp"),
                   TMP=str(home / "tmp"), NO_PROXY="127.0.0.1",
                   no_proxy="127.0.0.1", NO_COLOR="1")
        build_baseline(exe, baseline, env)
        # Original E2E stopped its server; don't share its state. Port must
        # be the exact already-patched localhost endpoint or fail setup.
        with ThreadingHTTPServer(("127.0.0.1", 8765), Handler) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                def run(args, expected, body=None, no_body=None, code=0,
                        stderr_only=None):
                    before = snapshot(home)
                    requests.clear()
                    seconds = min(30, int(deadline - time.time()))
                    require(seconds >= 1, "paired query time budget exhausted")
                    result = subprocess.run(
                        [installed, *args], cwd=home, env=env, text=True,
                        capture_output=True, timeout=seconds,
                    )
                    require(result.returncode == code,
                            f"unexpected CLI exit {result.returncode} for {args!r}: "
                            f"{result.stdout} {result.stderr}")
                    report = result.stdout + result.stderr
                    if stderr_only:
                        require(not result.stdout and stderr_only in result.stderr,
                                f"expected parser rejection on stderr: {report}")
                    if body:
                        for fragment in body:
                            require(fragment in report, f"missing {fragment!r}: {report}")
                    if no_body:
                        for fragment in no_body:
                            require(fragment not in report, f"unexpected {fragment!r}: {report}")
                    require(requests == expected, f"unexpected GETs: {requests!r}")
                    require(snapshot(home) == before, f"query changed install/config: {args!r}")
                    require(time.time() < deadline, "paired query time budget exhausted")
                    return report

                def place(binary):
                    if installed.exists():
                        installed.unlink()
                    shutil.copyfile(binary, installed)
                    require(digest(installed) == digest(binary), "install fixture copy differs")
                    require(run(["--version"], [], [f"oms {OLD}"]).strip() == f"oms {OLD}",
                            "release stamp not exact")
                    run(["update", "--check"], ["/latest"],
                        [f"Installed: OMS {OLD}", f"Latest:    OMS {NEW}"])

                args = ["update", "--check", "--channel", "nightly"]
                place(baseline)
                run(args, [], code=2, stderr_only="unexpected argument '--channel'")
                print("BASELINE_EXPECTED_RED clap unknown --channel; zero GETs; unchanged state",
                      flush=True)
                place(candidate)
                run(args, [NIGHTLY_PATH],
                    [f"Installed build: OMS {OLD}", "Requested channel:  nightly",
                     f"Latest:    OMS {NIGHTLY}", "Installed channel: not verified.",
                     "Query only; no channel or installation was changed."],
                    ["Run " + chr(96) + "oms update" + chr(96)])
                run(["update", "--check", "--channel", "stable"], ["/latest"],
                    ["Requested channel:  stable", f"Latest:    OMS {NEW}"])
                run(["update", "--channel", "nightly"], [], code=2)
                run(["update", "--check", "--channel", "beta"], [], code=2)
                redirects[0] = True
                try:
                    run(args, [NIGHTLY_PATH],
                        ["OMS release metadata HTTP status 302"], ["Latest:"], code=1)
                finally:
                    redirects[0] = False
                run(["update", "--check"], ["/latest"],
                    [f"Installed: OMS {OLD}", f"Latest:    OMS {NEW}"])
                print("CANDIDATE_EXPECTED_GREEN stable, nightly, invalid args, no redirect "
                      "follow, legacy check; executable/config identities and hashes unchanged",
                      flush=True)
            finally:
                server.shutdown()
                thread.join()
    preflight()
    require(time.time() < deadline, "paired witness exceeded time budget")
    print("NATIVE_WINDOWS_CHANNEL_PAIRED_WITNESS_PASS", flush=True)


if __name__ == "__main__":
    require(len(sys.argv) == 2 and sys.argv[1] in ("preflight", "witness"),
            "expected preflight or witness")
    {"preflight": preflight, "witness": witness}[sys.argv[1]]()
