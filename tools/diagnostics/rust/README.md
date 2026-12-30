# rust-analyzer: detached single-file diagnostics

For native packaging, verify the release in `artifacts.json` for this OS and
architecture and stage the complete pack with [the OMS staging helper](../rust_web_go_stage.py). It provisions both `bin/rust-analyzer` and `standalone/lib.rs` under `/opt/oms/diagnostics/rust-analyzer/2026-12-21`. Installing only the upstream binary is insufficient. Restart OMS after provisioning; the next eligible edit uses it automatically. The root-controlled
`standalone/lib.rs` in this package must be **an empty, single-link ordinary
file**. It is never modified. OMS opens this virtual URI with the admitted
editor text in a peer dedicated to that document, retaining the user's actual
path for its report. Using a nonexistent root lets this upstream version
return a valid-looking empty report even for broken code.

OMS supplies an inline, one-crate Rust 2024 project. The child has no network,
`PATH`, Cargo, rustc, stdlib sources, proc macros, build scripts or project
configuration. Upstream rustc toolchain queries cannot launch an executable.
Wait for the first healthy, quiescent `experimental/serverStatus` *before*
opening the source. No bootstrap diagnostic is attributed to an edit. Native
`textDocument/diagnostic` checks local Rust syntax and supported semantics,
not `cargo check`. The CLI tests demand a real E0308 and its removal.
