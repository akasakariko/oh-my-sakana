"""Build the Linux x86_64 pack from a previously verified Swift release; no installation."""
from pathlib import Path
import hashlib
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile

HERE=Path(__file__).resolve().parent
sys.path.insert(0,str(HERE.parent))
from ci_build_env import build_env,selected_go
PREFIX="/opt/oms/diagnostics/swift/1"
VROOT="/__oms_c_lsp_buffers"
ARCHIVE_PREFIX="swift-6.2.2-RELEASE-ubuntu22.04/"
ARCHIVE_SHA="b3cafe1ca87ba0bf253639aec53052b545c9fcccd810da8cf15ac9ad62561f7e"
SOURCEKIT_HEADER="usr/include/SourceKit/sourcekitd.h"

def expected_files():
    return (HERE/"linux-x86_64.files").read_text().splitlines()

def extract(archive, resource_dir, include_dir):
    if platform.system()!="Linux" or platform.machine()!="x86_64":
        raise ValueError("no verified Swift pack for this target")
    with archive.open("rb") as f:
        if hashlib.file_digest(f,"sha256").hexdigest()!=ARCHIVE_SHA:raise ValueError("wrong Swift release")
    pins=dict(line.split("  ",1)[::-1] for line in (HERE/"linux-x86_64.sha256").read_text().splitlines())
    if set(pins)!=(set(expected_files())-{"SwiftShims.pcm"})|{SOURCEKIT_HEADER}:
        raise ValueError("inconsistent swift manifests")
    got=set()
    with tarfile.open(archive,"r|gz") as tf:
        for item in tf:
            if not item.name.startswith(ARCHIVE_PREFIX):continue
            rel=item.name[len(ARCHIVE_PREFIX):]
            if rel not in pins:continue
            if not item.isfile() or rel in got or not 0<item.size<240*1024*1024:raise ValueError(rel)
            got.add(rel)
            dst=include_dir/"sourcekitd/sourcekitd.h" if rel==SOURCEKIT_HEADER else resource_dir/rel
            dst.parent.mkdir(parents=True,exist_ok=True)
            with tf.extractfile(item) as src, dst.open("xb") as target:shutil.copyfileobj(src,target)
            with dst.open("rb") as f:
                if hashlib.file_digest(f,"sha256").hexdigest()!=pins[rel]:raise ValueError("wrong file "+rel)
    if got!=set(pins):raise ValueError("incomplete signed Swift distribution")

def prepare_shims(stage, tools, inc, env):
    # Fixed trusted input only. Bootstrap is not stored in the shipping pack. SourceKit cannot see a host project.
    probe=tools/"stage-stdlib";cache=tools/"module-output";cache.mkdir()
    subprocess.run(["/usr/bin/cc","-std=gnu11","-O2","-Wall","-Werror","-DOMS_PROVISION_SWIFT_SHIMS","-I"+str(inc),
        "-I"+str(HERE),str(HERE/"bridge.c"),"-x","c",str(HERE/"provision_main.inc"),"-x","none","-ldl","-o",probe],env=env,check=True)
    required=expected_files();libs={Path(n).name:n for n in required if ".so" in Path(n).name}
    files={PREFIX+"/"+n:str(stage/n) for n in required if n!="SwiftShims.pcm"};files["/oms-pack-bootstrap"]=str(probe)
    sysdirs=("/usr/lib/x86_64-linux-gnu","/lib/x86_64-linux-gnu","/lib64","/usr/lib64")
    images=[str(probe)]+[str(stage/n) for n in libs.values()];seen=set()
    while images:
        f=images.pop()
        if f in seen:continue
        seen.add(f)
        for name in re.findall(r"\(NEEDED\).*?\[(.*?)\]",subprocess.check_output(["/usr/bin/readelf","-d",f],env=env,text=True)):
            if not re.fullmatch(r"(?:lib|ld-)[a-zA-Z0-9._+-]+\.so(?:\.[.0-9]+)?",name):raise ValueError("nonliteral image "+name)
            if name in libs:continue
            src=next((Path(d)/name for d in sysdirs if (Path(d)/name).is_file()),None)
            if not src:raise ValueError("missing compiler runtime "+name)
            files[str(src)]=str(src.resolve());images.append(str(src.resolve()))
    linker="/lib64/ld-linux-x86-64.so.2";files[linker]=str(Path(linker).resolve(strict=True))
    # An offline build-only namespace leaves loopback DOWN, while bubblewrap supplies the empty file view.
    # The only writable location is temporary package output for compiler-owned standard headers.
    cmd=["/usr/bin/unshare","--user","--map-root-user","--net","--","/usr/bin/bwrap","--unshare-user","--unshare-ipc","--unshare-pid",
        "--unshare-uts","--disable-userns","--die-with-parent","--cap-drop","ALL","--clearenv",
        "--setenv","HOME",VROOT,"--setenv","XDG_CACHE_HOME",VROOT]
    for path,src in sorted(files.items()):cmd+=["--ro-bind",src,path]
    cmd+=["--bind",str(cache),PREFIX+"/build-cache","--dir",VROOT,"--chdir",VROOT,"--remount-ro","/","--","/oms-pack-bootstrap"]
    subprocess.run(cmd,env=env,check=True,timeout=60)
    pcm=list(cache.rglob("SwiftShims-*.pcm"))
    if len(pcm)!=1 or not pcm[0].is_file() or not 0<pcm[0].stat().st_size<=2*1024*1024:
        raise ValueError("did not produce one bounded SwiftShims module")
    shutil.copyfile(pcm[0],stage/"SwiftShims.pcm")

def build(stage, work, archive, go):
    stage.mkdir(parents=True,exist_ok=False); inc=work/"include"; extract(archive,stage,inc)
    # The local module replacement points at the sibling OMS peer, never an external Go dependency.
    go=selected_go(go);env=build_env(work/"child-env",go=go)
    env.update(CGO_ENABLED="1",CGO_CFLAGS="-I"+str(inc))
    subprocess.run([go,"build","-mod=readonly","-trimpath","-buildvcs=false","-o",stage/"oms-sourcekit","."],
        cwd=HERE,env=env,check=True)
    prepare_shims(stage,work,inc,env)
