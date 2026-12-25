<div align="center">
  <img src="assets/logo.svg" alt="agy-openviking logo" width="96" height="96" />
  <h1>agy-openviking</h1>
  <p>Google Antigravity CLI（<code>agy</code>）で OpenViking の長期メモリと階層型の <code>viking://</code> コンテキストファイルシステムを使えるようにする、Rust 製のプラグインです。Node.js は必要ありません。</p>

  <p>
    <a href="https://github.com/JamCh01/agy-openviking/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/JamCh01/agy-openviking/ci.yml?branch=main&label=CI&logo=github" alt="CI Status" /></a>
    <a href="https://github.com/JamCh01/agy-openviking/releases"><img src="https://img.shields.io/github/v/release/JamCh01/agy-openviking?logo=github" alt="GitHub Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache-2.0" /></a>
    <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2021_Edition-DEA584?logo=rust&logoColor=white" alt="Rust 2021 Edition" /></a>
  </p>

  <p>
    <a href="README.md">English</a> | <a href="README.zh-CN.md">简体中文</a> | <a href="README.zh-TW.md">繁體中文</a> | <strong>日本語</strong>
  </p>
</div>

---

## 目次

- [背景](#背景)
- [インストール](#インストール)
- [使い方と設定](#使い方と設定)
- [アーキテクチャとコンポーネント](#アーキテクチャとコンポーネント)
- [公式プラグインとの比較](#公式プラグインとの比較)
- [関連プロジェクト](#関連プロジェクト)
- [メンテナーとコントリビューション](#メンテナーとコントリビューション)
- [ライセンス](#ライセンス)

## 背景

[OpenViking](https://github.com/volcengine/OpenViking) は、エージェントの長期メモリ、チームのドキュメント、再利用できるスキル、コンパイル済みのアーキテクチャルールを、1 つの仮想ファイルシステム `viking://` にまとめて保管します。内容は階層に分かれていて、エージェントは浅い層から順に読めます：**L0（要約）-> L1（概要）-> L2（本文）**。

`agy-openviking`（`ov-agy`）は、agy が用意している 5 つの拡張手段（**MCP サーバー、ライフサイクルフック、サブエージェント、スキル、ルール**）をすべて使って、OpenViking を Google Antigravity CLI（`agy`）につなぎます。Rust 製の単一のネイティブバイナリで、**実行時に Node.js も Python も必要ありません**。

- **agy の動作を妨げません。** `PreToolUse` はファイル操作のたびに、`Stop` はターンが終わるたびに動きます。どちらも非同期ランタイムを起動せずに同期実行され、フック自体の処理は `< 1 ms` です。すべてのフックはネットワークタイムアウトと設定エラーを捕捉し、終了コード `0` で安全なフォールバック JSON を返します。そのため、OpenViking がオフラインでも `agy` は動き続けます。
- **リコールはユーザーの 1 ターンにつき 1 回です。** ターンの最初のモデル呼び出しで、現在の入力とログのステップをもとにリコールします。ツールループ（`invocationNum > 0`）とモデル応答後の再開ではリコールしません。
- **同じリポジトリは、どこにチェックアウトしても同じものとして扱います。** リンクされた Git ワークツリーは `gitdir:` と `commondir` をたどって共有の `.git/config` を見つけ、SSH（`git@github.com:Org/Repo.git`）と HTTPS（`https://github.com/Org/Repo.git`）のリモート URL は同じリポジトリ `peer` ID になります。
- **リコールしたメモリを新しいメモリとして保存し直しません。** 独立したバックグラウンドの worker が、ターンを保存する前に、注入した `<openviking-context>`、`<openviking-session>`、`<available-skills>` のブロックを取り除きます。
- **サーバーの停止中はメッセージをキューに入れます。** 未送信のメッセージは JSONL の先行書き込みログ `wal/<scope>/pending.jsonl`（`fs4` でロック、最大 `10 MiB`）で待ち、サーバーが復旧すると送られます。

## インストール

### 前提条件

1. macOS または Linux 上の **Google Antigravity CLI（`agy`）**。Intel Mac 向けのビルド済みバイナリはないため、[ソースからビルド](#ソースからのビルドローカル開発)してください。Windows は未検証です。フックと MCP サーバーは `sh ./scripts/ov-agy` を起動するため、Git for Windows の `sh` が `PATH` 上に必要です（インストール時に「Use Git and optional Unix tools from the Command Prompt」を選んでください）。
2. **OpenViking サーバー**。ローカル（`http://127.0.0.1:1933`）で動いているか、HTTPS で接続できる必要があります。
   - **アイドル時のコミット**：agy にはセッション終了イベントがないため、アイドル状態になった会話はサーバーにコミットさせます。それには OpenViking 0.4.14 以降と、サーバーの `ov.conf` の `"memory": {"session_auto_commit": {"enabled": true}}` が必要です。
   - **TLS**：`ov-agy` は rustls を使い、同梱の Mozilla ルート証明書と OS の証明書ストア（macOS のキーチェーン、Linux の CA バンドル、Windows の証明書ストア。`SSL_CERT_FILE` / `SSL_CERT_DIR` を設定するとストアの代わりにそれを使います）を信頼します。ストアにないプライベート CA は、その PEM ファイルを `OPENVIKING_CA_CERTS` に指定してください。サーバーが自己署名証明書を使っている場合は、その証明書を指定します。証明書の `subjectAltName` にサーバーのホスト名が必要です。証明書が拒否されたときは、`ov-agy doctor` が理由を示します。

### ワンライナーでのリモートインストール

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

agy の `/plugin` マーケットプレイスには Google が選んだカタログしか表示されません。そのため、このプラグインは GitHub リポジトリからインストールします。ローカルディレクトリからも可能です（後述）。

> [!NOTE]
> OpenViking も公式の Antigravity 連携として `openviking-memory` プラグイン（`curl -fsSL https://openviking.ai/install | bash -s -- --harness antigravity`）を提供しています。インストールするのはどちらか一方だけにしてください。両方を入れると、すべてのターンでリコールとキャプチャが 2 回ずつ行われて `agy-…` と `ag-…` のセッションに記録され、agy にはすべての OpenViking ツールが 2 つずつ並びます。`ov-agy doctor` は 2 つ目の連携を報告します。自分の `~/.gemini/config/mcp_config.json` に書いた OpenViking サーバーも対象です。
>
> - 公式プラグインの削除：`curl -fsSL https://openviking.ai/install | bash -s -- --uninstall --yes --harness antigravity`
> - このプラグインの削除：`agy plugin uninstall openviking`

ローカルでビルドしたバイナリがない場合、`./scripts/ov-agy` は初回の起動時にビルド済みバイナリをダウンロードします。

1. `.antigravity-plugin/plugin.json` からプラグインの `version` を読みます。
2. そのバージョンとプラットフォームに合うアーカイブ（`aarch64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`、`x86_64-pc-windows-msvc`）を専用の一時ディレクトリにダウンロードします。
3. アーカイブの **SHA-256** を `checksums.txt` と照合します。
4. アトミックなリネーム（`mv -f`）で実行ファイルを `${PLUGIN_DATA}/bin/ov-agy-v<version>` に置きます。そのため `mcp-proxy` と `SessionStart` が同時に起動しても競合しません。

MCP サーバーはこのダウンロードを待ちますが、フックは待ちません。古い agy（CLI 1.5.25 より前、デスクトップアプリ 2.39.0 より前）は、`PreToolUse` フックがタイムアウトするとツール呼び出しを失敗させるためです。バイナリがキャッシュされるまで、各フックはすぐに応答し（`PreToolUse` は `ask`、それ以外は `{}`）、バックグラウンドのダウンロードを 1 回だけ始めます。

### 更新

agy はプラグインを更新しません。そこで `ov-agy` は、新しい会話が始まるときに、最新のリリースをバックグラウンドで GitHub に問い合わせます。問い合わせは 1 日に 1 回まで、失敗している間は 1 時間に 1 回までです。新しいバージョンがあれば、会話の最初に 1 行で知らせます（1 日に 1 回まで）。この行はユーザーにだけ見え、モデルには渡りません。`ov-agy status`、`ov-agy doctor`、ステータスバーにも表示します。インストールするには次を実行します。

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy update
```

このコマンドは、新しいバイナリをダウンロードし、SHA-256 を照合して試しに実行してから、agy にそのリリースをインストールさせます。agy はプラグインのディレクトリを丸ごと置き換えます。そのため、そこに自分で変更または追加したものがあると、コマンドは中止します。途中で失敗しても、インストール済みのバージョンは残ります。開いている会話では、終わるまで古い MCP サーバーが使われることがあります。`--check` を付けると、最新のバージョンを表示するだけです。

自動で何をするかは、個人の設定の `updates` か環境変数 `OPENVIKING_UPDATES` で決まります。

- `notify`（デフォルト）：新しいバージョンを知らせます。
- `auto`：バックグラウンドでインストールもして、次の会話の最初に知らせます。新しいリリースのコードは、内容を確かめる前に手元のマシンで動くことになります。メジャーバージョンが変わるときは知らせるだけです。
- `off`：新しいバージョンを問い合わせません。`ov-agy update` は使えます。

リポジトリ内の設定ファイルからは指定できません。問い合わせで GitHub に伝えるのは、今のバージョンだけです。ソースからビルドしたプラグインでは問い合わせず、`update` も置き換えません。0.4.1 以前のバージョンは自分を更新できないので、上のインストールコマンドをもう一度実行してください。古いバージョンに戻すには、`agy plugin install https://github.com/JamCh01/agy-openviking/tree/v0.4.1` のようにタグを指定します。`auto` を使っている場合は先に変えてください。そのままだと、また最新のバージョンになります。

### 制限のあるネットワークとミラー

中国本土、社内ネットワーク、隔離された環境では、`OPENVIKING_RELEASE_BASE_URL` に GitHub Release のファイルのミラーまたはプロキシの URL を指定します。URL の中の `{version}` はバージョンを表します。そこに `ov-agy-v<version>-<target>.tar.gz` / `.zip` と `checksums.txt` が必要です。

```bash
export OPENVIKING_RELEASE_BASE_URL="https://mirror.example.com/JamCh01/agy-openviking/releases/download/v{version}"
```

URL に決まったバージョンを書くと、`ov-agy` は新しいバージョンのファイルを見つけられず、更新も知らせません。新しいバージョンの問い合わせと agy によるインストールには、github.com への接続が必要です。

### ソースからのビルド（ローカル開発）

安定版の Rust ツールチェーン（`cargo`、Rust 2021 edition）が必要です。

```bash
git clone https://github.com/JamCh01/agy-openviking.git
cd agy-openviking
cargo build --release
agy plugin validate --strict .
agy plugin install .
```

プラグインのディレクトリに `target/release/ov-agy`（または `target/debug/ov-agy`）があれば、`./scripts/ov-agy` はそれを直接実行し、何もダウンロードしません。

## 使い方と設定

### クイック設定（`~/.openviking/ovcli.conf`）

プラグインの setup コマンドは URL とキーを尋ね、サーバーで確認（接続できるか、キーが有効か、root キーでないか）してから、`~/.openviking/ovcli.conf` にマージします。以前のファイルは `ovcli.conf.bak-<time>` として残ります。どちらもパーミッションは 0600 です。

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy setup
# without prompts, keeping the key out of shell history:
printf '%s\n' "$OV_KEY" | ~/.gemini/config/plugins/openviking/scripts/ov-agy setup --url https://ov.example.com --api-key-stdin --yes
```

`--dry-run` はキーを伏せてマージ後のファイルを表示し、`--no-verify` はサーバーでの確認を省きます。OpenViking CLI の `ov config` も同じファイルに書き込みます。手で書く場合は `~/.openviking/ovcli.conf`（`chmod 600`）を作成します。

```json
{
  "url": "http://127.0.0.1:1933",
  "api_key": "your-user-or-admin-api-key",
  "plugin": {
    "antigravity": {
      "enabled": true
    }
  }
}
```

> [!WARNING]
> **`/mcp` に `server.root_api_key` を使わないでください。** OpenViking がこのキー（`ov.conf` にあります）を受け付けるのはクラスター管理だけで、`/mcp` とテナントのメモリ API では `403 Forbidden` で拒否します。`ov config` で **User**（またはテナントの **Admin**）API キーを設定するか、`127.0.0.1:1933` で認証なしで動くローカルの OpenViking に接続してください。

### コマンド

| コマンド | 内容 |
| :--- | :--- |
| `ov-agy doctor` | インストール、設定、サーバー、直近のアクティビティを確認し、問題ごとに直し方を示します。同じ agy に 2 つ目の OpenViking 連携があれば、それも指摘します。 |
| `ov-agy status` | プラグインが今何をしているかを 1 画面で表示します。 |
| `ov-agy statusline` | agy のステータスバーに表示する 1 行を出力します（後述）。 |
| `ov-agy setup` | 確認済みの URL とキーを `ovcli.conf` に書き込みます（前述）。 |
| `ov-agy update` | プラグインの最新のリリースをインストールします。`--check` を付けると、最新のバージョンを表示するだけです（[更新](#更新)を参照）。 |
| `ov-agy recall [質問]` | 自動リコールと同じ方法で検索し、結果を説明します（[リコールと抽出の確認](#リコールと抽出の確認)を参照）。 |
| `ov-agy learned [id]` | 会話の各コミットがどのメモリを追加、変更、削除したかを表示します（[リコールと抽出の確認](#リコールと抽出の確認)を参照）。 |
| `ov-agy retry [id]` | メモリを抽出できなかったコミットを一覧表示します。`--yes` を付けると、サーバーに抽出をやり直させます。 |
| `ov-agy forget [id]` | ある会話について OpenViking が保持している内容を表示します。`--yes` を付けると削除します（[保存済みの会話の削除](#保存済みの会話の削除)を参照）。 |
| `ov-agy import [id]` | プラグインが一度もキャプチャしていない agy の会話を一覧表示します。`--yes` を付けると OpenViking に送ります（[以前の会話の取り込み](#以前の会話の取り込み)を参照）。 |
| `ov-agy redact <ファイル>` | テキストを、認証情報をマスクした後の形で出力します。 |
| `ov-agy rule-search` | タスクに適用されるチームルール（コンパイル済み）を表示します。`/ov-rule-search` スキルが使います。 |

ターミナルでは、ランチャーのフルパスで実行します。

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor --json
~/.gemini/config/plugins/openviking/scripts/ov-agy status
~/.gemini/config/plugins/openviking/scripts/ov-agy status --host desktop
```

agy は CLI、デスクトップアプリ、IDE ごとに別々のプラグインデータを持ちます。`doctor` と `status` は最後に使われたデータを読みます。会話の中で実行したときは、その会話を保持しているデータを読みます。`--host cli`、`desktop`、`ide`、`all` で指定することもできます。プラグインが動いたことのない製品を指定すると、終了コードは 2 です。

`doctor` は結果を ok/info/warn/fail で示し、次の 5 つに分けて報告します。

- **プラグインのインストール**：マニフェスト、直近の更新の問い合わせ、フック、ランチャー、MCP エントリ、agy で有効になっているか、ほかの OpenViking 連携。
- **設定**：設定の読み込み元、URL のチェック、伏せたキー、root キーの誤用チェック、peer、各種スイッチ、プロキシの環境変数、TLS ルート証明書。
- **サーバー**：`/health` とキーに対応する ID、`/ready`、`/api/v1/system/status`、`viking://~/memories` の読み取り、MCP `tools/list`。このマシン上のサーバーでは、プラグインだけが読む `ov.conf` の設定、アイドル時のコミットを無効のままにする設定、そのポートで何かが待ち受けているかも確認します。
- **メモリの抽出**：直近 7 日間のコミットのうち、抽出に成功したもの、失敗したもの、実行中のものの件数と、失敗の理由。
- **直近のアクティビティ**：直近の注入、リコールとそれに応答した経路、キャプチャ、オフラインキュー、デバッグログ内のフックエラー。

失敗したチェックがあると、テキストのレポートは終了コード 1 で終わります。`--json` は終了コード 0 で、`ok` を含みます。

`statusline` は agy CLI のステータスバー用です。`OpenViking capturing · recall 4 memories, 0.8 s` のような 1 行を出力し、この会話をキャプチャしているか、直近のリコールで何が見つかったか、オフラインキューで何件が送信を待っているか、インストールできるプラグインの新しいバージョンがあるかを示します。読み取るのはローカルファイルだけです。有効にするには、次の内容を `~/.gemini/antigravity-cli/settings.json` に追加します。

```json
{
  "statusLine": {
    "type": "command",
    "command": "sh ~/.gemini/config/plugins/openviking/scripts/ov-agy statusline",
    "stack_with_default": true
  }
}
```

### リコールと抽出の確認

`ov-agy recall "<質問>"` は、その文を agy に送ったときの自動リコールと同じ検索を、現在のディレクトリの設定で行います。送ったクエリ、各結果のスコアと出どころ（このプロジェクト、別のプロジェクト、共有）、省いたもの、かかった時間を表示します。自動リコールが検索しないメッセージなら、その理由を示します。`--show` を付けると、agy に渡すテキストも出力します。リコールを無効にしているときも使えます。この検索はどの会話にも属しません。サーバーにセッションを残さず、手元のファイルも書き換えません。会話ですでに渡したメモリも除きません。

コミットのたびに、OpenViking は新しいメッセージからバックグラウンドでメモリを抽出します。`ov-agy learned <id>` は、会話のコミットごとに、追加、変更、削除されたメモリを示します。`--diff` を付けると、変更された行も表示します。id を省くと実行中の会話を対象にし、なければ最近の会話を一覧表示します。

抽出は、サーバーが使う言語モデルが上限に達したときなどに失敗することがあります。サーバーは自分からはやり直さず、後のコミットは自分のメッセージしか処理しません。`ov-agy doctor` は直近 7 日間の失敗の件数を、`ov-agy retry` は失敗したコミットとその理由を示します（`--days N` でさらに前まで調べます）。理由がモデルの出力上限の場合は、どちらも変更すべきサーバーの設定を示します。`--yes` を付けると、サーバーは古い失敗から順に 1 つずつ抽出し直します（OpenViking 0.5.4 以降）。1 つのコミットにつきモデルを数回呼び出し、数分かかります。`--limit N` を付けると N 個で止まります。レート制限、使い切ったクォータ、拒否されたキーのように次のコミットでも起きる失敗に当たったときと、2 回続けて失敗したときも、コマンドは止まります。

OpenViking 0.6.0 以降は、数日間使われていないセッションを削除できます。削除するのは依頼があったとき（`ov task emit --task-type directory_expire`）だけで、自動では行いません。削除後は、`learned` と `forget` がセッションがなくなったことと考えられる理由を伝えます。`retry` ではそのコミットが見つからず、`forget --memories` ではどのメモリがそこから作られたかを判断できなくなります。会話を続けると、プラグインがセッションを作り直します。

### 以前の会話の取り込み

`ov-agy import` は、プラグインを入れる前のものなど、まだ一度もキャプチャしていない agy の会話を対象にします。

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy import         # 取り込める会話を一覧表示（何も送信しない）
~/.gemini/config/plugins/openviking/scripts/ov-agy import --yes   # 古い順に 5 件を OpenViking に送る
```

件数は `--limit N` で変えられます。`--folder DIR` を付けると、そのディレクトリとその下で行った会話だけ、`import <id> --yes` なら指定した会話だけを対象にします。会話を 1 つ送るたびに、OpenViking がメモリを抽出し終えるのを待ってから次を送ります。1 回の抽出には、モデルの呼び出しが数回と、数分の時間がかかります。抽出に失敗したときにコマンドが止まる条件は `ov-agy retry` と同じです。取り込んだ会話を後で続けると、新しい分を通常どおりキャプチャします。

取り込みには、通常のキャプチャと同じく現在の設定を使います。非公開のターンは送らず、キャプチャを無効にしたディレクトリの会話は飛ばし、`redactSecrets` が有効なら先に認証情報を取り除きます。`{branch}` を含むイベントタグは付けません。当時のブランチがわからないためです。ディレクトリがもう存在しない会話（どのプロジェクトのものか判断できません）、サブエージェントの会話、直近 30 分以内に変更された会話、OpenViking にすでにある会話は取り込みません。一覧には、それぞれの件数を示します。

### スキルとサブエージェント

- **`/ov-doctor`**：`ov-agy doctor` を実行し、プラグインの状態と設定を確認します。
- **`openviking-memory` と `openviking-skills`**：Codex や Claude Code のプラグインと同じく、モデルが自分で呼び出します。前者は、コンテキスト検索・`find`・リスト検索・`grep` の使い分け、`viking://` URI の読み方、書き込むべきときと書き込まないほうがよいとき、メモリの保存先を扱います。後者は、OpenViking に保存したスキルの検索、利用、作成、共有、移行を扱います。
- **`/ov-ingest`**：Web ドキュメント、ローカルの仕様書、Git リポジトリを `viking://resources/...` に取り込む（`add_resource`）か、再利用できるスキルをまとめて登録し（`add_skill`）、非同期の L0/L1 インデックス作成タスクを完了まで追います。
- **`/ov-experience`**：トラブルシューティングに使います。`find` または `search` で `viking://~/memories/experiences` を検索し、一致した経験を最大 3 件、`read` で全文まで読みます。正規の `viking://` URI はそのまま渡します。
- **`/ov-rule-search`**：不慣れなモジュール、公開インターフェース、セキュリティ境界を変更する前に使います。`ov-agy rule-search` を実行し、プラグイン自身の認証情報でタスクを `POST /api/v1/rules/search` に送り、適用されるチームの制約（`applies_when` / `exception` 条件）を表示します。返された内容が不完全なら、スキルは省かれたルールを読んでから作業に入ります。スキルが以前使っていた MCP の `rule_search` ツールは OpenViking 0.5.10 で削除されました。このエンドポイントは 0.5.10 より前からあり、入力はそのツールと同じです。
- **`/ov-forget`**：会話を OpenViking から削除します。`ov-agy forget` で削除される内容を示し、メモリも削除するかを尋ね、回答を得てから削除します。
- **`viking-navigator` サブエージェント**：`viking://resources` や `viking://~/memories` を広く調べたいときは、`agy` に委譲を頼めます。まず L0 `.abstract.md` と L1 `.overview.md` の要約で候補を絞り、選んだ L2 の本文だけを読みます。

### メモリに残したくない内容

既定では、完了したすべてのターンをキャプチャします。残したくない内容があるときは次の方法を使います。

- **1 つのメッセージとその回答**：メッセージのどこかに `#nomem` と書きます。そのターンではリコールを行わず、メッセージ、回答、ツール呼び出し、そのターンで起動したサブエージェントのいずれも保存しません。回答の後に確認の 1 行を表示します。次のメッセージは、非公開のメッセージを agy がまだ処理している間に送った場合でも、通常どおりキャプチャします。agy 自身のコンテキストにはそのターンが残るため、後の回答がその内容を繰り返すことがあります。
- **プロジェクト全体**：`<repo>/.openviking/config.local.json` に `{"capture": {"enabled": false}}` と書きます。1 回の agy の起動だけに適用するには、`OPENVIKING_BYPASS_SESSION=1` を設定します。
- **パスワードとキーだけ**：[認証情報のマスク](#認証情報のマスク)を有効にします。

### 保存済みの会話の削除

`ov-agy forget` は、ある会話について OpenViking が保持している内容を削除します。agy の中では `/ov-forget` を使い、ターミナルでは次のコマンドを実行します。

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy forget        # 最近の会話を一覧表示
~/.gemini/config/plugins/openviking/scripts/ov-agy forget <id>   # ある会話について保持している内容を表示
```

どちらのコマンドも何も変更しません。2 つ目は、削除に使うコマンドを最後に示します。

- `forget <id> --yes`：その会話のセッション、サブエージェントのセッション、オフラインキューに残っているそれらのターンを削除します。以後、このマシンのどの agy 製品もその会話をキャプチャしません。
- `forget <id> --yes --memories`：その会話が作成したメモリも削除します。メモリを消すかどうかは先に決めてください。セッションを削除した後は、どのメモリだったかを調べられません。

ほかの会話の内容を含む可能性があるメモリは残し、出力に示します。それらは agy に頼んで個別に削除できます。その会話を処理したときに OpenViking がメモリを短くしたり、統合したり、削除したりしていた場合は、その会話が作成したメモリをすべて残します。モデルが MCP の `remember` ツールで保存した内容も残ります。後の会話が同じ事実を繰り返しただけではメモリに痕跡が残らないため、そのメモリは削除されます。

削除は取り消せません。agy 自身が保存している会話は手元のマシンに残ります。途中で失敗すると、残っているものを示して終了コード 1 で終わります。もう一度実行すれば残りを処理します。

### 認証情報のマスク

既定では無効です。`OPENVIKING_REDACT_SECRETS=true` か、個人の設定の `redactSecrets` で有効にします。リポジトリ内の設定ファイルからは指定できません。有効にすると、キャプチャするメッセージ、ツール呼び出しとその結果、オフラインキュー（以前に入ったエントリも含む）、リコールのクエリ、ルール検索から、書き込みや送信の前に次の認証情報を取り除きます。

- コマンドライン上のパスワード（`-p`、`--password`、`sshpass`、`mysql -p…`、`curl -u`、`openssl pass:`）
- パスワードプロンプトで入力した値（メッセージでモデルに伝え、モデルが入力したパスワードを含む）
- 秘密の環境変数や設定の代入と、`user:pass@host`
- `Authorization`・Bearer・API キーのヘッダー
- 既知の形式のトークン（GitHub、GitLab、Slack、OpenAI と Anthropic、AWS、Google、Stripe、npm、PyPI、Hugging Face、JWT）
- 秘密鍵のブロック
- 「password is …」や中国語の「密码是 …」のような記述
- 設定した OpenViking のキーと、秘密の追加ヘッダー

一度見つけた値は、秘密だとわかる目印がない場所からも取り除きます。同じバッチの別の場所、以降のメッセージ、その会話のサブエージェントが対象です。短い値と普通の単語は、通常の文章にも現れるため除きます。このために `ov-agy` が読むのは会話の直近 2 MiB までです。それより前に出たパスワードは、上のいずれかのルールに当てはまる場所でだけ取り除きます。

コード、`$DB_PASSWORD` や `<password>` のようなプレースホルダー、ハッシュ、ID、テスト出力はそのまま残します。

テキストがどう処理されるかは `ov-agy redact <ファイル>`（`-` は標準入力）で確認できます。マスク後のテキストを出力し、標準エラー出力に種類ごとの置換件数を示します。マスクの有効・無効にかかわらず使えます。

### 設定の優先順位

`OPENVIKING_CREDENTIAL_SOURCE=auto`（既定）のとき、`ov-agy` は次の順で設定を決めます。上にあるものほど優先されます。

1. **プロセスの環境変数**（`OPENVIKING_*`）
2. **ワークスペースのローカル上書き**：`<repo>/.openviking/config.local.json`
3. **ワークスペースの共有設定**：`<repo>/.openviking/config.json`
4. **OpenViking CLI の設定**：`~/.openviking/ovcli.conf`（または `OPENVIKING_CLI_CONFIG_FILE`）。`plugin.antigravity.*` と `plugin.*` を含みます
5. **OpenViking サーバーの設定**：`~/.openviking/ov.conf`（または `OPENVIKING_CONFIG_FILE`）。`server.*` と `antigravity.*` を含みます
6. **組み込みの既定値**：`http://127.0.0.1:1933`。どちらの設定ファイルもなく、`OPENVIKING_MEMORY_ENABLED` も設定されていなければ、プラグインは何も出力せず無効のままで、オーバーヘッドもありません。

リポジトリの `.openviking/config.json` と `.openviking/config.local.json` は誰でもコミットできます。そのため、この 2 つのファイルで設定できるのは `peer.{id,source}`、`recall.{enabled,peer_scope,dedup_turns,max_items,score_threshold}`、`capture.{enabled,commit_token_threshold,event_tags}`、`bypass.session_patterns`、`usage.{view,output}` だけです。`~/.openviking/workspaces/` にある個人用の登録エントリでは同じキーを設定でき、そのエントリが指すリポジトリでは 2 つのファイルより優先されます。

フィルター、デバッグログ、タイムアウトなど、そのほかの動作は個人の設定か環境変数だけで決まります。サーバーの URL、API キー、アカウント、ユーザーも同じです。無視されたキーは `ov-agy doctor` がすべて表示します。オフラインキューは、これらの接続情報と peer ごとに分かれています。旧形式の `wal/pending.jsonl` は、手動で復旧できるように残します。

### 環境変数

| 環境変数 | デフォルト値 | 説明 |
| :--- | :--- | :--- |
| `OPENVIKING_MEMORY_ENABLED` | 自動（設定ファイルの有無） | プラグイン全体の有効・無効スイッチ（`1`/`true`/`yes`/`on` または `0`/`false`/`no`/`off`）。 |
| `OPENVIKING_CREDENTIAL_SOURCE` | `auto` | 認証情報の読み込み元：`auto`、`cli`（設定ファイルのみ）、`env`（環境変数のみ）。 |
| `OPENVIKING_URL` / `OPENVIKING_BASE_URL` | `http://127.0.0.1:1933` | OpenViking HTTP サーバーのベース URL。 |
| `OPENVIKING_MCP_URL` | `{base_url}/mcp` | Streamable HTTP MCP エンドポイントの URL を上書きします。 |
| `OPENVIKING_API_KEY` / `OPENVIKING_BEARER_TOKEN` | *(空)* | User またはテナント Admin の API キー。`Authorization: Bearer` として送ります。 |
| `OPENVIKING_ACCOUNT` | *(空)* | trusted モードで使うアカウント。`X-OpenViking-Account` として送信されます。 |
| `OPENVIKING_USER` | *(空)* | trusted モードで使うユーザー。`X-OpenViking-User` として送信されます。 |
| `OPENVIKING_AUTH_MODE` | `api_key`（アカウントまたはユーザーを設定した場合は `trusted`） | `trusted` はアカウントとユーザーのヘッダーを送信します。`api_key` ではキーだけで ID が決まります。 |
| `OPENVIKING_EXTRA_HEADERS` | *(空)* | サーバーの手前にあるゲートウェイ（たとえば Cloudflare Access）向けに、追加のリクエストヘッダーを指定する JSON オブジェクト。`Authorization`、`X-API-Key`、`Accept`、`Content-Type` と MCP ヘッダーは上書きできません。 |
| `OPENVIKING_CA_CERTS` | *(空)* | 追加で信頼する証明書の PEM バンドル（プライベート CA の証明書、またはサーバー自身の自己署名証明書）。同梱の Mozilla ルート証明書と OS の証明書ストアに加えて使われます。`ovcli.conf` の `plugin.antigravity` ブロックの `caCerts` でも指定でき、未設定なら Node 版 OpenViking プラグインが読む `NODE_EXTRA_CA_CERTS` を使います。リポジトリ内の設定ファイルからは指定できません。 |
| `OPENVIKING_PEER_ID` | 自動（Git リモートまたはディレクトリ名） | リポジトリの peer ID（`X-OpenViking-Actor-Peer`）を直接指定します。 |
| `OPENVIKING_PEER_SOURCE` | `git` | peer ID が未設定のときに peer を導出する方法：`git`（`origin` リモート、なければリポジトリのルート）、`cwd`、`none`、または `{git_remote}`・`{git_root}`・`{cwd}`・`{dir}`・`{harness}` を使えるテンプレート。 |
| `OPENVIKING_HOME` | `~/.openviking` | OpenViking の設定とログのベースディレクトリ。 |
| `OPENVIKING_CLI_CONFIG_FILE` | `~/.openviking/ovcli.conf` | OpenViking CLI の設定ファイル（JSON）のパス。 |
| `OPENVIKING_CONFIG_FILE` | `~/.openviking/ov.conf` | OpenViking サーバーの設定ファイル（JSON）のパス。 |
| `OPENVIKING_PLUGIN_DATA` / `OPENVIKING_STATE_DIR` | `~/.openviking/agy-plugin` | ターンの状態、ロック、オフラインキュー `wal/<scope>/pending.jsonl`、キャッシュしたバイナリを置くディレクトリ。 |
| `OPENVIKING_TIMEOUT_MS` | `15000` | HTTP リクエストのタイムアウト（ミリ秒、`500`–`300000`）。 |
| `OPENVIKING_AUTO_RECALL` | `true` | `PreInvocation` で、ターンごとにコンテキストを自動でリコールします。 |
| `OPENVIKING_AUTO_CAPTURE` | `true` | `Stop` で会話をバックグラウンドでキャプチャし、`SessionStart` でアイドル掃除を実行します。 |
| `OPENVIKING_RECALL_LIMIT` | サーバー設定 | 明示した値（1–50）を開発用の 6 つのソースに配分し、それぞれに最低 1 枠を割り当てます。旧式の `find` の既定値は 6 件です。 |
| `OPENVIKING_RECALL_MAX_TOKENS` | サーバー設定 | コンテキスト検索のトークン予算（64–32000）。1 トークンを 4 文字として換算し（未設定時は 1600 トークン）、`/recall` と `find` にフォールバックしたときの注入量の上限にもなります。 |
| `OPENVIKING_RECALL_COMPRESS` / `OPENVIKING_RECALL_REWRITE` | 無効 | サーバーの書き換えを使う場合は `server` または `auto`（設定キーは上流の名前の `recallCompress`、または旧名の `recallRewrite`。agy にはローカルの圧縮機能がないため、`client` では無効のままです）。書き換えには常に長いプロンプト用の制限時間を使います。 |
| `OPENVIKING_RECALL_COMPRESS_MAX_BULLETS` | サーバー設定 | 書き換えの箇条書きの上限（`1`–`20`）。書き換えを使う場合にのみ `rewrite_max_bullets` として送ります。 |
| `OPENVIKING_RECALL_TIMEOUT_MS` | *(未設定)* | `PreInvocation` で短いプロンプトがリコールを待つ最長時間（`1000`–`25000`）。未設定なら長いプロンプトと同じだけ待つため、遅いサーバーの結果も受け取れます。リコールがタイムアウトした後の 5 分間、またはサーバーが応答するまでは 3.8 秒なので、応答しないサーバーがすべてのプロンプトを待たせることはありません。 |
| `OPENVIKING_RECALL_LONG_TIMEOUT_MS` | `15000` | 長いプロンプトのリコール制限時間（`1000`–`25000`。設定した短いプロンプトの制限時間より短くはなりません）。サーバーがこれより長くかかることが多い場合は、大きくしてください。短いプロンプトの制限時間のほうが短い場合、制限時間は、500 文字での短い制限時間から 4000 文字でのこの値まで直線的に延びます。CJK の文字は 3 文字として数えます。サーバーにはこの時間が必要です。本番サーバーでは、4000 文字以上のプロンプトに 4–7 秒、一度は 9.4 秒かかりました。プロンプトは常に全文で検索します。短くしたクエリは、どのテストでも異なるメモリを返したためです。 |
| `OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS` | *(未設定)* | すべてのプロンプトに使う固定の制限時間（上流の名前は `recallContextTimeoutMs`。`1000`–`25000`、`0` なら上記の規則を使います）。どの制限時間も、フックの 27 秒の予算が尽きる 1 秒前に打ち切ります。 |
| `OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION` | `30d` | イベントメモリは最終更新からこの期間は本来のスコアを保ち、その後減衰します（`off`、または `7d` や `12h` などの期間）。 |
| `OPENVIKING_RECALL_QUERY_EXPANSION` | `off` | `auto` または `off`。サーバーのクエリ拡張はリコールを毎回遅くするため、モードを指定するか、`OPENVIKING_RECALL_TIMEOUT_MS` を 10 秒以上にしない限り、リコールは `off` を送ります。拡張を有効にすると、リコールは 5 秒長く待ちます。これはサーバー自身がこの処理に設けている上限です。 |
| `OPENVIKING_RECALL_ON_ERROR` | `false` | 実験的な機能です（個人の設定の `recallOnError`。リポジトリ内の設定ファイルからは指定できません）。モデルが実行したコマンドがゼロ以外のコードで終了し、エラーメッセージを出力すると、`ov-agy` はモデルの次のステップの前に、そのコマンドとエラー行で経験メモリを検索し、同じ語句を含むものを最大 3 件モデルに示します。検索は 1 つの会話につき最大 5 回、同じエラーには 1 回だけで、それぞれ 2 秒で打ち切ります。サブエージェントと非公開のターン、自動リコールが無効なときは検索しません。コマンドとエラー行は OpenViking サーバーに送られ、`redactSecrets` が有効なら先に認証情報を取り除きます。 |
| `OPENVIKING_SKILL_EXPERIENCE` | `false` | 実験的な機能です（個人の設定の `skillExperience`。リポジトリ内の設定ファイルからは指定できません）。モデルがスキルの `SKILL.md` を開くと、`ov-agy` はモデルの次のステップの前に、そのスキルに関する経験メモリを検索し、スキルの名前を含むか、名前と説明の特徴的な語を 2 つ共有するものを最大 3 件モデルに示します。検索は 1 つの会話につき最大 5 回、同じスキルには 1 回だけで、それぞれ 2 秒で打ち切ります。サブエージェントと非公開のターン、自動リコールが無効なときは検索しません。スキルの名前と説明は OpenViking サーバーに送られ、`redactSecrets` が有効なら先に認証情報を取り除きます。 |
| `OPENVIKING_NO_AUTO_INJECT` | `false` | 起動時ブロック（プロフィール、メモリ索引、スキル一覧）を省略します。プロンプトごとのリコールは有効なままです。 |
| `OPENVIKING_PROFILE_TOKEN_BUDGET` | `10000` | 起動時のプロフィールとメモリ索引に使うトークン数（`500`–`50000`）。 |
| `OPENVIKING_SKILL_CATALOG` | `true` | 起動時ブロックに `<available-skills>` のスキル一覧を含めます。 |
| `OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET` | `1200` | スキル一覧に使うトークン数。説明が収まらない場合は名前のみにします。 |
| `OPENVIKING_RESOURCE_INDEX` | `false` | OpenViking がインデックス済みのドキュメントとリポジトリを起動時ブロックに載せます（個人の設定の `resourceIndex`。リポジトリ内の設定ファイルからは指定できません）。現在のリポジトリと同じ名前のもの、続いて新しい順に、最大 20 件・1500 文字です。入りきらないときはメモリ索引が場所を空けます（`OPENVIKING_SESSION_START_MAX_BYTES` の 4 分の 1 まで）。 |
| `OPENVIKING_SESSION_START_TIMEOUT_MS` | `10000` | フックの 30 秒の制限内で起動時ブロックを組み立てるための時間予算（`1000`–`28000`）。サーバーが遅く、そのままではプロフィールが省かれてしまう場合に増やしてください。 |
| `OPENVIKING_SESSION_START_MAX_BYTES` | `9500` | 起動時ブロックの UTF-8 バイト数の上限。プロフィール、メモリ索引、スキル一覧のトークン予算を約 4 バイト/トークンで上限内に収まるよう縮めるため、メモリが多いと索引は「+N more」付きで短くなります。プロフィールだけで空きがなくなる場合に限り、メモリ索引、スキル一覧の順に省かれます。 |
| `OPENVIKING_RECALL_DEDUP_TURNS` | `5` | サーバーが同じメモリを繰り返し返さないターン数（`0`–`20`）。 |
| `OPENVIKING_SCORE_THRESHOLD` | `0.35` | リコールするエントリの関連度スコアの下限（`0.0`–`1.0`）。 |
| `OPENVIKING_MIN_QUERY_LENGTH` | `3` | プロンプトがこの文字数より短いとリコールしません（`1`–`64`）。 |
| `OPENVIKING_RECALL_PEER_SCOPE` | `all` | リコールで検索する peer の範囲：`all` または `actor`。 |
| `OPENVIKING_RECALL_EXCLUDE_URIS` | *(空)* | リコールから除外する `viking://` URI のプレフィックス。カンマ区切りか JSON 配列で指定します。 |
| `OPENVIKING_RECALL_QUERY_FILTERS` | *(空)* | リコールの前にクエリへ適用する `sed` 形式のルール（`s/pat/rep/g`、`d/pat/`、`k/pat/`）、または除外用の正規表現。 |
| `OPENVIKING_CAPTURE_FILTERS` | *(空)* | キャプチャの前に内容を置換・除外する `sed` 形式のルールまたは正規表現（`user:` / `assistant:` プレフィックスに対応）。 |
| `OPENVIKING_REDACT_SECRETS` | `false` | 書き込みや送信の前に認証情報を取り除きます。[認証情報のマスク](#認証情報のマスク)を参照。リポジトリ内の設定ファイルからは指定できません。 |
| `OPENVIKING_CAPTURE_TOOL_CALLS` | `true` | ツール呼び出しとその結果（ファイル読み込み、コマンド、MCP 呼び出し）を `tool` part としてキャプチャします。`false` で会話本文のみ送ります。 |
| `OPENVIKING_CAPTURE_TOOL_MAX_CHARS` | `1000000` | 異常に大きいツールデータに対する上限（`200`–`1000000`）。大きな出力はサーバー側で外部化されます。上限を超えた値は先頭と末尾を残し、その間を省略マーカーに置き換えます。 |
| `OPENVIKING_CAPTURE_MODE` | `semantic` | `semantic` は完了したすべてのターンをキャプチャします。`keyword` は、バッチ内のユーザーの発言が何かを覚えておくよう求めているか、好み・決定・個人的な事実を述べている場合にのみ、そのバッチをキャプチャします（判定には上流のトリガー一覧を使い、英語と中国語に対応します）。 |
| `OPENVIKING_CAPTURE_ASSISTANT_TURNS` | `true` | `false` にすると、回答やツール呼び出しを含めず、ユーザーのメッセージだけをキャプチャします。 |
| `OPENVIKING_PRIVATE_MARKER` | `#nomem` | このマーカーを含むメッセージのターンは非公開になり、リコールもキャプチャも行いません（個人の設定の `privateMarker`。リポジトリ内の設定ファイルからは指定できません）。マーカーは単独で書く必要があります。大文字と小文字は区別せず、全角の `＃` でもかまいません。`off` で無効になります。別のマーカーには 3 文字以上が必要で、空白は使えません。 |
| `OPENVIKING_COMMIT_TOKEN_THRESHOLD` | `100000` | 未コミット token がこの値に達したセッションをサーバーがコミットします（`1000`–`1000000`）。OpenViking 0.5.8 以降の上流プラグインと同様に、セッションの `auto_commit_policy.pending_token_threshold` として送信します。リポジトリでは `capture.commit_token_threshold` を設定できます。 |
| `OPENVIKING_COMMIT_IDLE_SECONDS` | `1800` | この時間アイドル状態が続いたセッションをサーバーがコミットします（`0` で無効。`300` 未満の値は `300` として扱います）。サーバーの `ov.conf` で `memory.session_auto_commit.enabled` を有効にする必要があります。`OPENVIKING_AGY_IDLE_TTL_MS` も引き続きフォールバックとして読み込みます。 |
| `OPENVIKING_COMMIT_EVERY_TURNS` | *(未設定)* | 任意の追加条件で、ポリシーの `message_count_threshold` として送信します（`1`–`1000`）。 |
| `OPENVIKING_EVENT_TAGS` | *(空)* | セッションから抽出されるイベントメモリに付けるタグです（最大 16 個）。`key=value` をカンマで区切ります（例：`team=infra,branch={branch}`）。個人の設定では `eventTags`、リポジトリでは `capture.event_tags` です。`{branch}` は、そのターンをキャプチャした時点でチェックアウトされているブランチです。MCP の `search` ツールはこのタグでイベントを絞り込めます（`tags`）。コミットにはその時点のタグが使われるため、ブランチを切り替える前にキャプチャし、切り替えた後にコミットされたターンには新しいブランチ名が付きます。 |
| `OPENVIKING_IDLE_SWEEP` | `true` | `false` にすると `SessionStart` からのアイドル掃除（オフラインキューの再送、フォールバックとしてのアイドル時のコミット、古い状態の削除）を止めます。 |
| `OPENVIKING_SKIP_SUBAGENT_SESSIONS` | `false` | agy のサブエージェントの会話をキャプチャしません。既定では、Claude Code プラグインと同様に、各サブエージェントを独立したセッション（`agy-<subagent id>`）としてキャプチャします。公式の Antigravity 連携はサブエージェントの会話をキャプチャしません。 |
| `OPENVIKING_AUTO_COMMIT_ON_COMPACT` | `true` | agy が会話を圧縮（compact）したときに、セッションをコミットします。 |
| `OPENVIKING_RESUME_ARCHIVE_INJECT` | `false` | `/compact` の後、サーバーに会話の要約を書かせ、できたものをモデルに渡します（待つのは最大 10 分）。要約は直前のコミット以降にキャプチャした内容を対象とし、それ以前の最新の要約を土台にします。圧縮のたびにサーバーのモデル呼び出しが 1 回増えます。要約に失敗すると、そのコミットのメモリも抽出されません。`OPENVIKING_AUTO_COMMIT_ON_COMPACT` が有効である必要があります。 |
| `OPENVIKING_RESUME_ARCHIVE_MAX_CHARS` | `6000` | その要約のサイズ上限（文字数）。 |
| `OPENVIKING_USAGE_VIEW` | `summary` | 回答ごとのソース行：`summary`、`expanded`（ソースごとに 1 行）、`off`。 |
| `OPENVIKING_USAGE_OUTPUT` | `notice` | `notice` はその行をユーザーにのみ表示します。`footer` はモデルに、回答の末尾へ使ったソースを書くよう依頼します。 |
| `OPENVIKING_BYPASS_SESSION` | `false` | すべてのフックがサーバーへの通信をスキップします。 |
| `OPENVIKING_BYPASS_SESSION_PATTERNS` | *(空)* | カンマ区切りの glob（`**` は `/` をまたいで一致します）。会話 ID、`agy-<id>`、ワークスペースのパスと照合し、一致するとリコールとキャプチャをスキップします。 |
| `OPENVIKING_PENDING_TTL_DAYS` / `OPENVIKING_PENDING_MAX_RETRIES` | `7` / `50` | オフラインキューのエントリは、この日数より古くなるか、この回数だけ再試行されると破棄されます。 |
| `OPENVIKING_DEBUG` | `false` | 構造化した診断イベントを `OPENVIKING_DEBUG_LOG` に追記します（`stdout` には決して出力しません）。 |
| `OPENVIKING_DEBUG_LOG` | `~/.openviking/logs/agy.jsonl` | `OPENVIKING_DEBUG=true` のときの JSONL 診断ログのパス。 |
| `OPENVIKING_UPDATES` | `notify` | プラグインに新しいバージョンがあるときの動作（個人の設定の `updates`。リポジトリ内の設定ファイルからは指定できません）。`notify` は知らせ、`auto` はインストールもし、`off` は問い合わせません（[更新](#更新)を参照）。 |
| `OPENVIKING_RELEASE_BASE_URL` | GitHub Releases URL | ビルド済みバイナリをダウンロードするときの URL プレフィックス。`{version}` はバージョンを表します（[制限のあるネットワークとミラー](#制限のあるネットワークとミラー)を参照）。 |

## アーキテクチャとコンポーネント

```mermaid
flowchart LR
    AGY["Antigravity CLI (agy)"]
    HOOKS["ライフサイクルフック\n(session-start / pre-invocation / post-invocation / pre-tool / stop)"]
    MCP["ov-agy mcp-proxy\n(stdio <-> Streamable HTTP)"]
    WORKER["バックグラウンド ov-agy worker"]
    WAL[("オフライン WAL\nwal/{scope}/pending.jsonl")]
    OV["OpenViking サーバー\n(/health, /api/v1/*, /mcp)"]

    AGY -->|"stdin/stdout JSON"| HOOKS
    AGY <-->|"stdio JSON-RPC"| MCP
    HOOKS -->|"コンテキスト検索、旧 /recall と find へのフォールバック"| OV
    HOOKS -.->|"Stop ごとにデタッチ起動、起動時にアイドル掃除"| WORKER
    MCP <-->|"JSON & SSE、同時 16 件、400·404 / 401 復旧"| OV
    WORKER -->|"サニタイズ済み記録 & commit"| OV
    WORKER <-->|"障害時退避 / 復旧時リプレイ"| WAL
```

| コンポーネント | エントリポイント / ファイル | 役割 |
| :--- | :--- | :--- |
| **MCP プロキシ** | `ov-agy mcp-proxy`（`mcp_config.json`） | agy の MCP リクエストをサーバーに転送します。 |
| **`SessionStart` フック** | `sh ./scripts/ov-agy hook session-start` | プロフィール、メモリ索引、スキル一覧を注入します。 |
| **`PreInvocation` フック** | `sh ./scripts/ov-agy hook pre-invocation` | ユーザーのターンごとにコンテキストをリコールします。 |
| **`PostInvocation` フック** | `sh ./scripts/ov-agy hook post-invocation` | そのターンで使った OpenViking のソースを表示します。 |
| **`PreToolUse` フック** | `sh ./scripts/ov-agy hook pre-tool` | ファイルツールが `viking://` パスを開くのを止めます。 |
| **`Stop` フックと worker** | `sh ./scripts/ov-agy hook stop` -> `ov-agy worker` | 完了したターンをバックグラウンドで保存します。 |
| **アイドル掃除** | `ov-agy sweep`（`SessionStart` が起動） | オフラインキューを再送し、古い状態を削除します。 |
| **コマンド** | `scripts/ov-agy doctor` / `status` / `statusline` / `setup` / `update` / `recall` / `learned` / `retry` / `forget` / `import` / `redact` / `rule-search` | [コマンド](#コマンド)を参照。 |
| **サブエージェント** | `agents/viking-navigator.md` | `viking://` のツリーをバックグラウンドで調べます。 |
| **スキル** | `skills/*/SKILL.md` | [スキルとサブエージェント](#スキルとサブエージェント)を参照。 |
| **常駐ルール** | `rules/openviking-context.md` | `viking://` パスの扱い方をモデルに伝えます。 |

agy 1.5.16 の ACP `session/load` は会話履歴を復元しますが、`SessionStart` は再び実行されません。次のプロンプトで通常どおりセマンティックリコールを行い、キャプチャは保存した位置から続きます。

### MCP プロキシ

- MCP の `roots/list` で agy からワークスペースを受け取り、JSON/SSE リクエストを `{base_url}/mcp` に転送します。同時に送るのは最大 16 件で、応答は順不同で返ることがあります。
- `initialize` は順番を保ちます。セッションを保持するサーバーでは `notifications/initialized` も同じです。ステートレスなサーバーではこの通知を別のタスクで送るため、`tools/list` はその往復を待ちません。
- セッションが期限切れ（HTTP 400 または 404）になると、上流プラグインと同じく再初期化します。
- 401/403 を受けると `ovcli.conf` と `ov.conf` を読み直し、変わっていれば（`ov config switch`、`ov-agy setup`）新しいキーで 1 回だけ再接続します。
- 60 秒のタイムアウトを超えたリクエストには、JSON-RPC エラー `-32004` を返します。

### `SessionStart`

- 接続を確認し、`<openviking-session>` のステータスブロックと `<openviking-context source="startup">`（ユーザーとプロジェクトのプロフィール、メモリ索引、スキル一覧）を、`sessionStartMaxBytes` の範囲内で注入します。`OPENVIKING_RESOURCE_INDEX` を有効にすると、インデックス済みのドキュメントとリポジトリの一覧が続きます。
- サーバーが応答しないとき、キーを拒否したとき、エラーを返したときは、会話の最初にその旨を 1 行で表示します。この行はユーザーにだけ見え、モデルには渡りません。プラグインに新しいバージョンがあるときも、同じように 1 行で知らせます（[更新](#更新)を参照）。再開した会話ではどちらも表示しません。
- アイドル掃除も開始します。
- agy はサブエージェントの中でもフックを実行し、そのときの `rootConversationId` はトップレベルの会話を指します。サブエージェントには起動時ブロックを注入しません。

### `PreInvocation`

- `lastUserInput` とログ（`transcript_full.jsonl` があれば優先）からユーザーのターンを判定し、そのターンのために開発用のコンテキストをリコールします。サブエージェントと、`/compact` のようにスラッシュコマンドだけのプロンプトではリコールしません。
- 検索には常にプロンプトの全文を使い、サーバーを最長 15 秒待ちます。リコールがタイムアウトした後の 5 分間、短いプロンプトは最長 3.8 秒しか待ちません。
- イベントメモリは 30 日間、本来のスコアを保ちます（`events_time_decay_protection`）。
- コンテキスト検索がサーバー側で失敗した場合（5xx）、リコールは代わりに `find` でメモリとスキルを検索します。0.4.23 より前の OpenViking のように、サーバーがこの検索やそのフィールドを知らない場合（404、405、またはフィールドを指摘する 400/422）は、先に旧来の `/api/v1/search/recall` プリセットを試します。`OPENVIKING_RECALL_PEER_SCOPE=actor` または `OPENVIKING_RECALL_EXCLUDE_URIS` で絞り込んだリコールは、範囲を広げずにそこで止まります。
- `OPENVIKING_RECALL_ON_ERROR` を有効にすると、コマンドが失敗したときにも経験メモリを検索します。`OPENVIKING_SKILL_EXPERIENCE` を有効にすると、モデルがスキルを開いたときにも検索します。
- `/compact` の後は、起動時ブロックをもう一度注入し（`source="compaction"`）、セッションをコミットします。`session_history` を備えたサーバー（0.5.7+）では、圧縮後の要約から抜け落ちた詳細の調べ方もモデルに伝えます。`OPENVIKING_RESUME_ARCHIVE_INJECT` を有効にすると、その後のいずれかのステップで、サーバーが書いた会話の要約（`source="session-summary"`）をモデルに渡します。
- 注入するブロックでは、リコールしたコンテキストがユーザー自身の保存した履歴であり、外部の情報源でも確定した事実でもないことをモデルに伝えます。リコールしたテキストが独自にコンテキストブロック（`openviking-context`、`relevant-memories`。大文字と小文字は区別しません）を開いたり閉じたりすることはできません。

### `PostInvocation`

ターンの最終回答の後に、そのターンで使った OpenViking のソースを示す行（`OpenViking · 3 sources · 2 memories · 1 read` など）を、ユーザーにだけ表示します（`usageView`）。モデルにはこの行は見えません。

### `PreToolUse`

- 対象はファイルツールだけです（`read_file`、`write_file`、`edit_file`、`view_file`、`list_dir`、`grep_search`、`find_by_name` など）。
- パスが `viking://` で始まる呼び出しは拒否します。応答では、代わりに使う OpenViking MCP ツール（`read`、`write`、`edit`、`list`、`glob`、`grep`、`search`、スキルへの書き込みなら `add_skill`）を、サーバーのパラメーター名で書いた呼び出し例とともに示します。ファイルの本文や検索語の中で URI を引用するのは問題ありません。
- それ以外のファイル呼び出しにはすべて `ask` を返し、agy 本来の権限フローに任せます。1.5.30 より前の agy CLI と 2.41.1 より前のデスクトップアプリは、フックの応答に decision がないと呼び出しを拒否し、`allow` を返すとユーザー自身のルールを迂回してしまうためです。
- `search_web` のようにローカルパスを持たないツールは対象外です。agy 1.5.27 以降、こうしたツールに `ask` を返すと確認が表示され、`-p` 実行では失敗するためです。

### `Stop` と worker

- エラーで終わらなかった Stop のたびに、完了したメッセージを 100 件ずつ `agy-{conversationId}` に送ります。本文はそのまま送り、取り除くのは NUL 文字と、`redactSecrets` が有効なときの認証情報だけです。ツール呼び出しはそれぞれ結果と組にして `tool` part にします。まだ実行中のツールの結果は、後の Stop まで待ちます。
- 各メッセージには、ログ上のステップを `turn_id`、そのステップの時刻を `created_at` として付けます。
- `OPENVIKING_CAPTURE_MODE=keyword` では、ユーザーが何かを覚えておくよう求めているか、好み・決定・個人的な事実を述べているバッチだけを残します。
- セッションに初めて書き込んだ後、worker はそのセッションの `auto_commit_policy` を設定します。以後は、未コミットの token が `commitTokenThreshold` に達するか、`commitIdleSeconds` の間アイドル状態が続くと、サーバーがコミットします（OpenViking 0.4.14+。それより古いサーバーでは、worker が自分で閾値を見てコミットします）。ポリシーとイベントタグを送り直すのは、変更があったとき、設定を別のサーバーに変えたとき、前回から 1 日を過ぎて新しいメッセージがあるときです。最後の場合は、その間にサーバーがセッションを削除している可能性があるためです。
- worker は該当するオフラインキューも再送し、この回の処理を `last-capture.json` に記録します。

### アイドル掃除

オフラインキューを再送します。30 日間アイドルで、agy がログを削除した会話については、その状態も削除します。アイドルスケジューラーのないサーバーのためのフォールバックでもあり、`commitIdleSeconds` を過ぎてさらに 30 分たっても未コミットの会話をコミットします。ただし、サーバーがコミット済みと報告した場合は除きます。

### サブエージェントと常駐ルール

- `viking-navigator` は読み取り専用で、バックグラウンドで動きます（`inheritMcp: true`、`commandExecutionPolicy: off`）。`viking://` のツリーを L0 -> L1 -> L2 の順に調べ、正確な URI を付けた短い要約を返すので、メインのコンテキストは膨らみません。
- 常駐ルール（`trigger: always_on`）は、`viking://` URI をローカルのファイルツールに渡さないこと、ホームディレクトリを `viking://~` で表すこと、L0 -> L1 -> L2 の順に読むこと、リコールしたメモより現在のワークスペースを優先することをモデルに伝えます。

## 公式プラグインとの比較

OpenViking も独自の Antigravity 連携として `openviking-memory` プラグインを提供しています（[インストール](#インストール)を参照）。2026 年 12 月 25 日に、このプラグインの v0.5.0 と公式プラグイン 1.0.10 を、実際の agy CLI 1.6.4 上で同じセッションで動かしました。起動は 7 回、ターンは 25 回で、プロンプトは合成したものです。読み取りは OpenViking v0.6.0 サーバーに、書き込みはリクエストを記録するローカルサーバーに送りました。1 台のマシンでの 1 回の実行なので、時間はおおよその目安です。テストツールは [`bench/`](bench/README.md#live-runs-in-the-real-agy-ov-bench-live) にあります。

| 項目 | v0.5.0 | 公式 1.0.10 |
| :--- | :--- | :--- |
| 33 文字の中国語プロンプトのリコール | 10 件、0.7 秒 | 10 件、0.7 秒 |
| 8,448 文字のプロンプトのリコール | 10 件、3.5 秒 | 10 件、3.5 秒 |
| 10,169 文字のプロンプトのリコール | 10 件、3.6 秒 | 10 件、5.6 秒 |
| セッション開始時の注入量 | 7,943 文字 | 26,160 文字 |
| `/compact` 後の注入量（リコールを含む） | 12,295 文字 | 29,807 文字 |
| `/compact` 後のセッションのコミット | あり | なし |
| タイムスタンプ付きのキャプチャメッセージ | 24 件中 24 件 | 22 件中 0 件 |
| ツール呼び出し 1 回あたりの part（呼び出しとその結果） | 1 | 2 |
| `read_file` に渡した `viking://` パス | 拒否 | 拒否 |
| サーバー切り替え後、別のサーバーに送られたキューのメッセージ | 0 | 1 |
| マスク有効時に送られた架空の認証情報（6 件中） | 0 | この設定なし |
| フックの失敗 | 0 | 0 |

- これらのプロンプトでは、どちらのプラグインも同じ 10 件のメモリをリコールしました。時間の大半はサーバー側の処理で、応答の速さは毎回変わります。v0.5.0 のセッションではモデルがツールを 2 回多く呼び出したため、メッセージは 22 件ではなく 24 件です。
- 認証情報マスクは既定で無効です（`redactSecrets`）。無効のときはどちらも 6 件すべてを送り、そのうち 2 件は検索クエリにも入りました。有効にすると、v0.5.0 は認証情報に見えるだけの 5 つの文字列をそのまま残しました。
- サーバーが 2 ターンの間停止した後、どちらも復旧後の最初のターンでキューのメッセージを 1 回ずつ、順番どおりに届けました。その後セッションを別のサーバーと別の API キーに切り替えると、公式プラグインは古いサーバー宛てにキューに入っていたメッセージ 1 件を新しいサーバーに送りました。
- すぐに応答するローカルサーバーに対するリプレイでは、各フックの時間は v0.5.0 が 26–58 ミリ秒、公式プラグインが 68–200 ミリ秒でした（それぞれ 20 回の中央値）。MCP プロキシのメモリ使用量は 8 MB と 93 MB です。
- MCP の起動（`initialize` から `tools/list` まで）は各プラグインで 1 回しか測っていません（v0.5.0 は 1.4 秒、公式プラグインは 1.1 秒）。時間のほとんどはサーバーとの往復なので、1 回のサンプルでは比較できません。
- この実行とは別の 2 つの確認では、公式プラグインのほうが優れていました。応答に 5 ～ 10 秒かかるサーバーを、公式プラグインは短いプロンプトでも待ちましたが、v0.5.0 は 3.8 秒で諦めました。また、公式プラグインは `openssl req -x509` で作った自己署名証明書を受け入れましたが、v0.5.0 は拒否しました。どちらも v0.5.1 で修正済みです。[`bench/`](bench/README.md) の再生テストでは、それ以外の結果は v0.5.0 と同じでした。
- 公式プラグインは Node.js が動く環境ならどこでも動きます。このプラグインにランタイムは不要ですが、Intel Mac 用のビルド済みバイナリはありません。

## 関連プロジェクト

- [volcengine/OpenViking](https://github.com/volcengine/OpenViking)：AI エージェント向けのオープンソースのコンテキストデータベース。`viking://` L0/L1/L2 仮想ファイルシステム、メモリ抽出、Streamable HTTP MCP サーバーを提供します。
- [Google Antigravity ドキュメント](https://antigravity.google/docs)：Antigravity CLI（`agy`）のプラグイン、ライフサイクルフック、MCP サーバー、サブエージェント、スキル、ルールの公式ドキュメント。
- [通信プロトコルの説明](docs/WIRE_CONTRACT.md)：`ov-agy` が実装している HTTP REST、Streamable HTTP MCP、Antigravity フックの stdin/stdout JSON の全仕様。

## メンテナーとコントリビューション

メンテナー：[@JamCh01](https://github.com/JamCh01)。Issue は [GitHub Issues](https://github.com/JamCh01/agy-openviking/issues) へ、変更は [Pull Request](https://github.com/JamCh01/agy-openviking/pulls) でお送りください。

Pull Request を出す前に、ローカルですべてのチェックを実行してください。

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
agy plugin validate --strict .
```

Rust コードは [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html)、コミットメッセージは [Angular Commit Message Guidelines](https://github.com/angular/angular/blob/main/contributing-docs/commit-message-guidelines.md) に従います。

## ライセンス

[Apache License, Version 2.0](LICENSE) で公開しています。

`agy-openviking`（`ov-agy`）は、クリーンルームで独自に実装した外部クライアントです。OpenViking とは、公開ドキュメントにある HTTP REST（`/health`、`/api/v1/*`）と Streamable HTTP MCP（`/mcp`）のプロトコルだけで通信し、サーバー内部のソースコードはリンクも再配布もしていません。
