# Project layout

- `core/` — Frontend-agnostic agent library used by the `oms` CLI.
- `cli/` — `oms` TUI/headless frontend over `core`; no agent logic.
- `sdk/` — Rust and Go plugin SDKs. `sdk/rust` compiles for Wasm targets only;
  do not add implementations for other targets.
- `protocol/` — v0 JSON Schema contracts for plugins/relay; WIT is in
  `core/wit/`.
- `std_modules/` — Built-in plugins shipped with OMS.
- `test_modules/` — Test-only fixtures; a module that is both belongs in
  `std_modules/`.
- `docs/` — Documents.

# Background

Oh My Sakana (OMS) is an independent fork of Sakana Code. Keep `core`
frontend-agnostic and preserve its public APIs and wire formats. Everything
needed to build and test `core` and `cli` must be available in this repository.

# Build and test

`core` and `cli` are separate Cargo projects with separate locks (no root
workspace). Pass `--manifest-path` from the repo root.

Builds need Rust + a native toolchain, `cargo-component`
(`cargo install cargo-component --locked`), and `wasm32-wasip1`
(`rustup target add wasm32-wasip1`). `core/build.rs` embeds the components
built in `std_modules/` and linked under `core/embedded_wasm/`, so build those
first (see `core/README.md`, "Embedded modules").

```sh
# core
cargo build --manifest-path core/Cargo.toml
cargo test --manifest-path core/Cargo.toml

# CLI (also builds core and embeds std_modules)
cargo build --manifest-path cli/Cargo.toml
cargo test --manifest-path cli/Cargo.toml
cargo run --manifest-path cli/Cargo.toml --
```

After changing exported Rust types, run
`cargo test --manifest-path core/Cargo.toml export_bindings`.
After changing `protocol/`, run `./protocol/check-contracts.sh`.

For CLI development, isolate state with a temporary `SAKANA_HOME` (default
`~/.sakana`). Configure a Responses API endpoint with `SAKANA_BASE_URL` and
supply `SAKANA_API_KEY` if required. `SAKANA_MODEL` and
`SAKANA_REASONING_EFFORT` override defaults.

# Guidelines

- Follow `CONTRIBUTING.md` / `CONTRIBUTING_JA.md`: confirm scope in an issue
  first, keep PRs focused, and `git commit -s`. Report security issues via
  `SECURITY.md`.
- Add features as standalone modules/plugins, not by changing `core` or
  `cli`. Don't add general features to `std_modules/`; use `test_modules/`
  only for test fixtures.
- Preserve v0 protocol compatibility; don't hand-edit generated files
  (`core/bindings/*.ts`, `sdk/go/protocol/generated.go`).
- Add tests and run the relevant `cargo test`. Respect `core`'s Clippy lints.
  Don't commit secrets, `.sakana/`, or build artifacts.
