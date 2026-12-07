# REST API 仕様（Okuninushi）

REST API（`/api/v1/...`）の仕様を1か所にまとめた文書です。実装は `okuninushi/src/api.rs` と
`okuninushi/src/hayatama_api.rs` です。

## 共通事項

### 認証

- `Authorization: Bearer <APIトークン>`、または HTTP Basic 認証
  （ユーザー名＋パスワード／APIトークン）。
- APIトークンにはスコープがあります。読み取り専用
  スコープのトークンは GET/HEAD のみ可能です。パスワード認証と
  フルスコープトークンは全操作が可能です。
- 認証に失敗すると `401 {"error":"authentication required"}`。
- プロジェクトのメンバーでないリソースへのアクセスは、原則として
  存在を隠すため `404` になります。

### エラー形式

すべてのエラーは JSON で返ります：

```json
{"error": "メッセージ"}
```

代表的なステータス：`400` 入力値の検証失敗、`401` 認証失敗、
`403` 権限不足（例：`/api/v1/ci/pending` への一般ユーザーアクセス）、
`404` 対象なし（権限外を含む）、`409` 状態の競合。

### 時刻の表記

時刻フィールドは従来どおり unix 秒（`*_at` 等）で返し、あわせて
ISO 8601（UTC、`...Z`）の併記フィールド（`*_at_iso`）を返します。
値が無い場合は unix 側が `0`、ISO 側が `null` です。

併記のあるフィールドの例：

| リソース | unix フィールド | ISO 併記 |
|---|---|---|
| チケット | `created_at` / `updated_at` | `created_at_iso` / `updated_at_iso` |
| ノート（journal） | `created_at` | `created_at_iso` |
| 工数 | `created_at` / `updated_at` | `created_at_iso` / `updated_at_iso` |
| PR | `created_at` / `updated_at` / `merged_at` | `created_at_iso` / `updated_at_iso` / `merged_at_iso` |
| PRコメント | `created_at` | `created_at_iso` |
| パイプライン | `created_at` / `started_at` / `finished_at` | 同名＋`_iso` |
| CIジョブ | `started_at` / `finished_at` | 同名＋`_iso` |

### キーの揺れの両対応

互換のため、以下のキーは別名でも受け付けます：

- チケットへのコメント投稿（`POST /api/v1/issues/:id/comments`）：
  本文は `body` でも `comment` でも可（`body` が優先）。
- 工数のメモ（`POST /api/v1/issues/:id/time_entries`）：`comment`。

## チケット

### GET /api/v1/projects/:key/issues

プロジェクトのチケット一覧。クエリで絞り込みできます。

| パラメータ | 備考 |
|---|---|
| `status_id` | 状態ID |
| `tracker_id` | トラッカーID |
| `assignee_id` | 担当者ID |
| `priority` | 優先度（1〜4） |
| `assignee=me` | 呼び出し本人を担当者条件に加える |
| `subject~` | 件名の部分一致 |

各パラメータは繰り返し指定できます
（例：`?status_id=1&status_id=3`）。同じパラメータの複数値は
OR条件（いずれかに一致すれば残る）、パラメータどうしはAND条件に
なります。数値に解釈できない値は無視されます。`assignee=me` を
`assignee_id` と併せて指定した場合は和集合になります（本人が
担当者集合に加わります）。

### POST /api/v1/projects/:key/issues

チケットを作成します。

| キー | 必須 | 値の範囲・備考 |
|---|---|---|
| `subject` | ○ | 空は不可（`400 subject is required`） |
| `tracker_id` / `tracker` | 任意 | 省略時は既定トラッカー |
| `status_id` / `status` | 任意 | 省略時はワークフローの初期状態 |
| `priority` | 任意 | **1〜4**（`400 priority must be 1..4`） |
| `done_ratio` | 任意 | **0〜100**（`400 done_ratio must be 0..100`） |
| `description` | 任意 | 本文 |
| `assignee_id` | 任意 | プロジェクトメンバーのみ |
| `start_date` / `due_date` | 任意 | `YYYY-MM-DD` |
| `estimated_hours` | 任意 | 数値 |
| `template_id` | 任意 | テンプレートから各項目を補完 |

