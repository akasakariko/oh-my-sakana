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
    replace_once(updater, "https://github.com/akasakariko/oh-my-sakana/releases/download",
                 url + "/download")
    replace_once(updater, ".https_only(true)", ".https_only(false)")
    package(build(cli / "Cargo.toml", OLD), web / "install")

    installer = work / "install.sh"
    shutil.copyfile(ROOT / "install.sh", installer)
    replace_once(installer, "https://github.com/$repo/releases/latest/download", url + "/install")
    metadata = web / "latest"
    metadata.write_text(json.dumps(dict(tag_name=f"v{NEW}", draft=False, prerelease=False)))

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
    managed_packages = [newer]
    for counter in (1, 2):
        night = NEW + f"-nightly.20261226.{counter}"
        dest = work / f"managed-nightly-{counter}"
        package(build(ROOT / "cli/Cargo.toml", night), dest)
        managed_packages.append(dest)
    subprocess.run([sys.executable, "-u", ROOT / "cli/tests/managed_activation.py", asset,
                    *managed_packages], cwd=ROOT, check=True, timeout=480)
    print("Root installer and release-marked updater passed")


if __name__ == "__main__":
    main()
