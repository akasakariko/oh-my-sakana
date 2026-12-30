# Standalone C++17 diagnostics

The C++ lane uses a separate trusted clangd epoch, C++ language IDs and fixed
`-x c++ -std=c++17` flags. It is not a project build and does not run a
compiler driver to discover include paths. [clangd's header
guide](https://clangd.llvm.org/guides/system-headers) explains why clangd
also needs an installed C++ standard library.

Use the normal system clangd (Linux package or Apple Command Line Tools/Xcode),
plus the matching installed C++ development headers. The launcher chooses
trusted standard library headers and explicitly passes their paths; it does
not load compile_commands.json, .clangd, plugins or project module maps.
Standard C++17 templates and a bounded dependency graph of literal local headers
are supported. On Linux, the admitted installation profile is the native Debian/Ubuntu
glibc, Linux UAPI, versioned clangd and (for C++) GNU libstdc++ development
packages. OMS verifies the root-owned package file inventories against a
bounded fixed standard-header selection before accepting the backend, then
stages individual sealed header byte snapshots in the private read-only
filesystem at launch. Both C and C++ pass the exact LLVM resource directory from the verified package inventory; no host procfs, query driver or inferred working-directory path is needed. A low open-file limit can make this profile unavailable; OMS never raises the user's limit. Unrecognized package layouts are unavailable, not
silently treated as a complete standard library. It does not mount host include
directories or third-party development libraries. A missing, unsafe or
unmatched essential header makes the backend unavailable; a complete project
or every platform-specific/experimental header is not promised. Ambiguous preprocessing, module/header
imports, nontrivial pragmas and combining raw strings with physical line
splicing are outside this bounded analysis. Standalone .h files stay C;
.h headers referenced by an admitted C++ source belong to its separate epoch.

`tools/diagnostics/test_crps_protocol.py cpp /absolute/path/to/clangd` checks
a real std::vector program, an introduced error and its removal. For a
nonstandard test layout, supply trusted library paths with repeated
`--cpp-flag=-isystem --cpp-flag=/path`; these are fixture flags, never user
supplied runtime commands. The independent protocol test does not replace OMS's
native default-discovery, confinement and writer tests.
