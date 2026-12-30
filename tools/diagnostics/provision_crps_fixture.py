#!/usr/bin/env python3
"""CI/packager utility. Print official artifact URLs or stage verified *local*
files into a NEW disposable directory. Never downloads, installs, invokes a
package manager, touches /opt or participates in OMS runtime discovery.
"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile

# SHA-256 values are for the complete release archives, not on-disk executables.
# Mago: GitHub release API digest; Shuck: sha256.sum from v0.2.13;
# Prism: official RubyGems version API. Changing any pin requires native tests.
PLATFORMS = {
    "linux-x86_64": ("x86_64-unknown-linux-musl",
                     "205e70058cd156907f7234f97f09f90b3451f5c958503180d120a31b84d621f0",
                     "455a4b5868702f6c416b7b1f3da6526e03b67f2d2b03a8ed275639d9763712ad"),
    "linux-aarch64": ("aarch64-unknown-linux-musl",
                      "a2fc5d85aa8ed28e435383032e8dbd8c22cc33805cf39ba4ddef3698253c7f52",
                      "48186b285c184008f68691ce885cb5fab8636bc3b7210eac525598592ce2f574"),
    "macos-aarch64": ("aarch64-apple-darwin",
                      "764e7762d6698725e87ccc35fda1ddfc7eac8057c3e475e46b32fe1f08b28d3c",
                      "fc19fab62febc8df19e943e706e0598db085dce69b7869305a7bad147a4b40ff"),
}
PRISM = "dc0e3e00e93160213dc2a65519d9002a4a1e7b962db57d444cf1a71565bb703e"

def plan(platform):
    target, mago_sum, shuck_sum = PLATFORMS[platform]
    mago, shuck = f"mago-1.74.0-{target}", f"shuck-cli-{target}"
    return {
        "mago": {"filename": mago+".tar.gz", "sha256":mago_sum,
                 "url":f"https://github.com/carthage-software/mago/releases/download/1.74.0/{mago}.tar.gz",
                 "member":f"{mago}/mago"},
        "shuck": {"filename":shuck+".tar.xz", "sha256":shuck_sum,
                  "url":f"https://github.com/ewhauser/shuck/releases/download/v0.2.13/{shuck}.tar.xz",
                  "member":f"{shuck}/shuck"},
        "ruby-prism": {"filename":"prism-1.4.0.gem", "sha256":PRISM,
                       "url":"https://rubygems.org/downloads/prism-1.4.0.gem"},
    }

def verified_file(source, digest):
    h=hashlib.sha256()
    with source.open("rb") as f:
        while block:=f.read(512*1024):
            h.update(block)
    if h.hexdigest()!=digest:
        raise ValueError(f"digest mismatch: {source.name}")
    return source

def stage(items, incoming, output, go):
    sources={name:verified_file(incoming/item["filename"],item["sha256"]) for name,item in items.items()}
    # Do not replace, overlay or modify an existing install.
    output.mkdir(mode=0o700,exist_ok=False)
    for name in ("mago","shuck"):
        with tarfile.open(sources[name]) as archive:
            member=archive.getmember(items[name]["member"])
            if not member.isfile() or not 0<member.size<=160*1024*1024:
                raise ValueError("unexpected native archive entry")
            binary=output/name
            with archive.extractfile(member) as src, binary.open("xb") as dst:
                shutil.copyfileobj(src,dst)
            binary.chmod(0o755)
    helper=Path(__file__).resolve().parent/"ruby"/"build.py"
    subprocess.run([sys.executable,str(helper),str(sources["ruby-prism"]),
                    str(output/"oms-ruby-prism"),"--go",go],check=True)

if __name__=="__main__":
    a=argparse.ArgumentParser(description=__doc__)
    a.add_argument("mode",choices=("plan","stage"))
    a.add_argument("platform",choices=sorted(PLATFORMS))
    a.add_argument("--archives",type=Path)
    a.add_argument("--out",type=Path)
    a.add_argument("--go",default="go")
    opt=a.parse_args(); items=plan(opt.platform)
    if opt.mode=="plan":
        print(json.dumps(items,indent=2))
    else:
        if opt.archives is None or opt.out is None:
            a.error("stage needs --archives and --out")
        stage(items,opt.archives,opt.out,opt.go)
