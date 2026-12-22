"""Opt-in Unix installer through piped sh and real OMS releases on local TLS."""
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

if not __debug__:
    raise RuntimeError("OMS Unix installer fixture requires Python assertions enabled")

from oms220_unix_adoption import ASSET, HOSTS, LATEST, REPO, QuietHandler, ephemeral_tls
from oms220_unix_channels import NIGHTLY, PROMOTED, PREFIX, metadata, package, stub

RELEASES = "/repos/akasakariko/oh-my-sakana/releases"
LATEST_ASSET = "/akasakariko/oh-my-sakana/releases/latest/download/"
LEGACY_ASSET = ASSET.replace("oms-", "sakana-", 1)
SCRIPT = REPO / "install.sh"


def page(n):
    return f"{RELEASES}?per_page=20&page={n}"


def release_asset(version, *, checksum=False):
    return f"{PREFIX}/v{version}/{ASSET}" + (".sha256" if checksum else "")


def transfer(version):
    return [(HOSTS[1], release_asset(version)), (HOSTS[1], release_asset(version, checksum=True))]


class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in [host + ":443" for host in HOSTS]:
            self.server.unexpected_connects.append(self.path)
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
        response = self.server.routes.get((host, self.path))
        if response is None:
            return self.send_error(404)
        status, headers, payload = response
        self.send_response(status)
        if isinstance(payload, Path):
            length = payload.stat().st_size
        else:
            length = len(payload)
        self.send_header("Content-Length", str(length))
        for key, value in headers:
            self.send_header(key, value)
        self.end_headers()
        with contextlib.suppress(ConnectionError, BrokenPipeError):
            if isinstance(payload, Path):
                with payload.open("rb") as source:
                    shutil.copyfileobj(source, self.wfile, 1024 * 1024)
            else:
                self.wfile.write(payload)


def response(payload, status=200, headers=()):
    if not isinstance(payload, (Path, bytes)):
        payload = json.dumps(payload).encode()
    return status, headers, payload


def nightly_pages(server):
    server.routes[(HOSTS[0], page(1))] = response([
        metadata("99.0.0-nightly.20261222.1", draft=True, prerelease=True),
        metadata("99.0.0-nightly.20260230.1", prerelease=True),
        dict(tag_name="v99x0x0-nightlyx20261222x1", draft=False, prerelease=True),
        metadata("0.0.10-nightly.20261222.9", prerelease=True),
    ], headers=[("Link", '<https://must-not-be-followed.invalid/?page=2>; rel="next"')])
    server.routes[(HOSTS[0], page(2))] = response([
        metadata(NIGHTLY, prerelease=True),
        metadata("0.0.11-nightly.20261222.0", prerelease=True),
        metadata("99.0.0-nightly.20261222.1", prerelease=False),
    ])


def pinned(server, version, build):
    artifact, sha = build
    server.routes[(HOSTS[1], release_asset(version))] = response(artifact)
    server.routes[(HOSTS[1], release_asset(version, checksum=True))] = response(sha)


def legacy_package(root):
    payload = stub("0.0.8")
    out = root / LEGACY_ASSET
    with tarfile.open(out, "w:gz", format=tarfile.USTAR_FORMAT) as archive:
        t = tarfile.TarInfo("sakana")
        t.size = len(payload)
        t.mode = 0o755
        archive.addfile(t, io.BytesIO(payload))
    return out, f"{hashlib.sha256(out.read_bytes()).hexdigest()}  {LEGACY_ASSET}\n".encode()


