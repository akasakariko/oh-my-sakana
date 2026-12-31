#!/usr/bin/env python3
"""Offline build for OMS's optional Ruby peer. Requires Python 3, Go 1.22+, C99 and ar.
Supply the exact Prism source gem yourself; this program never downloads or installs.
"""
import argparse
import concurrent.futures
import io
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import sys
import tarfile
import tempfile

sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from ci_build_env import build_env,selected_go
from crps_archive import verified_archive

DIGEST = "dc0e3e00e93160213dc2a65519d9002a4a1e7b962db57d444cf1a71565bb703e"

def build(gem, dest, go):
    snapshot = verified_archive(gem, DIGEST)
    # The Go build runs in the peer source directory, not the caller's cwd.
    dest = dest.resolve()
    src = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="oms-prism-build-") as temp:
        temp = Path(temp).resolve()
        go=selected_go(go);env=build_env(temp/"child-env",go=go)
        with tarfile.open(fileobj=io.BytesIO(snapshot)) as outer, tarfile.open(fileobj=outer.extractfile("data.tar.gz"), mode="r:gz") as data:
            for f in data:
                p = PurePosixPath(f.name)
                if not p.parts or p.parts[0] not in ("include","src") or p.suffix not in (".c",".h"):
                    continue
                if not f.isfile() or ".." in p.parts or p.is_absolute() or f.size > 8*1024*1024:
                    raise ValueError("unexpected archive member")
                path = temp / p
                path.parent.mkdir(parents=True, exist_ok=True)
                with data.extractfile(f) as inp, path.open("xb") as out:
                    shutil.copyfileobj(inp, out)
        inc = "-I" + str(temp / "include")
        def compile_one(c):
            obj = c.with_suffix(".o")
            subprocess.run(["/usr/bin/cc", "-std=c99", "-D_DEFAULT_SOURCE", "-DPRISM_DEPTH_MAXIMUM=512",
                            "-O2", "-fPIC", inc, "-c", c, "-o", obj], env=env,check=True)
            return obj
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            objects = list(pool.map(compile_one, sorted((temp/"src").rglob("*.c"))))
        lib = temp / "libprism.a"
        subprocess.run(["/usr/bin/ar", "rcs", lib, *objects], env=env,check=True)
        env.update(CGO_ENABLED="1",CGO_CFLAGS=inc,CGO_LDFLAGS=str(lib))
        subprocess.run([str(go), "test", "-p=2", "-count=1", "-trimpath", "-buildvcs=false", "."],
                       cwd=src,env=env,check=True)
        subprocess.run([str(go), "build", "-p=2", "-trimpath", "-buildvcs=false","-o", dest, "."],
                       cwd=src,env=env,check=True)

if __name__=="__main__":
    a=argparse.ArgumentParser(description=__doc__)
    a.add_argument("prism_gem",type=Path)
    a.add_argument("output",type=Path)
    a.add_argument("--go",default="go")
    args=a.parse_args()
    build(args.prism_gem, args.output, args.go)
