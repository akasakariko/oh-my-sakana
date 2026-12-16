# Oh My Sakana (OMS)

<a href="https://sakana.ai/"><img src="https://img.shields.io/badge/by%20sakana.ai-E10600" alt="by sakana.ai" /></a>
<a href="https://crates.io/crates/sakanacode"><img src="https://img.shields.io/crates/v/sakanacode?label=crates.io%20(cli)" alt="sakanacode on crates.io" /></a>
<a href="https://crates.io/crates/sakanacode-core"><img src="https://img.shields.io/crates/v/sakanacode-core?label=crates.io%20(core)" alt="sakanacode-core on crates.io" /></a>
<a href="https://crates.io/crates/sakanacode-sdk"><img src="https://img.shields.io/crates/v/sakanacode-sdk?label=crates.io%20(sdk)" alt="sakanacode-sdk on crates.io" /></a>
<a href="https://github.com/SakanaAI/SakanaCode/blob/main/LICENSE"><img src="https://img.shields.io/github/license/SakanaAI/SakanaCode" alt="license file" /></a>

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="#install">install</a> · <a href="#documentation">docs</a> · <a href="core/README.md">core/</a> · <a href="cli/README.md">cli/</a> 
</p>

An open-source coding agent built for extensibility. This repository contains 
the `sakana` CLI and the `sakanacode-core` Rust library.

<p align="center">
  <img src="assets/cli.png" alt="Sakana Code terminal with the prompt: Create a realistic, interactive 3D school of fish in Three.js." width="640" />
</p>

## Install

### Oh My Sakana CLI (macOS, Linux)

This fork adds [`/init`](docs/USER_GUIDE.md#project-instructions-oms),
[`/goal`](docs/USER_GUIDE.md#session-goals-oms) and
[`/learn`](docs/USER_GUIDE.md#learning-from-a-session-oms) to the interactive
`sakana` CLI. The upstream installer and crates.io package do **not** install
this fork.

With Git, current stable Rust/Cargo and a native C/C++ toolchain installed:

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Configure your provider in the shell or launcher that starts `sakana`.
For example, if a local gateway serves the OpenAI Responses API on port 8000,
use its base URL and model ID. Supply `SAKANA_API_KEY` through the environment
if the gateway requires a bearer token.

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
sakana doctor
sakana
```

Cargo uses `~/.cargo/bin` by default. If you also have the upstream CLI,
check `command -v sakana` and run `~/.cargo/bin/sakana` directly if needed.
Check `/help` for `/init`, `/goal` and `/learn`. To update, rerun the Cargo command
above; source builds don't auto-update. The bundled Wasm components are
already checked in.

From a local checkout, run `cargo install --path cli --locked` at the
repository root. For more details see the [CLI guide](cli/README.md#build).

The CLI reads model credentials only from the provider environment. Saved
desktop keys are ignored. Without a custom endpoint, set `SAKANA_API_KEY`
for the default Sakana API. The same settings apply to `sakana exec` and
`sakana resume`. See [provider configuration](cli/README.md#auth--environment).

### Desktop app from official releases (macOS)

For official desktop app builds based on this core, see <https://sakana.ai/code>.

## Documentation

- **[User Guide (English)](docs/USER_GUIDE.md#2-interactive-cli-sakana-tui) / [ユーザーガイド (日本語)](docs/USER_GUIDE_JA.md#2-対話型-clisakana-tui):** Setup, interactive CLI, headless scripting, permissions, and configuration.
- **[CLI Reference](cli/README.md):** Commands, slash commands, keybindings, and headless flags.
- **[Core library](core/README.md):** Rust API, build and test instructions, and TypeScript bindings.

## Support & contributing

- **[Support](SUPPORT.md):** Usage questions, bug reports, and where to get help.
- **Contributing Guide:** [English](CONTRIBUTING.md) | [日本語](CONTRIBUTING_JA.md)

## Product status

The Sakana Code core library and CLI are experimental software
from Sakana AI K.K. Features may change, and we do not guarantee support
response times or a fixed release schedule.

Sakana CodeのコアライブラリおよびCLIは、Sakana AI株式会社による実験的なソフトウェア（Experimental Software）です。機能は予告なく変更される場合があり、サポートの応答時間や一定のリリーススケジュールを保証するものではありません。

## Legal & Policies

- **Privacy Policy:** [English](PRIVACY_POLICY.md) | [日本語](PRIVACY_POLICY_JA.md)
- **Security Policy:** [English](SECURITY.md) | [日本語](SECURITY_JA.md)

## License

Copyright 2026 Sakana AI K.K. First-party code in this repository is licensed
under the [Apache License, Version 2.0](LICENSE). Third-party code and assets
keep their own licenses.

The copied Wasmtime WIT files retain their
[upstream license](core/third_party/wasmtime-wasi-http-46.0.1_wit/LICENSE).
With our official binary build, running `sakana show-third-party-licenses`
displays the license terms of all dependent software packages.
