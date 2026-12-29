# AGENTS.md loader middleware

An OMS WebAssembly middleware (Rust) that appends the project's `AGENTS.md` to the
base system prompt **before every model call**.

## What it does

- Hook point: `model.before_call`.
- The host supplies approved ancestor instructions followed by the current directory’s instruction. The nearest checkout marker (directory or worktree file) is the boundary. Outside Git, only the working directory is considered.
- If the file exists and is non-empty, it reads the assembled request's first
  `system` message from the `model.before_call` payload, appends a short
  `AGENTS.md` provenance header plus the file contents, and returns a
  `model.system.replace` action with the combined prompt.
- The host then replaces only the leading/base system message content. User,
  assistant, tool messages, and tool calls are left untouched. If there is no
  system message, the host inserts one.
- If there is no `AGENTS.md` (or it is empty), it returns no actions.

## Build

Requires [`cargo component`](https://github.com/bytecodealliance/cargo-component).
Build through the manifest-driven CLI from the repository root:

```sh
cargo install cargo-component --locked
rustup target add wasm32-wasip1
oms module build std_modules/agents_md_loader/manifest.toml
```

This produces `agents_md_loader.wasm` next to `manifest.toml`.
[Rebuild the OMS CLI](../../core/README.md#embedded-modules) to embed the updated component.

## Enable in a project

The middleware is registered by the process. Its project-local switch lives at
`<project>/.sakana/config.toml`:

```toml
[runtime.middleware]
enabled = true

[runtime.middleware.modules]
"@std/agents-md-loader" = true
```

## Capabilities / security

- The embedded loader has no filesystem preopens. The host selects regular, non-symlink instruction files and passes text only to this component. Interactive approval fixes the selected contents for that launch; editing a file requires approval on the next launch. A fresh `oms exec` needs the same approval to inherit parent instructions. The existing unchecked cwd-only headless mode still rereads its local file each turn.
- Only `model.system.replace` is permitted; any other action the module might
  emit is dropped by the host permission gate.

## Notes / limits

- The combined replacement prompt must fit within the host rewrite cap and the
  module output cap (`limits.max_output_bytes`, 256 KiB by default). Raise the
  limit in `manifest.toml` if you need bigger files.
- If space runs out, nearer rules get priority. A file larger than the limit is not included.
