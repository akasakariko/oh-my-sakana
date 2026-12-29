# Stable と Nightly のインストール

管理型インストールを利用するには、その役割に対応する Stable リリースが実際に公開されている必要があります。新しいインストーラーを取得しただけでは、古い公開済みバイナリが管理型インストールに対応することはありません。

新規の既定インストールは Stable を選びます。対応する引き継ぎ用バイナリであれば、macOS/Linux では `~/.oms-managed`、Windows では `$HOME\oms-managed-v2` に新規管理型インストールを作成します。既存の通常インストールは従来の Stable 更新方法と配置を維持します。チャネルを明示せずに独自のインストール先を指定する場合も従来方式を維持します。勝手に移行したり、管理型インストールを上書きしたりしません。

## チャネルを明示する

まだ存在しない新しいディレクトリを指定します。macOS/Linux で Nightly を明示する例：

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

管理型 Stable を明示するには `nightly` を `stable` に変更します。別の新規ディレクトリを使う場合は、事前に `OMS_INSTALL_DIR` を設定してください。Windows では末尾の名前を `oms-managed-v2` とし、固定のローカル NTFS ボリューム、信頼できる親ディレクトリを使用し、途中のリパースポイントを避ける必要があります。Windows の管理型インストールでは、この予約名の大文字・小文字を区別しません。同じ親ディレクトリの設定先にその表記違いを使わないでください。旧バイナリが非対応だったり対象ディレクトリが既に存在したりする場合は、明示的なインストールを拒否し、Stable に黙って切り替えることはありません。インストーラーが表示した実際のパスを他の OMS より先に PATH に追加します。`command -v oms` または `Get-Command oms` で確認できます。

## 確認・更新・切り替え

```sh
oms update --check
oms update --check --channel nightly
oms update --check --channel stable
oms update
oms update --channel nightly
oms update --channel stable
```

チャネルは管理型インストール自体に保存され、再起動後も維持されます。その後に通常のアプリケーションプロファイルを変更しても、インストールチャネルは変更されません。`oms update` は保存済みチャネルに従います。`--check` はメタデータのみを確認し、実行ファイルのダウンロードやチャネルの変更は行いません。対応版の `oms update --check --channel nightly --verify-metadata` は選択されたリリースとアセットのメタデータを確認しますが、バイナリのダウンロードや検証が完了したことを示すものではありません。

Stable は GitHub Latest の通常の SemVer リリース、Nightly は公開済みの正規 Nightly プレリリース（`vMAJOR.MINOR.PATCH-nightly.YYYYMMDD.N`）を公開日時ではなく SemVer で選びます。明示的なチャネル切り替えでは意図的により低い SemVer を選ぶ場合がありますが、同じチャネル内でダウングレードすることはありません。コーディネーターは公式アセットと実際の実行ファイルの同一性を検証してから有効化します。失敗または拒否された場合、現在有効なバージョンやチャネルを変更しません。新しいワーカーを使うには OMS セッションを再起動してください。

管理型の対話セッションは保存済みチャネルの手動更新を提案できます。管理型ではない旧 Nightly は対応していればメタデータを参照できますが、自己更新や切り替えはできません。旧 Stable は既存の更新方法を維持します。ソースビルドは再ビルドしてください。

## 旧バージョンの保持

過去のワーカーバイナリは実行中の旧セッションから使われる可能性があるため保持されます。有効化した異なるバージョンごとに、おおむねバイナリ一つ分の追加ディスク容量を使用します。自動世代削除や手動ロールバックコマンドはありません。個別のワーカーや記録を削除しないでください。整理する場合はそのインストールの全 OMS プロセスを停止し、別の新規専用ディレクトリに対応版をインストールし、パスとセッションを確認してから退役インストール専用のディレクトリのみを削除します。共有の `~/.sakana` プロファイルや別インストールの状態は削除しないでください。

[English](RELEASE_CHANNELS.md) · [中文](RELEASE_CHANNELS_ZH.md)
