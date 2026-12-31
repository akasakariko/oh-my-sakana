# OMS SourceKit diagnostics pack (ABI 1)

Each pull checks a new virtual Swift source file using the **in-process** SourceKit C API, with a
fixed standard library. No SwiftPM, package, compilation database, build server, project source,
code emission or plugins are available. The helper never chooses a compiler from PATH or uses
xcrun. A read-only SwiftShims PCM prevents Clang from building modules at run time. An internal
semantic sanity check rejects missing or broken standard libraries instead of reporting clean code.

**Linux x86_64, Swift 6.2.2:** Build it from this trusted
checkout with `python3 tools/diagnostics/prepare_jvm_dotnet_swift_ci.py --stage /tmp/new-stage swift`.
The build needs Go 1.25+, C, Python 3.11+, readelf, bubblewrap, user/network namespaces,
and Linux procfs (`/proc/self/fd`). Budget for both the downloaded archive and a full
private copy of the same size in `TMPDIR` (normally `/tmp`), plus the extracted
files and compiler/staging workspace. If those share a filesystem, count all of them
toward its free space. This is optional administrator provisioning, not a command run by OMS.
The fixed official Swift archive is checksum-locked to the Swift project's signed 6.2.2 release.
The builder verifies each additional vendor file, compiles a standard header module only from
trusted synthetic input in private bubblewrap user/network/IPC/PID/UTS namespaces, and requires
the same socket-denying seccomp policy as the runtime checker. It proves socket denial, an
isolated read-only filesystem and the one private writable module cache before loading
SourceKit. This build never changes global AppArmor or user-namespace settings. It stages **only** the
peer and regular files listed in `linux-x86_64.files`. Do not copy a project, private cache, Swift
toolchain directory, compiler executable or an Apple SDK. Checks for external project modules are
outside the standalone scope.

The isolated bootstrap has one 60-second deadline and a 64 KiB combined stdout/stderr budget.
Exactly its complete proof record and one ordinary bounded SwiftShims module are required. The
private cache is scanned without following links (256 entries, eight nesting levels); cleanup
is also a separate bounded descriptor-relative operation. Its private directory is an independent
child of the fixed physical `/tmp`, not a child of the ordinary SDK/build/runner temporary
directories. A host-owned 0700 guard directory contains the compiler's inner writable cache;
bubblewrap binds only the inner directory, so the compiler cannot expose its contents to other
host users by changing the inner mode. Failure never publishes a PCM or retries outside
confinement; if even the cleanup limit is exceeded, the rejected cache remains behind the
unexposed private guard rather than entering another recursive build cleanup.

Checks involving external modules, macros, packages or project dependencies are incomplete, not definitive deltas.

The program must be installed by an administrator at `/opt/oms/diagnostics/swift/1/oms-sourcekit`
with its exact root-controlled files. After provisioning use `tools/diagnostics/oms_jvm_swift_cases.py
/path/to/oms swift` for the real default-discovery OMS gate.

Unresolvable typealiases and imported members can also hide an unchanged local type error. Only known local conversion diagnostics count as complete in the presence of errors; other current errors remain visible.
