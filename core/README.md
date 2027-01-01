# sakanacode-core

Oh My Sakana (OMS) uses this Rust library for the agent loop, sessions and
transcripts, the model client, built-in and Wasm tools, sandbox policy,
middleware and engine hooks, credentials, and configuration. Frontends drive it
in-process through `Conversation::spawn`. The `oms` CLI is one such frontend.

This file is included as the crate's rustdoc (`src/lib.rs`), so it doubles as
the API landing page.

## Requirements

- Rust (stable) and a native C/C++ build toolchain.
- The repository includes prebuilt WebAssembly components. `core/build.rs`
  embeds them without invoking a Wasm compiler. Only install the toolchain
  in [Embedded modules](#embedded-modules) if you need to rebuild them.
- On Windows, make sure Git checked out the links in `core/embedded_wasm`
  and `core/protocol` as links. For a checkout with plain text placeholders,
  see the Windows job in `.github/workflows/rust_codehealth.yml`.
- macOS uses `/usr/bin/sandbox-exec` for sandboxed `bash`. Linux uses Landlock
  (kernel 6.2+) and, when available, bubblewrap for extra protection. Older
  kernels cannot run confined shell commands. On Windows, the PowerShell tool
  currently requires Full Access.

## Build and test

```sh
cargo build --manifest-path core/Cargo.toml
cargo test --manifest-path core/Cargo.toml
cargo clippy --manifest-path core/Cargo.toml --tests -- -D warnings
cargo fmt --manifest-path core/Cargo.toml -- --check
```

The crate enables a broad set of Clippy lints, and CI treats warnings as
errors. Linux sandbox tests use bubblewrap when it is installed and fall back
to Landlock and seccomp otherwise.

The `keychain` feature is off by default. It stores credentials in the OS
credential store instead of `$SAKANA_HOME/credentials.json`; unsigned macOS
builds prompt for the login password after every rebuild, so normal
development keeps it off.

## Using it

One pattern for every frontend: build an `AgentState`, spawn a `Conversation`
once, submit `Op`s through its `Submitter`, and drain `Event`s.

```rust,no_run
use sakanacode_core::agent::AgentState;
use sakanacode_core::client::LlmClient;
use sakanacode_core::session::client::Conversation;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = LlmClient::from_env()?;
    let cwd = std::env::current_dir()?;
    let mut convo = Conversation::spawn(AgentState::new(client, &cwd))?;

    convo.submitter().user_input("Summarize this repository.");
    while let Some(event) = convo.next_event().await {
        if event.msg.ends_turn() {
            break;
        }
        println!("{:?}", event.msg);
    }
    convo.shutdown().await;
    Ok(())
}
```

Call `Conversation::spawn` and `Conversation::resume` from within a Tokio
runtime: they start the engine loop as a background task. The event channel is
unbounded, so drain it continuously. The crate logs through the `log` facade;
a frontend that does not install a logger silently drops these warnings.

Each turn emits exactly one `EventMsg::TurnStarted` followed by exactly one
terminal event (`TurnComplete`, `TurnAborted`, or `Error`);
`EventMsg::ends_turn` identifies the terminal ones, so a frontend can pair
events to track in-flight turns. `Event` also carries the submission id and
the agent id that emitted it.

`Conversation::spawn` checks whether the workspace's repository prompts are
trusted and returns `OpenSessionError::TrustRequired` until they are.
`Conversation::spawn_unchecked` skips that check for callers that have already
established trust. Use `Conversation::resume` to reopen a session by id.
Dropping a conversation ends it; `shutdown` waits for its engine loop and any
running turn to stop.

## Public surface

| Module or type | Role |
| --- | --- |
| `agent::AgentState` | Per-session configuration: client, working directory, system prompts, policy, tool and middleware activation, and engine. `AgentState::new` plus `with_*` builders. |
| `session::client::Conversation` | Spawns or resumes a session and exposes `submitter()`, `next_event()`, `session_id()`, and `shutdown()`. |
| `session::client::Submitter` | Sends `Op`s (`user_input`, `interrupt`, `compact`, `submit`); cloneable for multiple producers. |
| `protocol::{Op, Event, EventMsg}` | The duplex frontend protocol and its event payloads. |
| `client::LlmClient` | Streaming, OpenAI-compatible model client (`from_env`, `new_http`, `new_null`) with retry support. |
| `policy::{Policy, ReadMode, WriteMode}` | Filesystem and network policy enforced by the file tools and the `bash` sandbox. |
| `tools::{ToolRegistry, wasm}` | Built-in tools, tool capabilities, and the Wasm tool host. |
| `middleware` | Middleware host, hook points, and activation configuration. |
| `engine::EngineBuilder` | Selects the built-in agent loop or a Wasm engine. |
| `session::store::SessionStore` | SQLite index of sessions across workspaces (`$SAKANA_HOME/sessions.db`). |
| `project_config` | Global `$SAKANA_HOME/config.toml` and workspace `.sakana/config.toml`. |
| `chatgpt::BrowserLogin` | Sign in with ChatGPT using a loopback callback and PKCE. |
| `credentials` | Credential vault: the OS keychain with the `keychain` feature, otherwise `$SAKANA_HOME/credentials.json`. |
| `sandbox` | Kernel confinement for the processes tools spawn. |
| `transcript`, `attachments` | JSONL session transcripts and files kept with a session. |

## Environment variables (excerpt)

| Variable | Effect |
| --- | --- |
| `SAKANA_HOME` | Base directory for config, sessions, and credentials (default `~/.sakana`). |
| `SAKANA_PROVIDER` | Select a provider by ID, such as `chatgpt` for a saved ChatGPT login or `deepseek` for the DeepSeek preset. |
| `SAKANA_CHATGPT_ACCOUNT` | Local account label for ChatGPT sign-in and requests (default `default`). |
| `SAKANA_API_KEY` | Key for the default Sakana API. `LlmClient::from_env` can fall back to a stored key for the bundled endpoint. The CLI reads API keys from the environment. |
| `SAKANA_MODEL` | Model ID or `provider/model`. |
| `SAKANA_REASONING_EFFORT` | Preferred reasoning effort, when supported by the selected model. |
| `SAKANA_MAX_RETRIES` | Overrides the default retry budget. |

For a ChatGPT subscription, `LlmClient::from_env()` does not fetch model capabilities.
If your frontend needs to send a specific reasoning level, call
`model_catalog::refresh_provider(provider).await?` for the selected account's
provider first. Use the provider from an explicit `SAKANA_MODEL` reference if
set, otherwise `providers::active()`. The client retains the configured effort,
but omits it from requests unless the live catalog advertises that level for
the selected model. The provider then uses its default.

When building the core, `SAKANA_CODE_BUILD_EMBED_MODULES` (colon-separated
directories) adds prebuilt components to the embedded set; relative paths
resolve from the `core/` crate root, and absolute paths are used as they are.

## Wasm runtime compatibility

OMS uses the Wasmtime 48 LTS runtime. The OMS guest WIT interfaces, bundled
component binaries, and QuickJS Wasm binary are unchanged by this
upgrade. Existing guest modules do not need rebuilding solely for the host
upgrade. Wasmtime's compiled-code disk cache is runtime-version specific:
the first run on 48 can be cold. Subsequent invocations reuse compiled code
and prelinked components, not per-call stores or filesystem permissions.

## Structured sub-agent results

The built-in `run_sub_agent` and `spawn_sub_agent` accept an optional
`output_schema`. Omit it for the original text behavior. For example:

```json
{"name":"check","system_prompt":"Check the supplied fixture.","instruction":"Summarize the result.","output_schema":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}}
```

A successful synchronous call returns JSON such as
`{"status":"ok","value":{"ok":true}}`. A spawned child sends the same JSON as
one terminal mailbox message attributed to its subtask ID; the initial spawn
receipt is not the result. `wait_sub_tasks` still reports task status rather
than consuming the mail. Failure envelopes have no `value`; their statuses
are `invalid_output`, `cancelled`, `timeout`, and `failed` (engine failure).
A valid JSON `null`, `""`, `[]`, or `{}` is not a failure.

This local JSON Schema subset requires one explicit JSON type per node.
Objects accept `properties`, `required`, and boolean `additionalProperties`;
arrays accept `items`. Unknown keywords and all references are rejected before
launch. The compact schema is limited to 4 KiB and 12 levels below its root.
A final answer must be a single JSON value, within 16 KiB including surrounding
whitespace, whose envelope fits the model's tool-result budget. Numeric
literals must survive a decimal round trip: `1.2500e2` may become `125.0`,
but a decimal that would silently change value is rejected. Invalid
answers do not trigger another child run. Use `timeout_seconds` for an optional
structured child deadline; timing out a wait alone does not stop the child.

## Embedded modules

`build.rs` embeds every `<name>.wasm` in `core/embedded_wasm/`, paired with
`<name>.toml` as `std_modules::MIDDLEWARE` or `std_modules::TOOLS`; a missing
pair or an unknown `kind` is a build error. The `*.wasm` entries are symlinks to
components built in `std_modules/`, so the embedded set changes as soon as a
module is rebuilt.

To rebuild an existing component after editing its Rust source, run these
commands from the repository root in a POSIX shell. Replace
`read_before_write` with the module directory name as needed.

```sh
cargo install cargo-component --locked
rustup target add wasm32-wasip1
name=read_before_write
dir="std_modules/$name"
out="$PWD/target/oms-components"
CARGO_TARGET_DIR="$out" cargo component build --release --manifest-path "$dir/Cargo.toml"
cp "$out/wasm32-wasip1/release/$name.wasm" "$dir/$name.wasm"
cargo build --manifest-path cli/Cargo.toml
```

For a new component, add links for both the binary and the manifest under
`core/embedded_wasm/` before building the CLI. Existing modules already have
these links. Run `cargo run --manifest-path cli/Cargo.toml -- module list` to inspect the loaded modules.

The bundled modules are middleware and tool components; a frontend selects an
engine with `EngineBuilder`.

## TypeScript bindings

Rust types are the source of truth. Regenerate `bindings/*.ts` with:

```sh
rm -f core/bindings/*.ts
cargo test --manifest-path core/Cargo.toml export_bindings
```

ts-rs does not prune types that were removed, so clear the directory first (as
CI does). Do not edit `core/bindings/*.ts` by hand; commit the regenerated
files with the Rust change. TypeScript frontends import these types and switch
on the tagged `type` field.

## Protocol and WIT

- `../protocol/` holds the language-neutral v0 JSON Schemas shared with plugins
  and relay. Validate changes with `../protocol/check-contracts.sh` (needs
  `jsonschema-cli` and `jq`).
- `wit/tool`, `wit/middleware`, and `wit/engine` define the WebAssembly
  interfaces the host implements.
- Copied Wasmtime WIT files under `third_party/` retain their upstream license.

## License

First-party code in this repository is licensed under the
[Apache License, Version 2.0](https://github.com/akasakariko/oh-my-sakana/blob/main/LICENSE).
Third-party code and assets keep their own licenses.

[Edit diagnostics](../docs/edit-diagnostics.md) are on by default in trusted workspaces on supported Linux hosts. After a successful edit, OMS reports new or cleared findings from the installed checker and leaves the change in place if feedback is unavailable. Use `OMS_LSP=0` to opt out for a launch.
