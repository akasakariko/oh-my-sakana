"""Real release-stamped CLI enrollment, switching and rollback on loopback only."""
import argparse
import io
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import threading
import time
from startup_update import update_pty
from urllib.parse import urlsplit

from provider_presets import QuietHandler, ephemeral_tls

HOST = "api.github.com"
INSTALL_HOST = "github.com"
INSTALL_BASE = "/akasakariko/oh-my-sakana/releases/latest/download/"
BASE = "/repos/akasakariko/oh-my-sakana/releases"
STABLE = "0.0.11"
N1 = STABLE + "-nightly.20261226.1"
N2 = STABLE + "-nightly.20261226.2"


def digest(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in (HOST + ":443", INSTALL_HOST + ":443"):
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        with self.server.tls.wrap_socket(self.connection, server_side=True) as sock:
            API(sock, self.client_address, self.server)


class API(QuietHandler):
    def do_GET(self):
        server = self.server
        host = self.headers.get("Host", "").removesuffix(":443")
        path = urlsplit(self.path).path
        if host == INSTALL_HOST:
            server.installer_requests.append(path)
            if not path.startswith(INSTALL_BASE):
                return self.send_error(404)
            asset_name = path[len(INSTALL_BASE):]
            override = getattr(server, "bootstrap_override", None)
            if override is not None and asset_name in (server.asset, server.asset + ".sha256"):
                return self.blob(override / asset_name)
            matches = [item for item in server.rows[STABLE]["assets"] if item["name"] == asset_name]
            if len(matches) != 1:
                return self.send_error(404)
            return self.blob(server.files[str(matches[0]["id"])])
        if host != HOST:
            return self.send_error(403)
        server.requests.append(self.path)
        if path == BASE + "/latest":
            response = server.rows[STABLE]
        elif path == BASE:
            response = [server.rows[x] for x in (STABLE, server.nightly)]
        elif path == BASE.replace("/releases", "/git/matching-refs/tags/v"):
            response = [{"ref": "refs/tags/v" + x} for x in (STABLE, server.nightly)]
        elif path.startswith(BASE + "/tags/v"):
            response = server.rows.get(path[len(BASE + "/tags/v"):])
            if response is None:
                return self.send_error(404)
        elif path.startswith(BASE + "/assets/"):
            item = server.files.get(path.rsplit("/", 1)[-1])
            if item is None or self.headers.get("Accept") != "application/octet-stream":
                return self.send_error(404)
            if server.refuse == item.name:
                return self.send_error(503)
            if server.hold == item.name:
                server.arrived.set()
                if not server.release_gate.wait(25):
                    return self.send_error(503)
            return self.blob(item)
        else:
            return self.send_error(404)
        body = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def blob(self, item):
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(item.stat().st_size))
        self.end_headers()
        with item.open("rb") as src:
            shutil.copyfileobj(src, self.wfile)


