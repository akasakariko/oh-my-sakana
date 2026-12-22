"""Drive actual release-stamped OMS executables against a non-forwarding local TLS fixture."""
from pathlib import Path
import contextlib
import hashlib
import http.server
import io
import json
import os
import shutil
import ssl
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

if not __debug__:
    raise RuntimeError("OMS update fixture requires assertions enabled")

from oms220_unix_adoption import ASSET, HOSTS, LATEST, REPO, QuietHandler, ephemeral_tls
from startup_update import update_pty

OLD = "0.0.10"
NIGHTLY = "0.0.11-nightly.20261222.1"
NEXT_NIGHTLY = "0.0.11-nightly.20261222.2"
PROMOTED = "0.0.11"
NIGHTLIES = "/repos/akasakariko/oh-my-sakana/releases?per_page=20&page=1"
PREFIX = "/akasakariko/oh-my-sakana/releases/download"


def metadata(version, *, draft=False, prerelease=False):
    return dict(tag_name=f"v{version}", draft=draft, prerelease=prerelease)


def package(root, name, exe=None, body=None):
    artifact = root / (name + ".tar.gz")
    with tarfile.open(artifact, "w:gz", format=tarfile.USTAR_FORMAT, compresslevel=1) as tar:
        if exe is not None:
            # Match cli/package_release.sh's single regular USTAR entry.
            # PAX metadata headers are deliberately refused by the updater.
            target = tarfile.TarInfo("oms")
            target.mode = 0o755
            target.size = exe.stat().st_size
            with exe.open("rb") as stream:
                tar.addfile(target, stream)
        else:
            target = tarfile.TarInfo("oms")
            target.mode = 0o755
            target.size = len(body)
            tar.addfile(target, io.BytesIO(body))
    sha = hashlib.sha256()
    with artifact.open("rb") as stream:
        for part in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(part)
    return artifact, f"{sha.hexdigest()}  {ASSET}\n".encode()


def stub(version, proof=None):
    lines = ["#!/bin/sh", "case \"$1\" in", f"--version) echo 'oms {version}' ;;"]
    if proof:
        lines.append(f"--oms-update-protocol) echo '{proof}' ;;")
    lines.extend(["*) exit 2 ;;", "esac", ""])
    return "\n".join(lines).encode()


class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in [host + ":443" for host in HOSTS]:
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        try:
            connection = self.server.tls.wrap_socket(self.connection, server_side=True)
        except (ssl.SSLEOFError, ConnectionResetError):
            return
        with connection:
            Releases(connection, self.client_address, self.server)


class Releases(QuietHandler):
    def do_GET(self):
        host = self.headers["Host"].removesuffix(":443")
        self.server.requests.append((host, self.path))
        if host == HOSTS[0] and self.path == LATEST:
            return self.send_data(
                json.dumps(metadata(self.server.stable)).encode()
            )
        if host == HOSTS[0] and self.path == NIGHTLIES:
            held = getattr(self.server, "hold_nightly", None)
            if held is not None and not held.wait(8):
                return self.send_error(503)
            entries = [
                metadata("999.0.0-nightly.20261222.1", draft=True, prerelease=True),
                metadata("999.0.0-nightly.20260230.1", prerelease=True),
                metadata(self.server.nightly, prerelease=True),
            ]
            return self.send_data(json.dumps(entries).encode())
        if host != HOSTS[1]:
            return self.send_error(404)
        for version, (archive, checksum) in self.server.assets.items():
            route = f"{PREFIX}/v{version}/{ASSET}"
            if self.path == route + ".sha256":
                return self.send_data(checksum)
            if self.path == route:
                held = getattr(self.server, "hold_archive", None)
                if held is not None and not held.wait(8):
                    return self.send_error(503)
                self.send_response(200)
                self.send_header("Content-Length", str(archive.stat().st_size))
                self.end_headers()
                with archive.open("rb") as source, contextlib.suppress(ConnectionError):
                    shutil.copyfileobj(source, self.wfile, 1024 * 1024)
                return
        self.send_error(404)

    def send_data(self, data):
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        with contextlib.suppress(ConnectionError):
            self.wfile.write(data)


