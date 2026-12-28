# Oh My Sakana (OMS)

[English](README.md) · 简体中文 · [日本語](README_JA.md)

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="https://oh-my-sakana-website.vercel.app">官网</a> · <a href="#快速上手">快速上手</a> · <a href="#安装">安装</a> · <a href="#文档">文档</a> · <a href="core/README.md">核心库</a> · <a href="cli/README.md">命令行</a>
</p>

Oh My Sakana 是一款可扩展的终端编程助手。你可以在项目目录里启动 `oms` 与它对话，也可以在脚本里调用它来执行任务。
OMS 基于 Rust 核心库 `sakanacode-core` 构建，目前处于实验阶段，命令和配置可能会调整。

<p align="center">
  <img src="assets/cli.png" alt="在终端中让编程助手用 Three.js 创建可交互的三维鱼群" width="640" />
</p>

## 主要功能

- **先规划，再动手。** 用 `/plan` 以只读方式分析任务。确认方案后，可以在当前会话或新会话中实施。
- **按目标推进。** 用 `/goal` 指定可验证的目标，例如让某组测试通过。目标随会话保存，稍后可以继续。
- **管理项目约定。** 用 `/init` 生成 `AGENTS.md`，用 `/learn` 提议新规则或技能，审核后再保存。
- **按需选择运行方式。** 用 `/model` 切换服务商，在脚本中读取 JSONL 事件，或用 WebAssembly 模块扩展 OMS。

## 快速上手

