# Oh My Sakana (OMS)

English · [简体中文](README_ZH.md) · [日本語](README_JA.md)

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="https://oh-my-sakana-website.vercel.app">website</a> · <a href="#quick-start">Quick start</a> · <a href="#install">install</a> · <a href="#documentation">docs</a> · <a href="core/README.md">core/</a> · <a href="cli/README.md">cli/</a>
</p>

Oh My Sakana is an extensible coding agent for the terminal. Use the
`oms` CLI to work interactively in a project or run tasks from scripts.
The agent runs on the `sakanacode-core` Rust library. OMS is experimental,
so commands and configuration may change.

<p align="center">
  <img src="assets/cli.png" alt="Terminal prompt asking for an interactive 3D school of fish in Three.js." width="640" />
</p>

## Features

- **Plan and implement.** Review a read-only plan with `/plan`, then implement it in the same session or a fresh one.
- **Work toward a goal.** Give `/goal` a concrete check, such as passing a test suite. Reopen the session to resume a paused goal.
- **Keep project instructions close.** Generate `AGENTS.md` with `/init` and review proposed rules and skills with `/learn` before saving them.
- **Choose how to run.** Switch providers with `/model`, automate tasks with JSONL output, or extend OMS with WebAssembly modules.

## Quick start

After [installation](#install), run `oms` in your project. To use ChatGPT, enter `/login` and finish sign-in in your browser. For an API key, see [providers](#providers). Try this in the interactive prompt:

```text
/plan Find the parser tests and propose a regression test for empty input.
```

Review the plan before starting implementation. Use `/plan cancel` to leave without implementing it.

## Install

If you used `sakana` to launch OMS, switch your scripts to `oms`. The installer leaves any existing `sakana` command alone. Your `~/.sakana` data and `SAKANA_*` settings still work.

### Install a prebuilt binary (macOS, Linux, and Windows)

Install the [latest release](https://github.com/akasakariko/oh-my-sakana/releases/latest) on Apple Silicon or Intel Macs, on ARM64 or x86_64 Linux, and on x86_64 Windows. No Rust toolchain is required.

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
if [ -x "$HOME/.oms-managed/oms" ]; then
  export PATH="$HOME/.oms-managed:$PATH"
else
  export PATH="$HOME/.local/bin:$PATH"
fi
oms --version
```

On Windows, run in PowerShell:

```powershell
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
```

In builds with MXC support, restricted PowerShell commands use
[Microsoft MXC ProcessContainer](https://github.com/microsoft/mxc) on compatible
Windows hosts. Run `oms doctor` to check this device. Read Only blocks workspace
writes; Workspace Write permits writes in the project, not to protected paths.
`--deny-network` also applies inside the container. Without MXC, restricted
commands are refused, never retried with Full Access. Local `.ps1` scripts are
subject to the host's execution policy, capped at RemoteSigned.

The installer verifies the platform archive and its SHA-256 checksum. A fresh
default install follows Stable. When a **managed-install capable Stable**
release is published, the default new installation uses `~/.oms-managed` on
macOS/Linux or `$HOME\oms-managed-v2` on Windows. An existing ordinary
installation retains the legacy Stable layout (`~/.local/bin` or
`$HOME\.local\bin`); installers do not silently migrate it. Use the path
printed by the installer and make sure it precedes other `oms` executables
on PATH.

To explicitly install Nightly into a **new** managed directory:

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | OMS_CHANNEL=nightly sh
export PATH="$HOME/.oms-managed:$PATH"
oms update --check
```

On Windows PowerShell:

```powershell
$env:OMS_CHANNEL = 'nightly'
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
Remove-Item Env:OMS_CHANNEL
$env:Path = "$HOME\oms-managed-v2;$env:Path"
oms update --check
```

Use `stable` instead of `nightly` for an explicit managed Stable install.
Set `OMS_INSTALL_DIR` before installation to choose a different **new**
directory (on Windows its final directory name must be `oms-managed-v2`, on a
fixed local NTFS volume, with a trusted parent and no reparse-point ancestors).
An older published Stable bootstrap may not support managed installs; an
explicit channel choice then fails without installing the requested target.

Once managed:

```sh
oms update --check           # saved channel, installed version, available version
oms update                   # update within the saved channel
oms update --channel nightly # explicitly move to Nightly
oms update --channel stable  # explicitly move to Stable
```

See the [CLI update guide](cli/README.md#updates) for read-only channel
queries, older releases, retained generations and restart behavior. A failed
or refused activation does not select a different channel. Do not rerun a
legacy installer over a managed directory.

The PATH export applies to the current shell. To use OMS in new terminals,
add the actual installation directory to your shell startup file. Check
`command -v oms` (macOS/Linux) or `Get-Command oms` (PowerShell) to confirm
which installation is running.

### Build from source (main branch)

With Git, current stable Rust/Cargo and a native C/C++ toolchain installed:

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Cargo uses `~/.cargo/bin` by default. If you also have another `oms` installation,
check `command -v oms` and run `~/.cargo/bin/oms` directly if needed.
To update, rerun the Cargo command above. Source builds don't auto-update. The bundled Wasm components are
already checked in.

From a local checkout, run `cargo install --path cli --locked` at the
repository root. For more details see the [CLI guide](cli/README.md#build).

## Providers

| Provider | Authentication |
| --- | --- |
| ChatGPT Plus / Pro | `/login` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| OpenCode Go | `OPENCODE_API_KEY` |
| Command Code GOAT | `CMD_API_KEY` |
| Sakana API | `SAKANA_API_KEY` |
| Custom Responses API | `SAKANA_BASE_URL` and optional `SAKANA_API_KEY` |

With no custom providers file, set the API key in your shell and select a preset. For example, run

```sh
SAKANA_PROVIDER=deepseek oms --model deepseek-flash
```

### ChatGPT Plus or Pro

Use [Sign in with ChatGPT](https://developers.openai.com/siwc) to charge eligible
requests to your plan without an OpenAI API key. Complete the browser prompt
on the machine running the CLI.

```sh
oms login chatgpt
oms doctor
oms
```

ChatGPT mode ignores gateway URLs and API keys. Clear any gateway-specific
`SAKANA_MODEL` to use the first available model. Signing in from the shell makes ChatGPT the default for new sessions.
Use `/model provider/model` to save another default, or `SAKANA_PROVIDER` for one run. See [authentication](cli/README.md#auth--environment) for
account selection and usage limits.

### Responses API gateway

This example uses the bundled provider configuration and a local gateway
serving the OpenAI Responses API on port 8000. Replace `your-model-id` with
a model ID supported by your gateway. Supply `SAKANA_API_KEY` through the environment
if the gateway requires a bearer token.

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor
```

`oms doctor` checks local settings without sending a model request.
If you use `$SAKANA_HOME/providers.json` (default `~/.sakana/providers.json`), the first entry is the default until you select another. [Configure multiple providers](cli/README.md#multiple-providers), including [DeepSeek, OpenCode Go and Command Code GOAT](docs/PROVIDER_PRESETS.md), and switch with `/model provider/model` or `--model provider/model`.

For API key providers, the CLI reads keys from environment variables.
Without a custom endpoint, set `SAKANA_API_KEY` for the default Sakana API. The same settings apply to `oms exec` and
`oms resume`. See [provider configuration](cli/README.md#auth--environment).

## Usage

Choose a command to run from your project directory:

```sh
oms                              # Start an interactive session
oms resume --last                # Resume the latest session
oms exec "Explain this project"  # Run one task and exit
```

Interactive chat opens fullscreen. Scroll through the conversation with the mouse wheel or Page Up / Page Down; Ctrl+End returns to live output. The composer and status stay at the bottom. Exiting restores the shell. Use `oms --classic` for native terminal scrollback, selection and search, or `/copy` to copy the last reply in either mode.

## Interactive commands

| Command | Action |
| --- | --- |
| `/login` | Sign in to ChatGPT |
| `/model` | Select a provider and model |
| `/effort` | Adjust reasoning effort |
| `/plan [task]` | Plan before editing files |
| `/goal [objective]` | Set or inspect a goal. Use `pause`, `resume` or `clear` to manage it |
| `/init` | Create `AGENTS.md` if missing |
| `/learn` | Review proposed rules or skills |
| `/compact` | Summarize earlier context |
| `/resume` | Reopen a session |
| `/fork` | Continue in a copy of this session |
| `/usage` | Check available usage limits |
| `/help` | List commands and shortcuts |

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Shift+Tab` | Live mode switching requires the built-in engine. Visit `read-only`, then Plan if available. Cancel explicitly with `/plan cancel` to restore the previous mode. The next shortcut requests `workspace-write` from `read-only`, or `read-only` from `workspace-write`. Never enters `full-access`. |
| `Ctrl+J` | Insert a newline |
| `Ctrl+G` | Edit the draft in an external editor |
| `F3` | Expand/collapse the current group of successful file calls during a turn |
| `Ctrl+O` | Inspect each original tool call and its output, including past groups |
| `Ctrl+L` | Sign in to ChatGPT without losing the draft |
| `Esc` | Interrupt the current turn |

Consecutive successful `read_file`, `write_file`, or `edit_file` calls of the same kind share one chat row. During a turn, F3 shows its individual cards in place while that group is live (the latest 16 for long runs). Once it scrolls into terminal history, use Ctrl+O; OMS does not erase or repaint historical rows. Failed or interrupted calls stay separate and keep their diagnostics. Counts use reported paths: redundant `./` and separators do not inflate a count; OMS does not resolve links or inspect files to group them. Grouping does not change the stored conversation.

## Scripting

Run a task without opening the TUI. Send JSONL events to a log and save the final reply separately.

```sh
oms exec "Explain the test layout" --json -o summary.md > events.jsonl
```

## Extensions and Code Mode

Run `oms module list` to inspect middleware and its load status. To let the model batch read-only project queries in JavaScript, enable [Code Mode](docs/USER_GUIDE.md#read-only-code-mode-opt-in) in your **user** configuration (`~/.sakana/config.toml` or `$SAKANA_HOME/config.toml`) and start a new session.

```toml
[runtime.tool_activation.modules]
"@std/codemode" = true
```

This enables the `code` tool outside `/plan`. There is no `/code` command.

## Documentation

- **[User Guide (English)](docs/USER_GUIDE.md#1-interactive-cli-oms-tui) / [ユーザーガイド (日本語)](docs/USER_GUIDE_JA.md#1-対話型-clioms-tui):** Setup, interactive CLI, headless scripting, permissions, and configuration.
- **[CLI Reference](cli/README.md):** Commands, slash commands, keybindings, and headless flags.
- **[Core library](core/README.md):** Rust API, build and test instructions, and TypeScript bindings.

## Contributing

When describing a problem, include steps to reproduce it, the expected result
and the actual output. Remove credentials and private data from logs.

- [OMS support](SUPPORT.md)
- **Contributing Guide:** [English](CONTRIBUTING.md) | [日本語](CONTRIBUTING_JA.md)

## Project origins

OMS is an independent fork of [Sakana Code](https://github.com/SakanaAI/SakanaCode)
by Sakana AI. The upstream installer and crates.io packages are
distributed separately from OMS.

### Upstream resources

- **Privacy Policy:** [English](PRIVACY_POLICY.md) | [日本語](PRIVACY_POLICY_JA.md)
- **Security Policy:** [English](SECURITY.md) | [日本語](SECURITY_JA.md)

## License

Copyright 2026 Sakana AI K.K. First-party code in this repository is licensed
under the [Apache License, Version 2.0](LICENSE). Third-party code and assets
keep their own licenses.

The copied Wasmtime WIT files retain their
[upstream license](core/third_party/wasmtime-wasi-http-46.0.1_wit/LICENSE).
Run `oms show-license` to print the notices included in your build.
`oms show-third-party-licenses` is available only in builds that embed
third-party license texts.
