# TypeScript 7.1.2 native LSP (JS, JSX, TS, TSX)

Use Microsoft's native **platform package** in `artifacts.json` for the target
OS/architecture. The generic npm `bin/tsc` JavaScript launcher cannot run in
this isolated view. `../rust_web_go_stage.py` validates archive integrity and
stages the direct native `lib/tsc` and the pinned list of 116 `lib*.d.ts`
files. OMS never grants a source directory, node_modules, plugin, package
manager, or network access. On Linux, a synthetic read-only `/proc/self/exe`
link to the already admitted executable provides its identity without mounting
procfs. macOS uses native executable discovery.

The virtual `jsconfig.json` for JS/JSX/TSX is an OMS-owned constant, not a
workspace configuration. It enables checking ordinary JavaScript, preserves
JSX without assuming an installed React version, and disables type acquisition.
New and cleared diagnostics come from correlated native pull requests. The
CLI fixtures exercise Math library types, JS without `@ts-check`, and actual
component prop errors in JSX and TSX. Packages are not resolved using a user's
installed modules or project config; this is not a workspace `tsc` build.
