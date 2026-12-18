# Oh My Sakana (OMS)

[English](README.md) · [简体中文](README_ZH.md) · 日本語

<p align="center">
  <img src="assets/oms-logo.png" alt="Oh My Sakana" width="128" />
</p>

<p align="center">
  <a href="#インストール">インストール</a> · <a href="#ドキュメント">ドキュメント</a> · <a href="core/README.md">コアライブラリ</a> · <a href="cli/README.md">CLI</a>
</p>

Oh My Sakana は、ターミナルで使える拡張可能なコーディングエージェントです。プロジェクトのディレクトリで `oms` を起動して対話したり、スクリプトからタスクを実行したりできます。

OMS は Rust 製のコアライブラリ `sakanacode-core` を使用しています。現在は実験段階のため、コマンドや設定が変わることがあります。

<p align="center">
  <img src="assets/cli.png" alt="Three.js で操作可能なリアルな魚の群れを 3D で作成するよう依頼しているターミナル画面" width="640" />
</p>

## インストール

これまで `sakana` で OMS を起動していた場合は、スクリプト内のコマンドを `oms` に変更してください。インストーラーは既存の `sakana` コマンドを変更しません。`~/.sakana` のデータと `SAKANA_*` の環境変数は引き続き使えます。

### ビルド済みバイナリを使う（macOS・Linux）

Apple シリコン搭載 Mac、Intel 搭載 Mac、ARM64 または x86_64 の Linux では、Rust をインストールせずに[最新のリリース](https://github.com/akasakariko/oh-my-sakana/releases/latest)を利用できます。

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
oms --version
```

[インストールスクリプト](install.sh)は、OS と CPU に合ったアーカイブをダウンロードし、SHA-256 チェックサムを検証してから `oms` を `~/.local/bin` にインストールします。インストール先を変更する場合は、事前に環境変数 `OMS_INSTALL_DIR` を設定してください。

```sh
oms update --check  # インストール済みのバージョンと最新の安定版を確認
oms update          # 新しい安定版がある場合のみ更新
```

更新時はアーカイブの SHA-256 チェックサムを検証してから、実行中の `oms` をアトミックに置き換えます。インストール先を変更していても同様です。v0.2.2 以前をお使いの場合は、この機能を含むバージョンのリリース後に一度だけインストールスクリプトを再実行してください。

上記の `export` は現在のシェルでのみ有効です。新しいターミナルでも `oms` を使えるようにするには、シェルの起動ファイルでインストール先を `PATH` に追加してください。

### ソースからビルドする（main ブランチ）

Git、最新の安定版 Rust（Cargo を含む）、C/C++ のビルドツールをインストールしてから、次のコマンドを実行してください。

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

Cargo の既定のインストール先は `~/.cargo/bin` です。複数の `oms` がインストールされている場合は、`command -v oms` で実行されるファイルのパスを確認できます。必要に応じて `~/.cargo/bin/oms` を直接実行してください。

ソースからビルドした場合は自動更新されません。更新するには、上記の Cargo コマンドを再実行してください。ビルド済みの Wasm コンポーネントはリポジトリに含まれています。

リポジトリをクローン済みの場合は、ルートディレクトリで `cargo install --path cli --locked` を実行することもできます。詳しくは [CLI のビルド手順](cli/README.md#build)をご覧ください。

## 設定

### ChatGPT Plus または Pro

公式の [Sign in with ChatGPT](https://developers.openai.com/siwc) を使うと、OpenAI API キーなしでプランの利用枠を使えます。CLI を実行している端末のブラウザーで認証してください。

```sh
oms login chatgpt
export SAKANA_PROVIDER=chatgpt
oms doctor
oms
```

ChatGPT モードではゲートウェイの URL と API キーは使いません。ゲートウェイ用の `SAKANA_MODEL` を解除すると、アカウントで利用可能な最初のモデルが選択されます。`unset SAKANA_PROVIDER` で元の設定に戻せます。

### Responses API ゲートウェイ

以下は、組み込みのプロバイダー設定を使い、ローカルのポート 8000 で動作する OpenAI Responses API 互換のゲートウェイに接続する例です。`your-model-id` はゲートウェイがサポートするモデル ID に置き換えてください。Bearer トークンが必要な場合は、環境変数 `SAKANA_API_KEY` も設定してください。

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor
```

`oms doctor` はローカルの設定を確認するだけで、モデルにリクエストを送りません。`$SAKANA_HOME/providers.json`（既定では `~/.sakana/providers.json`）を使う場合、先頭のプロバイダーが既定値です。[複数のプロバイダーを設定](cli/README.md#multiple-providers)すると、同じセッションで `/model provider/model`、ヘッドレスでは `--model provider/model` で切り替えられます。[DeepSeek・OpenCode Go・Command Code GOAT](docs/PROVIDER_PRESETS.md) 用の Responses プリセットも利用できます。

API キーを使う場合、CLI は環境変数からキーを取得します。既定の Sakana API を使う場合は `SAKANA_API_KEY` を設定してください。`oms exec` と `oms resume` にも同じ設定が適用されます。詳しくは[プロバイダーの設定](cli/README.md#auth--environment)をご覧ください。

## 使い方

プロジェクトのディレクトリで、目的に応じて次のいずれかを実行してください。

```sh
oms                                     # 対話セッションを開始
oms resume --last                       # 直近のセッションを再開
oms exec "このプロジェクトを説明して"   # タスクを一度実行して終了
```

対話モードは全画面表示です。ホイールや `Page Up` / `Page Down` で会話をスクロールし、`Ctrl+End` で最新のメッセージに戻れます。 返答の一部をドラッグしてマウスを離すと、その範囲をコピーできます。直前の返答全体をコピーするには `/copy` を使います。
対話中に `/help` と入力すると、コマンドとキーボードショートカットを確認できます。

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
