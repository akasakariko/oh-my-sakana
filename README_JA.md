# Oh My Sakana (OMS)

[English](README.md) · [简体中文](README_ZH.md) · 日本語

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="https://oh-my-sakana-website.vercel.app">公式サイト</a> · <a href="#クイックスタート">クイックスタート</a> · <a href="#インストール">インストール</a> · <a href="#ドキュメント">ドキュメント</a> · <a href="core/README.md">コアライブラリ</a> · <a href="cli/README.md">CLI</a>
</p>

Oh My Sakana は、ターミナルで使える拡張可能なコーディングエージェントです。プロジェクトのディレクトリで `oms` を起動して対話したり、スクリプトからタスクを実行したりできます。

OMS は Rust 製のコアライブラリ `sakanacode-core` を使用しています。現在は実験段階のため、コマンドや設定が変わることがあります。

<p align="center">
  <img src="assets/cli.png" alt="Three.js で操作可能なリアルな魚の群れを 3D で作成するよう依頼しているターミナル画面" width="640" />
</p>

## 主な機能

- **実装前に計画を確認。** `/plan` でファイルを変更せずに作業計画を立て、確認後に現在のセッションか新しいセッションで実装を始められます。
- **目標に沿って作業を継続。** `/goal` で「指定したテストをすべて通す」などの目標を設定します。目標はセッションに保存され、後から再開できます。
- **プロジェクトのルールを管理。** `/init` で `AGENTS.md` を生成し、`/learn` で提案されたルールやスキルを確認してから保存できます。
- **用途に合わせて実行。** `/model` でプロバイダーを切り替えたり、スクリプトで JSONL イベントを受け取ったり、WebAssembly モジュールで機能を拡張したりできます。

## クイックスタート