def record(version, channel):
    return f"\n{version}\n{channel}\n"


def exercise(root, server, stable_old, ref_nightly, ref_next_nightly, ref_stable):
    home = root / "private home"
    home.mkdir(mode=0o700)
    config = home / ".oms cfg"
    install = home / "custom bin"
    install.mkdir(mode=0o700)
    binary = install / "oms"
    shutil.copy2(stable_old, binary)
    original = install / "sakana"
    original.write_bytes(b"unchanged independent command")
    state = install / ".oms-updates-v1"
    env = {
        "HOME": str(home), "SAKANA_HOME": str(config), "PATH": os.defpath,
        "SSL_CERT_FILE": str(root / "ca.pem"),
        "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
    }

    def command(*args, ok=True, expected=None):
        server.requests.clear()
        got = subprocess.run([binary, *args], env=env, cwd=home, capture_output=True,
                             text=True, timeout=45)
        assert bool(got.returncode == 0) == ok, got
        if expected is not None:
            assert server.requests == expected, (server.requests, got)
        return got.stdout + got.stderr

    def current(version):
        assert command("--version", expected=[]).strip() == f"oms {version}"

    def old_state():
        assert not state.exists() and not config.exists()
        assert set(install.iterdir()) == {binary, original}

    def footprint(*, staged=False):
        def item(path):
            s = path.stat()
            data = path.read_bytes() if path.is_file() and s.st_size < 4096 else None
            # A refused candidate may create and remove a private staging
            # directory; retain the install dir inode and all persistent
            # contents/receipts but disregard its transient directory times.
            transient = staged and path == install
            mtime = None if transient else s.st_mtime_ns
            size = None if transient else s.st_size
            return (str(path.relative_to(home)), s.st_dev, s.st_ino, mtime, size, data)
        return sorted(item(p) for p in home.rglob("*"))

    def channel_receipt(tag, channel):
        dirs = list((config / ".oms-release-channels-v1").iterdir())
        assert len(dirs) == 1
        inode = binary.stat().st_ino
        found = 0
        for name in ("a", "b"):
            slot = state / name
            if slot.exists():
                for anchor in slot.iterdir():
                    if anchor.stat().st_ino == inode:
                        txt = (dirs[0] / name).read_text()
                        assert txt == f"{anchor.name}" + record(tag, channel), txt
                        found += 1
        assert found == 1

    stable_check = [(HOSTS[0], LATEST)]
    nightly_check = [(HOSTS[0], NIGHTLIES)]

    def transfer(version, feed):
        route = f"{PREFIX}/v{version}/{ASSET}"
        return feed + [(HOSTS[1], route + ".sha256"), (HOSTS[1], route)]

    server.stable = OLD
    server.nightly = NIGHTLY
    current(OLD)
    assert "Configured channel: stable" in command("update", "--check", expected=stable_check)
    checked = command("update", "--check", "--channel", "nightly", expected=nightly_check)
    assert "Configured channel: stable" in checked and "Requested channel:  nightly" in checked
    assert f"Installed: OMS {OLD}" in checked and f"Latest:    OMS {NIGHTLY}" in checked
    command("update", "--check", "--channel", "experimental", ok=False, expected=[])
    old_state()

    prior = footprint(staged=True)
    server.assets[NIGHTLY] = package(root, "old-nightly", body=stub(NIGHTLY))
    refused = command("update", "--channel", "nightly", ok=False,
                      expected=transfer(NIGHTLY, nightly_check))
    assert "does not support nightly channel updates" in refused, refused
    assert footprint(staged=True) == prior
    old_state()

    server.assets[NIGHTLY] = package(root, "real-nightly", exe=ref_nightly)
    command("update", "--channel", "nightly", expected=transfer(NIGHTLY, nightly_check))
    current(NIGHTLY)
    channel_receipt(NIGHTLY, "nightly")
    nightly_state = footprint()
    assert "Configured channel: nightly" in command("update", "--check", expected=nightly_check)
    assert "OMS is up to date." in command("update", expected=nightly_check)
    assert "OMS is up to date." in command("update", "--channel", "nightly", expected=nightly_check)
    stable_override = command("update", "--check", "--channel", "stable", expected=stable_check)
    assert "Configured channel: nightly" in stable_override and "Requested channel:  stable" in stable_override
    assert "Refusing a channel switch to older" in command("update", "--channel", "stable", ok=False,
                                                           expected=stable_check)
    assert footprint() == nightly_state

    server.nightly = NEXT_NIGHTLY
    server.assets[NEXT_NIGHTLY] = package(root, "real-next-nightly", exe=ref_next_nightly)
    server.stable = PROMOTED
    startup = "--skip-startup-pty" not in sys.argv
    later_nightly = NEXT_NIGHTLY[:-1] + "3"
    tty_env = {**env, "TERM": "xterm-256color", "SAKANA_THEME": "dark"}

    def launch(label):
        return update_pty(str(binary), ["--classic"], tty_env, home, label, 155,
                          time.monotonic() + 45)

    def offer(tty, old, new, channel="nightly"):
        # Requiring this complete title prevents a stale frame or a stable
        # offer satisfying a nightly assertion just by showing menu choices.
        tty.see(f"OMS update: {old} → {new} ({channel})")
        tty.see("Skip this version")

    def choose(tty, arrow, label):
        tty.send(arrow)
        tty.see("><> " + label)
        tty.send(b"\r")

    if startup:
        stable_skip = config / "skipped-release"
        nightly_skip = config / "skipped-release-nightly"
        # Even the exact same literal in the legacy stable preference is not
        # consent to skip a nightly. Keep this file intact throughout.
        stable_skip.write_text(later_nightly + "\n")
        server.nightly = later_nightly
        server.requests.clear()
        with launch("remember only the displayed nightly") as tty:
            offer(tty, NIGHTLY, later_nightly)
            choose(tty, b"\x1b[B", "Skip this version")
            tty.wait(lambda: nightly_skip.exists(), "nightly skip saved")
        assert nightly_skip.read_text().strip() == later_nightly
        assert stable_skip.read_text().strip() == later_nightly
        assert server.requests == nightly_check, server.requests
        server.requests.clear()
        with launch("same nightly tag skipped; signed-out editor still works") as tty:
            tty.see("Use /login")
            tty.wait(lambda: server.requests == nightly_check, "nightly metadata read")
            until = time.monotonic() + 3.3
            tty.wait(lambda: time.monotonic() > until, "quiet startup")
            assert b"Skip this version" not in tty.stream
            tty.paste("unsigned draft")
            tty.see("unsigned draft", at_caret=True)
        assert server.requests == nightly_check, server.requests

        server.nightly = NEXT_NIGHTLY
        server.requests.clear()
        with launch("feed changes between paint and confirmation") as tty:
            offer(tty, NIGHTLY, NEXT_NIGHTLY)
            server.nightly = later_nightly
            choose(tty, b"\x1b[A", "Update now")
            tty.see("Latest release changed")
        assert server.requests == nightly_check * 2, server.requests
        channel_receipt(NIGHTLY, "nightly")

        server.nightly = NEXT_NIGHTLY
        server.requests.clear()
        with launch("configured namespace moved while checking the confirmed tag") as tty:
            offer(tty, NIGHTLY, NEXT_NIGHTLY)
            receipts = config / ".oms-release-channels-v1"
            parked = home / "temporarily moved preferences"
            held = threading.Event()
            server.hold_nightly = held
            try:
                choose(tty, b"\x1b[A", "Update now")
                tty.wait(lambda: server.requests == nightly_check * 2, "confirmation metadata arrival")
                receipts.rename(parked)
                held.set()
                tty.see("OMS installation or channel changed")
                assert server.requests == nightly_check * 2, server.requests
                assert not receipts.exists()
            finally:
                held.set()
                server.hold_nightly = None
                if parked.exists():
                    parked.rename(receipts)
        channel_receipt(NIGHTLY, "nightly")
        server.requests.clear()
        with launch("install exact newer nightly from signed-out TUI") as tty:
            offer(tty, NIGHTLY, NEXT_NIGHTLY)
            choose(tty, b"\x1b[A", "Update now")
            tty.see(f"Updated to OMS {NEXT_NIGHTLY}. Restart OMS", timeout=34)
            tty.paste("after update")
            tty.see("after update", at_caret=True)
        assert server.requests == nightly_check + transfer(NEXT_NIGHTLY, nightly_check), server.requests
    else:
        command("update", expected=transfer(NEXT_NIGHTLY, nightly_check))
    current(NEXT_NIGHTLY)
    channel_receipt(NEXT_NIGHTLY, "nightly")
    nightly_state = footprint(staged=True)

    server.assets[PROMOTED] = package(root, "old-stable", body=stub(PROMOTED))
    old = command("update", "--channel", "stable", ok=False, expected=transfer(PROMOTED, stable_check))
    assert "does not support stable channel updates" in old, old
    assert footprint(staged=True) == nightly_state
    for suffix in (f"v{PROMOTED} nightly", f"v{OLD} stable"):
        server.assets[PROMOTED] = package(root, "wrong-stable", body=stub(PROMOTED, "OMS-UPDATE 1 " + suffix))
        wrong = command("update", "--channel", "stable", ok=False, expected=transfer(PROMOTED, stable_check))
        assert "does not support stable channel updates" in wrong, wrong
        assert footprint(staged=True) == nightly_state

    server.assets[PROMOTED] = package(root, "real-stable", exe=ref_stable)
    if startup:
        server.requests.clear()
        server.nightly = NEXT_NIGHTLY[:-1] + "4"
        with launch("nightly offer cannot transfer to a newly promoted installation") as tty:
            offer(tty, NEXT_NIGHTLY, server.nightly)
            assert server.requests == nightly_check, server.requests
            command("update", "--channel", "stable", expected=transfer(PROMOTED, stable_check))
            server.requests.clear()
            choose(tty, b"\x1b[A", "Update now")
            tty.see("Update failed:")
            tty.see("reopen OMS to check again")
            tty.paste("kept draft")
            tty.see("kept draft", at_caret=True)
            assert server.requests == [], server.requests
    else:
        command("update", "--channel", "stable", expected=transfer(PROMOTED, stable_check))
    current(PROMOTED)
    channel_receipt(PROMOTED, "stable")
    stable_state = footprint()
    assert "Configured channel: stable" in command("update", "--check", expected=stable_check)
    assert "OMS is up to date." in command("update", "--channel", "stable", expected=stable_check)
    assert footprint() == stable_state and original.read_bytes() == b"unchanged independent command"
    server.stable = OLD
    assert "OMS is up to date." in command("update", expected=stable_check)
    assert footprint() == stable_state
    server.stable = "0.0.12"
    server.assets[server.stable] = package(root, "old-newer-stable", body=stub(server.stable))
    stable_persistent = footprint(staged=True)
    assert "does not support stable channel updates" in command(
        "update", ok=False, expected=transfer(server.stable, stable_check)
    )
    assert footprint(staged=True) == stable_persistent
    print("PASS real OMS stable/nightly selection, staged capability refusals, exact no-op and stable promotion")


