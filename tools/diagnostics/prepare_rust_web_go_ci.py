#!/usr/bin/env python3
"""Prepare the four fixed native packages for OMS's Linux/macOS acceptance job.

Run unprivileged in CI. Nothing here is invoked by OMS or by the installation
offer. No system destination, shell command from the project, package manager,
account, or API key is used. The workflow may subsequently install the staged
files in the trusted image and run the common real OMS CLI edit fixtures.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.parse
import urllib.request

from rust_web_go_stage import stage

HERE = Path(__file__).resolve().parent
PEERS = ("rust", "python", "typescript", "go")
INPUT_LIMIT = 128 * 1024 * 1024


def fetch(url, output):
    allowed = {"github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com",
               "files.pythonhosted.org", "registry.npmjs.org", "dl.google.com"}
    def check(uri):
        parsed = urllib.parse.urlsplit(uri)
        if parsed.scheme != "https" or parsed.hostname not in allowed or parsed.username or parsed.password or parsed.port not in (None,443):
            raise ValueError("unexpected release host")
    class Redirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            check(newurl); return super().redirect_request(req, fp, code, msg, headers, newurl)
    check(url)
    request = urllib.request.Request(url, headers={"User-Agent":"oms-native-diagnostics-ci"})
    with urllib.request.build_opener(Redirect).open(request, timeout=90) as response, output.open("xb") as stream:
        check(response.geturl()); total = 0
        while block := response.read(1024*1024):
            total += len(block)
            if total > INPUT_LIMIT: raise ValueError("oversize release input")
            stream.write(block)


def unpack_sdk(archive, digest, dest):
    # Verify and extract from the same open file. Even verified SDK archives
    # admit only ordinary files and directories under a fresh private go/ root.
    with archive.open("rb") as stream:
        length=0; h=hashlib.sha256()
        while block := stream.read(1024*1024):
            length+=len(block)
            if length>INPUT_LIMIT: raise ValueError("oversize SDK")
            h.update(block)
        if h.hexdigest()!=digest: raise ValueError("Go SDK digest mismatch")
        stream.seek(0); total = 0
        with tarfile.open(fileobj=stream, mode="r:gz") as tar:
            for item in tar:
                path = PurePosixPath(item.name)
                if path.is_absolute() or not path.parts or path.parts[0] != "go" or ".." in path.parts:
                    raise ValueError("invalid SDK archive path")
                output = dest.joinpath(*path.parts)
                if item.isdir(): output.mkdir(parents=True, exist_ok=True); continue
                if not item.isfile() or item.size>256*1024*1024: raise ValueError("unexpected SDK member")
                total+=item.size
                if total>1024*1024*1024: raise ValueError("oversize unpacked SDK")
                output.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(item) as src, output.open("xb") as dst: shutil.copyfileobj(src,dst)
                output.chmod(0o755 if item.mode&0o111 else 0o644)
    return dest / "go/bin/go"


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--stage", required=True, type=Path, help="new staging directory (not a system path)")
    cli.add_argument("--input-dir", type=Path, help="optional pre-fetched, unprivileged CI inputs named rust.pkg/python.pkg/typescript.pkg/go.pkg")
    args=cli.parse_args()
    if os.getenv("CI", "").lower() != "true" or os.geteuid()==0:
        cli.error("run only in a non-root CI build, not during an OMS session")
    arch={"x86_64":"amd64","aarch64":"arm64","arm64":"arm64"}.get(platform.machine().lower())
    if arch is None or sys.platform not in ("linux","darwin"): cli.error("unsupported native validation target")
    target=sys.platform+"-"+arch; dest=args.stage.resolve();dest.mkdir(exist_ok=False)
    with tempfile.TemporaryDirectory(prefix="oms-native-validation-") as tmp:
        work=Path(tmp)
        for peer in PEERS:
            record=json.loads((HERE/peer/"artifacts.json").read_text())[target]
            if args.input_dir: archive=args.input_dir/(peer+".pkg")
            else: archive=work/(peer+".pkg");fetch(record["url"],archive)
            if peer!="go": stage(peer,target,archive,dest);continue
            sdk=unpack_sdk(archive,record["sha256"],work)
            out=dest/"opt/oms/diagnostics/oms-go-diagnostics/1/bin/oms-go-diagnostics";out.parent.mkdir(parents=True)
            subprocess.run([sys.executable,str(HERE/"go/build.py"),"--go",str(sdk),"--output",str(out)],check=True)
    print("Verified native diagnostic packages staged for",target,"at",dest,flush=True)


if __name__ == "__main__": main()
