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
    # GitHub's hosted TEMP can inherit effective write rights for additional
    # principals. Never change those existing ACLs, the user's home, or product
    # admission. Model a normal private, caller-owned install/profile parent.
    acl_script = work / "set-disposable-fixture-acl.ps1"
    acl_script.write_text("""param([string]$Path, [string]$SyntheticSid, [switch]$NormalParent)
$ErrorActionPreference = 'Stop'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$descriptor = "D:P(A;OICI;FA;;;$sid)(A;OICI;FA;;;SY)"
if ($NormalParent) { $descriptor += "(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)" }
if ($SyntheticSid) { $descriptor += "(A;;0x00000002;;;$SyntheticSid)" }
$acl = Get-Acl -LiteralPath $Path
$acl.SetSecurityDescriptorSddlForm($descriptor, [Security.AccessControl.AccessControlSections]::Access)
Set-Acl -LiteralPath $Path -AclObject $acl
""", encoding="ascii")
    def fixture_acl(path, synthetic=None, normal=False):
        assert path.resolve().is_relative_to(work.resolve())
        args = ["pwsh", "-NoProfile", "-NonInteractive", "-File", acl_script, path]
        if synthetic is not None:
            args.extend(["-SyntheticSid", synthetic])
        if normal:
            args.append("-NormalParent")
        subprocess.run(list(map(str, args)), check=True, timeout=30)
    fixture_acl(work)
    private_temp = work / "process-temp"
    private_temp.mkdir()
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
    fixture_acl(parent, normal=True)  # user/system/admin write; ordinary Users read only
    install = parent / "oms-managed-v2"
    oms = install / "oms.exe"
    conf = home / ".sakana"
    # Start each shell with its own edition's standard system modules.
    # Inheriting the CI host pwsh's PSModulePath into Windows PowerShell 5.1
    # can hide the inbox Desktop modules. Never inherit any user module path.
    env = {k:v for k,v in os.environ.items() if k.upper() in {
        "PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP",
        "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS", "SYSTEMDRIVE", "PROGRAMFILES",
        "PROGRAMFILES(X86)", "PROGRAMDATA", "LOCALAPPDATA", "APPDATA", "USERDOMAIN", "USERNAME"}}
    env.update(HOME=str(home), USERPROFILE=str(home), SAKANA_HOME=str(conf), NO_PROXY="127.0.0.1",
               TMP=str(private_temp), TEMP=str(private_temp))
    def run(*cmd, extra=None, success=True):
        r = subprocess.run(list(map(str, cmd)), cwd=home, env=dict(env, **(extra or {})),
                           text=True, capture_output=True, timeout=150)
        assert (r.returncode == 0) == success, (cmd, r.returncode, r.stdout, r.stderr)
        return r.stdout + r.stderr
    # Positive admission above never weakens its negative counterpart. A
    # synthetic unassigned SID with add-file access on this empty child
    # causes refusal; no real account gains access outside the private fixture.
    import secrets
    third = work / "synthetic-shared-parent"
    third.mkdir()
    unused = "S-1-5-21-" + "-".join(str(secrets.randbits(32)) for _ in range(3)) + "-424242"
    fixture_acl(third, unused)
    server.calls.clear()
    blocked = run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer,
                  extra={"OMS_CHANNEL":"stable", "OMS_INSTALL_DIR":str(third / "oms-managed-v2")},
                  success=False)
    assert "shared writable OMS installation parent" in blocked, blocked
    assert not (third / "oms-managed-v2").exists() and not any("/assets/" in x for x in server.calls)
    # Explicit profile overlap must not occupy the previously absent final
    # directory; normal enrollment below retries exactly that destination.
    for profile in (install, install / "nested", parent, install.with_name("OMS-MANAGED-V2")):
        server.calls.clear()
        run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer,
            extra={"OMS_CHANNEL":"stable", "OMS_INSTALL_DIR":str(install), "SAKANA_HOME":str(profile)},
            success=False)
        assert not install.exists(), "failed enrollment created its final directory"
        assert not any(p.startswith(BASE) for p in server.calls), "overlap reached release API"
    # A Unicode sibling profile is not an overlap. Exercise the same real
    # installer, child coordinator, and explicit profile on native NTFS.
    unicode_root = work / "unicode-profile-parent"
    unicode_root.mkdir()
    fixture_acl(unicode_root, normal=True)
    unicode_target = unicode_root / "oms-managed-v2"
    unicode_profile = unicode_root / "配置"
    custom = {"OMS_CHANNEL":"stable", "OMS_INSTALL_DIR":str(unicode_target),
              "SAKANA_HOME":str(unicode_profile)}
    run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=custom)
    assert run(unicode_target / "oms.exe", "--version", extra=custom).strip() == "oms " + STABLE
    assert len(list((unicode_profile / ".oms-channels-v2").glob("*/active.json"))) == 1
    # NTFS's uppercase table can differ from an ASCII casefold. Test a
    # non-ASCII alias only if it resolves to the same directory on this volume.
    check_parent = work / "alias-check-parent"
    check_parent.mkdir()
    fixture_acl(check_parent, normal=True)
    normal_name = check_parent / "oms-managed-v2"
    alias_name = check_parent / "omſ-managed-v2"
    normal_name.mkdir()
    aliases = alias_name.exists() and alias_name.samefile(normal_name)
    normal_name.rmdir()
    if aliases:
        bad = dict(custom, OMS_INSTALL_DIR=str(normal_name), SAKANA_HOME=str(alias_name))
        run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=bad, success=False)
        assert not normal_name.exists() and not alias_name.exists()
        good = dict(bad, SAKANA_HOME=str(check_parent / "retry-config"))
        run("pwsh", "-NoProfile", "-NonInteractive", "-File", installer, extra=good)
        assert run(normal_name / "oms.exe", "--version", extra=good).strip() == "oms " + STABLE
    else:
        print("Unicode alias test not applicable on this native NTFS directory", flush=True)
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
    def isolated_profile(name, shell="pwsh"):
        p = work / name
        p.mkdir()
        fixture_acl(p, normal=True)
        extra = {"HOME":str(p), "USERPROFILE":str(p), "SAKANA_HOME":str(p / ".sakana")}
        observed = run(shell, "-NoProfile", "-NonInteractive", "-Command", "$HOME", extra=extra).strip()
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
    # Windows PowerShell 5.1 uses a different web engine and native stderr
    # policy than pwsh. Exercise real loopback downloads and successful verified
    # enrollment rather than a mocked call or syntactic preflight.
    desktop = "powershell.exe"
    ps5, ps5_env = isolated_profile("desktop-managed", desktop)
    run(desktop, "-NoProfile", "-NonInteractive", "-File", installer,
        extra=dict(ps5_env, OMS_CHANNEL="nightly"))
    assert run(ps5 / "oms-managed-v2/oms.exe", "--version", extra=ps5_env).strip() == "oms " + N2

    # Model the historical process contract with an actual, harmless .NET PE.
    # It prints its stable version; other arguments write a diagnostic and
    # exit 2, as Clap did before the managed protocol was introduced.
    pre = work / "old-bootstrap"
    pre.mkdir()
    build_fixture = pre / "build.ps1"
    build_fixture.write_text("""param([string]$Out)
$ErrorActionPreference = 'Stop'
Add-Type -Language CSharp -OutputType ConsoleApplication -OutputAssembly $Out -TypeDefinition @'
using System;
public class Fixture {
    public static int Main(string[] args) {
        if (args.Length == 1 && args[0] == "--version") {
            Console.WriteLine("oms 0.0.11");
            return 0;
        }
        Console.Error.WriteLine("unknown argument");
        return 2;
    }
}
'@
""", encoding="ascii")
    pre_exe = pre / "oms.exe"
    run(desktop, "-NoProfile", "-NonInteractive", "-File", build_fixture, pre_exe)
    with zipfile.ZipFile(pre / ASSET, "w", zipfile.ZIP_DEFLATED) as z:
        z.write(pre_exe, "oms.exe")
    (pre / (ASSET + ".sha256")).write_text(sha(pre / ASSET) + "  " + ASSET + "\n", encoding="ascii")
    canonical_source = server.stable_files
    server.stable_files = pre
    try:
        legacy5, l5 = isolated_profile("desktop-legacy", desktop)
        run(desktop, "-NoProfile", "-NonInteractive", "-File", installer,
            extra=dict(l5, OMS_CHANNEL="nightly"), success=False)
        assert not (legacy5 / "oms-managed-v2").exists() and not (legacy5 / ".local/bin/oms.exe").exists()
        run(desktop, "-NoProfile", "-NonInteractive", "-File", installer, extra=l5)
        oldexe = legacy5 / ".local/bin/oms.exe"
        assert sha(oldexe) == sha(pre_exe)
        assert run(oldexe, "--version", extra=l5).strip() == "oms " + STABLE
        assert not (legacy5 / "oms-managed-v2").exists()
    finally:
        server.stable_files = canonical_source

    # A stopped managed installation renamed away from its reserved leaf
    # is damaged rather than standalone; coordinator bytes/receipt must not change.
    moved = parent / "renamed-managed"
    old = record.read_bytes()
    install.rename(moved)
    try:
        server.calls.clear()
        run(moved / "oms.exe", "--version", success=False)
        run(moved / "oms.exe", "update", success=False)
        assert not server.calls and sha(moved / "oms.exe") == original and record.read_bytes() == old
    finally:
        moved.rename(install)
    assert run(oms, "--version").strip() == "oms " + STABLE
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
