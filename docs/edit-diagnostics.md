# Edit diagnostics

On supported Linux hosts, start OMS normally. After a successful `write_file`, `edit_file`, or `apply_patch` in an approved workspace, the model receives the findings introduced or cleared by that edit. A location is reported as file, line and UTF-16 column. An update that merely moves an existing finding is not a new finding.

**Missing a checker?** The TUI waits until you are idle and offers local installation guidance, once per server per session. You can choose **Not now** and keep editing. OMS does not run an installer, open a link, download a package, or request elevated privileges. A missing sandbox, untrusted package, wrong version, failed launch or unsupported platform is not an installation prompt. Headless sessions do not show dialogs.

**The edit does not depend on the diagnostic result.** If the file changes again, trust is revoked, the server times out, or a complete current result cannot be obtained, OMS preserves the successful edit. It does not substitute a stale report or suppress an error by treating a failed check as clean. Results are scoped to the bytes admitted for this edit; they are not a replacement for your normal project build or test suite.

## Checkers and scope

| Files | What the checker sees |
| --- | --- |
| C, C++ | System clangd. Separate C and C++17 modes, bounded literal local headers, and trusted installed headers. An edited standalone `.h` is C; a `.h` included by a C++ source is supplied to that C++ epoch. See [C](c-lsp.md) and [C++](../tools/diagnostics/cpp/README.md). |
| Rust | A detached, one-file rust-analyzer crate. No Cargo workspace, build script, proc macro or project toolchain. |
| Python | Native ty checks one file, using its bundled types. No environment discovery or package installation. |
| JavaScript, TypeScript, JSX, TSX | The native TypeScript language server, with its own fixed declarations. Ordinary JavaScript is checked without a per-file opt-in; OMS supplies its own in-memory configuration. No Node, npm, project plugins or package.json scripts. |
| Go | A diagnostics-only Go peer checks one source file using the real Go parser and type checker, with packaged standard-library types. It does not run `go` or resolve external modules. |
| Java | A standalone javac peer parses and analyzes source with JDK references, no annotation processors, code emission, Maven or Gradle. |
| C# | A Roslyn peer parses and binds one C# file using packaged .NET references, no MSBuild, restore, analyzers, generators or emitted assembly. |
| Kotlin | A Kotlin/JVM peer checks ordinary `.kt` source with the Kotlin front end and standard library. It does not load builds, plugins or `.kts` scripts. |
| Swift | A [SourceKitD peer](../tools/diagnostics/swift/README.md) uses a pinned Swift module set and prebuilt SwiftShims module. The defined pack is Linux x86-64; no SwiftPM, packages, project build or writable runtime cache. |
| PHP, Ruby, Shell | Bounded syntax diagnostics from [Mago](../tools/diagnostics/php/README.md), [Prism](../tools/diagnostics/ruby/README.md) and [Shuck](../tools/diagnostics/shell/README.md). These tools do not run the edited program or a package manager. |

## Controls and trust

- `OMS_LSP=0 oms` turns off all edit diagnostics for that launch. No setting is required to turn them on.
- `OMS_LSP_C=0` turns off the clangd lanes without disabling the other languages. The existing `OMS_LSP_CLANGD` and `OMS_LSP_C_WORKSPACE` remain specific to clangd; neither confers workspace trust.
- An installed reference must actually be readable, and the launcher and server executable by the current user. OMS never changes these permissions.
- OMS uses fixed administrator-controlled package locations, not the shell's PATH, a workspace executable, or a repository-configured command. The package must match the approved native server identity and protocol. On Linux an explicit clangd pin selects a supported packaged compiler; it does not authorize an arbitrary executable or unverified SDK.
- A genuinely absent server is offered only after a trusted edit and a successful sandbox check for that specific edit. Missing languages changed together share one check; a previous edit's success does not authorize a new offer. The fixed OS utility receives only a constant echo challenge and EOF, no project data; a missing or nonfunctional sandbox produces no installation offer.
- All 16 language IDs are supported on Linux x86-64. Linux arm64 has the C/C++, Rust, Python, JS/TS (including JSX/TSX), Go, PHP, Ruby and Shell pack layouts. Missing packs on an unsupported architecture are not offered.
- Linux requires the dedicated bubblewrap namespace. There is no ordinary shell, MCP or unconfined fallback. On macOS and Windows, editing and the TUI work normally, but OMS does not probe, launch a checker, append a diagnostic report, or prompt to install one. Native macOS diagnostics remain tracked in [#248](https://github.com/akasakariko/oh-my-sakana/issues/248).
- The language server does not receive the live checkout. It receives bounded, admitted buffers, and only the installed resources required by its recipe. For single-file adapters, the original file's directory is not supplied to the peer. On a different file, dependency view, or language, OMS discards any incompatible server and cached findings.
- Comparisons require a matching document version on pushed diagnostics or the exact outstanding full-document pull response. Partial reports, unknown versions, and stale responses are not evidence that a diagnostic cleared.
- Non-clangd compilers can hide one real error while reporting another. When both snapshots have findings of any severity, OMS only counts a change if it can match the location or prove that the source range changed. Unmatched findings with the same message and severity may also be ambiguous after a move or reflow. Instead of guessing, OMS shows current findings without counts for an uncertain comparison. A truncated or incomplete non-clangd comparison likewise shows current findings, never a guessed lower bound. A genuinely complete clean result can still confirm that a fully observed set of earlier findings cleared.