class Install:
    def __init__(self, root, server, label):
        self.root = root / label
        self.root.mkdir(mode=0o700)
        self.server = server
        self.bin = self.root / "custom bin"
        self.config = self.root / "custom config"
        self.exe = self.bin / "oms"
        self.state = self.bin / ".oms-updates-v1"
        self.env = {
            "HOME": str(self.root),
            "SAKANA_HOME": str(self.config),
            "OMS_INSTALL_DIR": str(self.bin),
            "PATH": os.environ["PATH"],
            "SSL_CERT_FILE": str(root / "ca.pem"),
            "CURL_CA_BUNDLE": str(root / "ca.pem"),
            "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
        }

    def run(self, channel=None, *, ok=True, requests=None, extra=None):
        env = self.env.copy()
        if channel is not None:
            env["OMS_CHANNEL"] = channel
        if extra:
            env.update(extra)
        self.server.requests.clear()
        result = subprocess.run(
            ["/bin/sh", "-s"],
            input=SCRIPT.read_bytes(),
            env=env,
            cwd=self.root,
            capture_output=True,
            timeout=60,
        )
        assert (result.returncode == 0) == ok, result
        if requests is not None:
            assert self.server.requests == requests, (self.server.requests, result)
        assert not self.server.unexpected_connects, self.server.unexpected_connects
        if self.bin.exists():
            assert not list(self.bin.glob(".oms-install.*")), "leftover sibling stage"
        return (result.stdout + result.stderr).decode("utf-8", "replace")

    def version(self):
        return subprocess.check_output([self.exe, "--version"], env=self.env, text=True, timeout=10).strip()

    def receipt(self, version, channel):
        directory, = (self.config / ".oms-release-channels-v1").iterdir()
        active = None
        for name in ("a", "b"):
            slot = self.state / name
            if slot.exists():
                for anchor in slot.iterdir():
                    if os.path.samefile(self.exe, anchor):
                        assert active is None
                        active = directory / name
                        assert active.read_text() == f"{anchor.name}\n{version}\n{channel}\n"
        assert active is not None
        return active

    def footprint(self):
        def info(path):
            st = path.stat()
            # Failed attempts and same-tag replays may still create and
            # remove a private sibling stage; disregard bin-dir mtime only.
            return (
                str(path.relative_to(self.root)), st.st_ino,
                None if path == self.bin else st.st_mtime_ns,
                path.read_bytes() if path.is_file() and st.st_size < 4096 else None,
            )
        return sorted(info(path) for path in self.root.rglob("*"))


def metadata_case(root, server, case):
    """Test the response before any archive request, through the real piped shell."""
    current = metadata(NIGHTLY, prerelease=True)
    older = metadata("0.0.10-nightly.20261222.9", prerelease=True)
    pathname = (HOSTS[0], page(1))
    later = (HOSTS[0], page(2))
    target = "https://must-not-be-followed.invalid/path?a=one%2Ctwo,three"
    path = Install(root, server, "metadata " + case)
    if case == "uppercase_next":
        server.routes[pathname] = response([older], headers=[
            ("Link", f'<{target}>; rEl="NeXt", <{target}>; rel="last"'),
        ])
        server.routes[later] = response([current], headers=[
            ("Link", f'<{target}>; rel="prev", <{target}>; rel="first"'),
        ])
        path.run("nightly", requests=[pathname, later] + transfer(NIGHTLY))
        assert path.version() == f"oms {NIGHTLY}"
        path.receipt(NIGHTLY, "nightly")
        return

    path.bin.mkdir(mode=0o700)
    path.exe.write_bytes(stub("0.0.8"))
    path.exe.chmod(0o755)
    path.config.mkdir(mode=0o700)
    (path.config / "existing-settings").write_text("untouched")
    before = path.footprint(), path.bin.stat().st_mtime_ns
    bad_rows = {
        "non_object": False,
        "missing_tag": dict(draft=False, prerelease=True),
        "missing_draft": dict(tag_name="v0.0.12-nightly.20261222.1", prerelease=True),
        "missing_prerelease": dict(tag_name="v0.0.12-nightly.20261222.1", draft=False),
        "bad_tag": dict(tag_name=123, draft=False, prerelease=True),
        "bad_draft": dict(tag_name="v0.0.12-nightly.20261222.1", draft=0, prerelease=True),
        "bad_prerelease": dict(tag_name="v0.0.12-nightly.20261222.1", draft=False, prerelease="true"),
    }
    bad_links = {
        "empty_link": "",
        "empty_rel": f'<{target}>; rel=""',
        "blank_rel": f'<{target}>; rel="  "',
        "valueless_rel": f'<{target}>; rel',
        "malformed_rel": f'<{target}>; rel="next" last"',
        "unusable_target": '<>; rel="last"',
        "invalid_percent_escape": '<https://api.github.com/releases%ZZ>; rel="last"',
        "trailing_separator": f'<{target}>; rel="last",',
    }
    if case in bad_rows:
        server.routes[pathname] = response([current, bad_rows[case]])
        requests = [pathname]
    elif case == "later_bad_row":
        server.routes[pathname] = response([current], headers=[("Link", f'<{target}>; rel=next')])
        server.routes[later] = response([older, bad_rows["missing_draft"]])
        requests = [pathname, later]
    else:
        server.routes[pathname] = response([current], headers=[("Link", bad_links[case])])
        requests = [pathname]
    assert "could not resolve nightly release" in path.run("nightly", ok=False, requests=requests)
    assert (path.footprint(), path.bin.stat().st_mtime_ns) == before


