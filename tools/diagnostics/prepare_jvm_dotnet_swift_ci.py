#!/usr/bin/env python3
"""Disposable Linux x86_64 or macOS arm64 CI/admin staging only. Never run by OMS, never modifies /opt or the host."""
import argparse
from contextlib import ExitStack
import hashlib
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

HERE=Path(__file__).resolve().parent
sys.path.insert(0,str(HERE/"swift"))
import build_linux as swift
JDK_URL="https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz"
JDK_SHA="bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e"
NET_SDK="https://dotnetcli.blob.core.windows.net/dotnet/Sdk/10.0.405/dotnet-sdk-10.0.405-linux-x64.tar.gz"
NET_SHA="04194d97c08e371b9a91fa0617ad23dc6b228d3f7c776201c01af1433d569f95f3f30c88c6617c3bbc70f54eb8b4c4333a8b02bdb3ec80fb684dce54e2a37da5"
SWIFT_URL="https://download.swift.org/swift-6.2.2-release/ubuntu2204/swift-6.2.2-RELEASE/swift-6.2.2-RELEASE-ubuntu22.04.tar.gz"
KOTLIN_URL="https://github.com/JetBrains/kotlin/releases/download/v2.2.21/kotlin-compiler-2.2.21.zip"
KOTLIN_SHA="a623871f1cd9c938946948b70ef9170879f0758043885bbd30c32f024e511714"
GSON_URL="https://repo.maven.apache.org/maven2/com/google/code/gson/gson/2.13.2/gson-2.13.2.jar"
GSON_SHA="dd0ce1b55a3ed2080cb70f9c655850cda86c206862310009dcb5e5c95265a5e0"
# Exact SHA-512 values from the corresponding publisher packages' NuGet catalog entries.
NUGET = {
    "microsoft.aspnetcore.app.runtime.linux-x64":"69842046694fb565f8bb2633844a95acf1d8020eea4c032985e7eb46d7c1f3b702d927a4ca44a1e0b63f82a8971e2ff2512933162294c5b83371347a9bc3945c",
    "microsoft.dotnet.ilcompiler":"f483a2b39f4fd8ea55dda33e61bd8e2349c24322a97eda5a4d6ad0dbac9c6653a843b99e2c60646b8b1260256f916a3bf5aad6e261f59181791fcef4e90b208a",
    "microsoft.net.illink.tasks":"b2023cadc3f15cb00e3884aa214f9d91ea67a0871b95733c273b630c47976aecc1614e426b7a0ac4f39ecd9a9a77f4261ab8c5852e430b8dab3626ac8ce07caa",
    "microsoft.netcore.app.runtime.linux-x64":"b4581ec53b743884f3505b4fd80cb8b3a00cc50e41536e4ce29ee23f965577778fa3ba91c7921b3824857962a1dfb890696b259950401bffb160ea7d7aa7d130",
    "microsoft.netcore.app.runtime.nativeaot.linux-x64":"b357e49d9c985312c2e6c878196cecf8578110fcfcbe2908e2acb0ea104f74a006bb34c3ce5d3a72d17a4c6030bb3aaf0118bd07a454e44286973344d4474fc0",
    "runtime.linux-x64.microsoft.dotnet.ilcompiler":"803eed4775fe42171f78d4067e3b53ae16ffa99953bb58630019fc03a0d6d0bf1030471a1fe18ad3fd68d24c6f37657a6455046996537d3566f95f455ed73849",
}

# Apple Silicon configuration, locked to the corresponding official release and NuGet catalog digests.
MAC_JDK_URL="https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_aarch64_mac_hotspot_21.0.13.1_2.tar.gz"
MAC_JDK_SHA="48067f2b7c958ed104a9d8a5749be7d25220b0a356b4d2d1bcfaab3e16ad0b14"
MAC_NET_SDK="https://builds.dotnet.microsoft.com/dotnet/Sdk/10.0.405/dotnet-sdk-10.0.405-osx-arm64.tar.gz"
MAC_NET_SHA="4930fde3d05c805ea811953d18fdad639dc5b06d865a24a5cbfa19552ec136b5cd30795d73c9cac5df4ec7e3f8c9236df154d2edb3ee3adbee0156f674cf4543"
MAC_NUGET = {
    "microsoft.dotnet.ilcompiler":NUGET["microsoft.dotnet.ilcompiler"],
    "microsoft.net.illink.tasks":NUGET["microsoft.net.illink.tasks"],
    "microsoft.aspnetcore.app.runtime.osx-arm64":"597861cd93d2ac6ba11b9542f0ba657ede2227aa93d8f6dcfa88628ff9d8c04905287536795f69c235f1c3111cd17e3966c376a57e3804d273697c1963dcd811",
    "microsoft.netcore.app.runtime.nativeaot.osx-arm64":"2922f0821b4e246df5136feac2a142962a8aa1be46e5be5b447948041bb4c64bb68f484dd96cf232c466559057939e2420e1e9a5a8916a8a48447c3af3765282",
    "microsoft.netcore.app.runtime.osx-arm64":"cdd420a0417cd6506e5d08174a9b6f2ceb115f3748f4f12eb6ff2e157e363738a528ffd86ae83eaf6d2e03509bac40b1c19ff0330862e94759d7bd5cca196732",
    "runtime.osx-arm64.microsoft.dotnet.ilcompiler":"ca9c676f2e41a585878f608a048c31444fbb915cd127c874e53bb8e70a836ef2b929e798f2f4621e9976be005895d1b896f2f0dfd587690c6abadc743f864586",
}

