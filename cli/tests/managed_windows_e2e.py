"""Windows NTFS: exercise ordinary PowerShell installer and real, stamped OMS binaries.
Only the fixed transport endpoints in disposable CI builds are pointed to loopback.
No production feed override, external release, or Windows trust-store change.
"""
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit
import zipfile

ROOT = Path(__file__).resolve().parents[2]
REPO = "/repos/akasakariko/oh-my-sakana"
BASE = REPO + "/releases"
BOOT = "/bootstrap/"
ASSET = "oms-windows-x86_64.zip"
STABLE = "0.0.11"
N1 = STABLE + "-nightly.20261226.1"
N2 = STABLE + "-nightly.20261226.2"


def sha(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


class API(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        s = self.server
        path = urlsplit(self.path).path
        s.calls.append(path)
        if path == BASE + "/latest":
            value = s.rows[STABLE]
        elif path == BASE:
            value = [s.rows[STABLE], s.rows[s.latest]]
        elif path.startswith(BASE + "/tags/v"):
            value = s.rows.get(path[len(BASE + "/tags/v"):])
            if not value:
                return self.send_error(404)
        elif path.startswith(BOOT):
            name = path[len(BOOT):]
            if name not in (ASSET, ASSET + ".sha256"):
                return self.send_error(404)
            return self.send_file(s.stable_files / name)
        elif path.startswith(BASE + "/assets/"):
            key = path.rsplit("/", 1)[1]
            if self.headers.get("Accept") != "application/octet-stream" or key not in s.files:
                return self.send_error(404)
            if key == s.fail_asset:
                return self.send_error(503)
            return self.send_file(s.files[key])
        else:
            return self.send_error(404)
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def send_file(self, path):
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(path.stat().st_size))
        self.end_headers()
        with path.open("rb") as src:
            shutil.copyfileobj(src, self.wfile)


def replace_once(source, old, new):
    assert source.count(old) == 1, ("expected unique fixture substitution", old)
    return source.replace(old, new)


def exercise(work, server):
    origin = f"http://127.0.0.1:{server.server_port}"
    updater = ROOT / "cli/src/update.rs"
    saved = updater.read_bytes()
    source = saved.decode("utf-8")
    # The public roots are string literals, never configurable in the actual CLI.
    source = replace_once(source, f'"https://api.github.com{BASE}"', f'"{origin}{BASE}"')
    source = replace_once(source, f'"https://api.github.com{BASE}/latest"', f'"{origin}{BASE}/latest"')
    source = replace_once(source, '"https://github.com/akasakariko/oh-my-sakana/releases/download"',
                          f'"{origin}/download"')
    source = replace_once(source, ".https_only(true)", ".https_only(false)")
    server.latest, server.fail_asset = N1, None
    server.rows, server.files, server.calls = {}, {}, []
    try:
        updater.write_bytes(source.encode("utf-8"))
        for number, version in enumerate((STABLE, N1, N2), 1):
            env = dict(os.environ, OMS_RELEASE_TAG="v" + version)
            subprocess.run(["cargo", "build", "--release", "--locked", "--manifest-path",
                            str(ROOT / "cli/Cargo.toml")], cwd=ROOT, env=env, check=True)
            target = Path(env.get("CARGO_TARGET_DIR", ROOT / "cli/target"))
            exe = target / "release/oms.exe"
            assert subprocess.check_output([exe, "--version"], text=True).strip() == "oms " + version
            package = work / ("v" + version)
            package.mkdir()
            if version == STABLE:
                server.stable_files = package
            with zipfile.ZipFile(package / ASSET, "w", zipfile.ZIP_DEFLATED, compresslevel=3) as z:
                z.write(exe, "oms.exe")
            (package / (ASSET + ".sha256")).write_bytes((sha(package / ASSET) + "  " + ASSET + "\r\n").encode())
            row = dict(id=number, tag_name="v" + version, draft=False, prerelease=version != STABLE, assets=[])
            for idx, name in enumerate((ASSET, ASSET + ".sha256")):
                path = package / name
                aid = number * 10 + idx
                row["assets"].append(dict(name=name, size=path.stat().st_size, state="uploaded", id=aid,
                                         content_type="application/octet-stream", digest="sha256:" + sha(path)))
                server.files[str(aid)] = path
            server.rows[version] = row
    finally:
        updater.write_bytes(saved)

    # Only the public installer's delivery URL is substituted, like the existing
    # platform E2E. Bootstrap, compiled role probe and coordinator are real.
    installer = work / "install.ps1"
    text = (ROOT / "install.ps1").read_text(encoding="utf-8")
    installer.write_text(replace_once(text, "https://github.com/$repo/releases/latest/download",
                                      origin + BOOT.rstrip("/")), encoding="utf-8")
    home, parent = work / "home", work / "chosen [path]"
    home.mkdir()
    parent.mkdir()
    install = parent / "oms-managed-v2"
    oms = install / "oms.exe"
    conf = home / ".sakana"
    env = {k:v for k,v in os.environ.items() if k.upper() in {
        "PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP",
        "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS", "PSMODULEPATH", "PROGRAMFILES",
        "PROGRAMFILES(X86)", "PROGRAMDATA", "LOCALAPPDATA", "APPDATA", "USERDOMAIN", "USERNAME"}}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(conf), NO_PROXY="127.0.0.1")
    def run(*cmd, extra=None, success=True):
        r = subprocess.run(list(map(str, cmd)), cwd=home, env=dict(env, **(extra or {})),
                           text=True, capture_output=True, timeout=150)
        assert (r.returncode == 0) == success, (cmd, r.returncode, r.stdout, r.stderr)
        return r.stdout + r.stderr
    server.calls.clear()
    run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer,
        extra={"OMS_CHANNEL":"stable", "OMS_INSTALL_DIR":str(install)})
    assert oms.is_file() and (install / ".oms-generations-v2").is_dir(), "installer did not create managed Stable layout"
    assert BOOT + ASSET in server.calls and BASE + "/assets/10" in server.calls
    assert run(oms, "--version").strip() == "oms " + STABLE
    record, = (conf / ".oms-channels-v2").glob("*/active.json")
    original = sha(oms)
    before = record.read_bytes()
    server.fail_asset = "20"
    run(oms, "update", "--channel", "nightly", success=False)
    assert record.read_bytes() == before and sha(oms) == original
    assert run(oms, "--version").strip() == "oms " + STABLE
    server.fail_asset = None
    activated = run(oms, "update", "--channel", "nightly")
    assert "Downloading " + ASSET in activated, activated
    assert run(oms, "--version").strip() == "oms " + N1
    changed = home / "other-app-profile"
    different = {"SAKANA_HOME":str(changed)}
    assert run(oms, "--version", extra=different).strip() == "oms " + N1
    assert "Installed channel: nightly" in run(oms, "update", "--check", extra=different)
    assert not changed.exists()
    # Hold the actual immutable Nightly image mapped, blocked on stdin in its
    # public, offline validation command. Switch away/back while it is still
    # running. Reactivating the identical member must not try to replace it.
    old = json.loads(record.read_bytes())
    held_exe = install / ".oms-generations-v2" / ("oms-worker-" + old["member"] + ".exe")
    held = subprocess.Popen([held_exe, "telemetry", "validate"], cwd=home, env=env,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        assert held.poll() is None
        run(oms, "update", "--channel", "stable")
        run(oms, "update", "--channel", "nightly")
        assert held.poll() is None and run(oms, "--version").strip() == "oms " + N1
        after = record.read_bytes()
        assert json.loads(after)["generation"] > old["generation"]
        run(oms, "__managed-confirm-v2", str(old["generation"]), "nightly", N1, success=False)
        assert after == record.read_bytes()
    finally:
        held.communicate(input=b"{}", timeout=20)
    server.latest = N2
    before = record.read_bytes()
    server.calls.clear()
    q = run(oms, "update", "--check")
    assert N1 in q and N2 in q and "Installed channel: nightly" in q, q
    assert record.read_bytes() == before and not any("/assets/" in p for p in server.calls)
    q = run(oms, "-C", home, "update", "--check", "--channel", "nightly", "--verify-metadata")
    assert "Installed: OMS " + N1 in q and "Candidate tag: v" + N2 in q, q
    run(oms, "update")
    assert run(oms, "--version").strip() == "oms " + N2
    run(oms, "update", "--channel", "stable")
    assert run(oms, "--version").strip() == "oms " + STABLE
    assert "Installed channel: stable" in run(oms, "update", "--check") and sha(oms) == original
    def isolated_profile(name):
        p = work / name
        p.mkdir()
        extra = {"HOME":str(p), "USERPROFILE":str(p), "SAKANA_HOME":str(p / ".sakana")}
        observed = run("pwsh", "-NoProfile", "-NonInteractive", "-Command", "$HOME", extra=extra).strip()
        assert Path(observed).resolve() == p.resolve(), "PowerShell HOME not isolated; refusing default install"
        return p, extra
    auto, auto_env = isolated_profile("default-stable")
    run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=auto_env)
    canonical = auto / "oms-managed-v2" / "oms.exe"
    assert canonical.is_file() and not (auto / ".local/bin/oms.exe").exists()
    path_env = dict(auto_env, PATH=str(canonical.parent) + os.pathsep + env["PATH"])
    assert "Installed channel: stable" in run("pwsh", "-NoProfile", "-NonInteractive", "-Command",
                                              "& oms.exe update --check; exit $LASTEXITCODE", extra=path_env)
    other, other_env = isolated_profile("explicit-nightly")
    run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=dict(other_env, OMS_CHANNEL="nightly"))
    assert run(other / "oms-managed-v2/oms.exe", "--version", extra=other_env).strip() == "oms " + N2
    # Rerunning an unselected install alongside an existing real legacy
    # executable must remain legacy: no new managed entry/receipt or PATH move.
    old, old_env = isolated_profile("existing-legacy")
    legacy = old / ".local/bin/oms.exe"
    legacy.parent.mkdir(parents=True)
    shutil.copy2(canonical, legacy)
    run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=old_env)
    assert run(legacy, "--version", extra=old_env).strip() == "oms " + STABLE
    assert not (old / "oms-managed-v2").exists()
    print("Windows PowerShell enrollment, persisted Nightly update, refusal and two-way switch passed", flush=True)


if __name__ == "__main__":
    assert os.name == "nt"
    with tempfile.TemporaryDirectory(prefix="oms-win-channel-") as temp:
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), API) as server:
            t = threading.Thread(target=server.serve_forever, daemon=True)
            t.start()
            try:
                exercise(Path(temp).resolve(), server)
            finally:
                server.shutdown()
                t.join()