def exercise(root, server, packages, asset):
    server.rows, server.files, server.requests, server.installer_requests = {}, {}, [], []
    server.nightly, server.refuse, server.hold = N1, None, None
    server.arrived, server.release_gate = threading.Event(), threading.Event()

    def add(version, folder, rid):
        row = dict(id=rid, tag_name="v" + version, draft=False, prerelease=version != STABLE, assets=[])
        for i, name in enumerate([asset, asset + ".sha256"]):
            path = folder / name
            aid = rid * 10 + i
            row["assets"].append(dict(name=name, size=path.stat().st_size, state="uploaded",
                                      id=aid, content_type="application/octet-stream",
                                      digest="sha256:" + digest(path)))
            server.files[str(aid)] = path
        server.rows[version] = row

    for idx, (v, folder) in enumerate(zip([STABLE, N1, N2], packages), 1):
        add(v, folder, idx)
    server.asset = asset
    home, target = root / "home", root / "managed"
    home.mkdir(mode=0o700)
    env = {"PATH": os.defpath, "HOME": str(home), "SAKANA_HOME": str(home / ".sakana"),
           "SSL_CERT_FILE": str(root / "ca.pem"), "CURL_CA_BUNDLE": str(root / "ca.pem"), "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}"}
    bootstrap = root / "bootstrap"
    with tarfile.open(packages[0] / asset, "r:gz") as tar, bootstrap.open("wb") as out:
        with tar.extractfile("oms") as src:
            shutil.copyfileobj(src, out)
    bootstrap.chmod(0o500)

    def run(binary, *args, fail=False, timeout=150, extra=None):
        p = subprocess.run([str(binary), *map(str, args)], env=dict(env, **(extra or {})), cwd=home,
                           capture_output=True, text=True, timeout=timeout)
        assert (p.returncode != 0) == fail, (args, p.returncode, p.stdout, p.stderr)
        return p.stdout + p.stderr

    # Both real channel names parse, but an ordinary unmanaged binary
    # refuses the mutating request without consulting any release server.
    original_bootstrap = digest(bootstrap)
    for channel in ("stable", "nightly"):
        server.requests.clear()
        assert "--channel requires --check" in run(bootstrap, "update", "--channel", channel, fail=True)
        assert not server.requests and digest(bootstrap) == original_bootstrap
    # Invoke the repository's actual unmodified installer. Both the historic
    # release download and the coordinator's distinct fixed GitHub API are
    # served by our disposable local TLS fixture, without a real release.
    installer = Path(__file__).resolve().parents[2] / "install.sh"
    # The destination must remain absent even when a misconfigured profile
    # points at the new install itself. Retrying the same path must work.
    alias = root / "config-parent-alias"
    alias.symlink_to(root, target_is_directory=True)
    for profile in (target, target / "nested", root, alias / target.name):
        server.requests.clear()
        run(bootstrap, "__managed-install-v2", "--channel", "stable", "--target", target,
            extra={"SAKANA_HOME": str(profile)}, fail=True)
        assert not target.exists(), "failed enrollment created its final directory"
        assert not server.requests, "overlap was not rejected before release transfer"
    alias.unlink()
    # Both Unicode sibling arrangements must work through the real installer.
    for suffix, config_name in (("unicode-control", "配置"), ("工具", "plain-config")):
        chosen = root / suffix
        profile = root / config_name
        custom = {"OMS_CHANNEL": "stable", "OMS_INSTALL_DIR": str(chosen),
                  "SAKANA_HOME": str(profile)}
        run("/bin/sh", installer, extra=custom)
        assert run(chosen / "oms", "--version", extra=custom).strip() == "oms " + STABLE
        assert len(list((profile / ".oms-channels-v2").glob("*/active.json"))) == 1

    # A case-only spelling difference is not a collision on filesystems
    # that actually support separate names. Probe this parent, not the OS.
    case_target, case_config = root / "OMS-工具", root / "oms-工具"
    case_target.mkdir()
    same_case = case_config.exists() and case_target.samefile(case_config)
    case_target.rmdir()
    if not same_case:
        custom = {"OMS_CHANNEL": "stable", "OMS_INSTALL_DIR": str(case_target),
                  "SAKANA_HOME": str(case_config)}
        run("/bin/sh", installer, extra=custom)
        assert run(case_target / "oms", "--version", extra=custom).strip() == "oms " + STABLE
        assert len(list((case_config / ".oms-channels-v2").glob("*/active.json"))) == 1
        existing_target, existing_config = root / "OMS-预建", root / "oms-预建"
        existing_config.mkdir(mode=0o700)
        existing = dict(custom, OMS_INSTALL_DIR=str(existing_target), SAKANA_HOME=str(existing_config))
        run("/bin/sh", installer, extra=existing)
        assert run(existing_target / "oms", "--version", extra=existing).strip() == "oms " + STABLE
    else:
        run(bootstrap, "__managed-install-v2", "--channel", "stable", "--target", case_target,
            extra={"SAKANA_HOME": str(case_config)}, fail=True)
        assert not case_target.exists() and not case_config.exists()
        other = {"OMS_CHANNEL": "stable", "OMS_INSTALL_DIR": str(case_target),
                 "SAKANA_HOME": str(root / "config-after-case")}
        run("/bin/sh", installer, extra=other)
        assert run(case_target / "oms", "--version", extra=other).strip() == "oms " + STABLE

    # Observe normalization on the actual parent filesystem before running
    # the alias case; case-sensitive Linux need not pretend to be APFS.
    normalized, alias_name = root / "café", root / "cafe\u0301"
    normalized.mkdir()
    aliases = alias_name.exists() and normalized.samefile(alias_name)
    normalized.rmdir()
    if aliases:
        run(bootstrap, "__managed-install-v2", "--channel", "stable", "--target", normalized,
            extra={"SAKANA_HOME": str(alias_name)}, fail=True)
        assert not normalized.exists() and not alias_name.exists()
        other = {"OMS_CHANNEL": "stable", "OMS_INSTALL_DIR": str(normalized),
                 "SAKANA_HOME": str(root / "config-after-alias")}
        run("/bin/sh", installer, extra=other)
        assert run(normalized / "oms", "--version", extra=other).strip() == "oms " + STABLE
    else:
        print("Unicode alias test not applicable on this native filesystem", flush=True)
    server.requests.clear()
    server.installer_requests.clear()
    run("/bin/sh", installer, extra={"OMS_CHANNEL": "stable", "OMS_INSTALL_DIR": str(target)})
    assert server.installer_requests == [INSTALL_BASE + asset, INSTALL_BASE + asset + ".sha256"]
    assert any(path.startswith(BASE + "/assets/") for path in server.requests)

    oms = target / "oms"
    original = (oms.stat().st_ino, digest(oms))
    record, = (home / ".sakana" / ".oms-channels-v2").glob("*/active.json")
    assert run(oms, "--version").strip() == "oms " + STABLE
    prior = record.read_bytes()
    assert oms.is_symlink() and os.readlink(oms) == ".oms-coordinator-v2"
    # Damage never silently reclassifies the fixed coordinator as a legacy
    # Stable OMS, nor permits advancing the receipt past a missing worker.
    gens = target / ".oms-generations-v2"
    for damaged in (gens, gens / ("oms-worker-" + json.loads(prior)["member"])):
        hidden = damaged.with_name(damaged.name + "-fixture-aside")
        damaged.rename(hidden)
        try:
            server.requests.clear()
            run(oms, "update", fail=True)
            run(oms, "-C", home, "update", "--check", "--channel", "nightly", "--verify-metadata", fail=True)
            assert not server.requests and record.read_bytes() == prior
            assert (oms.stat().st_ino, digest(oms)) == original
        finally:
            hidden.rename(damaged)
    # A fixed coordinator with a lost selector must not fall through to
    # its Stable build stamp, query a release, or create default state.
    aside = record.with_name("receipt-fixture-aside")
    record.rename(aside)
    try:
        server.requests.clear()
        run(oms, "-C", home, "update", "--check", "--channel", "nightly", "--verify-metadata", fail=True)
        assert not server.requests and not record.exists()
    finally:
        aside.rename(record)
    # An ordinary Stable installer rerun must not overwrite either half of a
    # managed installation; a user can still update through the coordinator.
    server.requests.clear()
    server.installer_requests.clear()
    run("/bin/sh", installer, extra={"OMS_INSTALL_DIR": str(target)}, fail=True)
    assert not server.requests and not server.installer_requests
    assert (oms.stat().st_ino, digest(oms)) == original and record.read_bytes() == prior
    # Occupied enrollment has no authority to overwrite the target.
    server.requests.clear()
    assert "new directory" in run(bootstrap, "__managed-install-v2", "--channel", "nightly",
                                  "--target", target, fail=True)
    assert not server.requests and record.read_bytes() == prior
    # An ambiguous catalog or changed sidecar bytes must leave this exact
    # installation/receipt untouched. The action uses the real public CLI.
    row = server.rows[N1]
    row["assets"].append(dict(row["assets"][0]))
    try:
        server.requests.clear()
        run(oms, "update", "--channel", "nightly", fail=True)
        assert not any("/assets/" in path for path in server.requests) and record.read_bytes() == prior
    finally:
        row["assets"].pop()
    sidecar_id = str(row["assets"][1]["id"])
    genuine = server.files[sidecar_id]
    damaged_sidecar = root / "fixture-sidecar"
    original_sidecar = genuine.read_bytes()
    damaged_sidecar.write_bytes(bytes([ord('a') if original_sidecar[0] != ord('a') else ord('b')]) + original_sidecar[1:])
    server.files[sidecar_id] = damaged_sidecar
    try:
        server.requests.clear()
        run(oms, "update", "--channel", "nightly", fail=True)
        assert BASE + "/assets/" + sidecar_id in server.requests and record.read_bytes() == prior
        assert run(oms, "--version").strip() == "oms " + STABLE
    finally:
        server.files[sidecar_id] = genuine
    server.refuse = asset
    run(oms, "update", "--channel", "nightly", fail=True)
    assert record.read_bytes() == prior and run(oms, "--version").strip() == "oms " + STABLE
    server.refuse = None
    # Change only the recorded config namespace identity while a genuine
    # update has already captured its prior generation and is awaiting bytes.
    config_id = gens / "config-id"
    good_id = config_id.read_bytes()
    server.hold = asset
    proc = subprocess.Popen([str(oms), "update", "--channel", "nightly"],
                            cwd=home, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert server.arrived.wait(30), "candidate never reached the held download"
        config_id.write_bytes(b"damaged binding\n")
        server.hold = None
        server.release_gate.set()
        out, err = proc.communicate(timeout=90)
        assert proc.returncode and "configuration namespace changed" in out + err, (out, err)
        assert record.read_bytes() == prior
    finally:
        server.hold = None
        server.release_gate.set()
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        config_id.write_bytes(good_id)
    assert run(oms, "--version").strip() == "oms " + STABLE
    # Valid official-shaped metadata and checksums, but no managed protocol.
    # The old standalone process can answer --version; no installer should
    # publish this incompatible worker or advance the current receipt.
    legacy = root / "legacy-archive"
    legacy.mkdir()
    payload = ("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'oms " + N1
               + "'; exit 0; fi\nexit 2\n").encode()
    def add_script_candidate(payload, release_id):
        with tarfile.open(legacy / asset, "w:gz") as tar:
            member = tarfile.TarInfo("oms")
            member.size, member.mode = len(payload), 0o755
            tar.addfile(member, io.BytesIO(payload))
        (legacy / (asset + ".sha256")).write_text(digest(legacy / asset) + "  " + asset + "\n")
        add(N1, legacy, release_id)
    add_script_candidate(payload, 20)
    before_files = sorted(p.name for p in (target / ".oms-generations-v2").iterdir())
    refusal = run(oms, "update", "--channel", "nightly", fail=True)
    assert "does not support managed OMS updates" in refusal, refusal
    assert record.read_bytes() == prior and run(oms, "--version").strip() == "oms " + STABLE
    assert sorted(p.name for p in (target / ".oms-generations-v2").iterdir()) == before_files
    # A valid role reply is not the public startup smoke test. A broken
    # --version command must not switch the active file or channel either.
    invalid = ('#!/bin/sh\nif [ "$1" = --oms-managed-probe-v2 ]; then echo "OMS-MANAGED/2 $2"; exit 0; fi\nexit 9\n').encode()
    add_script_candidate(invalid, 21)
    failure = run(oms, "update", "--channel", "nightly", fail=True)
    assert "failed its public --version check" in failure, failure
    assert record.read_bytes() == prior and sorted(p.name for p in gens.iterdir()) == before_files
    assert run(oms, "--version").strip() == "oms " + STABLE
    add(N1, packages[1], 2)
    activated = run(oms, "update", "--channel", "nightly")
    assert "Activated OMS " + N1 in activated and "Downloading " + asset in activated, activated
    assert run(oms, "--version").strip() == "oms " + N1
    # Application profiles are independent of the installed release channel.
    moved = home / "different-profile"
    app_profile = {"SAKANA_HOME": str(moved)}
    assert run(oms, "--version", extra=app_profile).strip() == "oms " + N1
    assert "Installed channel: nightly" in run(oms, "update", "--check", extra=app_profile)
    assert not moved.exists()
    previous_record = record.read_bytes()
    for global_args in ([], ["-C", home]):
        server.requests.clear()
        verified = run(oms, *global_args, "update", "--check", "--channel", "nightly", "--verify-metadata")
        assert "Installed: OMS " + N1 in verified and "Candidate tag: v" + N1 in verified, verified
        assert server.requests and not any("/assets/" in path for path in server.requests)
        assert record.read_bytes() == previous_record
    # A new process follows the saved channel, even though SemVer of Stable
    # was higher than the selected Nightly. A newer nightly is installed.
    server.nightly = N2
    # Hold the actual N1 worker open with its N2 offer painted, then let
    # separate fresh invocations switch away and back to the SAME N1 inode.
    # Accepting the old prompt must not activate N2 in the newer generation.
    env["TERM"] = "xterm-256color"
    with update_pty(str(oms), [], env, home, "managed ABA offer", 150, time.monotonic() + 100) as tui:
        tui.see("Update now", timeout=20)
        run(oms, "update", "--channel", "stable")
        server.nightly = N1
        run(oms, "update", "--channel", "nightly")
        server.nightly = N2
        held = record.read_bytes()
        tui.send(b"\x1b[A")
        time.sleep(.1)
        tui.send(b"\r")
        tui.see("Update failed:", timeout=15)
        assert record.read_bytes() == held and run(oms, "--version").strip() == "oms " + N1
    report = run(oms, "update", "--check")
    assert "Installed channel: nightly" in report and "Latest:    OMS " + N2 in report, report
    assert "Activated OMS " + N2 in run(oms, "update")
    assert run(oms, "--version").strip() == "oms " + N2
    before = record.read_bytes()
    run(oms, "__managed-confirm-v2", "1", "stable", STABLE, fail=True)
    assert record.read_bytes() == before
    assert "Activated OMS " + STABLE in run(oms, "update", "--channel", "stable")
    assert "Installed channel: stable" in run(oms, "update", "--check")
    assert run(oms, "--version").strip() == "oms " + STABLE
    assert json.loads(record.read_bytes())["generation"] == 6
    assert (oms.stat().st_ino, digest(oms)) == original
    # A new shell using the published PATH entry keeps the selected channel,
    # without sharing the application's profile or an existing install.
    def profile(label):
        directory = root / label
        directory.mkdir(mode=0o700)
        return directory, {"HOME": str(directory), "SAKANA_HOME": str(directory / ".sakana")}
    clean, clean_env = profile("default-profile")
    run("/bin/sh", installer, extra=clean_env)
    public = clean / ".oms-managed" / "oms"
    query = dict(clean_env, PATH=str(public.parent) + os.pathsep + os.defpath)
    assert "Installed channel: stable" in run("/bin/sh", "-c", "exec oms update --check", extra=query)
    other, other_env = profile("explicit-nightly-profile")
    run("/bin/sh", installer, extra=dict(other_env, OMS_CHANNEL="nightly"))
    user_entry = other / ".oms-managed" / "oms"
    assert run(user_entry, "--version", extra=other_env).strip() == "oms " + N2
    assert run(oms, "--version").strip() == "oms " + STABLE

    # Simulate the historical bootstrap's real public contract (it can start,
    # but Clap returns 2 for unknown options). Explicit enrollment is never
    # downgraded to legacy; implicit legacy remains usable and never overwrites
    # an existing managed installation.
    script = b"#!/bin/sh\n" + b'if [ "$1" = --version ]; then echo "oms 0.0.11"; exit 0; fi\nexit 2\n'
    legacy_boot = root / "old-stable-bootstrap"
    legacy_boot.mkdir()
    with tarfile.open(legacy_boot / asset, "w:gz") as tar:
        member = tarfile.TarInfo("oms")
        member.size, member.mode = len(script), 0o755
        tar.addfile(member, io.BytesIO(script))
    (legacy_boot / (asset + ".sha256")).write_text(digest(legacy_boot / asset) + "  " + asset + "\n")
    server.bootstrap_override = legacy_boot
    try:
        old, old_env = profile("legacy-bootstrap-profile")
        run("/bin/sh", installer, extra=dict(old_env, OMS_CHANNEL="nightly"), fail=True)
        assert not (old / ".oms-managed").exists() and not (old / ".local/bin/oms").exists()
        run("/bin/sh", installer, extra=old_env)
        assert run(old / ".local/bin/oms", "--version", extra=old_env).strip() == "oms " + STABLE
        assert not (old / ".oms-managed").exists()
    finally:
        server.bootstrap_override = None
    # Once a newer bootstrap exists, an occupied legacy default remains
    # standalone instead of silently moving PATH or changing saved state.
    run("/bin/sh", installer, extra=old_env)
    assert run(old / ".local/bin/oms", "--version", extra=old_env).strip() == "oms " + STABLE
    assert not (old / ".oms-managed").exists()
    print("Fresh managed enrollment, two-way switch, persisted Nightly update and refusal passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("asset")
    parser.add_argument("packages", type=Path, nargs=3)
    a = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="oms-v2-e2e-") as temp:
        root = Path(temp).resolve()
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            server.tls = ephemeral_tls(root, (HOST, INSTALL_HOST))
            t = threading.Thread(target=server.serve_forever, daemon=True)
            t.start()
            try:
                exercise(root, server, a.packages, a.asset)
            finally:
                server.shutdown()
                t.join()
