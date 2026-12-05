# プラグイン開発ガイド

Okuninushiのプラグインは、Redmineのように「本体を改造せずに機能を足す」ための仕組みです。
プラグインは本体とは別プロセスで動き、本体が発行するイベント（チケット作成、push、PRマージなど）を
JSONで受け取って、好きな言語で処理できます。

同梱のサンプルは `plugins/event-logger/`（受けたイベントをファイルに記録するプラグイン）です。

---

## 1. 信頼モデル（重要）

**プラグインのインストールは「そのコードを信頼する」という行為です。**

- インストールは、サーバーのファイルシステムにファイルを置くことでだけ行います。
  **Web画面からのアップロードやインストール機能は存在しません。**
- したがって、インストールできるのはサーバー管理者（`plugins/` ディレクトリへの
  書き込み権限を持つ人）だけです。これが信頼の境界です。
- コマンド型プラグインは、サーバーを実行しているOSユーザー権限で任意のプログラムを
  実行します。出所の分からないプラグインをインストールしないでください。
- Web画面（プロジェクト設定）でできるのは、**インストール済みプラグインの
  プロジェクトごとの有効化／無効化と、設定値の編集だけ**です（プロジェクト管理者のみ）。
- 有効化・無効化・設定変更と、配信の成否は監査ログ（DBの `plugin_audit` /
  `plugin_deliveries` テーブル）に残ります。

本体側の安全策:

- コマンドはシェルを介さず argv 配列で直接起動し、イベントJSONは標準入力でのみ渡します
  （チケットの題名などがコマンド文字列に混入する経路はありません）。
- 子プロセスの環境変数はクリアされ、最小限（`PATH`、`LANG`、`OKUNINUSHI_*` マーカー）だけが
  渡ります。サーバー側の秘密情報（管理者パスワード等）は継承されません。
- イベントJSONにAPIトークン・パスワードハッシュ・セッション情報は**含まれません**。
- HTTPエンドポイントはマニフェスト（管理者が書いたもの）だけが情報源です。加えて
  リンクローカル／クラウドメタデータ宛（169.254.0.0/16、fe80::/10）への配信は拒否します。
- 配信ごとにタイムアウト（10秒）、同時配信数の上限（4）、プラグイン出力の
  取り込み上限（64KB）を設けており、プラグインの暴走が本体を巻き込むことはありません。

---

## 2. インストール方法

プラグインは「ディレクトリ1つ」で配布されます。

```
plugins/
  my-plugin/
    plugin.yml      ← 必須（マニフェスト）
    handler.py      ← 実装（形式は自由）
    ...
```

このディレクトリをサーバーのプラグインディレクトリに置き、サーバーを再起動する
（マニフェストはイベント発行のたびに読み直すので、有効化の反映に再起動は不要です）
だけでインストール完了です。アンインストールはディレクトリを消すだけです。

プラグインディレクトリの解決順（最初に見つかったもの）:

1. 環境変数 `OKUNINUSHI_PLUGINS_DIR`
2. 実行ファイルと同じ場所の `plugins/`
3. カレントディレクトリの `plugins/`
4. データディレクトリの `plugins/`

有効化はプロジェクトごとです。プロジェクトページ（管理者向け）の「プラグイン」
セクションでチェックを入れて保存してください。**既定は無効**で、有効化した
プロジェクトのイベントだけが届きます。

---

## 3. plugin.yml（マニフェスト）の書き方

形式はフラットなYAMLサブセット（`key: value` の行、行頭 `#` はコメント）です。

```yaml
id: my-plugin
name: My Plugin
version: 1.0.0
description: 何をするプラグインかの説明
author: 作者名
command: python3 handler.py
hooks: issue.created, repo.push
setting.greeting.type: string
setting.greeting.default: こんにちは
setting.greeting.label: 挨拶文
```

| キー | 必須 | 説明 |
|---|---|---|
| `id` | ○ | プラグインID（小文字英数・`-`・`_`、ディレクトリ名と揃えること） |
| `name` | | 表示名（省略時は `id`） |
| `version` | | バージョン文字列 |
| `description` | | 説明文 |
| `author` | | 作者名 |
| `endpoint` | △ | HTTP配信先URL（`http://...` のみ。後述） |
| `command` | △ | コマンド配信の実行コマンド（後述）。`endpoint` とどちらか必須 |
| `hooks` | ○ | 購読するイベントのリスト（カンマ区切り、または `hooks:` の後に `- item` 行を並べるブロック形式） |
| `provides` | | 提供する能力（プロバイダ型。カンマ区切り、またはブロック形式）。現在は `code.symbols` のみ。詳細は8章 |
| `accuracy` | | プロバイダ結果の精度宣言：`heuristic`（推測）/ `exact`（正確）。未記入や未知の値は `heuristic` として扱われます（不正にはなりません） |
| `setting.<key>.type` | | 設定項目の型：`string` / `number` / `bool` / `text` |
| `setting.<key>.default` | | 設定項目の既定値 |
| `setting.<key>.label` | | 設定画面に表示するラベル（省略時はキー名） |