def untracked_exact_nightly(root, server, artifact, archive_image):
    home = root / "untracked nightly home"
    home.mkdir(mode=0o700)
    install = home / "bin"; install.mkdir(mode=0o700)
    binary = install / "oms"; shutil.copy2(artifact, binary)
    original = binary.stat()
    config = home / "private config"
    env = {"HOME": str(home), "SAKANA_HOME": str(config), "PATH": os.defpath,
           "SSL_CERT_FILE": str(root/"ca.pem"),
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}"}
    server.nightly = NIGHTLY
    server.assets[NIGHTLY] = package(root, "exact-untracked-nightly", exe=archive_image)
    server.requests.clear()
    refused = subprocess.run(
        [binary,"update","--channel","nightly"], cwd=home, env=env,
        capture_output=True, text=True, timeout=45)
    assert refused.returncode != 0 and "channel-aware installer" in refused.stderr, refused
    assert server.requests == [(HOSTS[0],NIGHTLIES)], server.requests
    assert binary.stat().st_ino == original.st_ino and binary.stat().st_mtime_ns == original.st_mtime_ns
    assert set(install.iterdir()) == {binary} and not config.exists()
    server.requests.clear()
    checked = subprocess.run(
        [binary,"update","--check","--channel","nightly"], cwd=home, env=env,
        capture_output=True, text=True, timeout=15, check=True)
    assert "Configured channel: stable" in checked.stdout and f"Latest:    OMS {NIGHTLY}" in checked.stdout
    assert server.requests == [(HOSTS[0],NIGHTLIES)] and not config.exists()
    print("PASS exact untracked Nightly tag refuses enrollment without assets or writes")


