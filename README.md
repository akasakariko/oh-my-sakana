# Oh My Sakana (OMS)

English · [简体中文](README_ZH.md) · [日本語](README_JA.md)

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="#install">install</a> · <a href="#documentation">docs</a> · <a href="core/README.md">core/</a> · <a href="cli/README.md">cli/</a>
</p>

Oh My Sakana is an extensible coding agent for the terminal. Use the
`oms` CLI to work interactively in a project or run tasks from scripts.
The agent runs on the `sakanacode-core` Rust library. OMS is experimental,
so commands and configuration may change.

<p align="center">
  <img src="assets/cli.png" alt="Sakana Code terminal with the prompt: Create a realistic, interactive 3D school of fish in Three.js." width="640" />
</p>

## Install

If you used `sakana` to launch OMS, switch your scripts to `oms`. The installer leaves any existing `sakana` command alone. Your `~/.sakana` data and `SAKANA_*` settings still work.

### Install a prebuilt binary (macOS, Linux, and Windows)

Install the [latest release](https://github.com/akasakariko/oh-my-sakana/releases/latest) on Apple Silicon or Intel Macs, on ARM64 or x86_64 Linux, and on x86_64 Windows. No Rust toolchain is required.

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
oms --version
```

On Windows, run in PowerShell:

```powershell
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
```

Restricted PowerShell commands use [Microsoft MXC ProcessContainer](https://github.com/microsoft/mxc)
on compatible Windows hosts. Run `oms doctor` to check this device. Read Only
blocks workspace writes; Workspace Write permits writes in the project, not to
protected paths. `--deny-network` also applies inside the container. Without
MXC, restricted commands are refused, never retried with Full Access. Local
`.ps1` scripts are subject to the host's execution policy, capped at RemoteSigned.

The [installer](install.sh) downloads the archive for your platform, verifies
its SHA-256 checksum and installs `oms` in `~/.local/bin`. To choose another
directory, export `OMS_INSTALL_DIR` before running the installer.

```sh
oms update --check  # show the installed and latest stable versions
oms update          # install the latest stable release if newer
```

Updates verify the archive's SHA-256 checksum and atomically replace the
`oms` you ran, even in a custom directory. If you installed v0.2.2 or earlier,
rerun the installer once after a release with this updater is available.

The `export` above applies to the current shell. To make `oms` available
in new terminals, add the installation directory to `PATH` in your shell
startup file.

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

## Configuration

### ChatGPT Plus or Pro

Use [Sign in with ChatGPT](https://developers.openai.com/siwc) to charge eligible
requests to your plan without an OpenAI API key. Complete the browser prompt
on the machine running the CLI.

```sh
oms login chatgpt
export SAKANA_PROVIDER=chatgpt
oms doctor
oms
```

ChatGPT mode ignores gateway URLs and API keys. Clear any gateway-specific
`SAKANA_MODEL` to use the first available model. Run `unset SAKANA_PROVIDER`
to switch back. See [authentication](cli/README.md#auth--environment) for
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
If you use `$SAKANA_HOME/providers.json` (default `~/.sakana/providers.json`), the first entry is the default. [Configure multiple providers](cli/README.md#multiple-providers), including [DeepSeek, OpenCode Go and Command Code GOAT](docs/PROVIDER_PRESETS.md), and switch with `/model provider/model` or `--model provider/model`.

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

Interactive sessions run fullscreen. Scroll with the mouse wheel or `Page Up` / `Page Down`, and press `Ctrl+End` to follow new messages. Drag over part of a reply and release to copy it; `/copy` still copies the whole last reply.
Enter `/help` in an interactive session to see commands and shortcuts.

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
