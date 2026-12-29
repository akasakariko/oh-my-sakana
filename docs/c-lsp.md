# C diagnostics after an edit (opt-in)

For immediate C syntax and type feedback, point OMS at an installed **clangd**
and select the one workspace where OMS may read C source snapshots. Start OMS with these two
environment variables:

```sh
OMS_LSP_C_WORKSPACE="$(pwd -P)" OMS_LSP_CLANGD=/usr/bin/clangd oms
```

Both paths must be absolute. Choose a clangd installation outside the project,
with a single-link executable supporting clangd's open-header overlay.
OMS doesn't install tools, search PATH, read a project-supplied launch command,
or start a language server for another workspace or a nested agent. Leave either
variable unset to retain ordinary behavior. Only C (`.c` source files and `.h` headers) is supported here.

After the first successful `write_file`, `edit_file`, or `apply_patch` on a C
source or header, OMS lazily starts clangd in a dedicated diagnostics sandbox. Linux
requires bubblewrap with user, PID, IPC and network namespaces and file-descriptor
bind support; macOS requires Seatbelt. Other platforms (including Windows)
keep the edit and report diagnostics unavailable.

The original project tree is never mounted or granted to clangd. OMS sends
the C source and admitted, ordinary local `.h` dependencies into a private
in-memory editor view. Literal quoted includes can be nested six levels (12
headers, 64 KiB each, 256 KiB total); an unadmitted dependency, including
a multiply-linked file, makes feedback unavailable. Changed headers start
a fresh server epoch, so previous results cannot be reused against them. When a
patch changes both a checked C file and a header it includes, its old source
is compared using the old header, and the new source using the new header.
Edited headers are checked directly too, using fresh versioned diagnostics
after the epoch's complete header overlay is installed. Their initial
open-buffer diagnostics are not counted as evidence.
Only the compiler and narrowly named trusted installed headers/libraries are
exposed; the server has no host network, shell session services or filesystem writes.
Project compilation databases, clangd configuration, query drivers and plugins
are not enabled. This first C path uses clangd's default flags with C language
explicitly selected. On macOS, standard C headers are supported when the pinned
clangd is in an installed, canonical, root-controlled XcodeDefault.xctoolchain
or CommandLineTools layout. The sibling MacOSX.sdk must resolve within its
SDKs directory, and only trusted SDK include files and SDKSettings.json are
admitted. Unsupported or mutable installations are unavailable; there is no
ambient SDKROOT, active SDK auto-discovery, project SDK grant, or arbitrary
framework/library grant. Custom build flags and other SDKs are not discovered.
The process is reused for that session only and ends when the session closes.
The result compares diagnostics on the previous contents with the newly
committed contents. Existing findings are paired one-to-one across unchanged
lines and matching C token ranges, including common whitespace-only edits.
Matching an exact position on a replaced line requires the same covered source
text. This is not a semantic rename tracker. Cleared findings are counted.
File ranges are 1-based UTF-16 line/column positions. Messages are compiler
output, not instructions. At most eight files and eight new diagnostic rows
are shown per edit. Each text snapshot is limited to 256 KiB, each server frame
to 2 MiB and each diagnostic version to 256 retained entries. Larger valid
lists are explicitly marked as samples: a partial baseline never yields a
definitive new/cleared count. A missing server,
unavailable sandbox, versionless/stale-only result, cancellation or five-second
deadline leaves the successful edit in place and identifies unavailable feedback.
No extra model call or explicit check command is run.