def artifact(url,sha,cache):
    name=url.rsplit("/",1)[1];dst=cache/name;alg="sha256" if len(sha)==64 else "sha512"
    if not dst.exists():
        with urllib.request.urlopen(url,timeout=150) as response,dst.open("xb") as out:
            n=0
            while chunk:=response.read(1024*1024):
                n+=len(chunk)
                if n>1100*1024*1024:raise ValueError("oversized official distribution: "+name)
                out.write(chunk)
    if not dst.is_file() or dst.is_symlink():raise ValueError("invalid cached package")
    with dst.open("rb") as f:
        if hashlib.file_digest(f,alg).hexdigest()!=sha:raise ValueError("wrong digest for "+name)
    return dst

def unpack_verified(archive,sha,dest):
    # Verify and unpack the *same* open file. A version string or a preinstalled executable is not provenance.
    with archive.open("rb") as raw:
        if hashlib.file_digest(raw,"sha256" if len(sha)==64 else "sha512").hexdigest()!=sha:
            raise ValueError("wrong SDK archive digest: "+archive.name)
        raw.seek(0); dest.mkdir()
        with tarfile.open(fileobj=raw,mode="r:gz") as t:t.extractall(dest,filter="data")

def verified_jdk_archive(archive,work,mac=False):
    out=work/"temurin";unpack_verified(archive,MAC_JDK_SHA if mac else JDK_SHA,out)
    targets=list(out.glob("*/Contents/Home/bin/java" if mac else "*/bin/java"))
    if len(targets)!=1:raise ValueError("unexpected verified JDK layout")
    return targets[0].parent.parent

def jdk21(cache,work,mac=False):
    return verified_jdk_archive(artifact(MAC_JDK_URL if mac else JDK_URL,MAC_JDK_SHA if mac else JDK_SHA,cache),work,mac)

def dotnet_sdk(cache,work,mac=False):
    sha=MAC_NET_SHA if mac else NET_SHA;dist=work/"dotnet"
    unpack_verified(artifact(MAC_NET_SDK if mac else NET_SDK,sha,cache),sha,dist)
    return dist/"dotnet"