`hooks` に `*` を書くと全イベントを購読します。

設定項目は、プロジェクト設定画面にフォームとして自動生成され、プロジェクトごとに
値を保存できます。値はイベントJSONの `settings` オブジェクトに、型どおりのJSON値
（bool/numberはリテラル、string/textは文字列）で入って届きます。

**秘密情報を設定項目に入れないでください。** 設定値はDBに保存され、イベントJSONに
含まれてプラグインへ渡ります。APIトークンなどは、後述のようにプラグイン側の
ファイルで管理してください。

---

## 4. イベント

| イベント | 発行タイミング | データキー |
|---|---|---|
| `issue.created` | チケット作成時（Web/API） | `issue` |
| `issue.updated` | チケット更新時（編集、カンバンの移動、API）。`changes` に変更内容の要約 | `issue` |
| `issue.commented` | チケットにコメントが付いた時。`comment` にコメント本文 | `issue` |
| `repo.push` | pushを受け付け、新規コミットを処理した時 | `push` |
| `pull.created` | プルリクエスト作成時（Web/API） | `pull_request` |
| `pull.merged` | プルリクエストがマージされた時（Web/API） | `pull_request` |
| `time_entry.created` | 工数が登録された時（Web/API） | `time_entry` |

### イベントJSONの形式

```json
{
  "event": "issue.created",
  "occurred_at": 1764900000,
  "project": {"id": 1, "key": "demo", "name": "Demo Project"},
  "actor": {"id": 2, "login": "alice", "display_name": "Alice", "is_ai": false},
  "issue": {
    "id": 10, "number": 3,
    "subject": "ログイン画面でエラーになる",
    "description": "再現手順: ...",
    "tracker": "バグ", "status": "新規", "priority": 2,
    "author": "alice", "assignee": null,
    "done_ratio": 0,
    "start_date": null, "due_date": "2026-12-31",
    "estimated_hours": null,
    "created_at": 1764900000, "updated_at": 1764900000
  },
  "settings": {"prefix": "event"}
}
```

- `actor` はその操作を行ったユーザーです（AIワーカーの操作なら `is_ai: true`）。
- `issue.updated` では `changes`（変更内容の要約テキスト）、`issue.commented` では
  `comment`（コメント本文）がトップレベルに追加されます。
- `push` は `{"repository": "名前", "commits_count": 2, "commits": [{"sha": "...", "message": "..."}]}`。
- `pull_request` は `{"id", "number", "repository", "source_branch", "target_branch",
  "title", "body", "status", "author", "merged_by", "merge_method"}`。
- `time_entry` は `{"id", "issue_number", "spent_on", "hours", "activity", "comment", "user"}`。

配信は非同期で、本体の処理はプラグインの応答を待ちません。配信は「最大1回」
（失敗しても再送しません）で、イベント間の順序も保証しません。成否は本体の
配信ログ（`plugin_deliveries` テーブル）に記録されます。

---

## 5. 受け取り方

### 5.1 HTTPエンドポイント型

`endpoint: http://127.0.0.1:18080/hook` のように書くと、そのURLへPOSTします。

- メソッド: POST、ボディ: イベントJSON
- ヘッダ: `Content-Type: application/json`、`X-Okuninushi-Event: <イベント名>`、
  `X-Okuninushi-Plugin: <プラグインID>`
- 成功扱い: HTTPステータス 2xx。それ以外とタイムアウト（10秒）は失敗として記録されます
- `https://` は未対応です（ローカル配信が前提。外部へ出す場合はリバースプロキシ側で
  終端してください）
- 169.254.0.0/16 と fe80::/10 への配信はSSRFガードで拒否されます

### 5.2 コマンド型

`command: python3 handler.py` のように書くと、イベントのたびにそのコマンドを
起動し、標準入力にイベントJSONを渡します。

- **シェルは介しません。** コマンド文字列は空白で分割されて argv 配列として
  直接実行されます。クォート、パイプ、リダイレクト、環境変数展開は効きません
  （引数に空白を含めることもできません）
- 作業ディレクトリはプラグインのディレクトリです
- 環境変数は最小限だけ渡ります：`PATH`、`LANG`、`OKUNINUSHI_EVENT`（イベント名）、
  `OKUNINUSHI_PLUGIN_ID`、`OKUNINUSHI_PROJECT_KEY`
- 成功扱い: 終了コード 0。標準出力・標準エラーは最大64KBまで取り込まれ、
  失敗時は標準エラーの末尾が配信ログに残ります