### GET /api/v1/projects/:key/issues/:number

プロジェクト内番号でチケットを1件取得します。

### GET /api/v1/issues/:id

IDでチケットを1件取得します（ノート・工数の要約を含みます）。

### PATCH /api/v1/issues/:id

チケットを更新します。送ったキーだけが変更されます。

- `priority` は 1〜4、`done_ratio` は 0〜100（範囲外は `400`）。
- `status_id` の変更はワークフローの遷移規則で検証されます。
  許可されない遷移は `400` で、**許される遷移先が文面に含まれます**：

```json
{"error": "status transition not allowed by workflow: 新規 -> 完了 (allowed transitions from 新規: 進行中)"}
```

### GET /api/v1/issues/:id/transitions

現在の状態から遷移できる先の一覧を返します。

```json
{"issue_id": 12, "status_id": 1, "status": "新規",
 "transitions": [{"id": 2, "name": "進行中", "is_closed": false}]}
```

### GET /api/v1/statuses / GET /api/v1/trackers

状態とトラッカーの一覧（ID・名前・クローズド属性）。

### POST /api/v1/issues/:id/comments

ノート（コメント）を追加します。本文キーは `body`（別名 `comment`
も可）。空の本文は `400 body is required`。二重送信ガードがあり、
同じ作者が同じチケットに同一の本文（クイックアクションを取り除
いた残り）を10秒以内に再投稿すると、副作用を一切起こさず
`409 duplicate comment` を返します。

### PATCH /api/v1/issues/:id/comments/:comment_id

ノート（コメント）の本文を編集します。本文キーは POST と同じ
`body`（別名 `comment` も可）で、空白のみ・欠落は
`400 body is required`。編集できるのはノートの作者本人、プロジェ
クトの `admin` ロールのメンバー、サイト管理者のみです。変更され
るのは本文だけで、変更詳細（`details`）と作成時刻は変わりません。
成功時は `200` で対象ジャーナルの JSON を返します（`comment` に
新しい本文が入ります）。すでに削除されたノート（墓標）の編集は
`400 comment already deleted`。プロジェクトのメンバーだが権限の
ない場合は `403`、プロジェクトのメンバーでない場合、存在しない
`comment_id` の場合、コメントがそのチケットに属さない場合は
`404` になります。

### DELETE /api/v1/issues/:id/comments/:comment_id

ノート（コメント）を削除します。削除できるのはノートの作者本人、
プロジェクトの `admin` ロールのメンバー、サイト管理者のみです。
削除は墓標化です：ジャーナルの行は常に行として残り、本文
（`comment`）を `null` にしたうえで、変更詳細（`details`）の末尾
に削除の記録（削除した人・元の作者・削除時刻）を1行追加します。
成功時は `200` で削除後のジャーナルの JSON を返します（`id`、
`issue_id`、`user`、`user_id`、`comment`、`details`、
`created_at`、`created_at_iso`、`deleted`）。`comment` は `null`、
`deleted` は `true` です。すでに削除されたノートへの再削除は
`400 comment already deleted`。プロジェクトのメンバーだが権限の
ない場合は `403`、プロジェクトのメンバーでない場合、存在しない
`comment_id` の場合、コメントがそのチケットに属さない場合は
`404` になります。削除に伴う通知は送りません。

### GET /api/v1/issues/:id/time_entries

チケットの工数一覧。

### POST /api/v1/issues/:id/time_entries

工数を記録します。

| キー | 必須 | 値の範囲・備考 |
|---|---|---|
| `spent_on` | ○ | `YYYY-MM-DD`（`400 spent_on is required`） |
| `hours` | ○ | **正の数で 0.25 の倍数**（`400 hours must be a positive multiple of 0.25`） |
| `activity` | 任意 | 活動名。定義済みの活動のみ（`400 activity must be one of ...`） |
| `comment` | 任意 | メモ |