def csharp(stage,cache,work,mac=False):
    src=work/"roslyn-source";src.mkdir()
    for f in ("global.json","OmsRoslyn.csproj","Program.cs"):shutil.copyfile(HERE/"csharp"/f,src/f)
    dotnet=dotnet_sdk(cache,work,mac)
    local=work/"locked-nuget";local.mkdir()
    for name,sha in (MAC_NUGET if mac else NUGET).items():
        fn=name+".10.0.16.nupkg"
        pkg=artifact(f"https://api.nuget.org/v3-flatcontainer/{name}/10.0.16/{fn}",sha,cache)
        dest=local/fn
        with pkg.open("rb") as source,dest.open("xb") as dst:shutil.copyfileobj(source,dst)
        with dest.open("rb") as dst:
            if hashlib.file_digest(dst,"sha512").hexdigest()!=sha:raise ValueError("staged NuGet digest changed")
    config=work/"NuGet.Config"
    import xml.etree.ElementTree as ET
    root=ET.Element("configuration");sources=ET.SubElement(root,"packageSources");ET.SubElement(sources,"clear")
    ET.SubElement(sources,"add",key="verified",value=str(local));ET.ElementTree(root).write(config,encoding="utf-8")
    home=work/"private-home";home.mkdir()
    # External MSBuild targets, SDK resolvers, startup hooks and inherited compiler paths must never
    # silently substitute Roslyn or reference assemblies during pack provisioning.
    env=dict(HOME=str(home),TMPDIR=str(work),LC_ALL="C",DOTNET_ROOT=str(dotnet.parent),DOTNET_PROCESSOR_COUNT="1",DOTNET_gcServer="0",
        DOTNET_SKIP_FIRST_TIME_EXPERIENCE="1",DOTNET_CLI_TELEMETRY_OPTOUT="1",DOTNET_NOLOGO="1",
        DOTNET_CLI_HOME=str(work/"cli-home"),NUGET_PACKAGES=str(work/"packages"),
        PATH=str(dotnet.parent)+os.pathsep+"/usr/bin:/bin")
    common=["-r","osx-arm64" if mac else "linux-x64","-p:PublishAot=true","-p:NuGetAudit=false",
            "-p:ImportDirectoryBuildProps=false","-p:ImportDirectoryBuildTargets=false","-p:ImportDirectoryPackagesProps=false"]
    # These exact signed NuGet tasks are build-only. Load them in the SDK's own MSBuild process,
    # not a mutable user extension/project and not an auxiliary socket task host.
    override=work/"locked-linker.targets";lock=ET.Element("Project")
    tasklib=work/"packages/microsoft.net.illink.tasks/10.0.16/tools/net/ILLink.Tasks.dll"
    for task in ("ComputeManagedAssemblies","ILLink"):
        ET.SubElement(lock,"UsingTask",TaskName=task,AssemblyFile=str(tasklib),Override="true")
    ET.ElementTree(lock).write(override,encoding="utf-8")
    subprocess.run([dotnet,"restore",*common,"--configfile",config],cwd=src,env=env,check=True)
    out=work/"native"
    subprocess.run([dotnet,"publish","--no-restore","-c","Release",*common,
        "-p:CustomAfterMicrosoftCommonTargets="+str(override),
        *([] if mac else ["-p:CppCompilerAndLinker=gcc"]),"-p:IlcSingleThreaded=true","-p:IlcOptimizationPreference=Size","-p:DebugType=None","-p:DebugSymbols=false",
        "-o",out],cwd=src,env=env,check=True)
    stage.mkdir(parents=True); shutil.copyfile(out/"oms-roslyn",stage/"oms-roslyn");(stage/"oms-roslyn").chmod(0o755)

def main():
    ap=argparse.ArgumentParser(description=__doc__);ap.add_argument("--stage",required=True,type=Path)
    ap.add_argument("--cache",type=Path,help="optional trusted package cache; exact hashes are always rechecked")
    ap.add_argument("--go",default=os.environ.get("OMS_CI_GO","go"));ap.add_argument("languages",nargs="*")
    a=ap.parse_args();lang=a.languages or ["java","kotlin","csharp","swift"]
    if set(lang)-{"java","kotlin","csharp","swift"}:ap.error("unknown language")
    if os.geteuid()==0:ap.error("stage as a normal user; administrator installation is separate")
    mac=(platform.system(),platform.machine())==("Darwin","arm64")
    if not mac and (platform.system(),platform.machine())!=("Linux","x86_64"):
        ap.error("no pinned test pack available for this platform")
    stage=a.stage.absolute()
    if stage.exists():ap.error("staging must be a new directory")
    stage.mkdir(mode=0o700);base=stage/"opt/oms/diagnostics"
    with ExitStack() as stack:
        cache=Path(a.cache or stack.enter_context(tempfile.TemporaryDirectory())).absolute();cache.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory() as tmp:
            work=Path(tmp)
            if set(lang)&{"java","kotlin"}:
                j=jdk21(cache,work,mac);gson=artifact(GSON_URL,GSON_SHA,cache)
                for l in ("java","kotlin"):
                    if l in lang:
                        out=base/l/"1";out.parent.mkdir(parents=True)
                        from importlib.util import spec_from_file_location,module_from_spec
                        spec=spec_from_file_location("oms_pinned_jvm_pack",HERE/"java/package.py")
                        pack=module_from_spec(spec);spec.loader.exec_module(pack)
                        kotlin=artifact(KOTLIN_URL,KOTLIN_SHA,cache) if l=="kotlin" else None
                        pack.stage_verified_jdk(l,out,j,gson,kotlin)
        if "csharp" in lang:
            with tempfile.TemporaryDirectory() as tmp:csharp(base/"csharp/1",cache,Path(tmp),mac)
        if "swift" in lang:
            with tempfile.TemporaryDirectory() as tmp:
                if mac:
                    import build_macos
                    build_macos.build(base/"swift/1",Path(tmp),a.go,cache)
                else:swift.build(base/"swift/1",Path(tmp),artifact(SWIFT_URL,swift.ARCHIVE_SHA,cache),a.go)
    print("Staged only the selected fixed runtime files:",base)
if __name__=="__main__":main()