- 10秒でタイムアウトし、プロセスは強制終了されます

---

## 6. 本体APIへのコールバック（必要な場合）

プラグインが本体に書き戻したい場合（例：チケットにコメントを投稿する）は、
本体のREST APIを使ってください。その際の認証は次の方式にしてください。

- 管理者が**プラグイン専用のユーザー**を作成し（AIユーザーなら
  `okuninushi create-ai-user <login>`）、そのユーザーのAPIトークンを発行する
- トークンはプラグインのディレクトリ内のファイル（例 `token.txt`、
  パーミッション 0600）に置き、プラグインが読み取る
- トークンは「設定 → APIトークン」からいつでも失効・再発行できます
- **本体に万能トークンを埋め込んだり、管理者本人のトークンを流用したりしないでください**
  （プラグインが侵害されても、専用ユーザーの権限の範囲で被害が止まります）

例（issue.created を受けて挨拶コメントを投稿するコマンド型プラグインの骨格）:

```python
#!/usr/bin/env python3
import json, os, sys, urllib.request

BASE = "http://127.0.0.1:3000"
here = os.path.dirname(os.path.abspath(__file__))
token = open(os.path.join(here, "token.txt"), encoding="utf-8").read().strip()

event = json.load(sys.stdin)
if event["event"] != "issue.created":
    sys.exit(0)
issue_id = event["issue"]["id"]
message = event["settings"].get("greeting") or "チケットを受け付けました。"
req = urllib.request.Request(
    f"{BASE}/api/v1/issues/{issue_id}/comments",
    data=json.dumps({"body": message}).encode(),
    headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
    method="POST",
)
urllib.request.urlopen(req, timeout=10)
```

このプラグインのマニフェストには、挨拶文を設定項目として持たせます:

```yaml
id: greeter
name: Greeter
version: 1.0.0
command: python3 handler.py
hooks: issue.created
setting.greeting.type: string
setting.greeting.default: チケットを受け付けました。
setting.greeting.label: 挨拶文
```

---

## 7. 同梱サンプル: event-logger

`plugins/event-logger/` は、受けたイベントを `events.log`（プラグインの
ディレクトリ内）に1行JSONで追記するコマンド型プラグインです。
設定項目 `prefix`（ログ行の接頭辞）を持ち、設定が配信内容に反映される
ことも確認できます。まずこれを有効化して、イベントの形を眺めるのがおすすめです。

---

## 8. プロバイダ型プラグイン（同期問い合わせ）

イベント配信とは別に、プラグインが本体からの**問い合わせに同期で答える**
仕組みがあります。マニフェストに `provides` を書いたプラグインが
プロバイダです。イベント型とプロバイダ型は同じプラグインが兼ねられます
（例：push イベントでインデックスを作り、問い合わせに答える）。

現在本体が問い合わせる能力は1つだけです。

| 能力 | 問い合わせる場面 | 期待する答え |
|---|---|---|
| `code.symbols` | コード検索画面の表示時 | 検索語に対する定義候補（パス・行・名前など） |

### 8.1 有効化は2段

プロバイダは、置いただけ・プロジェクトで有効にしただけでは動きません。

1. **サイト管理者の許可**：`/admin/plugins` で、そのプラグインをプロバイダとして
   許可する（サイト全体に効く。本体は許可状態をサイト設定に保存します）。
2. **プロジェクトでの有効化**：プロジェクト設定のプラグイン欄で有効にする。
   未許可の間は有効化チェックボックスが使えず、理由が表示されます
   （サーバー側でも同じゲートを強制します）。

同じ能力のプロバイダは**プロジェクトあたり1つまで**です。別のプロバイダを
有効にすると、先に有効だったものは自動で無効になります（監査に残ります）。
許可・有効化の変更はすべて監査テーブル（`plugin_audit`）に記録されます。

### 8.2 問い合わせJSONの形式

コマンド型は標準入力、HTTP型はPOSTボディで、次のJSONが1つ届きます。

```json
{
  "query": "code.symbols",
  "version": 1,
  "project": {"id": 3, "key": "demo", "name": "Demo"},
  "repository": {"name": "app", "ref": "main", "sha": "0123abcd..."},
  "params": {"text": "greet", "mode": "definition", "limit": 50},
  "settings": {"...": "プロジェクト設定（イベントと同じ整形）"}
}
```

- `repository.sha` は、検索対象ブランチを**本体が解決したコミット**です。
  プラグインはブランチ名ではなくこの sha で対象を特定してください。
- `params.mode` は現在 `definition`（定義を探す）のみです。
- **認証情報は含まれません**。リポジトリの内容そのものも渡されません。
  内容が必要な場合は、6章と同じ流儀で、プラグイン専用ユーザーのAPIトークンを
  プラグイン側のファイルに置き、本体APIやgit読み取りで自分で取得してください。

