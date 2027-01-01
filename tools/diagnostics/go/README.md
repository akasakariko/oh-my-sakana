# OMS Go diagnostics 1

This is a diagnostics-only Go language server, **not gopls**. It checks the
single admitted editor buffer with the Go project's `go/parser` and `go/types`.
The parser never receives a path to open. The type checker reads compiler export
data for the target's public standard library from the peer executable. It
cannot run `go list`, use cgo, fetch modules, discover sibling files, evaluate
`go generate`, or run build tags/scripts. Non-standard imports cannot be
semantically checked in this view and yield unavailable, not a fake clean
version. Syntax-only reports (such as an unfinished declaration preventing
type checking) or intentionally capped analysis carry an explicit incomplete
phase marker. OMS can show genuine current findings but cannot certify
newness or clearance while the compiler phase is incomplete. Positions are physical UTF-16 positions, including for `//line`.

**Packaging, outside an OMS session.** On the target platform and architecture,
provide the official Go 1.27.5 SDK and run:

```sh
python3 tools/diagnostics/go/build.py --go /absolute/path/to/go/bin/go --output /tmp/oms-go-diagnostics
```

The builder uses only the installed SDK and trusted OMS sources. Network module
lookup, toolchain switching and cgo are off; generated exports and caches stay
in a fresh temporary directory. The builder runs unit tests (including native
semantic introduction/clear on a real `strings` import) before producing the
peer. A platform package may place the result at
`/opt/oms/diagnostics/oms-go-diagnostics/1/bin/oms-go-diagnostics`. The host
validates that installed path, ownership, and the server identity. No part of
this build or installation is invoked from OMS or its installation prompt.
