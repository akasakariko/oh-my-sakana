#!/usr/bin/env python3
"""Build the diagnostics peer offline from an operator-selected, pinned installed Go SDK.

No part of this script runs in OMS sessions. Run only against the trusted OMS
source tree. Generated standard-library exports and caches stay in staging.
"""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

VERSION = "go1.27.5"
HERE = Path(__file__).resolve().parent


def export_member(archive):
    # Keep *only* __.PKGDEF: go/importer needs the ar magic and first member
    # header, never machine code, debug objects or subsequent ar members.
    with archive.open("rb") as stream:
        header = stream.read(68)
        if (len(header) != 68 or header[:8] != b"!<arch>\n" or
                header[8:24].strip() != b"__.PKGDEF" or header[66:] != b"`\n"):
            raise ValueError(f"unexpected standard-library archive {archive.name}")
        length = int(header[56:66]); body = stream.read(length)
        if not 0 < length <= 32*1024*1024 or len(body) != length:
            raise ValueError("invalid package export size")
        return header + body


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--go", type=Path, required=True, help="absolute path to Go 1.27.5")
    ap.add_argument("--output", type=Path, required=True)
    args = ap.parse_args()
    if not args.go.is_absolute(): ap.error("--go must be absolute")
    go = args.go.resolve(strict=True); output = args.output.resolve()
    with tempfile.TemporaryDirectory(prefix="oms-go-diagnostic-build-") as tmp:
        stage = Path(tmp); project = stage / "go"; project.mkdir()
        shutil.copytree(HERE.parent / "peer", stage / "peer", ignore=shutil.ignore_patterns("*.bin", "vendor"))
        for f in list(HERE.glob("*.go")) + [HERE/"go.mod"]: shutil.copy(f, project / f.name)
        (project / "assets").mkdir(); shutil.copy(HERE/"assets/README", project / "assets/README")
        env = {"PATH": "", "GOTOOLCHAIN": "local", "GOENV": "off", "GOPROXY": "off", "GOSUMDB": "off",
               "GOWORK": "off", "GOPATH": str(stage / "gopath"), "CGO_ENABLED": "0", "GOCACHE": str(stage / "cache"),
               "GOMODCACHE": str(stage / "modules"), "HOME": str(stage), "GOMAXPROCS": "3", "TMPDIR": str(stage)}
        def run(*params):
            return subprocess.check_output([str(go), *params], cwd=project, env=env, text=True).strip()
        if run("env", "GOVERSION") != VERSION: raise SystemExit(f"expected {VERSION}")
        libraries = [pkg for pkg in run("list", "std").splitlines() if
                     not {"internal", "vendor", "cmd"}.intersection(pkg.split("/")) and pkg not in {"unsafe", "builtin", "main"}]
        # Paths are supplied exclusively by this *pinned SDK*; no module lookup,
        # repository file or package supplied by an OMS user is ever consulted.
        exports = run("list", "-p=3", "-export", "-f", "{{.ImportPath}}\t{{.Export}}", *libraries)
        with zipfile.ZipFile(project/"assets/stdlib.zip", "w", compression=zipfile.ZIP_DEFLATED) as pack:
            for row in sorted(exports.splitlines()):
                name, filename = row.split("\t"); archive = Path(filename).resolve(strict=True)
                if name not in libraries or not archive.is_relative_to(stage/"cache"):
                    raise ValueError("unexpected standard-library export")
                member = zipfile.ZipInfo(name); member.compress_type = zipfile.ZIP_DEFLATED
                pack.writestr(member, export_member(archive))
        print(f"packaged {len(libraries)} public standard-library exports for {run('env','GOOS')}/{run('env','GOARCH')}", flush=True)
        print(run("test", "-v", "-trimpath", "-buildvcs=false", "./...", "oms.local/diagnostics/peer"), flush=True)
        run("build", "-trimpath", "-buildvcs=false", "-ldflags=-s -w -buildid=", "-o", str(stage/"peer.bin"), ".")
        # The caller places this binary in the root-controlled discovery path
        # using normal packaging. This build step never modifies that path.
        shutil.copyfile(stage/"peer.bin", output); output.chmod(0o755)


if __name__ == "__main__": main()
