#!/usr/bin/env python3
"""Verify an already downloaded official release; assemble a private package staging tree.

Offline. Not linked into OMS or called by a TUI prompt. Only the known, ordinary
members of the pinned archive can be copied. No system installation or sudo.
"""
import argparse
import base64
import gzip
import hashlib
import io
import json
import re
import tarfile
from pathlib import Path
import zipfile

HERE = Path(__file__).resolve().parent
LAYOUT = {"rust": "rust-analyzer/2026-12-21", "python": "ty/1.5.0", "typescript": "typescript/7.1.2"}
MAX_ARCHIVE = 128 * 1024 * 1024


def stage(peer, platform, archive, dest):
    record = json.loads((HERE / peer / "artifacts.json").read_text())[platform]
    with archive.open("rb") as raw:
        contents = raw.read(MAX_ARCHIVE + 1)
    if len(contents) > MAX_ARCHIVE: raise ValueError("oversize package")
    if "sha256" in record:
        valid = hashlib.sha256(contents).hexdigest() == record["sha256"]
    else:
        valid = record["integrity"] == "sha512-" + base64.b64encode(hashlib.sha512(contents).digest()).decode("ascii")
    if not valid: raise ValueError("pinned official package digest mismatch")
    # dest is build staging, not an installation prefix; never overwrite an
    # existing staged package. Every output filename is known before extraction.
    out = dest / "opt/oms/diagnostics" / LAYOUT[peer]
    out.mkdir(parents=True, exist_ok=False)
    def write(name, source, limit, executable=False):
        with source:
            data = source.read(limit + 1)
        if len(data) > limit: raise ValueError("oversize release member: " + name)
        p = out / name; p.parent.mkdir(parents=True, exist_ok=True)
        with p.open("xb") as output: output.write(data)
        p.chmod(0o755 if executable else 0o644)
    if peer == "rust":
        write("bin/rust-analyzer", gzip.GzipFile(fileobj=io.BytesIO(contents)), MAX_ARCHIVE, True)
        write("standalone/lib.rs", io.BytesIO(b""), 0)
    elif peer == "python":
        with zipfile.ZipFile(io.BytesIO(contents)) as z:
            members = [i for i in z.infolist() if i.filename == "ty-1.5.0.data/scripts/ty"]
            if len(members) != 1: raise ValueError("unexpected ty package layout")
            write("bin/ty", z.open(members[0]), MAX_ARCHIVE, True)
    else:
        source = (HERE.parent.parent / "core/src/lsp/adapters/rust_web_go.rs").read_text()
        files = re.findall(r'^\s*ts_lib!\("(lib(?:[.][a-z0-9-]+)*\.d\.ts)"\),$', source, re.M)
        if len(files) != 116 or files != sorted(set(files)): raise ValueError("invalid pinned resource list")
        with tarfile.open(fileobj=io.BytesIO(contents), mode="r:gz") as tar:
            members = tar.getmembers(); names = {m.name: m for m in members}
            wanted = ["lib/tsc", *("lib/"+f for f in files), "NOTICE.txt"]
            if len(names) != len(members): raise ValueError("duplicate release member")
            for name in wanted:
                m = names["package/"+name]
                if not m.isfile(): raise ValueError("not an ordinary release member: " + name)
                write(name, tar.extractfile(m), MAX_ARCHIVE if name == "lib/tsc" else 8*1024*1024, name == "lib/tsc")
    return out


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("peer", choices=LAYOUT); ap.add_argument("platform", choices=["linux-amd64","linux-arm64","darwin-amd64","darwin-arm64"])
    ap.add_argument("archive", type=Path); ap.add_argument("staging_directory", type=Path)
    args = ap.parse_args(); print(stage(args.peer, args.platform, args.archive, args.staging_directory))