def legacy_generation_change(root, server, source):
    # No model, config or managed release state. The owner changes only the
    # mtime, leaving the path, version, size and inode untouched while the
    # authorized download is in flight.
    install = root / "legacy generation"
    install.mkdir(mode=0o700)
    exe = install / "oms"
    shutil.copy2(source, exe)
    before = exe.stat()
    home = root / "legacy home"
    home.mkdir(mode=0o700)
    env = {"HOME": str(home), "SAKANA_HOME": str(home / "cfg"), "PATH": os.defpath,
           "SSL_CERT_FILE": str(root / "ca.pem"), "TERM": "xterm-256color", "SAKANA_THEME": "dark",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}"}
    old = subprocess.check_output([exe, "--version"], env=env, text=True).strip().split()[1]
    server.stable = "1.0.1"
    archive_url = f"{PREFIX}/v{server.stable}/{ASSET}"
    server.assets[server.stable] = package(root, "legacy-next-stable", body=stub(server.stable))
    held = threading.Event()
    server.hold_archive = held
    server.requests.clear()
    try:
        with update_pty(str(exe), ["--classic"], env, home, "legacy image touched during download",
                        155, time.monotonic() + 45) as tty:
            tty.see(f"OMS update: {old} → {server.stable} (stable)")
            tty.send(b"\x1b[A")
            tty.see("><> Update now")
            tty.send(b"\r")
            tty.wait(lambda: (HOSTS[1], archive_url) in server.requests, "held archive request")
            os.utime(exe, ns=(before.st_atime_ns, before.st_mtime_ns + 2_000_000_000))
            touched = exe.stat()
            assert touched.st_mtime_ns != before.st_mtime_ns and touched.st_ino == before.st_ino
            held.set()
            tty.wait(lambda: b"Update failed:" in tty.stream or b"Restart OMS to use it" in tty.stream,
                     "installation result")
            assert exe.stat().st_ino == before.st_ino, "stale legacy offer replaced the touched executable"
            tty.see("Update failed:")
        assert exe.stat().st_mtime_ns == touched.st_mtime_ns
        assert not (install / ".oms-updates-v1").exists() and set(install.iterdir()) == {exe}
        assert server.requests == [(HOSTS[0], LATEST)] * 2 + [
            (HOSTS[1], archive_url + ".sha256"), (HOSTS[1], archive_url)]
        print("PASS changed legacy image after package request refuses publication")
    finally:
        held.set()
        server.hold_archive = None


if __name__ == "__main__":
    fixture_parent = Path(os.environ.get("OMS_ADOPTION_FIXTURE_TMP", REPO))
    with tempfile.TemporaryDirectory(prefix="manual-channel-fixture-", dir=fixture_parent) as tmp:
        root = Path(tmp).resolve()
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            server.tls = ephemeral_tls(root, HOSTS)
            server.requests = []
            server.assets = {}
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                if len(sys.argv) > 1 and sys.argv[1] == "--legacy-guard-only":
                    legacy_generation_change(root, server, Path(sys.argv[2]).resolve())
                elif len(sys.argv) > 1 and sys.argv[1] == "--equal-only":
                    untracked_exact_nightly(root, server, Path(sys.argv[2]).resolve(),Path(sys.argv[3]).resolve())
                else:
                    artifacts = [Path(p).resolve() for p in sys.argv[1:5]]
                    legacy_generation_change(root, server, artifacts[0])
                    exercise(root, server, *artifacts)
                    untracked_exact_nightly(root, server, artifacts[1], artifacts[1])
            finally:
                server.shutdown()
                worker.join()