[インストール](#インストール)後、プロジェクトのディレクトリで `oms` を実行します。ChatGPT を使う場合は `/login` と入力し、ブラウザーでログインします。API キーを使う場合は[プロバイダー](#プロバイダー)を参照してください。対話画面で次の例を試せます。

```text
/plan パーサーのテストを探し、空入力に対する回帰テストを提案して。
```

計画を確認してから実装に進めます。計画モードを終了するには `/plan cancel` を使います。

## インストール

これまで `sakana` で OMS を起動していた場合は、スクリプト内のコマンドを `oms` に変更してください。インストーラーは既存の `sakana` コマンドを変更しません。`~/.sakana` のデータと `SAKANA_*` の環境変数は引き続き使えます。

### ビルド済みバイナリを使う（macOS・Linux・Windows）

Apple シリコン搭載 Mac、Intel 搭載 Mac、ARM64 または x86_64 の Linux、x86_64 の Windows では、Rust をインストールせずに[最新のリリース](https://github.com/akasakariko/oh-my-sakana/releases/latest)を利用できます。

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
if [ -x "$HOME/.oms-managed/oms" ]; then
  export PATH="$HOME/.oms-managed:$PATH"
else
  export PATH="$HOME/.local/bin:$PATH"
fi
oms --version
```

Windows では PowerShell で次のコマンドを実行します。

```powershell
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
```

MXC 対応ビルドでは、対応する Windows 環境で [Microsoft MXC ProcessContainer](https://github.com/microsoft/mxc) を使って PowerShell コマンドを制限付きで実行できます。`oms doctor` で確認してください。Read Only ではワークスペースへの書き込みが禁止され、Workspace Write ではプロジェクト内への書き込みが可能ですが、保護対象のパスには書き込めません。`--deny-network` はコンテナー内でも有効です。MXC を利用できない場合は実行を拒否し、Full Access に切り替えて再試行することはありません。ローカルの `.ps1` はホストの実行ポリシーに従い、RemoteSigned より緩い設定では実行されません。

インストーラーは各プラットフォーム用のアーカイブと SHA-256 チェックサムを検証します。新規の既定インストールは Stable を選びます。**管理型インストールに対応する Stable リリース**が公開されている場合、新規の既定インストール先は macOS/Linux では `~/.oms-managed`、Windows では `$HOME\oms-managed-v2` です。既存の通常インストールは従来の Stable の配置（`~/.local/bin` または `$HOME\.local\bin`）のままで、自動移行しません。インストーラーが表示した実際のパスを PATH の先頭側に追加してください。

Nightly を明示的に選ぶには、**まだ存在しないディレクトリ**にインストールします。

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

管理型 Stable を明示的にインストールする場合は `nightly` を `stable` に変更します。`OMS_INSTALL_DIR` で未作成のインストール先を指定できます（Windows では末尾のディレクトリ名を `oms-managed-v2` とし、固定のローカル NTFS ボリューム上で信頼できる親ディレクトリを使用し、途中のリパースポイントを避ける必要があります）。既に公開されている古い Stable が管理型インストールに対応していない場合、明示的なチャネル指定はインストール先を書き換えずに失敗します。

管理型インストール後：

```sh
oms update --check           # 保存済みチャネル、インストール済み・利用可能バージョンの確認
oms update                   # 保存済みチャネル内で更新
oms update --channel nightly # Nightly へ明示的に切り替え
oms update --channel stable  # Stable へ明示的に切り替え
```

読み取り専用の確認、旧バージョンの制限、過去の実行ファイルの保持、再起動による反映については [CLI 更新ガイド](cli/README.md#updates)を参照してください。更新が失敗または拒否された場合、保存済みのチャネルは切り替わりません。管理型インストール先に従来の上書きインストーラーを実行しないでください。

PATH の設定は現在のシェルに適用されます。新しいターミナルでも使うには実際のインストール先を起動設定に追加してください。`command -v oms`（macOS/Linux）または `Get-Command oms`（PowerShell）で、どの実行ファイルが選ばれているか確認できます。

### ソースからビルドする（main ブランチ）

Git、最新の安定版 Rust（Cargo を含む）、C/C++ のビルドツールをインストールしてから、次のコマンドを実行してください。

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Cargo の既定のインストール先は `~/.cargo/bin` です。複数の `oms` がインストールされている場合は、`command -v oms` で実行されるファイルのパスを確認できます。必要に応じて `~/.cargo/bin/oms` を直接実行してください。

ソースからビルドした場合は自動更新されません。更新するには、上記の Cargo コマンドを再実行してください。ビルド済みの Wasm コンポーネントはリポジトリに含まれています。

リポジトリをクローン済みの場合は、ルートディレクトリで `cargo install --path cli --locked` を実行することもできます。詳しくは [CLI のビルド手順](cli/README.md#build)をご覧ください。

## プロバイダー

| プロバイダー | 認証方法 |
| --- | --- |
| ChatGPT Plus / Pro | `/login` |
| DeepSeek | `DEEPSEEK_API_KEY` |
| OpenCode Go | `OPENCODE_API_KEY` |
| Command Code GOAT | `CMD_API_KEY` |
| Sakana API | `SAKANA_API_KEY` |
| 独自の Responses API | `SAKANA_BASE_URL` と必要に応じて `SAKANA_API_KEY` |

プロバイダー設定ファイルがない場合は、シェルで対応する API キーを設定してからプリセットを選択します。次の例では DeepSeek を使います。

```sh
SAKANA_PROVIDER=deepseek oms --model deepseek-flash
```

### ChatGPT Plus または Pro

公式の [Sign in with ChatGPT](https://developers.openai.com/siwc) を使うと、OpenAI API キーなしでプランの利用枠を使えます。CLI を実行している端末のブラウザーで認証してください。

```sh
oms login chatgpt
oms doctor
oms
```

ChatGPT モードではゲートウェイの URL と API キーは使いません。ゲートウェイ用の `SAKANA_MODEL` を解除すると、アカウントで利用可能な最初のモデルが選択されます。上のコマンドでサインインすると、新しい端末でも ChatGPT が既定になります。`/model プロバイダー/モデル` で既定を変更できます。`SAKANA_PROVIDER` での指定は、その実行だけに適用されます。

### Responses API ゲートウェイ

以下は、組み込みのプロバイダー設定を使い、ローカルのポート 8000 で動作する OpenAI Responses API 互換のゲートウェイに接続する例です。`your-model-id` はゲートウェイがサポートするモデル ID に置き換えてください。Bearer トークンが必要な場合は、環境変数 `SAKANA_API_KEY` も設定してください。

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor
```

`oms doctor` はローカルの設定を確認するだけで、モデルにリクエストを送りません。`$SAKANA_HOME/providers.json`（既定では `~/.sakana/providers.json`）を使う場合、別のプロバイダーを選択するまでは先頭が既定値です。[複数のプロバイダーを設定](cli/README.md#multiple-providers)すると、同じセッションで `/model provider/model`、ヘッドレスでは `--model provider/model` で切り替えられます。[DeepSeek・OpenCode Go・Command Code GOAT](docs/PROVIDER_PRESETS.md) 用の Responses プリセットも利用できます。

API キーを使う場合、CLI は環境変数からキーを取得します。既定の Sakana API を使う場合は `SAKANA_API_KEY` を設定してください。`oms exec` と `oms resume` にも同じ設定が適用されます。詳しくは[プロバイダーの設定](cli/README.md#auth--environment)をご覧ください。

## 使い方

プロジェクトのディレクトリで、目的に応じて次のいずれかを実行してください。

```sh
oms                                     # 対話セッションを開始
oms resume --last                       # 直近のセッションを再開
oms exec "このプロジェクトを説明して"   # タスクを一度実行して終了
```

対話モードは既定で全画面表示です。入力欄とステータスは画面下部に固定されます。ホイールまたは Page Up / Page Down で履歴を読み、Ctrl+End で最新の出力に戻れます。終了すると元のシェル画面に戻ります。ターミナル標準のスクロールバック・選択・検索を使いたい場合は `oms --classic` で起動してください。どちらのモードでも `/copy` で直前の返答をコピーできます。

## 対話コマンド

| コマンド | 操作 |
| --- | --- |
| `/login` | ChatGPT にログイン |
| `/model` | プロバイダーとモデルを選択 |
| `/effort` | 推論の強度を変更 |
| `/plan [task]` | 編集前に計画を作成 |
| `/goal [objective]` | 目標を設定・確認。`pause`、`resume`、`clear` で一時停止・再開・解除 |
| `/init` | `AGENTS.md` がなければ作成 |
| `/learn` | ルールやスキルの提案を確認 |
| `/compact` | 会話の文脈を要約 |
| `/resume` | 過去のセッションを再開 |
| `/fork` | 現在のセッションを複製して続行 |
| `/usage` | 利用枠を確認 |
| `/help` | コマンドとショートカットを表示 |

## キーボードショートカット

| キー | 操作 |
| --- | --- |
| `Shift+Tab` | 実行中の切り替えには内蔵エンジンが必要です。`workspace-write` → `read-only` → Plan（利用可能な場合）。`/plan cancel` は直前の権限モードに戻します。次のキー操作は、`read-only` なら `workspace-write`、`workspace-write` なら `read-only` への切り替えです。`full-access` は起動時のみ。 |
| `Ctrl+J` | 改行を挿入 |
| `Ctrl+G` | 外部エディターで下書きを編集 |
| `Ctrl+O` | ツールの呼び出しと出力を確認 |
| `Ctrl+L` | 下書きを残して ChatGPT にログイン |
| `Esc` | 実行中のターンを中断 |

## スクリプトでの実行

対話画面を開かずに実行できます。次の例では、JSONL イベントをログに書き出し、最後の回答を別のファイルに保存します。

```sh
oms exec "テストのディレクトリ構成を説明して" --json -o summary.md > events.jsonl
```

## 拡張機能と Code Mode

`oms module list` でミドルウェアの読み込み状況を確認できます。モデルが JavaScript で複数の読み取り専用クエリをまとめて実行できるようにするには、**ユーザー設定**（`~/.sakana/config.toml` または `$SAKANA_HOME/config.toml`）で [Code Mode](docs/USER_GUIDE.md#read-only-code-mode-opt-in) を有効にし、新しいセッションを開始します。

```toml
[runtime.tool_activation.modules]
"@std/codemode" = true
```

有効にすると、モデルは `/plan` 以外で `code` ツールを使えます。`/code` コマンドはありません。

## ドキュメント

- ユーザーガイド（[日本語](docs/USER_GUIDE_JA.md#1-対話型-clioms-tui)・[英語](docs/USER_GUIDE.md#1-interactive-cli-oms-tui)）では、初期設定、対話操作、スクリプトからの実行、権限、設定方法を解説しています。
- [CLI リファレンス](cli/README.md)には、コマンド、ショートカット、非対話モードのオプションをまとめています。
- [コアライブラリ](core/README.md)では、Rust API、ビルドとテストの手順、TypeScript バインディングについて説明しています。

## 開発への参加

問題を報告する際は、再現手順、期待した結果、実際の出力を記載してください。ログを共有する前に、認証情報や個人情報を削除してください。

- [OMS のサポート](SUPPORT.md)
- コントリビューションガイド（[日本語](CONTRIBUTING_JA.md)・[英語](CONTRIBUTING.md)）

## プロジェクトの由来

OMS は、Sakana AI の [Sakana Code](https://github.com/SakanaAI/SakanaCode) から派生し、独立して開発・保守されているプロジェクトです。上流のインストールスクリプト、crates.io のパッケージは OMS とは別に配布されています。

### 派生元の関連資料

- プライバシーポリシー（[日本語](PRIVACY_POLICY_JA.md)・[英語](PRIVACY_POLICY.md)）
- セキュリティポリシー（[日本語](SECURITY_JA.md)・[英語](SECURITY.md)）

## ライセンス

Copyright 2026 Sakana AI K.K. 本リポジトリの独自コードには [Apache License 2.0](LICENSE) が適用されます。サードパーティのコードや素材にはそれぞれのライセンスが適用されます。

リポジトリに収録された Wasmtime の WIT ファイルには[配布元のライセンス](core/third_party/wasmtime-wasi-http-46.0.1_wit/LICENSE)が適用されます。
`oms show-license` を実行すると、使用中のビルドに含まれるライセンス表記を確認できます。`oms show-third-party-licenses` は、サードパーティのライセンス全文を埋め込んだビルドでのみ利用できます。
