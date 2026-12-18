# Oh My Sakana (OMS)

[English](README.md) · 简体中文 · [日本語](README_JA.md)

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="#安装">安装</a> · <a href="#文档">文档</a> · <a href="core/README.md">核心库</a> · <a href="cli/README.md">命令行</a>
</p>

Oh My Sakana 是一款可扩展的终端编程助手。你可以在项目目录里启动 `oms` 与它对话，也可以在脚本里调用它来执行任务。
OMS 基于 Rust 核心库 `sakanacode-core` 构建，目前处于实验阶段，命令和配置可能会调整。

<p align="center">
  <img src="assets/cli.png" alt="在终端中让编程助手用 Three.js 创建可交互的三维鱼群" width="640" />
</p>

## 安装

如果你之前用 `sakana` 启动 OMS，请将脚本中的命令改为 `oms`。安装程序会保留已有的 `sakana` 命令。`~/.sakana` 中的数据和 `SAKANA_*` 环境变量可继续使用。

### 安装预编译版本（macOS、Linux、Windows）

在 Apple Silicon 或 Intel Mac、ARM64 或 x86_64 Linux，以及 x86_64 Windows 上，可以直接安装[最新发布版](https://github.com/akasakariko/oh-my-sakana/releases/latest)，无需安装 Rust。

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
oms --version
```

Windows 上在 PowerShell 中运行：

```powershell
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
```

[安装脚本](install.sh)会根据系统和处理器架构下载对应的压缩包，校验 SHA-256 后将 `oms` 安装到 `~/.local/bin`。要更改安装目录，请在运行脚本前设置 `OMS_INSTALL_DIR`。

```sh
oms update --check  # 仅查看已安装版本和最新稳定版
oms update          # 有新版本时才更新
```

更新时会先校验压缩包的 SHA-256，再原子替换你运行的那个 `oms`，自定义目录也适用。如果安装的是 v0.2.2 或更早版本，请在支持此功能的版本发布后重新运行一次安装脚本。

上面的 `export` 只对当前终端生效。要让新终端也能找到 `oms`，请将安装目录加入 shell 启动文件中的 `PATH`。

### 从源码安装（main 分支）

请先安装 Git、稳定版 Rust（含 Cargo）和本机 C/C++ 编译工具链，然后运行以下命令。

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Cargo 默认将可执行文件安装到 `~/.cargo/bin`。如果电脑上装有多个版本，可以用 `command -v oms` 检查实际路径，或直接运行 `~/.cargo/bin/oms`。

源码安装的版本不会自动更新。需要更新时，重新运行上面的安装命令即可。仓库已包含预编译的 Wasm 组件。

如果已克隆仓库，也可以在仓库根目录运行 `cargo install --path cli --locked`。详见[本地构建说明](cli/README.md#build)。

## 配置

### ChatGPT Plus 或 Pro

通过官方 [Sign in with ChatGPT](https://developers.openai.com/siwc) 使用订阅额度，无需 OpenAI API Key。在运行 CLI 的机器上完成浏览器授权。

```sh
oms login chatgpt
export SAKANA_PROVIDER=chatgpt
oms doctor
oms
```

ChatGPT 模式会忽略网关地址和 API Key。如果之前设置了网关专用的 `SAKANA_MODEL`，请先取消该变量以使用账号可用的首个模型。运行 `unset SAKANA_PROVIDER` 即可切回原来的配置。

### Responses API 网关

下面的示例使用内置的服务商配置。假设本地网关在 8000 端口提供兼容 OpenAI Responses API 的服务，请在启动 `oms` 的终端中设置环境变量，将 `your-model-id` 换成网关支持的模型 ID。如果网关要求 Bearer 令牌，还需设置 `SAKANA_API_KEY`。

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor
```

`oms doctor` 只检查本地配置，不会向模型发送请求。如果使用自定义的 `$SAKANA_HOME/providers.json`（默认路径为 `~/.sakana/providers.json`），首项是默认服务商。[配置多个服务商](cli/README.md#multiple-providers)后，可以用 `/model 服务商/模型` 在同一会话切换。内置 [DeepSeek、OpenCode Go、Command Code GOAT](docs/PROVIDER_PRESETS.md) 的 Responses 接入。无界面模式用 `--model 服务商/模型`。

使用 API Key 时，CLI 从环境变量读取密钥。使用默认的 Sakana API 时，必须设置 `SAKANA_API_KEY`。`oms exec` 和 `oms resume` 也使用相同的配置。详见[服务商配置](cli/README.md#auth--environment)。

## 使用

在项目目录中，根据需要选择一条命令运行。

```sh
oms                            # 启动交互式会话
oms resume --last              # 恢复最近一次会话
oms exec "介绍一下这个项目"    # 执行一次任务后退出
```

交互会话使用全屏界面。用滚轮或 `Page Up` / `Page Down` 回看对话，按 `Ctrl+End` 回到最新消息。 拖选回复中的一段文字，松开鼠标即可复制；`/copy` 仍可复制整条回复。
在交互式会话中输入 `/help`，即可查看命令和快捷键。

## 文档

- 用户指南（[英文](docs/USER_GUIDE.md#1-interactive-cli-oms-tui) / [日文](docs/USER_GUIDE_JA.md#1-対話型-clioms-tui)）介绍安装、交互操作、脚本调用、权限和配置。
- [CLI 参考](cli/README.md)列出了命令、快捷键和非交互模式参数。
- [核心库文档](core/README.md)介绍 Rust API、构建与测试方法以及 TypeScript 绑定。

## 参与贡献

描述问题时，请提供复现步骤、预期结果和实际输出。分享日志前，请删除密钥和私人信息。

- [OMS 支持说明](SUPPORT.md)
- 贡献指南（[英文](CONTRIBUTING.md) / [日文](CONTRIBUTING_JA.md)）

## 项目来源

OMS 是基于 Sakana AI 的 [Sakana Code](https://github.com/SakanaAI/SakanaCode) 独立维护的项目。上游的安装脚本和 crates.io 软件包与 OMS 分开发布。

### 上游资料

- 隐私政策（[英文](PRIVACY_POLICY.md) / [日文](PRIVACY_POLICY_JA.md)）
- 安全政策（[英文](SECURITY.md) / [日文](SECURITY_JA.md)）

## 许可证

Copyright 2026 Sakana AI K.K. 本仓库的第一方代码采用 [Apache License 2.0](LICENSE)。第三方代码和资源保留各自的许可证。

仓库中复制的 Wasmtime WIT 文件沿用[上游许可证](core/third_party/wasmtime-wasi-http-46.0.1_wit/LICENSE)。
运行 `oms show-license` 可查看当前构建包含的许可声明。只有在构建时嵌入了第三方许可证文本，才会提供 `oms show-third-party-licenses` 命令。
