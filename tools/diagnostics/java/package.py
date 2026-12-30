#!/usr/bin/env python3
"""Build one private staging pack from previously verified admin-provided tools. Never downloads or installs."""
import argparse
import hashlib
import pathlib
import platform
import sys
import shutil
import subprocess
import tempfile
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
KJARS = ("kotlin-compiler.jar", "kotlin-stdlib.jar", "kotlinx-coroutines-core-jvm.jar", "annotations-13.0.jar")
GSON = "dd0ce1b55a3ed2080cb70f9c655850cda86c206862310009dcb5e5c95265a5e0"
KOTLIN = "a623871f1cd9c938946948b70ef9170879f0758043885bbd30c32f024e511714"

def checked(path, expected):
    with path.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != expected:
            raise ValueError(f"wrong digest for {path.name}")

def run(args):
    # Ignore JAVA_TOOL_OPTIONS, JDK_JAVA_OPTIONS, CLASSPATH, compiler/linker overrides and project paths.
    subprocess.run(list(map(str,args)),check=True,env={"PATH":"/usr/bin:/bin","HOME":"/nonexistent","LC_ALL":"C"})

def stage_verified_jdk(language,staging,jdk,gson,kotlin_zip=None):
    # Internal entry point used only after the caller verifies/expands the whole locked SDK.
    # The public command below accepts an archive, never a user-selected live JDK path.
    a=argparse.Namespace(language=language,staging=staging,jdk=jdk,gson=gson,kotlin_zip=kotlin_zip)
    if language not in {"java","kotlin"} or (language=="kotlin" and not kotlin_zip):raise ValueError("incorrect JVM package")
    target=staging.absolute();jdk=jdk.resolve();java=jdk/"bin/java";system=platform.system()
    if system not in {"Linux","Darwin"}:raise ValueError("only Linux/macOS packs")
    if target.exists():raise ValueError("choose a new private staging directory")
    target.mkdir(mode=0o700)
    shutil.copyfile(a.gson,target/"gson.jar");checked(target/"gson.jar",GSON)
    suffix="dylib" if system=="Darwin" else "so"
    resources=["lib/modules","lib/jrt-fs.jar","conf/security/java.security",
        "lib/server/libjvm."+suffix]+["lib/lib"+n+"."+suffix for n in ("java","jimage","verify","nio","net","zip")]
    for resource in resources:
        dest=target/"jdk"/resource;dest.parent.mkdir(parents=True,exist_ok=True)
        # Only known vendor runtime files, materialized as independent ordinary files (no symlinks/hardlinks).
        shutil.copyfile(jdk/resource,dest)
    with tempfile.TemporaryDirectory() as temp:
        build=pathlib.Path(temp);classes=build/"classes";classes.mkdir()
        java_files=[HERE/"Peer.java"]
        if a.language=="java": java_files.append(HERE/"JavaDiagnostics.java")
        run([java,"-m","jdk.compiler/com.sun.tools.javac.Main","-proc:none","-cp",target/"gson.jar","-d",classes,*java_files])
        if a.language=="kotlin":
            with a.kotlin_zip.open("rb") as raw:
                if hashlib.file_digest(raw,"sha256").hexdigest()!=KOTLIN:raise ValueError("wrong Kotlin compiler archive")
                raw.seek(0)
                with zipfile.ZipFile(raw) as z:
                    for n in KJARS + ("kotlin-reflect.jar",):
                        dest=(build if n=="kotlin-reflect.jar" else target)/n
                        with z.open("kotlinc/lib/"+n) as src,dest.open("wb") as output:shutil.copyfileobj(src,output)
            compiler_cp=":".join(str(target/n) for n in KJARS)+":"+str(build/"kotlin-reflect.jar")
            user_cp=":".join(map(str,[classes,target/"gson.jar",target/"kotlin-compiler.jar",target/"kotlin-stdlib.jar"]))
            run([java,"-Xmx512m","-cp",compiler_cp,"org.jetbrains.kotlin.cli.jvm.K2JVMCompiler",
                "-no-stdlib","-no-reflect","-cp",user_cp,"-d",classes,HERE.parent/"kotlin/KotlinDiagnostics.kt"])
        run([java,"-m","jdk.jartool/sun.tools.jar.Main","--create","--file",target/"peer.jar","-C",classes,"."])
    inc=jdk/"include"
    cc=["/usr/bin/cc","-Wall","-Wextra","-Werror","-O2","-std=c11","-I"+str(inc),
        "-I"+str(inc/("darwin" if system=="Darwin" else "linux"))]
    if a.language=="kotlin":cc.append("-DOMS_KOTLIN")
    run([*cc,HERE/"jvm_peer.c","-ldl","-o",target/("oms-javac" if a.language=="java" else "oms-k2")])
    print(f"Staged {a.language} source-only diagnostics at {target}; nothing was installed.")

def main():
    p=argparse.ArgumentParser(description=__doc__,allow_abbrev=False)
    p.add_argument("language",choices=("java","kotlin"));p.add_argument("staging",type=pathlib.Path)
    p.add_argument("--jdk-archive",type=pathlib.Path,required=True,help="exact official Temurin21.0.13.1+2 distribution")
    p.add_argument("--gson",type=pathlib.Path,required=True);p.add_argument("--kotlin-zip",type=pathlib.Path)
    a=p.parse_args();system=platform.system();arch=platform.machine()
    if (system,arch) not in {("Linux","x86_64"),("Darwin","arm64")}:p.error("no pinned JDK for this platform")
    sys.path.insert(0,str(HERE.parent))
    from prepare_jvm_dotnet_swift_ci import verified_jdk_archive
    with tempfile.TemporaryDirectory() as work:
        jdk=verified_jdk_archive(a.jdk_archive,pathlib.Path(work),system=="Darwin")
        stage_verified_jdk(a.language,a.staging,jdk,a.gson,a.kotlin_zip)
if __name__=="__main__":main()