### DELETE /api/v1/time_entries/:id

工数を削除します。削除できるのは本人の工数か、プロジェクトの
`admin` ロールのメンバーのみです。成功時は `200` で削除した
エントリを返します。プロジェクトのメンバーだが権限のない場合は
`403`、プロジェクトのメンバーでない場合と存在しない `id` の
場合は `404` になります。

### PATCH /api/v1/time_entries/:id

工数を修正します。変更できるのは `hours`・`activity`・`comment`
のみで、他のキーは無視されます。成功時は `200` で更新後の
エントリを返します。権限と `403` / `404` の扱いは DELETE と
同じです。

| キー | 値の範囲・備考 |
|---|---|
| `hours` | **正の数で 0.25 の倍数**（`400 hours must be a positive multiple of 0.25`） |
| `activity` | プロジェクトで有効な活動名のみ（`400 activity must be one of ...`） |
| `comment` | メモ |

## プルリクエスト

### GET /api/v1/projects/:key/repos

プロジェクトのリポジトリ一覧。

### GET /api/v1/repos/:id/pulls / POST /api/v1/repos/:id/pulls

PRの一覧／作成。作成時の必須キーは `source_branch`、
`target_branch`、`title`（欠けると各 `400 ... is required`）。
`body` は任意、`draft: true` で下書きPRになります。

### GET /api/v1/pulls/:id

PRを1件取得します。

### POST /api/v1/pulls/:id/comments

PRコメントを追加します。`kind` は `comment`（既定）/ `approve` /
`request_changes`（それ以外は `400 kind must be comment, approve or
request_changes`）。行コメントは `path` と `line` を併せて指定します。

### POST /api/v1/pulls/:id/merge

PRをマージします。`method` は `merge`（既定）/ `squash`
（それ以外は `400 method must be merge or squash`）。
CI必須のリポジトリで対象コミットのCIが成功していない場合や、
承認ルール未達の場合は `400` で理由が返ります。

## CI

CIエンドポイントは原則として**ランナートークン**で認証します
（ランナー登録時に発行される `okuninushi-ci_...` トークン）。

### POST /api/v1/ci/runners/heartbeat

ランナーの生存通知。トークンが無効なら `401`（ランナーはこの応答を
受けたら再発行を促して停止します）。

### GET /api/v1/ci/jobs/next

次に実行すべきジョブを1件返します（無ければ `204`）。対象プロジェ
クトの許可リストで絞り込まれます。

### POST /api/v1/ci/jobs/:id/log / POST /api/v1/ci/jobs/:id/finish

ジョブのログ追記／完了報告（実行中かつ自ランナー所有のジョブのみ）。

### POST /api/v1/ci/jobs/:id/artifacts

成果物ファイルを1件アップロードします。本文はファイルの生バイト
列で、パスは `X-Artifact-Path` ヘッダーにパーセントエンコードして
指定します。上限は1ファイル100MiB・1ジョブ合計500MiB。同じパスの
再送は置き換えです。保持期限はジョブ設定の `artifacts.expire_in`
から決まり、リクエスト側では指定できません。

### GET /api/v1/ci/pending

待ちジョブの**件数だけ**を返します（ジョブの中身は返しません）。
ランナートークン、またはサイト管理者のユーザートークンで利用でき
ます。一般ユーザーは `403`、不明なトークンは `401` です。

```json
{"pending_jobs": 3, "by_project": [{"project_id": 1, "project_key": "demo", "pending_jobs": 3}]}
```

### GET /api/v1/repos/:id/pipelines / POST /api/v1/repos/:id/pipelines

パイプラインの一覧／手動作成。

### POST /api/v1/pipelines/:id/rerun / POST /api/v1/pipelines/:id/cancel

パイプラインの再実行／キャンセル。
