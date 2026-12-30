# OMS Roslyn diagnostics pack (ABI 1)

A single ordinary, edited C# 14 document is parsed and bound using Roslyn 5.9. The .NET 10
base reference assemblies named in the project are embedded as metadata. No runtime project discovery,
NuGet restore, MSBuild, analyzers, generators, executable code or assembly emission runs in the peer.

This is a source-built pack, not an automatic download. From this trusted packaging directory only,
use Microsoft's verified .NET SDK 10.0.405 plus that SDK's matching official NativeAOT prerequisites.
On a separate build machine, run:

    dotnet publish -c Release -r linux-x64 -p:PublishAot=true -p:IlcSingleThreaded=true -p:IlcOptimizationPreference=Size -o /tmp/oms-roslyn-pack

Select the matching native RID for another supported target. No dependencies are restored by OMS at
runtime. An administrator may place the native output, a single regular non-linked file, at
`/opt/oms/diagnostics/csharp/1/oms-roslyn` in an immutable root-controlled installation. The
Linux build needs individual trusted OpenSSL 3 library files for Roslyn's in-memory metadata hashing;
there is no host crypto configuration, certificate store or network grant. If these files or the
protected diagnostic sandbox are missing, diagnostics are unavailable. Referenced application
and third-party project types are not available; this is not solution-wide compilation.

The disposable native preparation command on Linux x86_64 or macOS arm64 is

    python3 tools/diagnostics/prepare_jvm_dotnet_swift_ci.py --stage /tmp/new-stage csharp

The builder does not install to the host. Native OMS edit verification is separate and required.

The staging command verifies the full official .NET 10.0.405 SDK and locked NuGet archives. A dotnet found on PATH or reporting the expected version is never used as the source of Roslyn or its references. Missing or ambiguous imports/receivers show current diagnostics but do not establish a clearance.