[安装](#安装)后，在项目目录运行 `oms`。使用 ChatGPT 时，输入 `/login` 并在浏览器中完成登录。使用 API Key 时，请参阅[服务商配置](#服务商)。可以在交互界面试试这条命令。

```text
/plan 找到解析器的测试，设计一个覆盖空输入的回归测试。
```

查看方案后再决定是否实施。输入 `/plan cancel` 可以退出规划模式。

## 安装

如果你之前用 `sakana` 启动 OMS，请将脚本中的命令改为 `oms`。安装程序会保留已有的 `sakana` 命令。`~/.sakana` 中的数据和 `SAKANA_*` 环境变量可继续使用。

### 安装预编译版本（macOS、Linux、Windows）

在 Apple Silicon 或 Intel Mac、ARM64 或 x86_64 Linux，以及 x86_64 Windows 上，可以直接安装[最新发布版](https://github.com/akasakariko/oh-my-sakana/releases/latest)，无需安装 Rust。

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
if [ -x "$HOME/.oms-managed/oms" ]; then
  export PATH="$HOME/.oms-managed:$PATH"
else
  export PATH="$HOME/.local/bin:$PATH"
fi
oms --version
```

Windows 上在 PowerShell 中运行：

```powershell
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
```

支持 MXC 的构建可以在兼容的 Windows 环境中通过 [Microsoft MXC ProcessContainer](https://github.com/microsoft/mxc) 执行受限的 PowerShell 命令。运行 `oms doctor` 检查当前设备。只读模式禁止写入工作区；工作区写入模式允许写入项目目录，但不能写入受保护的路径。`--deny-network` 在容器内同样生效。MXC 不可用时会拒绝执行，不会回退到 Full Access 重试。本地 `.ps1` 脚本遵循宿主机的执行策略，不会使用比 RemoteSigned 更宽松的设置。

安装脚本会校验平台压缩包的 SHA-256。全新默认安装仍然选择 Stable。只有在发布支持托管安装的 Stable 引导版本后，全新默认安装才会使用 macOS/Linux 的 `~/.oms-managed` 或 Windows 的 `$HOME\oms-managed-v2`。已有普通安装仍保留原先的 Stable 布局（`~/.local/bin` 或 `$HOME\.local\bin`），不自动迁移。以安装脚本输出的实际路径为准，并让它在 PATH 中优先于其他 `oms`。

如需显式安装 Nightly，请选择一个**尚不存在的目录**：

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | OMS_CHANNEL=nightly sh
export PATH="$HOME/.oms-managed:$PATH"
oms update --check
```

Windows PowerShell：

```powershell
$env:OMS_CHANNEL = 'nightly'
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
Remove-Item Env:OMS_CHANNEL
$env:Path = "$HOME\oms-managed-v2;$env:Path"
oms update --check
```

将 `nightly` 改为 `stable` 即可显式安装托管 Stable。可提前设置 `OMS_INSTALL_DIR` 自定义尚不存在的目标目录（Windows 的末级目录名必须为 `oms-managed-v2`，位于固定本地 NTFS 卷，父目录受信任且路径不经过重解析点）。当前已发布的旧 Stable 引导程序可能尚未支持托管安装；此时显式选择渠道会报错，不会安装到目标目录，也不会悄悄改装 Stable。

托管安装完成后：

```sh
oms update --check           # 查看已保存渠道、当前版本、可用版本
oms update                   # 在已保存的渠道内更新
oms update --channel nightly # 显式切换 Nightly
oms update --channel stable  # 显式切换 Stable
```

只读渠道查询、旧版限制、保留的历史可执行文件以及重启生效规则详见[CLI 更新指南](cli/README.md#updates)。更新失败或被拒绝时不会切换已保存的渠道。不要对托管安装目录运行旧式覆盖安装。

PATH 设置只影响当前终端；如需在新终端中生效，请将实际安装目录加入 shell 启动配置，可通过 `command -v oms`（macOS/Linux）或 `Get-Command oms`（PowerShell）确认当前运行的版本路径。

### 从源码安装（main 分支）

请先安装 Git、稳定版 Rust（含 Cargo）和本机 C/C++ 编译工具链，然后运行以下命令。

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Cargo 默认将可执行文件安装到 `~/.cargo/bin`。如果电脑上装有多个版本，可以用 `command -v oms` 检查实际路径，或直接运行 `~/.cargo/bin/oms`。

源码安装的版本不会自动更新。需要更新时，重新运行上面的安装命令即可。仓库已包含预编译的 Wasm 组件。

如果已克隆仓库，也可以在仓库根目录运行 `cargo install --path cli --locked`。详见[本地构建说明](cli/README.md#build)。

## 服务商

| 服务商 | 认证方式 |
| --- | --- |
| ChatGPT Plus / Pro | `/login` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| OpenCode Go | `OPENCODE_API_KEY` |
| Command Code GOAT | `CMD_API_KEY` |
| Sakana API | `SAKANA_API_KEY` |
| 自定义 Responses API | `SAKANA_BASE_URL` 和可选的 `SAKANA_API_KEY` |

未使用自定义服务商配置文件时，先在终端设置相应的 API Key，再选择预设。以下示例使用 DeepSeek。

```sh
SAKANA_PROVIDER=deepseek oms --model deepseek-flash
```

### ChatGPT Plus 或 Pro

通过官方 [Sign in with ChatGPT](https://developers.openai.com/siwc) 使用订阅额度，无需 OpenAI API Key。在运行 CLI 的机器上完成浏览器授权。

```sh
oms login chatgpt
oms doctor
oms
```

ChatGPT 模式会忽略网关地址和 API Key。如果之前设置了网关专用的 `SAKANA_MODEL`，请先取消该变量以使用账号可用的首个模型。用上述命令登录后，新终端默认使用 ChatGPT。用 `/model 服务商/模型` 保存其他默认服务商，或用 `SAKANA_PROVIDER` 临时指定本次运行的服务商。

### Responses API 网关

下面的示例使用内置的服务商配置。假设本地网关在 8000 端口提供兼容 OpenAI Responses API 的服务，请在启动 `oms` 的终端中设置环境变量，将 `your-model-id` 换成网关支持的模型 ID。如果网关要求 Bearer 令牌，还需设置 `SAKANA_API_KEY`。

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor
```

`oms doctor` 只检查本地配置，不会向模型发送请求。如果使用自定义的 `$SAKANA_HOME/providers.json`（默认路径为 `~/.sakana/providers.json`），在你主动选择其他服务商之前，首项是默认服务商。[配置多个服务商](cli/README.md#multiple-providers)后，可以用 `/model 服务商/模型` 在同一会话切换。内置 [DeepSeek、OpenCode Go、Command Code GOAT](docs/PROVIDER_PRESETS.md) 的 Responses 接入。无界面模式用 `--model 服务商/模型`。

使用 API Key 时，CLI 从环境变量读取密钥。使用默认的 Sakana API 时，必须设置 `SAKANA_API_KEY`。`oms exec` 和 `oms resume` 也使用相同的配置。详见[服务商配置](cli/README.md#auth--environment)。

## 使用

在项目目录中，根据需要选择一条命令运行。

```sh
oms                            # 启动交互式会话
oms resume --last              # 恢复最近一次会话
oms exec "介绍一下这个项目"    # 执行一次任务后退出
```

交互聊天默认全屏，输入框和状态栏固定在底部。用滚轮或 Page Up / Page Down 浏览对话，按 Ctrl+End 回到最新输出；退出后回到原来的终端。需要终端原生滚动、选区和搜索时，用 `oms --classic` 启动。两种模式都可用 `/copy` 复制上一条回复。

## 交互命令

| 命令 | 用途 |
| --- | --- |
| `/login` | 登录 ChatGPT |
| `/model` | 选择服务商和模型 |
| `/effort` | 调整推理强度 |
| `/plan [task]` | 修改前先规划 |
| `/goal [objective]` | 设置或查看目标。用 `pause`、`resume`、`clear` 暂停、继续或清除 |
| `/init` | 在缺少 `AGENTS.md` 时创建它 |
| `/learn` | 审核拟保存的规则或技能 |
| `/compact` | 压缩早期对话上下文 |
| `/resume` | 恢复历史会话 |
| `/fork` | 在当前会话的副本中继续 |
| `/usage` | 查看可用的额度信息 |
| `/help` | 查看命令和快捷键 |

### 在会话中使用 MCP 工具

在用户或工作区配置中声明服务器，再用独立的操作者配置固定服务器和允许申请的工具：
`oms --mcp-profile "$HOME/.config/oms/mcp.toml"`。输入 `/mcp` 查看当前会话发现的工具。交互调用会显示完整参数，按 F8 只批准这一次，回车或 Esc 拒绝。脚本入口同样支持 `oms --mcp-profile … exec "…"`，但只执行与预先批准参数完全匹配的调用。没有指定配置时不会启动服务器或连接网络。详见 [stdio / Streamable HTTP 的完整配置示例](docs/MCP.md)。

## 快捷键

| 按键 | 用途 |
| --- | --- |
| `Shift+Tab` | 仅内置引擎支持会话内切换。空闲时从 `workspace-write` 切到 `read-only`，再按可进入 Plan（不可用时直接返回）。用 `/plan cancel` 退出后恢复之前的权限模式：从只读退出再按会请求 `workspace-write`；若从 `workspace-write` 手动进入 Plan，退出后再按则请求 `read-only`。快捷键不能进入 `full-access`。 |
| `Ctrl+J` | 插入换行 |
| `Ctrl+G` | 用外部编辑器修改草稿 |
| `Ctrl+O` | 查看工具调用和输出 |
| `Ctrl+L` | 保留草稿并登录 ChatGPT |
| `Esc` | 中断当前任务 |

## 脚本调用

无需打开交互界面。下面的命令把 JSONL 事件流写入日志，将最终回复单独保存为 Markdown。

```sh
oms exec "说明项目的测试目录结构" --json -o summary.md > events.jsonl
```

## 扩展与 Code Mode

运行 `oms module list` 查看中间件及其加载状态。要让模型用 JavaScript 批量执行只读项目查询，请在**用户配置**（`~/.sakana/config.toml` 或 `$SAKANA_HOME/config.toml`）中启用 [Code Mode](docs/USER_GUIDE.md#read-only-code-mode-opt-in)，然后新建会话。

```toml
[runtime.tool_activation.modules]
"@std/codemode" = true
```

启用后，模型可以在 `/plan` 以外使用 `code` 工具。它没有对应的 `/code` 命令。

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