### 8.3 応答JSONの形式

コマンド型は標準出力に、HTTP型は2xxのボディに、次のJSONを**1つだけ**返します。
標準出力に他の文字（ログなど）を混ぜると応答として読めません。

```json
{
  "version": 1,
  "results": [
    {"path": "src/main.py", "line": 3, "kind": "function",
     "name": "greet", "signature": "(name)", "scope": ""}
  ],
  "total": 1,
  "truncated": false,
  "index": {"sha": "0123abcd...", "built_at": 1764900000},
  "accuracy_note": "プラグイン側の補足（任意）"
}
```

- `results[].path`（リポジトリ相対パス）と `line`（1始まり）が必須です。
  パスが絶対パスや `..` を含む候補は本体が捨てます。リンクは本体が
  `sha` を固定して組み立てます（プラグインはURLを作りません）。
- `kind` / `name` / `signature` / `scope` は任意の表示用文字列です。
- `total` は上限適用前の総件数、`truncated` は途中で切ったかどうかです。
  本体は常に「総件数」と「上限で切った場合は表示件数」を画面に出します。
- `index` は任意ですが、インデックス型のプラグインは付けることを強く
  推奨します。本体は `index.sha` と検索対象 `sha` を比べ、一致すれば
  「同じコミットで作成」、違えば「どのコミット時点のものか」を鮮度として
  表示します。無い場合は「作成時点は不明」と表示されます。
- `accuracy_note` は補足としてのみ表示されます。次項の固定注意書きを
  消したり弱めたりすることはできません。

### 8.4 本体側で強制する制限と、失敗時の振る舞い

以下はすべて本体側の強制で、プラグイン側の設定では変えられません。

| 制限 | 値 |
|---|---|
| タイムアウト | 既定3秒（環境変数 `OKUNINUSHI_PROVIDER_TIMEOUT_SECS`、1〜30） |
| 応答サイズ | 256KBまで |
| 同時実行 | プロバイダ呼び出し全体で2つまで |
| 返却件数 | 本体が `limit` を渡し、受け側でも同じ上限で切ります |

プラグインが**いない・未許可・未有効・タイムアウト・異常終了・不正なJSON・
版違い・サイズ超過**のいずれでも、本体は「プロバイダの答えなし」として
扱い、コード検索（git grep）だけを通常どおり表示します。検索が
プラグインのせいで壊れることはありません。

失敗が続くプラグインには**回路遮断**が働きます：3回連続で失敗すると
60秒間は呼び出し自体を止めます（その間も検索は通常動作します）。
失敗した呼び出しだけが監査（`plugin_deliveries`、event欄は
`query:code.symbols`）に記録されます。成功した呼び出しは記録されません。

### 8.5 表示の正直さ（本体の不変条件）

プロバイダの結果は、本体の grep 結果とは**別セクション**に、見出しへ
プラグイン名を明示して表示されます。`accuracy` が `heuristic` の場合
（未記入・未知の値を含む）は、本体固定の注意書き「パターン照合による
推測です。同名の別物や定義でない出現が混ざることがあります」が必ず
付きます。これはプラグイン側では消せません。`exact` を宣言できるのは、
コンパイラや言語サーバ級の正確なインデックスを持つ場合だけにしてください。
推測の仕組みで `exact` と書くのは虚偽表示です。

### 8.6 受け取り方

- **コマンド型**：環境変数 `OKUNINUSHI_QUERY` に能力名が入ります
  （イベント時は `OKUNINUSHI_EVENT`）。`OKUNINUSHI_PLUGIN_ID` と
  `OKUNINUSHI_PROJECT_KEY` もイベント時と同じく入ります。
  作業ディレクトリはプラグインのディレクトリ、環境は最小限
  （`PATH` と `LANG` のみ）です。
- **HTTP型**：`endpoint` へPOSTされ、ヘッダ `X-Okuninushi-Query: code.symbols` と
  `X-Okuninushi-Plugin: <id>` が付きます。SSRFガードはイベント配信と同じです
  （リンクローカル宛は拒否、解決したアドレスへ接続）。

### 8.7 同梱サンプル: ctags-symbols

`plugins/ctags-symbols/` は、イベント型とプロバイダ型を兼ねた見本です。
`repo.push` で専用ユーザーのトークンを使いリポジトリを取得し、
universal-ctags で定義インデックスを作り、`code.symbols` の問い合わせに
答えます（精度は `heuristic`）。イベント配信の時間制限を避けるため、
重い処理は切り離したワーカーで実行する形にしてあります。
セットアップ手順は同梱の README を参照してください。

開発中は、固定の応答を返すだけの小さなモックプロバイダで本体側の
表示（注意書き・鮮度・件数）を先に確認するのがおすすめです。
