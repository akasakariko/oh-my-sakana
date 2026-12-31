# C diagnostics after an edit

For other languages, installation prompts, and the global opt-out, see [Edit diagnostics](edit-diagnostics.md).

In a trusted workspace, OMS enables immediate C syntax and type feedback by
default. Start OMS normally: no activation command or environment variables
are required. After a successful C edit, OMS lazily discovers an installed
trusted clangd from fixed platform system locations (Linux distribution
clangd packages; macOS CommandLineTools or Xcode.app). It does not search
PATH, run project executables, consult project-configured language servers,
download or install anything.

To turn feedback off for a launch, use:

```sh
OMS_LSP_C=0 oms
```

An operator can select an absolute clangd executable outside the workspace,
and optionally bind the feature to one absolute workspace:

```sh
OMS_LSP_CLANGD=/usr/bin/clangd OMS_LSP_C_WORKSPACE="$(pwd -P)" oms
```

The selected executable must be a single-link installed program supporting
clangd's open-header overlay. An invalid explicit program gives unavailable
feedback rather than silently falling back. Neither override grants workspace
trust. Untrusted/unchecked workspaces, planning-only sessions and subagents
do not start a compiler. A cwd-only headless session keeps its existing prompt
behavior. Each independent eligible write observation checks current diagnostic
trust, and a successful edit rechecks it before dependency snapshots and
compiler submission. The bounded signature uses a 256 KiB prompt-byte limit,
128 skill-directory entries and a 500 ms foreground wait per check. A newly
unchecked prompt stops feedback and retires the idle peer. Unsupported or over-limit verification
does not block the edit. An unavailable executable or unsupported platform
or missing Linux sandbox launcher is detected before capturing diagnostic
source/header snapshots; executable discovery is bounded and cached for the session. If the compiler or required sandbox is unavailable,
a successful eligible edit still succeeds and the result explains unavailable
diagnostics. This page describes the C lane (.c source files and standalone .h headers). Other file types use separate, explicitly bounded adapters.

After the first successful `write_file`, `edit_file`, or `apply_patch` on a C
source or header, OMS lazily starts clangd in a dedicated diagnostics sandbox. Linux
requires bubblewrap with user, PID, IPC and network namespaces and file-descriptor
bind support; macOS requires Seatbelt. Other platforms (including Windows)
keep the edit and report diagnostics unavailable.

The original project tree is never mounted or granted to clangd. OMS sends
the C source and admitted, ordinary local `.h` dependencies into a private
in-memory editor view. Literal quoted includes can be nested six levels (12
headers, 64 KiB each, 256 KiB total). Commented directives and definitely
inactive literal 0/1 conditional branches are ignored; other conditions are
checked conservatively in all possible branches. Macro includes, unsupported
preprocessing constructs, structurally malformed conditional directives and
unadmitted dependencies (including multiply-linked files) make feedback unavailable. Ordinary
unfinished strings, characters or block comments still receive compiler
syntax diagnostics; malformed active include names remain unavailable. Changed headers start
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
On timeout, the report names the active phase and shows cumulative whole
milliseconds for phases lasting at least 1 ms. On Linux, `peer-startup` includes
private filesystem setup after launcher exec, loading the compiler, and its LSP
handshake. Timings are best effort: if observation is busy, they are omitted
rather than delaying the edit. No filenames, source or server output are recorded.
No extra model call or explicit check command is run.
