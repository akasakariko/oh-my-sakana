# Stable 和 Nightly 安装渠道

启用托管安装需要已发布支持托管引导协议的 Stable。仅下载新版安装脚本，无法让此前发布的旧二进制获得这一能力。

全新默认安装选择 Stable。兼容引导程序可将全新默认安装放在 macOS/Linux 的 `~/.oms-managed` 或 Windows 的 `$HOME\oms-managed-v2`。已有普通安装仍保留旧版 Stable 更新器和目录；未显式指定渠道的自定义安装也保留旧行为。安装程序不会自动迁移普通安装或覆盖托管安装。

## 显式选择渠道

选择一个尚不存在的安装目录。macOS/Linux 显式安装 Nightly：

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

将 `nightly` 改为 `stable` 即可显式安装托管 Stable。提前设置 `OMS_INSTALL_DIR` 可指定其他尚不存在的目录。Windows 目标末级目录名必须为 `oms-managed-v2`，位于固定本地 NTFS 卷，父目录受信任且路径不经过重解析点。注册托管安装时，Windows 的保留末级目录名不区分大小写，请勿将其大小写变体用作同级配置目录。旧引导程序不兼容或目标已存在时，显式安装会失败，不会悄悄安装 Stable。将安装脚本实际报告的目录在 PATH 中放到其他 OMS 之前，用 `command -v oms` 或 `Get-Command oms` 确认。

## 查询、更新与切换

```sh
oms update --check
oms update --check --channel nightly
oms update --check --channel stable
oms update
oms update --channel nightly
oms update --channel stable
```

渠道归托管安装所有，重启后保留，与随后选择的普通应用配置文件无关。普通 `oms update` 跟随已保存渠道。带 `--check` 的命令只查询发布元数据，不下载可执行文件或切换渠道。支持的版本还可通过 `oms update --check --channel nightly --verify-metadata` 查询所选发布及平台资产信息，但不表示已下载和验证二进制。

Stable 使用 GitHub Latest 的普通 SemVer 正式版。Nightly 根据 SemVer 选择最高的已发布标准 Nightly 预发行版（`vMAJOR.MINOR.PATCH-nightly.YYYYMMDD.N`），而非根据发布日期。显式跨渠道切换可能有意选择较低 SemVer；同渠道内不会降级。协调器先验证正式发布的资产和成员身份，再激活新版本。失败或被拒绝的激活不会改变生效版本或渠道。重启 OMS 会话后使用新激活的工作进程。

托管交互安装可以在保存的渠道内提供手动更新提示。旧的、非托管 Nightly 在支持时可以查询元数据，但不能直接自更新或切换。旧 Stable 仍使用原更新器。源码构建必须重新构建。

## 保留旧版本

不同版本的旧工作进程文件会保留，因为运行中的旧会话仍可能使用它们。每个成功激活的不同版本可能额外占用约一个二进制文件的空间。目前没有自动清理历史版本或手动回滚命令。不要单独删除工作进程文件或渠道记录。需要清理时，先停止该安装的全部 OMS 进程，在新的专用目录安装兼容版本、验证路径和会话，再仅删除退役安装自己的目录。不要删除共享的 `~/.sakana` 配置或其他安装的状态。

[English](RELEASE_CHANNELS.md) · [日本語](RELEASE_CHANNELS_JA.md)
