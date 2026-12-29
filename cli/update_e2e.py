"""Use the production packager, root installer, and real stamped OMS binaries.

Only the old test build and a copy of the installer have loopback URLs. The
candidate binary is built from unchanged sources. No release is published.
"""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
from threading import Thread


ROOT = Path(__file__).resolve().parents[1]
OLD, NEW = "0.0.10", "0.0.11"


def replace_once(path, before, after):
    source = path.read_text()
    if source.count(before) != 1:
        raise RuntimeError(f"expected one fixture substitution in {path}: {before}")
    path.write_text(source.replace(before, after, 1))


def main():
    system, machine = platform.system(), platform.machine()
    os_name = {"Darwin": "darwin", "Linux": "linux"}[system]
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[machine]
    stem = f"oms-{os_name}-{arch}"
    asset = stem + ".tar.gz"
    requests = []

    class Handler(SimpleHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if (Path(self.directory) / ".moving-catalog").is_file():
                # The highest published Nightly is initially row 21. After
                # the first page, removal of a preceding Stable row moves it
                # to row 20; it exists throughout both GETs.
                low = "v0.0.12-nightly.20261226.2"
                high = "v0.0.12-nightly.20261226.10"
                future = "v0.0.12-nightly.20261226.11"
                def release(tag):
                    return dict(tag_name=tag, draft=False, prerelease=True)
                headers = {}
                if self.path == "/releases?per_page=20&page=1":
                    payload = [release(low)] + [
                        dict(tag_name=f"v0.0.{n}", draft=False, prerelease=False)
                        for n in range(19)
                    ]
                    headers["Link"] = '<https://api.github.com/releases?page=2>; rel="next"'
                elif self.path == "/releases?per_page=20&page=2":
                    payload = []
                elif self.path == "/git/matching-refs/tags/v":
                    payload = [{"ref": f"refs/tags/{tag}"} for tag in (low, future, high)]
                elif self.path == f"/releases/tags/{future}":
                    self.send_error(404)  # An ordinary Git tag, not a release.
                    return
                elif self.path == f"/releases/tags/{high}":
                    payload = release(high)
                else:
                    self.send_error(400)
                    return
                data = json.dumps(payload).encode()
                self.send_response(200)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if (self.path == "/releases?per_page=20&page=1"
                    and (Path(self.directory) / ".redirect-channel-query").is_file()):
                # Only a synthetic local metadata response; the destination
                # is the same loopback server and contains a valid result.
                self.send_response(302)
                self.send_header("Location", "/channel-query-redirect-target")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            super().do_GET()

    with tempfile.TemporaryDirectory(prefix="oms-update-e2e-") as tmp:
        work = Path(tmp)
        web = work / "web"
        web.mkdir()
        handler = partial(Handler, directory=str(web))
        with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                exercise(work, web, server.server_port, stem, asset, requests)
            finally:
                server.shutdown()
                thread.join()


def exercise(work, web, port, stem, asset, requests):
    url = f"http://127.0.0.1:{port}"
    # Share dependencies between the two builds, never the caller's output
    # directory: the second oms points at a short-lived loopback server.
    target = work / "target"
    debug = os.environ.get("OMS_UPDATE_E2E_DEBUG") == "1"
    profile = "debug" if debug else "release"
    flags = ["--config", 'profile.dev.package."*".opt-level=0'] if debug else ["--release"]

    def build(manifest, version):
        subprocess.run(
            ["cargo", "build", "--locked", *flags, "--manifest-path", str(manifest)],
            env=dict(os.environ, CARGO_TARGET_DIR=str(target), OMS_RELEASE_TAG=f"v{version}"),
            cwd=ROOT,
            check=True,
        )
        binary = target / profile / "oms"
        assert subprocess.check_output([binary, "--version"], text=True).strip() == f"oms {version}"
        return binary

    def package(binary, destination):
        if debug:
            # Keep local diagnostic builds inside the production size limits
            # without changing the Cargo target or the shipped packager.
            staged = work / "test-oms"
            shutil.copy2(binary, staged)
            subprocess.run(["strip", "-S", staged], check=True)
            binary = staged
        subprocess.run(
            ["sh", ROOT / "cli/package_release.sh", binary, stem, destination],
            cwd=ROOT,
            check=True,
        )

    newer = web / "download" / f"v{NEW}"
    candidate = build(ROOT / "cli/Cargo.toml", NEW)
    # This is the unchanged, release-stamped CLI. The startup fixture serves
    # only metadata and errors over loopback TLS, never an executable.
    subprocess.run([sys.executable, "-u", ROOT / "cli/tests/startup_update.py", candidate],
                   cwd=ROOT, check=True, timeout=180)
    package(candidate, newer)

    # An isolated copy lets us test the public binary's exact CLI/update path
    # without adding a configurable feed to the real updater.
    cli = work / "cli"
    shutil.copytree(ROOT / "cli", cli, ignore=shutil.ignore_patterns("target", "__pycache__"))
    replace_once(cli / "Cargo.toml", 'path = "../core"',
                 f'path = {json.dumps(str(ROOT / "core"))}')
    for sibling in ("protocol", "sdk", "std_modules", "test_modules"):
        (work / sibling).symlink_to(ROOT / sibling, target_is_directory=True)
    updater = cli / "src/update.rs"
    replace_once(updater,
                 "https://api.github.com/repos/akasakariko/oh-my-sakana/releases/latest",
                 url + "/latest")
    channel_query_module = cli / "src/update/releases.rs"
    if channel_query_module.is_file():
        replace_once(channel_query_module,
                     "https://api.github.com/repos/akasakariko/oh-my-sakana/releases",
                     url + "/releases")
    replace_once(updater, "https://github.com/akasakariko/oh-my-sakana/releases/download",
                 url + "/download")
    replace_once(updater, ".https_only(true)", ".https_only(false)")
    package(build(cli / "Cargo.toml", OLD), web / "install")

    installer = work / "install.sh"
    shutil.copyfile(ROOT / "install.sh", installer)
    replace_once(installer, "https://github.com/$repo/releases/latest/download", url + "/install")
    metadata = web / "latest"
    metadata.write_text(json.dumps(dict(tag_name=f"v{NEW}", draft=False, prerelease=False)))
    nightly_rows = [
        dict(tag_name="v99.0.0", draft=False, prerelease=False),
        dict(tag_name="v99.0.0-nightly.20261226.1", draft=True, prerelease=True),
        dict(tag_name="v0.0.12-nightly.20261226.9", draft=False, prerelease=True),
        dict(tag_name="v0.0.12-nightly.20261226.10", draft=False, prerelease=True),
    ]
    (web / "releases").write_text(json.dumps(nightly_rows))
    (web / "channel-query-redirect-target").write_text(json.dumps(nightly_rows))

    home = work / "home"
    bin_dir = home / "custom bin"
    bin_dir.mkdir(parents=True)
    sakana = bin_dir / "sakana"
    sakana.write_bytes(b"unrelated existing sakana\n")
    oms = bin_dir / "oms"
    env = dict(os.environ, HOME=str(home), SAKANA_HOME=str(home / ".sakana"),
               NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    env.pop("OMS_INSTALL_DIR", None)
    subprocess.run(["sh", installer], cwd=home, check=True,
                   env=dict(env, OMS_INSTALL_DIR=str(bin_dir)), timeout=120)

    def invoke(*args, success=True):
        result = subprocess.run([oms, *args], cwd=home, env=env, text=True,
                                capture_output=True, timeout=120)
        assert (result.returncode == 0) == success, result
        return result.stdout + result.stderr

    assert invoke("--version").strip() == f"oms {OLD}"
    old_inode = oms.stat().st_ino
    requests.clear()
    checked = invoke("update", "--check")
    assert f"Installed: OMS {OLD}" in checked and f"Latest:    OMS {NEW}" in checked, checked
    assert requests == ["/latest"], requests
    assert oms.stat().st_ino == old_inode

    old_bytes = oms.read_bytes()
    old_sakana_bytes = sakana.read_bytes()
    old_home_entries = {p.relative_to(home) for p in home.rglob("*")}
    assert not (home / ".sakana").exists()

    def assert_query_did_not_write():
        assert oms.stat().st_ino == old_inode and oms.read_bytes() == old_bytes
        assert sakana.read_bytes() == old_sakana_bytes
        assert {p.relative_to(home) for p in home.rglob("*")} == old_home_entries
        assert not (home / ".sakana").exists()

    requests.clear()
    # Same ordinary installed executable, cwd, environment, and argument
    # vector on baseline and candidate. Capture stderr and observed GETs in
    # the failure diagnostic to distinguish unsupported flag from setup.
    queried_result = subprocess.run(
        [oms, "update", "--check", "--channel", "nightly"],
        cwd=home, env=env, text=True, capture_output=True, timeout=120)
    assert queried_result.returncode == 0, (queried_result, list(requests))
    queried = queried_result.stdout + queried_result.stderr
    assert f"Installed build: OMS {OLD}" in queried, queried
    assert "Requested channel:  nightly" in queried, queried
    assert "Latest:    OMS 0.0.12-nightly.20261226.10" in queried, queried
    assert "Installed channel: not verified." in queried, queried
    assert "Query only; no channel or installation was changed." in queried, queried
    assert "Run `oms update`" not in queried, queried
    assert requests == ["/releases?per_page=20&page=1"], requests
    assert_query_did_not_write()

    # Identical invocation and scripted catalog on old and fixed code.
    moving_catalog = web / ".moving-catalog"
    moving_catalog.touch()
    try:
        requests.clear()
        moving = invoke("update", "--check", "--channel", "nightly")
        assert "Latest:    OMS 0.0.12-nightly.20261226.10" in moving, (
            "a continuously published higher Nightly disappeared across list pages",
            moving, list(requests))
        assert_query_did_not_write()
    finally:
        moving_catalog.unlink()

    requests.clear()
    queried = invoke("update", "--check", "--channel", "stable")
    assert "Requested channel:  stable" in queried and f"Latest:    OMS {NEW}" in queried, queried
    assert requests == ["/latest"], requests
    assert_query_did_not_write()

    requests.clear()
    invoke("update", "--channel", "nightly", success=False)
    invoke("update", "--check", "--channel", "beta", success=False)
    assert not requests, requests
    assert_query_did_not_write()

    # Exercise the actual ordinary CLI production client policy, not just a
    # unit-test client that separately configures no redirects. A redirect
    # following implementation would make a second GET and receive valid
    # metadata; this test requires the original 302 to fail closed.
    redirect_marker = web / ".redirect-channel-query"
    redirect_marker.touch()
    try:
        requests.clear()
        refused = invoke("update", "--check", "--channel", "nightly", success=False)
        assert "OMS release metadata HTTP status 302" in refused, refused
        assert requests == ["/releases?per_page=20&page=1"], requests
        assert "Latest:" not in refused, refused
        assert_query_did_not_write()
    finally:
        redirect_marker.unlink()

    requests.clear()
    assert invoke("update", "--check") == checked
    assert requests == ["/latest"], requests
    assert_query_did_not_write()

    # Even if a GitHub-like feed misclassifies an RC, it must never be fetched.
    stable_metadata = metadata.read_text()
    metadata.write_text(json.dumps(dict(tag_name="v0.0.12-rc.1", draft=False, prerelease=False)))
    requests.clear()
    refused = invoke("update", success=False)
    assert "not a stable OMS version" in refused, refused
    assert requests == ["/latest"], requests
    metadata.write_text(stable_metadata)
    assert oms.stat().st_ino == old_inode

    checksum = newer / (asset + ".sha256")
    good_checksum = checksum.read_bytes()
    checksum.write_text(f"{'0' * 64}  {asset}\n")
    refused = invoke("update", success=False)
    assert "SHA-256 mismatch" in refused, refused
    assert oms.stat().st_ino == old_inode
    assert invoke("--version").strip() == f"oms {OLD}"

    checksum.write_bytes(good_checksum)
    invoke("update")
    assert oms.stat().st_ino != old_inode
    assert invoke("--version").strip() == f"oms {NEW}"
    assert sakana.read_bytes() == b"unrelated existing sakana\n"
    assert {p.name for p in bin_dir.iterdir()} == {"oms", "sakana"}
    assert not (home / ".sakana").exists()
    # Build the actual CLI from unchanged sources, separately stamped.
    # The startup fixture will copy it into its own temporary directory and
    # serve only pinned GitHub metadata over the local proxy. This does not
    # expose the installer, archive payloads or local configuration.
    # The same fixture also checks Nightly doctor guidance using an isolated
    # home and rejecting loopback endpoint, without making a provider request.
    nightly = build(ROOT / "cli/Cargo.toml", NEW + "-nightly.20261226.1")
    print("Exercise Nightly update, startup and doctor guidance", flush=True)
    nightly_status = subprocess.run([
        sys.executable, "-u", ROOT / "cli/tests/startup_update.py",
        nightly, "--nightly-only",
    ], cwd=ROOT, check=False, timeout=180)
    managed_n1 = work / "managed-nightly-1"
    package(nightly, managed_n1)
    managed_n2 = work / "managed-nightly-2"
    package(build(ROOT / "cli/Cargo.toml", NEW + "-nightly.20261226.2"), managed_n2)
    managed_status = subprocess.run([sys.executable, "-u", ROOT / "cli/tests/managed_activation.py", asset,
                    newer, managed_n1, managed_n2], cwd=ROOT, check=False, timeout=480)
    # Independent assertions: a standalone help regression must not hide
    # the managed installer/switch evidence, nor let either case turn green.
    nightly_status.check_returncode()
    managed_status.check_returncode()
    print("Root installer and release-marked updater passed")


if __name__ == "__main__":
    main()