METADATA_CASES = (
    "uppercase_next", "non_object", "missing_tag", "missing_draft", "missing_prerelease",
    "bad_tag", "bad_draft", "bad_prerelease", "later_bad_row", "empty_link", "empty_rel",
    "blank_rel", "valueless_rel", "malformed_rel", "unusable_target",
    "invalid_percent_escape", "trailing_separator",
)


def exercise(root, server, nightly_binary, stable_binary):
    invalid = Install(root, server, "invalid channel")
    assert "OMS_CHANNEL must" in invalid.run("", ok=False, requests=[])
    assert "OMS_CHANNEL must" in invalid.run("Nightly", ok=False, requests=[])
    assert not invalid.bin.exists()
    no_tools = root / "empty path"
    no_tools.mkdir()
    assert "requires python3" in invalid.run("nightly", ok=False, requests=[], extra={"PATH": str(no_tools)})
    assert not invalid.bin.exists()

    legacy = Install(root, server, "unmanaged legacy")
    archive, sha = legacy_package(root)
    server.routes[(HOSTS[1], LATEST_ASSET + LEGACY_ASSET)] = response(archive)
    server.routes[(HOSTS[1], LATEST_ASSET + LEGACY_ASSET + ".sha256")] = response(sha)
    legacy_trace = [(HOSTS[1], LATEST_ASSET + extension) for extension in
                    (ASSET, LEGACY_ASSET, LEGACY_ASSET + ".sha256")]
    assert "using legacy archive" in legacy.run(requests=legacy_trace)
    assert legacy.version() == "oms 0.0.8"
    assert not legacy.state.exists() and not legacy.config.exists()
    legacy_before = legacy.footprint()
    server.routes[(HOSTS[1], LATEST_ASSET + LEGACY_ASSET + ".sha256")] = response(b"0" * 64 + sha[64:])
    legacy.run(ok=False, requests=legacy_trace)
    assert legacy.footprint() == legacy_before
    server.routes[(HOSTS[1], LATEST_ASSET + LEGACY_ASSET + ".sha256")] = response(sha)

    server.routes[(HOSTS[0], LATEST)] = response(metadata(PROMOTED))
    pinned(server, PROMOTED, package(root, "old-stable", body=stub(PROMOTED)))
    assert "incompatible stable release" in legacy.run("stable", ok=False,
                                                       requests=[(HOSTS[0], LATEST)] + transfer(PROMOTED))
    assert legacy.footprint() == legacy_before

    nightly_pages(server)
    pages = [(HOSTS[0], page(1)), (HOSTS[0], page(2))]
    pinned(server, NIGHTLY, package(root, "wrong-nightly", body=(
        f"#!/bin/sh\nprintf 'OMS-INSTALL 2 v{NIGHTLY} stable\\n'\n".encode()
    )))
    assert "incompatible nightly release" in legacy.run("nightly", ok=False,
                                                         requests=pages + transfer(NIGHTLY))
    assert legacy.footprint() == legacy_before

    pinned(server, NIGHTLY, package(root, "extra-newline", body=(
        f"#!/bin/sh\nprintf 'OMS-INSTALL 2 v{NIGHTLY} nightly\\n\\n'\n".encode()
    )))
    assert "incompatible nightly release" in legacy.run("nightly", ok=False,
                                                         requests=pages + transfer(NIGHTLY))
    assert legacy.footprint() == legacy_before

    missing = Install(root, server, "fresh staged nightly")
    full_nightly = package(root, "real-nightly", exe=nightly_binary)
    pinned(server, NIGHTLY, (full_nightly[0], b"0" * 64 + full_nightly[1][64:]))
    missing.run("nightly", ok=False, requests=pages + transfer(NIGHTLY))
    assert not missing.exe.exists() and not missing.state.exists() and not missing.config.exists()

    pinned(server, NIGHTLY, full_nightly)
    assert "installed to" in missing.run("nightly", requests=pages + transfer(NIGHTLY))
    assert missing.version() == f"oms {NIGHTLY}"
    missing.receipt(NIGHTLY, "nightly")
    prior = missing.footprint()
    assert "channel update state" in missing.run(ok=False, requests=[])
    assert missing.footprint() == prior
    missing.run("nightly", requests=pages + transfer(NIGHTLY))
    assert missing.footprint() == prior

    alt = missing.root / "another config"
    assert "no matching channel receipt" in missing.run(
        "nightly", ok=False, requests=pages + transfer(NIGHTLY), extra={"SAKANA_HOME": str(alt)}
    )
    assert missing.footprint() == prior and not alt.exists()

    assert "incompatible stable release" in missing.run("stable", ok=False,
        requests=[(HOSTS[0], LATEST)] + transfer(PROMOTED))
    assert missing.footprint() == prior

    pinned(server, PROMOTED, package(root, "real-stable", exe=stable_binary))
    missing.run("stable", requests=[(HOSTS[0], LATEST)] + transfer(PROMOTED))
    assert missing.version() == f"oms {PROMOTED}"
    missing.receipt(PROMOTED, "stable")
    pinned_state = missing.footprint()
    missing.run("stable", requests=[(HOSTS[0], LATEST)] + transfer(PROMOTED))
    assert missing.footprint() == pinned_state
    assert "refusing to install older" in missing.run("nightly", ok=False,
                                                       requests=pages + transfer(NIGHTLY))
    assert missing.footprint() == pinned_state

    ambiguous = Install(root, server, "possibly prepared install")
    ambiguous.bin.mkdir(mode=0o700)
    ambiguous.state.mkdir(mode=0o700)
    assert "channel update state" in ambiguous.run(ok=False, requests=[])
    assert not ambiguous.exe.exists() and not ambiguous.config.exists()

    limited = Install(root, server, "bounded feed")
    for n in range(1, 33):
        server.routes[(HOSTS[0], page(n))] = response(
            [metadata(NIGHTLY, prerelease=True)],
            headers=[("Link", '<https://must-not-be-followed.invalid/?page=999>; rel="next"')],
        )
    assert "page limit" in limited.run("nightly", ok=False,
        requests=[(HOSTS[0], page(n)) for n in range(1, 33)])
    assert not limited.bin.exists()
    server.routes[(HOSTS[0], page(1))] = response(b"", status=302,
                                                  headers=[("Location", "https://must-not-be-followed.invalid/")])
    assert "could not resolve nightly release" in limited.run("nightly", ok=False,
                                                              requests=[(HOSTS[0], page(1))])
    assert not limited.bin.exists()
    for case in METADATA_CASES:
        metadata_case(root, server, case)
    print("PASS piped root installer: bounded feed, legacy fallback, missing-target Nightly, safe failures and Stable promotion")


if __name__ == "__main__":
    fixture_parent = Path(os.environ.get("OMS_ADOPTION_FIXTURE_TMP", REPO))
    with tempfile.TemporaryDirectory(prefix="installer-channel-fixture-", dir=fixture_parent) as tmp:
        root = Path(tmp).resolve()
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
            server.tls = ephemeral_tls(root, HOSTS)
            server.routes = {}
            server.requests = []
            server.unexpected_connects = []
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                exercise(root, server, *map(Path, sys.argv[1:3]))
            finally:
                server.shutdown()
                thread.join()
