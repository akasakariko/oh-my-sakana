# Oh My Sakana ユーザーガイド

[English](USER_GUIDE.md) | [日本語](USER_GUIDE_JA.md)

Oh My Sakana（OMS）は macOS、Linux、Windows（x86_64）で動作するターミナル向けコーディングエージェントです。対話型の `oms` とヘッドレス実行の `oms exec` は、同じ Rust コア（`sakanacode-core`）、スキル、WebAssembly プラグインを使用します。

---

## 目次

1. [対話型 CLI（`oms` TUI）](#1-対話型-clioms-tui)
   - [インストールと認証](#インストールと認証)
   - [セッションの開始と再開](#セッションの開始と再開)
   - [スラッシュコマンド](#スラッシュコマンド)
   - [CLI キーボードショートカット](#cli-キーボードショートカット)
   - [権限モードとサンドボックス](#権限モードとサンドボックス)
2. [ヘッドレス実行とスクリプト連携（`oms exec` / `-p`）](#2-ヘッドレス実行とスクリプト連携oms-exec---p)
   - [ワンショット実行と標準入力パイプ](#ワンショット実行と標準入力パイプ)
   - [JSON イベントストリームと出力ファイル保存](#json-イベントストリームと出力ファイル保存)
   - [CLI オプション一覧](#cli-オプション一覧)
   - [環境変数と保存先パス](#環境変数と保存先パス)
3. [設定ファイル仕様（`config.toml`）](#3-設定ファイル仕様configtoml)
   - [設定の優先順位](#設定の優先順位)
   - [設定ファイルの場所とスコープ](#設定ファイルの場所とスコープ)
   - [設定キー一覧](#設定キー一覧)
   - [設定例](#設定例)

---

## 1. 対話型 CLI（`oms` TUI）

### インストールと認証

[macOS・Linux・Windows 向けのビルド済み安定版](../README_JA.md#インストール)では、`oms update --check` でバージョンを比較し、`oms update` で新しい安定版に更新できます。自動更新は行いません。Nightly については [CLI の更新ガイド](../cli/README.md#updates)を参照してください。

ソースからインストールまたは更新する場合は、次のコマンドを実行します。

```sh
cargo install --git https://github.com/akasakariko/oh-my-sakana.git --branch main --locked sakanacode
```

`oms` を起動して `/login` を入力します。**Subscription → ChatGPT** を選ぶとブラウザーで認証できます。**API key** を選ぶと、プロバイダーを選んで画面に表示されない入力欄にキーを入力できます。ログインだけでは会話の接続先は切り替わりません。切り替えるには `/model` を使います。下書きを残したままログインメニューを開くには `Ctrl+L` を押します。ChatGPT の再認証には `/login renew` を使います。キーの保存先やスクリプトでの利用については[認証手順](../cli/README.md#auth--environment)を参照してください。

環境変数で API キーを設定すると、保存済みのキーより優先されます。既定の Sakana API を利用する場合は、シェルまたは起動スクリプトで `SAKANA_API_KEY` を設定してください。ローカルの Responses API サーバーを使う場合は、接続先とモデル ID を指定し、サーバーが認証を要求する場合にのみキーを設定します。

```sh
export SAKANA_BASE_URL=http://127.0.0.1:8000/v1
export SAKANA_MODEL=your-model-id
oms doctor            # モデルにリクエストを送信せずに設定を確認
```

独自の接続先を指定してキーを設定しない場合、`Authorization` ヘッダーは送信されません。ヘッドレス実行やセッションの再開にも同じ設定が適用されます。

[DeepSeek、OpenCode Go、Command Code GOAT](PROVIDER_PRESETS.md) をログインメニューを使わずに設定する場合は、各サービスの API キーを環境変数に設定します。`~/.sakana/providers.json` で[複数のプロバイダー](../cli/README.md#multiple-providers)を有効にすると、`/model` で一覧を開くか、`/model provider/model` で直接切り替えられます。

### セッションの開始と再開

```sh
oms                        # カレントディレクトリで対話型 TUI を起動
oms -C /path/to/repo       # 指定したワークスペースで対話型 TUI を起動
oms resume                 # このワークスペースの過去セッション選択一覧を開く
oms resume --last          # 最も新しいセッションを直接再開
oms resume "auth refactor" # /rename で付けた名前や短縮セッション ID で直接再開
oms resume --last --fork   # セッション（名前・ID・--last で指定）のコピーで続行。元のセッションはそのまま
```

会話・ツール出力・添付ファイル・アーカイブ済みの会話は、作業ディレクトリの `.sakana/sessions/` に保存されます。対話モードの入力履歴は `.sakana/history.jsonl` にあります。同じディレクトリで `oms resume` を実行すると再開できます。

セッションを開く際、OMS は `.sakana/.gitignore` がなければ作成します。既定では `/sessions/`、`/history.jsonl`、`/relocation/`（Sakana Code から移動された記録用）、`/.gitignore`、書き込み中断時の一時ファイル（`/.oms-gitignore-*.tmp`）を除外し、プロジェクトの設定やスキルは共有できます。既存の `.sakana/.gitignore` は変更しないため、必要なパターンは手動で追加してください。読み取り専用などの理由で作成できなくてもセッションは続行します。

作業ディレクトリで `git ls-files -- .sakana/sessions .sakana/history.jsonl .sakana/relocation` を実行すると追跡済みの記録を、`git diff --cached --name-only -- .sakana` でステージ済みの変更を確認できます。除外設定は追跡を解除せず、過去のコミットの削除やバックアップも行いません。グローバルの索引・診断ログ・認証情報は対象外なので、`SAKANA_HOME` はリポジトリの外に置いてください。

対話モードは既定で全画面表示です。入力欄とステータスは下部に固定されます。ホイールまたは Page Up / Page Down で履歴を読む間、新しい出力が届いても表示位置は変わりません。Ctrl+End で最新の出力に戻れます。終了時にはシェルの画面とスクロールバックが復元されます。ターミナル標準の履歴・選択・検索を使う場合は `oms --classic` で起動してください。

### スラッシュコマンド

コンポーザーで `/` を入力すると、コマンドパレットが開きます（`↑`/`↓` で選択、`Tab` で補完、`Enter` で実行）：

| コマンド | 説明 |
| --- | --- |
| `/help` | 利用可能なスラッシュコマンドとキーショートカットの一覧を表示 |
| `/login` | サブスクリプションまたは API キーを選択。ChatGPT の再認証には `/login renew` を使用 |
| `/btw 質問`、`/btw`、F6 | 現在のプロバイダーに、ツールなしの一時的な質問を送ります。メインの処理は継続し、F6 なら下書きもそのままです。Esc または Ctrl+C は質問パネルだけを閉じます。送信するのは入力した質問と直近最大12件の操作の種類のみで、会話本文、ファイル名、ツールの出力や添付は含みません。必要な公開可能な情報は質問に書き添えてください。利用量は報告があればパネルに表示し、メインの計数や OMS の履歴には残りません。プロバイダー側の課金・保持の対象にはなり得ます。|
| `/status` | セッションID/名前、モデル、推論エフォート、ワークスペース、権限モード、ネットワーク、Web検索状態を表示 |
| `/usage` | プランの利用率および制限リセット日時の確認 |
| `/model [name]` | モデルと推論エフォートの選択ピッカーを開く（または直接指定） |
| `/effort [level]` | 推論エフォートを切り替え（`high`, `xhigh`） |
| `/plan [タスク]` | 実装の前に計画を確認し、現在の会話または新しい会話で実行する |
| `/goal [目標]` | セッションの目標を設定・確認。`pause` で一時停止、`resume` で再開、`clear` で解除 |
| `/init` | 作業ディレクトリに `AGENTS.md` がない場合に作成 |
| `/learn [指示]` | ルールまたはスキルを提案し、差分を確認してから承認・修正・破棄する |
| `/compact` | 会話コンテキストを要約圧縮してトークン容量を確保 |
| `/copy` | 直前の応答をクリップボードにコピー |
| `/edit [seed]` | `$VISUAL` または `$EDITOR` でプロンプトを下書き編集 |
| `/clear` | 画面をクリアして新しいチャットセッションを開始 |
| `/resume` | セッションピッカーを開き、このワークスペースの過去セッションに切り替え |
| `/fork` | 現在のセッションを新しいセッションにコピーして続行（元のセッションは `/resume` に残る） |
| `/rename <name>` | `/resume` で見つけやすいようにセッションに名前を付与（空文字で解除） |
| `/exit`（別名: `/quit`） | OMS を終了 |

### 実装前に計画を確認する（OMS）

対話型 CLI で `/plan` または `/plan パーサーが空のフィールドを読み飛ばす原因を調べる` のように入力します。計画中はフルアクセスで起動した場合でも、プロジェクト内のファイルの読み取りと範囲を限定した文字列検索しかできません。シェル実行、ファイル編集、Web 検索、プラグイン、サブエージェントは無効です。会話履歴は通常どおり保存されます。

計画がまとまったら、↑/↓ で選び Enter で決定します。長い計画は上にスクロールして確認できます。

- **Implement in this session**：これまでの会話や調査結果を引き継いで実装します。
- **Clear context and implement in a new session**：承認した計画だけを同じプロジェクトの新しい会話に引き継ぎます。元の会話は `/resume` から開けます。
- **Stay in Plan mode**（既定、Esc でも可）：計画を引き続き検討し、修正を依頼できます。

提案が通常の文章として返った場合は、`/plan` で実装に渡す文章を確認できます。提案ブロックが一つだけあれば、前後の説明は含めません。ブロックが空、不完全、または複数の場合は承認できません。`/plan reformat` で、計画を一つの完全な提案として再提示するよう依頼できます。

`/plan` で選択肢を再表示し、`/plan cancel` で実装せずに終了します。実装時は元の権限に戻るため、読み取り専用で起動していれば書き込めません。保存済みの議論を確認できない場合、実装は始まりません。計画はその場に残り、`/plan` で確認、`/copy` でコピーできます。再試行には改めて承認が必要です。保存した会話を再開しても計画モードは復元されず、自動で実装を始めることもありません。

### セッションの目標（OMS）

このフォークの対話型 CLI で、達成条件を含む目標を設定します。

```text
/goal 失敗しているパーサーのテストを修正し、テスト一式を実行して結果を報告する
/goal
/goal pause
/goal resume
/goal clear
```

`/goal`（または `/goal status`）で目標、状態、直近の報告、使用量を確認できます。目標はセッションごとに保存され、`oms resume` で開き直した後は `/goal resume` で作業を再開します。未完了の目標を置き換える場合は、先に `/goal clear` で解除します。会話履歴は消えません。

`@oms/goal` はモデルに `update_goal` で根拠を報告するよう求め、新しい進捗があれば次のターンに進みます。完了、作業の行き詰まり、中断（Esc、Ctrl+C）、報告の欠落・不正・繰り返しで停止します。達成の判断はモデルが行います。`/goal pause` は次のモデル呼び出し前に処理されます。実行中のリクエストを止めるには中断してください。既存の権限設定と自動継続の制限は変わりません。

開始または明示的な再開ごとに最大 8 ターン、モデル呼び出しは最大 32 回です。`/goal --tokens 20000 パーサーのテストを直す` のようにトークンの目安も指定できます。プロバイダーが報告した入出力の合計をターン間で判定するため、最後のターンで超過する場合があります。再開時に使用枠がリセットされます。ツール呼び出し対応モデルが必要です。バックグラウンド実行や `oms exec` には対応していません。

### セッションから学習する（OMS）

```text
/learn
/learn このプロジェクトでは vitest に --pool=forks を付ける
/learn show
/learn revise 結合テストだけを対象にする
/learn approve <id>
/learn reject
```

`/learn` は最近の会話を振り返り、訂正や成功した対処から再利用できる教訓を探します。該当しなければ何も提案しません。引数を指定した場合はその内容に絞ります。サブコマンドと同じ語で始まる指示は `/learn -- <指示>` と入力してください。対話型 CLI 専用です。

現在のモデルに、直近のユーザー・アシスタントの発言と対象範囲の既存ルール・スキルの抜粋を、量を制限して送信します。ツールやウェブ検索は使わず、ツール出力と添付ファイルは除外します。一般的な認証情報のパターンを除外しますが、秘密情報は含めないでください。

`learning_proposal.md` はメモリ内だけのプレビューです。分類、範囲、理由、対象ファイルと差分を表示します。ルールはプロジェクトの `AGENTS.md`、手順は `.agents/skills/<名前>/SKILL.md` が対象です。`.sakana/skills` を含め、既存の同名スキルがあればそちらを更新します。`/learn --global <指示>` ではホーム直下の同じスキルディレクトリを使います。グローバルな `AGENTS.md` は読み込まれません。

最新の ID を指定して `/learn approve <id>` を実行するまで書き込みません。`show` で再表示、`revise` で再提案（ID も更新）、`reject` で中止・破棄します。新しいプロンプト、セッションの切り替え、対象ファイルの変更で以前の承認は無効になります。読み取り専用の場合や、既定の workspace-write で保護されるスキルディレクトリは**プレビューのみ**です。必要なら確認後に手動で反映してください。権限や信頼設定は変更しません。スキル一覧は CLI を再起動すると更新されます。

### CLI キーボードショートカット

| キー | 操作 |
| --- | --- |
| `Enter` | プロンプトを送信（末尾が `\` の場合は改行を挿入） |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J` | 送信せずに改行を挿入 |
| `Up` / `Down` | 複数行の下書き内を行移動（先頭・末尾で行移動するとプロンプト入力履歴を呼び出し） |
| `Shift+Tab` | 実行中の切り替えには内蔵エンジンが必要です。`workspace-write` → `read-only` → Plan（利用可能な場合）。`/plan cancel` は直前の権限モードに戻します。次のキー操作は、`read-only` なら `workspace-write`、`workspace-write` なら `read-only` への切り替えです。`full-access` には切り替わりません。 |
| `Ctrl+L` | 利用可能なときに、下書きを残したままログインメニューを開く |
| `Ctrl+G` | 現在の下書きを `$VISUAL` または `$EDITOR` で編集 |
| `Ctrl+O` | ツール呼び出しビューを開く：`/` で検索、`n/N` で次・前の一致、`f/r` で失敗・実行中の呼び出しを絞り込む。`y/Y` で選択中のコマンド・記録済み出力を折り畳んだままコピー。`End` で最新の表示項目へ。`Esc` は検索を解除してからチャットに戻る（ターンは続行） |
| `Ctrl+Z` | 直前の入力を取り消す（Undo） |
| `Alt+Left` / `Alt+Right`（または `Alt+B` / `Alt+F`） | 単語単位でカーソルを前後に移動 |
| `Ctrl+A` / `Ctrl+E`（または `Home` / `End`） | 行頭 / 行末に移動 |
| `Ctrl+W` / `Alt+Backspace` | カーソル前の 1 単語を削除 |
| `Ctrl+U` / `Ctrl+K` | カーソル位置から行頭 / 行末まで一括削除 |
| `Esc` | 実行中の応答を中断、開いているモーダルパネルを閉じる、または 2 回押すと下書きを消去 |
| `Ctrl+C` | 実行中の中断、下書きの消去、入力欄が空の状態で 2 回押すと終了 |
| `Ctrl+D` | 実行中の中断、入力欄が空のときは直ちに終了 |

### 権限モードとサンドボックス

TUI 待機中に `Shift+Tab` を押すと、まず `workspace-write` から `read-only` に切り替わります。次に押すと利用可能なら Plan に入り、利用できない場合は `workspace-write` に戻ります。Plan は空でもショートカットだけでは終了しません。`/plan` で確認するか、`/plan cancel` で実行せずに終了してください。`read-only` から Plan に入った場合、終了後の次のキー操作は `workspace-write` への切り替えです。`workspace-write` から手入力の `/plan` で入った場合は、終了後は `workspace-write` に戻り、次のキー操作で `read-only` に切り替わります。`full-access` は起動時のみ選択でき、ショートカットでは抜けることしかできません。実行中の権限変更と Plan への移行では、保存済みの会話のみを引き継ぎます。ツール画像の一時データは引き継ぎません。カスタムエンジン、未処理の入力、保存が不完全な履歴、保存済みの接続先との不一致がある場合は、現在の会話とモードを維持します。起動時の権限モードは次のとおりです：

- **`workspace-write`（デフォルト）：** ファイル書き込みやシェル実行は対象ワークスペースおよび一時フォルダ内に制限されます。`.git/hooks`、`.git/config`、`.cargo/config.toml`、`.sakana` などの重要設定ファイルは書き換えから保護されます。シェルの外部ネットワーク接続は標準で許可されます（`--deny-network` で拒否可能）。
- **`read-only`：** ファイルの読み取りのみ可能で、書き込みは禁止されます。シェルの外部ネットワーク接続は標準で許可されます（`--deny-network` で拒否可能）。
- **`full-access`（または `--yolo`）：** OS のサンドボックス保護を無効化し、全領域へのアクセスを許可します。

Windows では現在、Read Only と Workspace Write で PowerShell コマンドを実行できません。Full Access ではサンドボックスの制限が解除されます。`oms doctor` で設定を確認できます。

macOS では、シェルのサンドボックス化に `/usr/bin/sandbox-exec` を使用します。Linux 6.2 以降では、Landlock と seccomp が常に適用されます。

`workspace-write` の保護を提供するには bubblewrap（`/usr/bin/bwrap`）が必要です。OMS は bubblewrap を同梱していないため、別途インストールしてください。

bubblewrap がインストールされていない、または実行できない場合、OMS は Landlock と seccomp のみにフォールバックし、サンドボックスの保護が弱まります。このモードでは、`.git/hooks`、`.git/config`、`.cargo/config.toml`、`.sakana` などの重要なワークスペース内パスがシェルコマンドによって変更される可能性があります。TUI の起動時に警告が表示されます。

現在のサンドボックス構成は `oms doctor` で確認できます。

---

## 2. ヘッドレス実行とスクリプト連携（`oms exec` / `-p`）

スクリプト、CI パイプライン、シェルの自動処理には、`oms exec` または短縮形 `-p` / `--prompt` を使用して 1 ターンを非対話形式で実行できます。

ヘッドレス実行では、リポジトリの指示を信頼確認なしで読み込みます。信頼できるコードにのみ使用してください。信頼できないコードを扱う場合は、機密情報にアクセスできない分離された CI ランナーを使用し、外部ネットワークアクセスを制限してください。`--deny-network` はシェルコマンドの通信を制限するもので、OMS 自体のモデル接続を制限するものではありません。

### ワンショット実行と標準入力パイプ

```sh
# プロンプトを直接引数として指定
oms exec "cargo test を実行して失敗したテストを修正して"
oms -p "core/src/engine のアーキテクチャ概要を説明して"

# 標準入力からパイプで渡す（プロンプトを省略するか '-' を指定）
echo "現在の git diff に潜むバグをレビューして" | oms -p
cat prompt.txt | oms exec -
```

ヘッドレスモードでは、処理状況やツールの実行経過は `stderr`（ターミナル接続時）に出力され、AI の最終回答本文のみが `stdout` に出力されます。

### JSON イベントストリームと出力ファイル保存

- **構造化 JSONL ストリーム（`--json`）：** セッション開始、ツール呼び出し、ストリーミング差分、トークン消費量、完了イベントを 1 行 1 JSON オブジェクトとして `stdout` に出力します：
  ```sh
  oms exec "core/src/lib.rs 内の公開構造体を一覧化して" --json
  ```
- **最終回答のファイル保存（`-o` / `--output-last-message <PATH>`）：** 最終回答テキストのみを直接指定したファイルに書き出します：
  ```sh
  oms exec "直近5つのコミットからリリースノートの下書きを作成して" -o RELEASE_NOTES.md
  ```

### CLI オプション一覧

対話型 `oms`、セッション再開 `oms resume`、ヘッドレス実行 `oms exec` / `-p` で共通して利用できる主なオプションです：

| オプション | 説明 |
| --- | --- |
| `-p, --prompt [PROMPT]` | ヘッドレスで 1 プロンプトを実行して終了（省略時または `-` で標準入力から読み取り） |
| `-C, --cwd <DIR>`（別名: `--cd`） | セッションの作業ディレクトリを指定 |
| `--model <NAME>` | 使用するモデルを指定（環境変数 `SAKANA_MODEL` より優先） |
| `--effort <NAME>` | 推論エフォートを指定: `high`, `xhigh`（環境変数 `SAKANA_REASONING_EFFORT` より優先） |
| `--permission-mode <MODE>` | サンドボックスモード: `read-only`, `workspace-write`, `full-access` |
| `--yolo` | `--permission-mode full-access` の短縮形（サンドボックス無効） |
| `--deny-network` | サンドボックス内のシェルからのネットワークアクセスを遮断（`read-only` と `workspace-write` の両方） |
| `--no-web-search` | プロバイダーの Web 検索ツールを無効化 |
| `--engine <ENGINE>` | エージェントループエンジン: `builtin`（デフォルト）または Wasm エンジンの `manifest.toml` パス |
| `--json` | 機械可読な JSONL イベント（`exec` / `-p`）または JSON 配列（`module list`）を出力 |
| `-o, --output-last-message <PATH>` | 最終回答のメッセージ本文を指定したファイルに書き出し（`exec` / `-p`） |

### 環境変数と保存先パス

#### 主な環境変数

| 環境変数 | 説明 |
| --- | --- |
| `SAKANA_API_KEY` | モデルリクエストの認証に使用する API キー（既定の API では必須） |
| `SAKANA_BASE_URL` | API ベース URL（デフォルト: `https://api.sakana.ai/v1`） |
| `SAKANA_PROVIDER` | 既定のプロバイダー ID（`chatgpt`、`deepseek` など） |
| `SAKANA_MODEL` | 既定のモデル ID または `provider/model` |
| `SAKANA_REASONING_EFFORT` | デフォルトの推論エフォート（`high`, `xhigh`） |
| `SAKANA_HOME` | ユーザー設定、セッション索引、ユーザー共通スキルの基底ディレクトリ（デフォルト: `~/.sakana`） |
| `SAKANA_THEME` | CLI の配色パレットを強制（`dark` または `light`） |

#### ユーザーとプロジェクトのファイル（`$SAKANA_HOME` のデフォルトは `~/.sakana`）

| パス | 用途 |
| --- | --- |
| `~/.sakana/config.toml` | ユーザー設定（デフォルトモデル、`[runtime.client] web_search`、Wasm ツール登録など） |
| `~/.sakana/credentials.json` | OS のキーチェーンを使わないビルドでの ChatGPT やプラグインの認証情報（Unix では `0600`）。 |
| `<project>/.sakana/sessions/<id>.jsonl` | 会話のログおよび実行イベント履歴 |
| `~/.sakana/skills/<name>/SKILL.md` | 全ワークスペースで読み込まれるユーザー共通スキル |
| `~/.agents/skills/<name>/SKILL.md` | 他のエージェントとも共有できるユーザー共通スキル |
| `<project>/.sakana/skills/<name>/SKILL.md` | プロジェクト個別スキル（同名のユーザースキルより優先） |
| `<project>/.agents/skills/<name>/SKILL.md` | リポジトリで共有できるプロジェクト個別スキル |
| `<project>/AGENTS.md` | エージェントのコンテキストに自動読み込みされるプロジェクト指示書 |
| `~/.sakana/cli-log.txt` | アプリケーションおよびランタイムの診断ログ |

同名のスキルはプロジェクト側がユーザー側より優先されます。同じスコープ内では `.agents/skills` が `.sakana/skills` より優先されます。

---

## 3. 設定ファイル仕様（`config.toml`）

OMS は、ユーザー共通およびプロジェクト個別で、手動編集できる TOML 形式の設定ファイルをサポートしています。API キーや認証トークンは `config.toml` に保存されません。

### 設定の優先順位

複数の方法で指定できる項目の優先順位は、高い順に、明示的な CLI オプション、環境変数、該当する設定ファイル、組み込みの既定値です。2 種類の設定ファイルは対象が異なります。プロジェクト設定はミドルウェアの有効化のみを制御し、グローバル設定を上書きしません。

### 設定ファイルの場所とスコープ

| スコープ | 配置パス | 用途と動作 |
| --- | --- | --- |
| **グローバル / ユーザ** | `~/.sakana/config.toml`<br>（または `$SAKANA_HOME/config.toml`） | すべてのワークスペース共通。主な設定は `[runtime.client]`、`[runtime.context]`、`[runtime.tool_activation]`、`[runtime.tool_services]`、`[runtime.component_parameters]` です。 |
| **プロジェクト / ワークスペース** | `<workspace>/.sakana/config.toml` | リポジトリにコミットして共有できます。そのワークスペースの `[runtime.middleware_activation]` を制御します。全体設定が有効であれば、明示的に無効化していないミドルウェアは有効です。 |

> **セキュリティに関する注意：** API キーや秘密情報を `config.toml` に記述しないでください。CLI のモデル用キーはプロバイダーの環境変数に設定してください。

### 設定キー一覧

設定項目はすべて `[runtime.<セクション>]` テーブル配下に整理されています。あるセクションを保存しても、他の `[runtime.*]` セクションはそのまま保持されます。

| セクション | キー | 型 | デフォルト値 | スコープ | 説明 |
| --- | --- | --- | --- | --- | --- |
| `[runtime.client]` | `web_search` | boolean | `true` | グローバル | CLI におけるプロバイダー側 Web 検索ツールの既定の利用可否。`false` にすると CLI 実行時の Web 検索を無効化します（実行時に `--no-web-search` で一時的に無効化も可能）。 |
| `[runtime.context]` | `auto_compact_tokens` | integer | モデルから自動算出 | グローバル | 会話履歴の自動要約（コンパクション）を開始するトークン数閾値。未設定の場合は選択中のモデルのコンテキスト長から自動算出されます。 |
| `[runtime.context]` | `compact_keep_recent_tokens` | integer | 0（無効） | グローバル | 通常の要約時に、組み込みエンジンの現在のセッションで正常に完了した直前のターンが対象条件を満たすファイル読み取り専用のやり取りであり、予算内に収まる場合に限り、その `read_file` のテキスト出力（読み取りツール自体のページングや行の切り詰め通知を含む）を保持します。それ以前のターンは探索しません。ネイティブ読み取りの成功記録は、ファイル全体を読み取ったことの証明ではありません。標準 Chat コーデックかつ厳密に認識できるイベント形式に限定されます（xAI、Groq、Mistral はこのコーデックを使用しますが、プロバイダー固有の拡張や不明なフィールドがあるターンでは保持されないことがあります）。過去のセッションから復元した読み取りは新規保持の対象外です。概算トークン数の上限は 4,096 かつ要約閾値の 1/8。要約のタイミングは変わりません。非公開のプロバイダー状態、ミドルウェアによる読み取りの介入や書き換え、ホストによる出力の切り詰め、中断、他のツールとの混在、予算超過がある場合は保持しません。 |
| `[runtime.tool_activation.modules]` | `"<module-id>"` | boolean | モジュール既定値 | グローバル | ツールモジュール ID（`"@std/fs"`、`"@std/shell"`、`"@std/continue"` など）ごとに有効（`true`）または無効（`false`）を指定します。未指定のモジュールは各モジュールの既定値に従います。 |
| `[runtime.tool_services."<module-id>"]` | `"<service-id>"` | boolean | マニフェスト既定値 | グローバル | 複数サービスを持つツールモジュール（Google Workspace 等）のサービス単位での有効／無効切り替え。 |
| `[runtime.component_parameters.components."<module-id>"]` | `<parameter-name>` | string / integer / boolean | マニフェスト既定値 | グローバル | 拡張機能マニフェストの `[parameters]` で定義されたパラメータの上書き（例: `@std/output-limit` の `max_bytes = 40000`）。 |
| `[runtime.middleware_activation]` | `enabled` | boolean | `true` | プロジェクト | ワークスペース内の全ミドルウェアのマスター切り替え。`false` に設定するとこのプロジェクトでのすべてのミドルウェアの実行を停止します。 |
| `[runtime.middleware_activation.modules]` | `"<module-id>"` | boolean | `true`（オプトアウト） | プロジェクト | プロジェクト内でのミドルウェアモジュールごとの有効化。未指定のモジュールは有効なまま維持され、特定のモジュールを `false` で無効化できます。 |

### 設定例

#### グローバル設定例（`~/.sakana/config.toml`）

```toml
# ~/.sakana/config.toml — ユーザー共通設定

[runtime.client]
# CLI で Web 検索ツールを既定で有効化（または無効化）
web_search = true

[runtime.context]
# 会話履歴の自動要約をトリガーするトークン閾値を明示的に指定
auto_compact_tokens = 272000

[runtime.tool_activation.modules]
# 各種ツールの個別有効化・無効化
"@std/fs" = true
"@std/shell" = true
"@std/continue" = false

[runtime.component_parameters.components."@std/output-limit"]
# @std/output-limit の max_bytes 上書き（1024 未満の値は 1024 に切り上げられます）
max_bytes = 40000
```

#### プロジェクト個別設定例（`<workspace>/.sakana/config.toml`）

```toml
# .sakana/config.toml — プロジェクト個別設定（Git コミット対象）

[runtime.middleware_activation]
# このリポジトリでミドルウェアを有効化
enabled = true

[runtime.middleware_activation.modules]
# 特定のミドルウェアのみオプトアウト（無効化）
"@std/agents-md-loader" = true
"@std/read-before-write" = true
"@std/output-limit" = false
```

### 読み取り専用のコードモード

新しいセッションでは、`/plan` 以外でモデル用の `code` ツールを設定なしで使えます。
無効にする場合は、`~/.sakana/config.toml`（または `$SAKANA_HOME/config.toml`）の
ユーザー設定に次の項目を追加し、新しいセッションを開始してください。項目を削除すると
既定の動作に戻ります。プロジェクト設定からは変更できません。書き込み用の
`code_edit` は別のツールで、既定では無効です。

```toml
[runtime.tool_activation.modules]
"@std/codemode" = false
```

スラッシュコマンドではなく、たとえば
「code で src 直下の Rust ファイルを調べ、TODO を含む行数だけを集計して」
のように依頼できます。ツールは JSON の `code` 文字列として JavaScript の
非同期関数の本体を受け取ります。

```js
const paths = (await tools.ls({path: "src"})).filter(p => p.endsWith(".rs"));
return await Promise.all(paths.slice(0, 31).map(async name => ({
    name,
    lines: (await tools.grep({path: "src/" + name, pattern: "TODO"})).length
})));
```

[Pi の codemode](https://github.com/earendil-works/pi/blob/01ff087bc6b839e10ddb984d2d59cb1ded8a0245/packages/coding-agent/docs/codemode.md)
と同様、呼び出しごとに新しい QuickJS 環境を使います。ループ、絞り込み、
`Promise.allSettled` による個別のエラー処理が可能です。成功時にモデルへ返すのは
`text(value)` の出力と最後の戻り値だけです。通常の呼び出しでは状態を共有しません。

モデルは同じセッションで中間結果を再利用するときだけ、たとえば
`{"state":"use","code":"state.values = [2,4,6]"}`、
次に `{"state":"use","code":"return Math.max(...state.values)"}` と指定します。
保持されるのは `state` オブジェクトの内容（UTF-8 JSON で最大 8 KiB）のみです。
`{"state":"inspect"}` で表示、`{"state":"reset"}` で消去できます。
セッション終了時や権限・エージェント切替時に消去され、再開や分岐でも引き継がれません。
ミドルウェアの登録・再読込や設定値の再読込でも古い状態・実行中の操作は無効になります。
状態を使う内部呼び出しの監査には、ミドルウェア操作の種類を残し、変更前後の値は保存しません。
ツール引数や表示済みの内容は通常どおり履歴に残り得ます。
失敗・中断・上限超過では更新されず、同時更新の競合時は再試行が必要です。
ツールや実行権限は保存されず、`code_edit` からは利用できません。

- 大きなファイルの一部は `await tools.read({path, offset: 101, limit: 8})` で
  読めます。指定した行の UTF-8 テキストを返します。範囲指定時の開始行は
  既定で 1、行数は既定で 32 行（最大 48 行）です。末尾を過ぎると空文字列、
  走査が 4 MiB を超える場合や指定行が切り詰められる場合はエラーになります。
- `await tools.read({path})`（別名 `read_file`）は UTF-8 テキスト、
  `tools.grep({path, pattern})` は指定した文字列を含む行、
  `tools.ls({path: "."})` は直下の名前（ディレクトリの末尾は `/`）を返します。
  一覧は 16 KiB までです。対象が多いときは `tools.ls({path, prefix})` で名前の先頭を
  指定できます。結果フィルターが JSON を別のテキストに変えた場合、元の名前を返さず
  エラーにします。
- 対象はプロジェクト内の相対パスのみです。フルアクセスでも隠しファイル、
  シンボリックリンク、親ディレクトリの指定は許可されません。ファイルモジュール、
  `read_file`、セッション権限、ツールの実行制御と結果フィルターが適用されます。
  フィルターが読み取り結果を省略したと明示した場合、`read`、`read_file`、`grep` は
  不完全なデータを完全な結果として扱わないよう、エラーを返します。内部の読み取りは
  ファイル全体の上書きを許可する条件にはなりません。`/plan` では利用できません。
- シェル、編集、ネットワーク、他のツール、外部モジュール、Node は利用できません。
  通常のツールやサブエージェントを置き換えるものではありません。
- 上限はソースと最終出力が各 16 KiB（出力の省略時は明示）、実行時間 5 秒、
  JS ヒープ 16 MiB、WebAssembly メモリ 32 MiB、リクエスト 32 件（同時 4 件）、
  ページ指定なしの場合はファイルあたり 128 KiB、ディレクトリあたり 1,024 項目です。
