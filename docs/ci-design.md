# Okuninushi CI/CD 設計書

位置づけ：CI/CD 機能（DESIGN.md 5.10 節）の設計書。利用者向けの手順は `docs/ci-guide.md`。
前提：承認ルール・承認時自動マージ（DESIGN.md 5.6 節）があり、本書の「マージ条件への合流」（7.4 節）はそれに接続する。

---

## 0. 要点（推奨構成のまとめ）

- **設定ファイル**：リポジトリ直下の `.okuninushi-ci.yml`（GitLab 式の単一ファイル＋ステージ方式）。文法は既存の平坦 YAML サブセットでは表現できないため、インデント対応の最小パーサを新設する（既存部品 `plugins::split_kv`／`unquote` を再利用、対応範囲を文法として明記）。
- **ランナー**：AI ワーカーと同型の**別プロセス（Python、標準ライブラリのみ）のポーリング型ランナー**を推奨。REST API 経由でのみサーバーと連携し、ジョブ単位でクレーム→実行→ログ送信→結果報告を行う。アプリ内蔵実行は不採用（理由は 4 節）。
- **トリガー**：push と PR は、HTTP／SSH 両経路が合流する既存の単一フック点 `git_http::process_push` と、PR 作成の2経路（Web／API）に CI キュー投入を追加する。マージは receive-pack を通らないため、PR マージ完了点にも push パイプラインの投入を置く。手動実行・再実行も用意する。
- **データ**：新テーブル `hayatamas`／`ci_pipelines`／`ci_jobs`／`ci_variables`／`ci_repo_settings`（スキーマステップ `0015_ci`）。ログ本文は Omoikane に入れず、データディレクトリ下のファイルに置く（マスク済みのみを保存）。
- **画面**：リポジトリ配下にパイプライン一覧／詳細／ログ閲覧、コミットへの状態バッジ、PR のマージボックス内に「マージ条件」リストとしてのチェック欄。承認ルールのゲートと**単一のマージ可否評価**で合流し、CI 完了が自動マージの再評価トリガーになる。
- **セキュリティ**：CI は「push できる者の任意コードをサーバーで実行する」機能であることを明記した上で、ランナー専用 OS ユーザー分離、環境変数の最小化、シークレットのマスクと protected 制御、タイムアウトとログ上限で v1 の範囲を切る。
- **範囲**：対応済みの範囲と拡張の候補は 10 節。拡張の候補は、キャッシュ、手動ジョブ、ジョブリトライ、ライブログ、スケジュール、マトリクス、needs、環境／デプロイ、ランナータグ等。

---

## 1. 現行コードの事実（設計の土台）

設計に先立ち、現行コードで確認した事実を固定する。

### 1.1 push の経路は1箇所に合流している

- HTTP 経路：`okuninushi/src/git_http.rs` の `service_rpc` が receive-pack 成功後に `PostPush::process()` を呼び、新規コミット走査（`Refs #n`／`Closes #n` 連携）とプラグインイベント `repo.push` の配信を行う。`PostPush` は push 前後の ref 先端（`old_tips`／`new_tips`）を保持しており、「どのブランチがどの SHA へ動いたか」がここで分かる。
- SSH 経路：`okuninushi/src/ssh.rs` の `ssh_shell` は push 成功後に `git_http::process_push(..., sync_dispatch=true)` を呼ぶ。**HTTP／SSH どちらも最終的に `process_push` に合流する**ため、CI のキュー投入をこの1点に置けば両経路をカバーできる（SSH 側は短命プロセスで同期実行になるが、投入処理は「設定ファイル読み取り＋DB 挿入」だけなので軽い）。
- ただし `PostPush::process()` は「新規コミットが無い push」では早期 return する。CI 投入は ref 変化ベースで判定する必要があるため、早期 return の前段に置くか、ref 変化リストを別途受け取る形にする（6 節）。

### 1.2 マージは receive-pack を通らない

- PR マージは `pulls_web::perform_merge_for` が git plumbing（merge-tree→commit-tree→update-ref の CAS）で直接 ref を進める。したがって「PR をマージしたらデフォルトブランチで push パイプラインを回す」は receive-pack フックでは拾えず、**マージ完了点（Web の `pull_merge_submit` と API の `merge_pull` が共に通る `set_pr_merged`＋`pull.merged` イベント発火の近傍）に投入点を別途置く**必要がある。

### 1.3 既存の非同期・別プロセスのパターン

- プラグイン配信：アプリ内スレッド（mpsc チャネル＋単一ディスパッチャ、同時実行数・タイムアウト・出力上限つき）。ただし fire-and-forget で結果を受け取る形ではなく、10 秒上限のため CI には流用できない。
- AI ワーカー：**別プロセス（Python）が REST API をポーリング**し、git は smart-HTTP 経由。設定は JSON ファイル、認証は専用アカウントの API トークン。「Python 側は裏方、連携は API のみ」という DESIGN 3 節の方針が既に運用で固まっている。CI ランナーはこの型に合わせるのが最も一貫する。

### 1.4 YAML サブセットパーサの現状

- `i18n::parse`：1 行 `key: value` の平坦マップのみ（最初の `:` で分割、引用符とエスケープ対応）。
- `plugins::parse_manifest`：平坦スカラー＋ブロックリスト（`- item`）＋カンマ区切りインラインリスト＋ドットキー（`setting.<key>.<field>`）。`split_kv`（`": "` で分割するので値に `:` を含められる）と `unquote` を切り出して共有している（themes.rs も同じ部品）。
- **どちらもインデントによる入れ子マップと「マップのリスト」を表現できない**。CI 設定（ジョブ→キー群、script の行リスト）には入れ子が必須なので、そのままでは載らない。評価と方針は 3.3 節。

### 1.5 その他の土台

- DB：Omoikane の型は Text／Int／Float の3種（真偽は Int の 0/1）。テーブルは `db.rs` の `ALL_TABLES` に最終形で定義し、`init_schema` が不足テーブルを作成、`schema_meta` にステップ名を記録する方式（最新は `0014_issue_features`）。番号採番（チケット番号・PR 番号）はアプリ全体の単一 Mutex 下で「最大値＋1」。
- PR レビュー判定は `pr_comments.kind`（`approve`／`request_changes`／`comment`）に記録される。承認数カウントはここを読む。
- バックアップ（`okuninushi backup`）の対象ディレクトリは `backup.rs` の `DIR_COMPONENTS = ["repos", "wiki_files", "plugins"]`。CI のログ／アーティファクトを置く新ディレクトリはここへの追加が必要（9 節）。
- デプロイ実態：テスト環境は nohup 起動（systemd ではない）。本番想定（Raspberry Pi 4／小型VPS）でも、ランナーは「サーバーとは別の常駐プロセス」として systemd ユニット例を示す形が現実的。

---

## 2. 参考の要点：GitHub Actions と GitLab CI

一次情報（GitHub 公式 Actions チートシート／ワークフロー構文ドキュメント、GitLab CI/CD YAML リファレンスの解説資料群）で中核概念を確認した。両者の共通骨格は「リポジトリ内ファイルで定義／イベントでトリガー／ランナーがジョブを実行／結果をコミットと PR/MR に表示」であり、差は主に設定の書き味と周辺機能の厚みにある。

| 概念 | GitHub Actions | GitLab CI | Okuninushi への取り込み |
|---|---|---|---|
| 定義場所 | `.github/workflows/*.yml`（複数ファイル＝複数ワークフロー） | `.gitlab-ci.yml`（単一ファイル） | **単一ファイル** `.okuninushi-ci.yml`（小規模では GitLab 式が単純） |
| トリガー | `on:`（push／pull_request／schedule／workflow_dispatch 等＋branches・paths フィルタ） | パイプラインソース（push／merge_request_event／schedule／api 等）＋ `rules`／`workflow:rules` | push／pull_request／manual の3種。ブランチフィルタはジョブ単位の単純な include／exclude |
| ジョブ構造 | jobs（並列既定）＋`needs` で依存。steps の列（`run`／`uses`） | jobs を stages に割り当て、ステージ内並列・ステージ間直列。`needs` で DAG 化も可 | **ステージ方式**（GitLab 式）。ジョブ内は script 行の列。`needs` は拡張 |
| ランナー | GitHub 托管／self-hosted runner（ポーリングでジョブ取得） | GitLab Runner（ポーリング、executor は shell／docker 等） | self-hosted のみ。ポーリング型、shell executor のみ |
| 実行環境 | `runs-on` ラベル、コンテナ指定可 | `image:`（docker executor） | コンテナなし（ホストのシェルで直接実行）。v1 の割り切りとして明記 |
| アーティファクト | `actions/upload-artifact` 等で保存・ダウンロード | `artifacts:paths`＋`expire_in`、後段ジョブへ受け渡し | 対応済み（保存・ダウンロードと、後段ジョブへの受け渡し `downloads`。ステージ間の作業ディレクトリ引き継ぎで代替しない＝各ジョブ独立 checkout が原則） |
| キャッシュ | `actions/cache`（キー指定） | `cache:key/paths`（best effort） | 拡張候補（ランナーローカルのディレクトリキャッシュ） |
| シークレット | Secrets（マスク表示、fork PR には渡らない）、環境単位の保護 | CI/CD Variables（masked／protected、Settings で管理、YAML には書かない） | プロジェクト設定で管理（masked／protected）。YAML には書かせない |
| 状態表示 | コミット／PR に Checks、必須ステータスチェックでマージをゲート | パイプラインバッジ、MR にパイプライン欄、「マージ条件」（承認＋パイプライン成功） | コミットバッジ＋PR チェック欄＋マージゲート（7 節） |
| 自動マージ | auto-merge（条件達成で自動） | Set to auto-merge（パイプライン成功＋承認で自動） | 「承認時自動マージ」に CI 合否を合流（7.4 節） |
| スケジュール | `on.schedule`（cron） | Pipeline schedules | 拡張候補 |
| マトリクス | `strategy.matrix` | `parallel:matrix` | 拡張候補 |
| 再利用 | reusable workflows／composite actions、`uses:` の外部アクション | `include:`／`extends:`／`trigger:`（子パイプライン） | **取り込まない**（外部コードの取り込みは供給網リスクと実装量が見合わない。script の行列で十分） |
| 手動ジョブ | `workflow_dispatch`、環境の承認ゲート | `when: manual` | 拡張候補（ジョブ単位の手動開始） |
| ジョブの条件式 | `if:`（式言語） | `rules:if`（変数式） | **取り込まない**（式言語の実装・検証コストが大きい。ブランチフィルタ＋イベント種別で v1 は足りる） |

取り込まないものの理由まとめ：コンテナ実行（1 vCPU／1 GB 環境で docker/podman の常駐は重く、運用面も増える）、外部アクション／include（信頼境界がリポジトリ外へ広がる）、式言語（パーサと評価器が要る）、サービスコンテナ（DB 等のサイドカー。コンテナなしと同理由）、環境／デプロイ追跡（デプロイ先の概念が Okuninushi に無い）。

---

## 3. 設定ファイル形式 `.okuninushi-ci.yml`

### 3.1 位置と読み取り

- リポジトリ直下の `.okuninushi-ci.yml` を、そのパイプラインの対象コミット（SHA）のツリーから読む（`git_ops::read_blob(repo, sha, ".okuninushi-ci.yml")`）。作業ツリーやブランチ先端の「現在」ではなく**対象 SHA 時点の内容**を使う（再現性と「どの設定で回ったか」の監査のため。パイプライン行に原文スナップショットも保存する＝5 節）。
- ファイルが無いコミットではパイプラインを作らない（エラーでもない。通常状態）。
- ファイル上限 64 KiB。超過は設定エラーとして扱う。

### 3.2 文法案

```yaml
# .okuninushi-ci.yml
version: 1
on: push, pull_request
timeout: 30
variables:
  CARGO_TERM_COLOR: never
stages:
  - build
  - test
jobs:
  build:
    stage: build
    script:
      - cargo build --release
  test:
    stage: test
    script:
      - cargo test
      - cargo clippy -- -D warnings
    timeout: 10
  deploy-note:
    stage: test
    branches: main
    script:
      - echo "built for main"
    allow_failure: true
```

トップレベルキー：

| キー | 型 | 必須 | 意味 |
|---|---|---|---|
| `version` | 数値 | ○ | 文法バージョン。v1 は `1` のみ受理 |
| `on` | リスト（カンマ区切り or ブロック） | ― | トリガー種別：`push`／`pull_request`。省略時は `push` のみ。手動実行は常時可能（ここに書かない） |
| `timeout` | 数値（分） | ― | ジョブ既定タイムアウト。既定 30、上限 120 |
| `variables` | 平坦マップ | ― | 全ジョブ共通の環境変数（平文のみ。秘密は書かない＝3.5 節） |
| `stages` | リスト | ― | ステージ名の順序。省略時は全ジョブが単一ステージ（定義順に実行） |
| `jobs` | マップ | ○ | ジョブ定義。キー＝ジョブ名（表示名を兼ねる） |

ジョブキー：

| キー | 型 | 必須 | 意味 |
|---|---|---|---|
| `stage` | 文字列 | ― | 所属ステージ（`stages` に無い名前はエラー）。省略時は先頭ステージ |
| `script` | リスト | ○ | 実行するコマンド行の列。各行を `/bin/sh -c` で順に実行し、非ゼロで即失敗（fail-fast） |
| `timeout` | 数値（分） | ― | このジョブのタイムアウト（トップの `timeout` を上書き） |
| `allow_failure` | 真偽 | ― | true のジョブの失敗はパイプラインを失敗にしない（警告表示）。既定 false |
| `branches` | リスト or 単一文字列 | ― | 実行するブランチのパターン（3.4 節）。省略時は全ブランチ |
| `branches_ignore` | リスト or 単一文字列 | ― | 除外パターン（`branches` より優先） |
| `env` | 平坦マップ | ― | ジョブ単位の環境変数（トップの `variables` を上書き） |

検証ルール：未知のキーは**エラー**にする（タイプミスを黙って通さない）。ジョブ数上限 20、script 行数上限 50／ジョブ、ステージ数上限 10。エラーは行番号つきで報告し、設定エラーのパイプラインとして可視化する（6.2 節）。

### 3.3 既存 YAML サブセットパーサで読めるか（評価）

**結論：現行の平坦サブセットでは読めない。インデント対応の最小拡張パーサを新設する。**

- 平坦化して既存パーサ（`plugins::parse_manifest`）に載せる案（例：`job.test.script.1: cargo test`）も検討したが、(1) ジョブ名にドットや数字が使えない、(2) script の連番キーは抜け・重複に弱い、(3) 利用者にとって読み書きしにくい、の3点で不採用。
- 新パーサ（新モジュール想定名 `ci_config.rs`）の仕様：
  - インデントはスペースのみ、2 スペース単位の階層（タブはエラー）。最大深度 3（トップ→`jobs`→ジョブ名→キー。`script` 等のリスト項目はその下）。
  - 対応する形：`key: value` スカラー、`key:` の後に続くインデントされたマップ／`- item` リスト、インラインのカンマ区切りリスト（`on:` 用。plugins と同じ流儀）、二重引用符スカラー（既存 `unquote` を再利用）、`#` コメント、空行。
  - 対応しない形（エラーにする）：アンカー／エイリアス、フロー記法（`{}`／`[]`）、ブロック文字列（`|`／`>`）、複数行文字列、リストの中のマップ（GitHub の steps 形式は採らない）、キー内の特殊文字。
  - スカラーの型付けは最小限：真偽（`true`／`false`）、整数、それ以外は文字列。引用符つきは常に文字列。
  - 行分割は既存 `plugins::split_kv`（`": "` で分割）を再利用し、`cargo clippy -- -D warnings` のような値中の `:` を壊さない。
- パーサは純粋関数（文字列→構造体 or 行番号つきエラー）にし、単体テストで文法の対応／非対応を固定する（移行ツール等で定着した「実物フィクスチャ＋往復」作法に倣い、サンプル設定を `tests/` に置く）。

### 3.4 ブランチパターン

- 完全一致、末尾 `*` の前方一致（`release/*`）、`*`（全て）の3形のみ。正規表現と否定（GitHub の `!`）は v1 では持たない。
- 判定対象：push パイプラインでは push 先ブランチ、pull_request パイプラインでは**ソースブランチ**（GitHub の pull_request フィルタがベースブランチ基準なのとは異なる。Okuninushi では「そのブランチの変更を検証する」が素直で、PR のチェック欄もソース先端 SHA に紐づくため）。

### 3.5 環境変数と組み込み変数

ジョブ実行時にランナーが用意する組み込み変数：

| 変数 | 内容 |
|---|---|
| `OKUNINUSHI_CI` | `1` |
| `CI` | `true`（他ツールの CI 検出互換） |
| `OKUNINUSHI_PROJECT_KEY` / `OKUNINUSHI_REPO` | プロジェクトキー／リポジトリ名 |
| `OKUNINUSHI_REF` | ブランチ名 |
| `OKUNINUSHI_SHA` | 対象コミット |
| `OKUNINUSHI_EVENT` | `push`／`pull_request`／`manual` |
| `OKUNINUSHI_PIPELINE_ID` / `OKUNINUSHI_JOB_NAME` | 実行中のパイプライン行 ID／ジョブ名 |
| `OKUNINUSHI_ACTOR` | トリガーしたユーザーのログイン ID |
| `CI_COMMIT_BRANCH` / `CI_COMMIT_SHA` / `CI_PIPELINE_SOURCE` | GitLab 式の別名（移行組への配慮として同値を入れる） |

優先順位：組み込み ＜ トップ `variables` ＜ ジョブ `env` ＜ プロジェクト変数（シークレット含む。5 節／8 節）。同名は後勝ち。

---

## 4. ランナー方式

### 4.1 方式比較

| 方式 | 概要 | 長所 | 短所 | 判定 |
|---|---|---|---|---|
| (a) アプリ内蔵 | okuninushi 内のバックグラウンドスレッドがキューを消費し、そのままサブプロセス実行 | 新規プロセス不要、DB 直接アクセス、API 追加なし | 実行がサーバーと**同一 OS ユーザー**（DB ファイル＝パスワードハッシュや全プロジェクトのシークレット、bare リポジトリへ到達可能）。1 vCPU／1 GB で Web 応答と資源を奪い合う。**デプロイのたびのサーバー再起動で実行中ジョブが死ぬ**（本プロジェクトは再起動が頻繁） | 不採用 |
| (b) 別プロセスのポーリング型（AI ワーカー同型） | Python ランナーが REST API でジョブをクレームし、実行・ログ送信・結果報告 | 既存の確立パターン（`yatagarasu/`）と同型で運用が揃う。専用 OS ユーザーに分離でき、systemd の資源上限もランナーだけに掛けられる。サーバー再起動と独立。将来は別ホスト（Pi 側にランナー、Oracle 側にサーバー等）にも置ける | ランナー用 API とトークンの新設が必要。ログのチャンク送信の設計が要る | **推奨** |
| (c) systemd-run 等の外部スケジューラ委譲 | サーバーが `systemd-run` で一時ユニットを起動 | OS の資源制御をそのまま使える | サーバーにユニット起動権限が要る（権限昇格に近い）。結果・ログの回収は結局自前実装。systemd の無い環境（テスト用 nohup 起動）で動かない | 不採用 |
| (d) プラグイン機構の流用 | `repo.push` イベントをコマンドプラグインへ | 既存部品がある | fire-and-forget・10 秒上限・結果チャネルなし。CI の形ではない | 不採用 |

### 4.2 推奨構成（方式 b）の詳細

配置：`hayatama/`（`yatagarasu/` と同格）。`runner.py`＋`config.example.json`、Python 標準ライブラリのみ。

```
okuninushi (サーバー)  ──REST──▶  キュー (Omoikane: ci_pipelines / ci_jobs)
      ▲                            │
      └── ログ受信・結果受信 ── hayatama/runner.py（ポーリング）
                                   │ git clone（対象リポジトリのみ）
                                   ▼
                              作業ディレクトリで sh -c 実行
```

ランナー設定（JSON、AI ワーカーと同形式）：

```json
{
  "api_base": "http://127.0.0.1:3000",
  "token": "okuninushi-ci_REPLACE_WITH_RUNNER_TOKEN",
  "name": "my-pc",
  "work_dir": "./ci-work",
  "poll_interval_secs": 5,
  "concurrency": 1,
  "local_repos_dir": null
}
```

- **登録と認証**：サイト管理者が管理画面 `/admin/runners` でランナーを作成するとトークンを1回だけ表示（API トークンと同じ流儀）。ハッシュ（SHA-256）を `hayatamas.token_hash` に保存。ランナーは `Authorization: Bearer` で提示し、CI 用エンドポイントでのみ受理する（ユーザートークン・セッションでは叩けない）。
- **クレーム（ジョブ単位）**：`GET /api/v1/ci/jobs/next`。サーバーはアプリ全体の DB Mutex 下で次を原子的に決める：status=`pending` のジョブのうち「同一パイプラインで自分より前のステージのジョブが全て終端（成功、または allow_failure の失敗、または skipped）」であるものから最古の1件を `running` にし、`runner_id` と `started_at` を記録して仕様を返す。ステージ内並列はランナーの `concurrency` 分だけクレームを繰り返すことで自然に実現する（サーバー側は並列度を持たない）。
- **ジョブ仕様**：pipeline／job の ID、プロジェクトキー、リポジトリ ID と clone 情報、対象 SHA とブランチ、script 行列、解決済み環境変数（プロジェクト変数を含む。protected の出し分けはサーバー側で済ませる＝8.3 節）、タイムアウト秒、ログ送信先。
- **checkout**：ジョブごとに新規作業ディレクトリ `<work_dir>/job-<job_id>/` を作り、対象 SHA を checkout する。
  - 既定は git HTTP（`git clone`＋`git checkout <sha>`）。認証にはランナートークンを使う：git transport の認可に「ランナートークンは upload-pack（読み取り）のみ全リポジトリ可」の特例を足す。ランナーは対象リポジトリ以外を clone しない（仕様で渡された URL のみを使う）が、トークン自体の権限範囲はサイト全体の読み取りになる点は 8.2 節に明記する。
  - `local_repos_dir`（サーバーの repos ディレクトリのパス）を設定した場合はローカルパスから clone する（高速・認証不要）。同一ホスト配置専用の最適化で、ファイルシステム権限で bare リポジトリ群の読み取りを許可することと等価である点をドキュメントに書く。
  - PR パイプラインの checkout 対象は**ソースブランチ先端 SHA**（GitLab の MR パイプラインの簡易形）。マージ結果ツリーでの実行（GitHub 式）は拡張扱い（10 節）。
- **実行**：script 行を順に `/bin/sh -c` で実行。プロセスグループを分離し（`start_new_session` 相当）、タイムアウト時はグループごと kill。stdout／stderr は統合して行単位でバッファし、秘密値のマスク（8.3 節）を施してから、5 秒間隔または 32 KiB ごとに `POST /api/v1/ci/jobs/:id/log` へ追記送信する。終了時に `POST /api/v1/ci/jobs/:id/finish`（status と exit_code）で報告。
- **キャンセル**：ログ追記 API の応答に `{"cancel": true}` を含められるようにし、ランナーは受けたらプロセスグループを kill して `canceled` で finish する（ポーリング間隔＝数秒で効く）。
- **ハートビートと回収**：ランナーはポーリングのたびに `POST /api/v1/ci/runners/heartbeat` を兼ねる（`last_seen_at` 更新）。サーバーは `/next` 処理の冒頭で「`last_seen_at` が 5 分以上古いランナーが `running` のままにしているジョブ」を `failed`（理由：runner lost）に戻す**遅延リーパー**を行う（アプリに定期タイマーが無いための近似。管理画面のランナー一覧で最終確認時刻が見える）。
- **後片付け**：finish 後に作業ディレクトリを削除する（成功・失敗とも）。デバッグ用に `keep_failed_workdir: true`（既定 false）を用意。
- **資源の既定値**：同時実行 1（設定上限 4）。小型VPS級（1 vCPU／1 GB）ではサーバー（RSS 約 44 MB）と合わせてもジョブ側に数百 MB を残せるが、重いビルドはホスト全体を圧迫しうるため、systemd 例では `MemoryMax`／`CPUQuota` をランナーユニットにだけ掛ける形を示す（9 節のデプロイ例）。

### 4.3 ログの保存先

- **ログ本文はファイル**：`<data_dir>/ci/logs/<pipeline_id>/<job_id>.log`。Omoikane には入れない（理由：ログは追記型の大きなテキストで、Omoikane の変更ジャーナルと単一ファイル DB を肥大させる。プラグイン出力上限やバックアップの考え方とも、ファイル分離が整合する）。
- 1 ジョブ上限 **5 MiB**：ランナー側で打ち切り（末尾に打ち切りマーカー行を付ける）、サーバー側の追記 API でも上限を超えた分は捨てて数える（二重防御）。
- DB 側（`ci_jobs`）には `log_path` と `log_bytes` だけを持つ。保持期間と削除の実行主体は 11 節。

---

## 5. データモデル

スキーマステップ `0015_ci` を追加し、`db.rs` の `ALL_TABLES` に最終形で定義する（既存方式どおり）。型は Omoikane の T（Text）／I（Int）／F（Float）、真偽は I の 0/1、時刻は UNIX 秒（I）。

| テーブル | 主な列 | 備考 |
|---|---|---|
| `hayatamas` | name T, token_hash T, description T, last_seen_at I, created_by I, created_at I | サイト単位のランナー登録。トークンはハッシュのみ |
| `ci_pipelines` | project_id I, repo_id I, pr_id I（0＝なし）, number I, event T, ref T, sha T, status T, message T, config_yaml T, actor_id I, created_at I, started_at I, finished_at I | `number` はリポジトリ単位の連番（PR 番号と同じ「最大値＋1」方式）で URL に使う。`config_yaml` は実行時点の設定スナップショット（監査・表示用。再実行時は SHA から読み直す） |
| `ci_jobs` | pipeline_id I, name T, stage T, position I, status T, allow_failure I, exit_code I（-1＝なし）, runner_id I, log_path T, log_bytes I, created_at I, started_at I, finished_at I | `position` はステージ内の定義順（表示順） |
| `ci_variables` | project_id I, key T, value T, masked I, protected I, created_by I, created_at I, updated_at I | プロジェクト単位の環境変数／シークレット。(project_id, key) の一意性はアプリ側で検証（既存テーブル群と同じ流儀） |
| `ci_repo_settings` | repo_id I, ci_required I, updated_by I, updated_at I | リポジトリ単位の設定行（無ければ既定）。当面は「CI 成功をマージ必須にするか」のみ。置き場所は 11 節の 1 |

状態の語彙：

- パイプライン：`pending`（作成済み・未開始）／`running`／`success`／`failed`／`canceled`／`error`（設定エラー等で実行前に失敗）
- ジョブ：`pending`／`running`／`success`／`failed`／`canceled`／`skipped`（前段ステージの必須ジョブ失敗により実行しない）

パイプライン状態の集約（サーバー側の単一関数 `ci::recompute_pipeline` で、ジョブ finish のたびに再計算して `ci_pipelines.status` に書き戻す）：

- いずれかのジョブが `running` → `running`
- 全ジョブ終端のとき：`allow_failure=0` のジョブに `failed` があれば `failed`。キャンセル要求で止まった場合は `canceled`。それ以外は `success`（allow_failure の失敗はジョブ行に警告として残る）
- 前段ステージの必須ジョブが失敗したら、後段ステージの未実行ジョブは `skipped` にする（クレーム対象から外れる）

検索・監査：パイプラインとジョブは `search_docs` には載せない（横断検索の対象外）。プラグインイベントへの `pipeline.finished` 追加は拡張（9 節）。

---

## 6. トリガー

### 6.1 push（HTTP／SSH 共通）

投入点は `git_http::process_push`（1.1 節）。ここが受け取る ref 変化（refname、旧 SHA、新 SHA）ごとに：

1. `refs/heads/*` の変化で、新 SHA がゼロ（ブランチ削除）でないものを対象にする。タグ（`refs/tags/*`）は v1 では対象外。
2. 新 SHA のツリーから `.okuninushi-ci.yml` を読む。無ければ何もしない。読み取り・検証に失敗したら `error` 状態のパイプラインを1件作り、`message` に行番号つきエラーを入れる（ジョブは作らない）。
3. 設定の `on` に `push` を含み、かついずれかのジョブのブランチフィルタ（`branches`／`branches_ignore`）に合えば、対象ジョブだけを含むパイプライン（event=`push`、ref＝ブランチ、actor＝push したユーザー）を作る。フィルタに合うジョブが1つも無ければ作らない。
4. 同じブランチをソースとする**オープン PR** がある場合、設定の `on` に `pull_request` を含めば、PR 用パイプライン（event=`pull_request`、pr_id つき、sha＝新先端）も作る（6.2 節と合わせて PR のチェック欄の供給源になる）。
5. 重複防止：同一（repo_id, sha, event, pr_id）で `pending`／`running` のパイプラインが既にあれば新規作成しない（PR 作成と push が競合しても二重に走らない）。

なお AI ワーカーの push（`ai/issue-*` ブランチ）も通常の push として扱われる。AI ブランチで CI を回したくないプロジェクトは `branches_ignore: ai/*` で外せる（設定例としてドキュメントに載せる）。

### 6.2 PR の作成・再オープン

- Web の `pulls_create_submit` と API の `create_pull` は、どちらも PR 作成後にプラグインイベント `pull.created` を発火している。その隣に CI 投入（`ci::on_pr_changed`）を置く。再オープン（`pull_reopen_submit`）も同じ。
- 設定はソースブランチ先端 SHA のツリーから読む。`on` に `pull_request` を含み、ソースブランチがフィルタに合うジョブがあればパイプラインを作る。
- PR への新しい push（synchronize）は 6.1 の手順 4 でカバーされる（PR 作成フックは不要）。

### 6.3 マージ完了（デフォルトブランチの push 相当）

1.2 節のとおり、マージは receive-pack を通らない。Web／API 両マージ経路が通る「`set_pr_merged`＋`pull.merged` 発火」の近傍で、マージ結果コミット（`perform_merge_for` の戻り値 SHA）を対象に、event=`push`、ref＝ターゲットブランチとして 6.1 と同じ投入を行う。これにより「マージ後にデフォルトブランチで CI が回る」が成立する。

### 6.4 手動実行・再実行・キャンセル

- 手動実行：パイプライン一覧画面の「新規実行」（ブランチ選択→その先端 SHA で event=`manual`）。権限はリポジトリ書き込みロール（管理者／開発者）。REST でも `POST /api/v1/repos/:id/pipelines`（`{ref}`）を用意する。
- 再実行：パイプライン詳細の「再実行」。同じ SHA・event・PR 紐付けで新しいパイプラインを作る（設定は SHA から読み直す。保存済みスナップショットは表示専用）。
- 失敗ジョブだけの再実行（GitLab の retry）は拡張扱い（v1 はパイプライン単位）。
- キャンセル：`pending` は即 `canceled`。`running` はキャンセル要求を立て、ランナーがログ追記の応答で受けて停止する（4.2 節）。権限は手動実行と同じ。

### 6.5 REST API まとめ（新規分）

| メソッド・パス | 用途 | 認証 |
|---|---|---|
| `GET /api/v1/ci/jobs/next` | ジョブのクレーム | ランナートークン |
| `POST /api/v1/ci/runners/heartbeat` | 生存通知 | ランナートークン |
| `POST /api/v1/ci/jobs/:id/log` | ログ追記（応答に cancel フラグ） | ランナートークン（自ランナーのジョブのみ） |
| `POST /api/v1/ci/jobs/:id/finish` | 結果報告 | 同上 |
| `GET /api/v1/repos/:id/pipelines` | 一覧取得 | メンバー（読み取りロール可） |
| `POST /api/v1/repos/:id/pipelines` | 手動実行 | 書き込みロール |

---

## 7. 画面

ルートはリポジトリ配下に置く（プロジェクト共通タブ `.ptabs` では「リポジトリ」が現在地になる。PR 画面と同じ扱い）。

| ルート | 内容 |
|---|---|
| `GET /:key/:repo/pipelines` | パイプライン一覧：番号、状態バッジ、イベント種別（push／PR #n／手動）、ブランチ、短縮 SHA（コミット詳細へのリンク）、実行者、作成日時、所要時間。手動実行フォーム（ブランチ選択） |
| `GET /:key/:repo/pipelines/:number` | パイプライン詳細：メタ情報（イベント、SHA、実行者、設定スナップショットへの折りたたみ表示）、ステージ順のジョブ表（名前、状態、所要時間、終了コード、ログへのリンク）。再実行／キャンセルボタン（書き込みロール） |
| `GET /:key/:repo/pipelines/:number/jobs/:job_id/log` | ログ閲覧：`<pre>` でマスク済みログを表示（既定は末尾 2000 行、`?full=1` で全量）、`.log` ダウンロード。実行中ジョブでは「再読み込み」導線（ライブ追尾は拡張候補） |
| `GET /admin/runners` / `POST /admin/runners` ほか | サイト管理者：ランナー作成（トークン1回表示）、一覧（名前、最終確認時刻）、削除。テーマ・祝日の管理画面と同じ流儀でサイドバーの管理セクションから辿る |
| プロジェクト設定 `/:key/settings` の新節 | 「CI/CD 変数」：変数の一覧（キー、masked／protected の印、更新日時）と追加・編集・削除。**値は再表示しない**（編集は値の再入力式）。プロジェクト管理者のみ |

状態バッジは既存 `.badge` の修飾クラスで表す（色は既存トークンのみ：success＝緑系、failed／error＝赤系、running＝アクセント、pending＝グレー、canceled＝弱色、skipped＝弱色＋斜体等）。新規 i18n キーは `ci.*` に約 35 件（両ロケール）を見込む。

### 7.1 コミットへの状態表示

- コミット一覧とコミット詳細に、その SHA の最新パイプライン（イベント不問）の状態バッジを出し、パイプライン詳細へリンクする。取得は SHA の集合に対する一括引き（`ci_pipelines` を sha で引く）にし、一覧の N+1 を避ける。
- リポジトリトップの最終コミット表示にも同じバッジを付けられる（プロジェクトトップと同じ部分劣化の方針で、CI が無い場合は何も出さない）。

### 7.2 PR のチェック欄

PR 詳細のマージボックス（`.merge-box`）内に「チェック」節を新設する。

- 対象は PR の現在のソース先端 SHA。優先順位：その PR の `pull_request` パイプライン最新 ＞ その SHA の `push` パイプライン最新。
- 表示：全体状態の1行（成功／失敗／実行中／未実行）＋ジョブごとの行（名前、状態、所要時間、ログへのリンク）。
- パイプラインが無い PR では節自体を「CI 未設定」として薄く出すか、設定ファイルが無い場合は節を出さない（7.3 のゲート無効時は何も出さないのが既定。リポジトリに `.okuninushi-ci.yml` がある場合のみ「未実行」を出す）。

### 7.3 マージゲート（CI をマージ条件にする）

- リポジトリ設定 `ci_required`（`ci_repo_settings`、既定 OFF）を ON にすると、そのリポジトリの PR マージには「現在のソース先端 SHA の最新パイプラインが `success`」を必須にする。
- 効く範囲：Web のマージボタン、REST の `POST /api/v1/pulls/:id/merge` の両方（AI のマージも同じ条件。`ai_merge_allowed` の既存チェックとは独立に効く）。
- 失敗時の見せ方：Web は既存の `?merge_error=` パターンに `ci_pending`／`ci_failed` を追加、API は 400＋理由。マージボックスのチェック節に理由を明示する。
- **設定ファイルが無い SHA ではゲートを掛けない**（CI を導入していないリポジトリで `ci_required` を誤って ON にしても詰まらないため）。設定エラー（`error` 状態）のパイプラインは「成功していない」としてゲートを掛ける。

### 7.4 承認ルール・自動マージとの継ぎ目

承認ルール（必要承認数の設定、承認不足時のマージ拒否）と「承認が揃ったら自動マージ」がある。CI はここへ次の形で合流する。

1. **単一のマージ可否評価**：マージ可否は「ブロッカーの列挙」として一箇所で評価する形を前提にする（評価対象：ドラフト、承認数、CI 状態、競合、変更なし等）。手動マージ（Web／API）と自動マージの双方がこの評価を通る。CI 側はブロッカーとして `ci_pending`／`ci_failed`（7.3 節の条件）を追加するだけにし、評価の呼び出し側は増やさない。
   - 評価は `db::merge_check` に切り出されている（DESIGN.md 5.6 節）。
2. **自動マージの再評価トリガー追加**：自動マージは「承認が揃った時点」で評価されるが、CI 併用時は「承認は揃っているが CI 実行中→成功した時点」が最後の条件充足になる。そこで、**パイプラインが終端状態になった時点**（ランナーの finish 受信→`recompute_pipeline` の直後）を再評価トリガーに追加する：その SHA をソース先端に持つオープン PR のうち自動マージが予約されているものを評価し、可否が通れば既存の `perform_merge_for` でマージする。
   - マージの実行者は「自動マージを予約したユーザー」とし、`merged_by` もそのユーザーにする。PR コメントに「CI 成功により自動マージしました」の記録を残す（履歴の通常経路）。
   - 競合・変更なし等で失敗した場合は自動マージ予約を解除し、理由を PR コメントに残す（無言で諦めない）。
   - 評価時点ではソース先端 SHA がパイプラインの SHA と一致することを再確認する（評価後に新しい push が来ていたらマージしない。`perform_merge_for` 内の update-ref CAS が最終防衛）。
3. **マージボックスの表示統合**：7.2 節のチェック節と承認状態は、マージボックス内で「マージ条件」のリストとして並べる（条件ごとに ✓／✗／実行中）。利用者からは「あと何が揃えばマージできるか」が1箇所で読める形にする。

---

## 8. セキュリティ

### 8.1 前提（正直な明記）

CI は本質的に「**リポジトリへ push できる者（書き込みロール）が書いた任意のシェルコマンドを、サーバーホスト上で実行する**」機能である。GitHub／GitLab でも信頼モデルは同じ（プライベートリポジトリの CI はその前提で運用される）だが、Okuninushi では置き場所が個人のホスト（Raspberry Pi／Oracle の小規模 VM）であり、サーバー本体・DB・他プロジェクトと同居する。したがって：

- **ランナーの登録はサイト管理者のみ**（プラグインのインストールと同じ信頼判断）。プロジェクト側は「設定ファイルを置く」ことはできても、ランナーが居なければ実行されない。
- ドキュメントと管理画面に「ランナーを有効にすると、書き込み権限を持つメンバーのコードがランナーの OS ユーザーで実行されます」と明記する。

### 8.2 実行環境の分離

- ランナーは**専用 OS ユーザー**（例：`okuninushi-ci`）で動かす。サーバーのデータディレクトリ（Omoikane ファイル＝パスワードハッシュ・全プロジェクトの変数値を含む）への読み取り権限を与えない。作業ディレクトリはランナーユーザーのホーム配下。
- ジョブの環境変数は最小構成から組み立てる：`PATH`、`HOME`＝作業ディレクトリ、`LANG`、`TERM=dumb` に、組み込み変数と設定・プロジェクト変数を重ねる。ランナープロセス自身の環境（サーバー側の秘密が混ざりうるもの）を継承しない（プラグイン配信の「環境変数最小化」と同じ作法）。
- clone は既定で git HTTP 経由（4.2 節）。ランナートークンの権限は「全リポジトリの upload-pack（読み取り）＋ CI API のみ」に限定し、書き込み・画面・通常 API には使えないようにする。ローカルパス clone を使う場合は、その範囲の読み取りを明示的に許可したものとして扱う。
- ネットワーク：v1 では**許可する**（依存取得が CI の通常用途のため）。ただしジョブコードからは LAN やクラウドメタデータへも到達しうることを明記し、緩和策として「ランナーを別ホストに置く（API 接続のみで成立する構成上の利点）」「OS 側の egress 制御」を運用ドキュメントに挙げる。ネットワーク名前空間での遮断は拡張候補（依存取得と両立しない場面が多いため既定にはしない）。

### 8.3 シークレット（プロジェクト変数）

- 置き場所は DB の `ci_variables`（プロジェクト単位）。**値は平文で保存する**（実行時に環境変数として渡す以上、ハッシュ化はできない）。DB ファイル自体の保護（ファイル権限、バックアップの扱い）がそのまま秘密の保護になることをドキュメントに明記する。暗号化保存は鍵管理の置き場所が新たな問題になるため v1 では行わない（「やらない」と決めている）。
- 画面：キーの一覧のみで、値は再表示しない（GitHub Secrets と同じ）。編集は値の入れ直し。作成・変更・削除はプロジェクト管理者のみで、変更は監査のため「誰がいつキー集合を変えたか」をプロジェクト設定の通常履歴とは別にサーバーログへ残す（値そのものはログに出さない）。
- **マスク**：`masked=1` の値は、ランナーがログ送信前に出現箇所を `***` へ置換する。対象は生値そのもの（URL エンコード形や Base64 形は v1 の対象外と明記）。マスクは「うっかり漏れ」の防止であり、ジョブコードが意図的に値を分割・変換して出せば防げないことも明記する（GitHub／GitLab のマスクも同性質）。
  - 短い値（3 文字未満）は誤置換が多いためマスク対象から外し、UI で注意を出す。
- **protected**：`protected=1` の変数は、「event が push／manual かつ ref がリポジトリのデフォルトブランチ」のパイプラインにだけ渡す。PR パイプラインと非デフォルトブランチには渡さない（GitLab の protected variables の簡易形）。判定はサーバー側（クレーム時の環境変数解決）で行い、ランナーは受け取った分だけを扱う。
- AI ワーカーとの関係：AI アカウントの push でも CI は走る。protected 変数が AI の作業ブランチに渡らないのは上記ルールどおりで、AI がシークレットを必要とする作業は v1 の想定外とする。

### 8.4 資源と濫用の上限

| 項目 | 既定 | 上限（サーバー側で強制） |
|---|---|---|
| ジョブのタイムアウト | 設定 30 分 | 120 分（設定ファイル検証でも弾く） |
| パイプラインあたりジョブ数 | ― | 20 |
| ログ | ― | 1 ジョブ 5 MiB（超過分は捨ててマーカー） |
| 設定ファイル | ― | 64 KiB |
| ランナー同時実行 | 1 | 4（ランナー設定） |
| 同一 SHA の重複パイプライン | 作らない（6.1 節の重複防止） | ― |

- ジョブの暴走対策はランナー側のプロセスグループ kill が担い、サーバー側は遅延リーパー（4.2 節）で状態を回収する。
- 変数の値の長さ上限（8 KiB／件、64 件／プロジェクト）を検証で設ける。

---

## 9. 運用まわり（デプロイ・バックアップ・プラグイン）

- **デプロイ例**（systemd、Raspberry Pi／Debian 想定）：
  ```ini
  [Service]
  User=okuninushi-ci
  WorkingDirectory=/home/okuninushi-ci/hayatama
  ExecStart=/usr/bin/python3 runner.py --config config.json
  Restart=always
  MemoryMax=768M
  CPUQuota=80%
  ```
  設定ファイル（トークンを含む）は所有者 `okuninushi-ci` の 600 にする。テスト環境のような nohup 起動でも同じ設定ファイルで動く。
- **バックアップ**：`backup.rs` の `DIR_COMPONENTS` に `"ci"` を追加し、ログ（と将来のアーティファクト）をバックアップ対象に含める。パイプライン／ジョブのメタデータは DB 内なので従来どおり含まれる。
- **プラグイン**：イベント種別は v1 では追加しない。`pipeline.finished` の追加は、既存の Event 構造（pr_id／repo_id を持つ）に載せられるため拡張候補とする（購読側の後方互換は「未知の種別は無視」が既存の作法）。
- **i18n**：新規キーは `ci.*` 名前空間で ja／en 両ロケールに追加（i18n スイートのキー集合一致で担保）。

---

## 10. 対応範囲と拡張の候補

### 対応済み

設定パーサ（行番号つきエラー）、トリガー（push／PR 作成・再オープン／マージ完了／手動・再実行・キャンセル）、ランナー API と git transport のランナー読み取り特例、Python ランナー、画面一式（パイプライン一覧／詳細／ログ、ランナー管理、プロジェクト設定の変数節、コミットバッジ、PR チェック欄）、マージゲート `ci_required` と自動マージへの CI 合流（7.4 節）、タグ契機、アーティファクトと `after_script`、後段ジョブへのアーティファクト受け渡し（受け取り側ジョブの `downloads: [ジョブ名]` で明示指定し、ランナーが checkout 直後に展開する。指定ジョブの成果物が無い場合はそのジョブを失敗させる。取得 API は `GET /api/v1/ci/jobs/:id/artifacts`（一覧）と同 `/:artifact_id`（実体）で、ランナー認証＋`downloads` 列挙分のみに制限）、プロジェクト別ランナー（対象プロジェクトの許可リスト）。

v2.44（DESIGN.md 5.44）で追加：依存キャッシュ（ランナーローカル。`<cache_dir>/<project>-<repo>/<key>.tar.gz` をジョブ前後で復元／保存し、`key` の `{branch}`／`{sha}` 置換と `restore_keys` の前方一致フォールバックを持つ。サーバーはキャッシュ内容を持たない）、`depends_on` と `when` 条件（events／branches／tags／paths／status。paths は対象コミットの変更ファイルで判定）、マトリクス展開（上限つき。値は環境変数として渡す）、スケジュール実行（cron 式をプロジェクト設定で登録し、ランナーのポーリングへの相乗りでサーバーが期限到来分を投入する。サイトタイムゾーン解釈・停止中の回は1回に集約）、ジョブの `retry`、ジョブ並行の常駐 `services`（プロセス方式。ポート待ちあり）。ジョブごとの定義メタデータは側表 `ci_job_defs`、スケジュールは `ci_schedules` に置く（既存テーブルへの列追加なし）。

v2.45（DESIGN.md 5.45）で追加：ステップ隔離（ジョブの `isolation: torifune`＋`image`＋`limits`）。ランナーが Torifune コンテナの中で script／after_script を実行し、ワークスペースは `/workspace` へバインドマウント、ジョブの timeout と limits はコンテナの timeout と cgroup 制限に渡る。前提（Linux・root・torifune バイナリ・登録済みイメージ）が満たない場合は理由をログに残してジョブを失敗させ、隔離なしへは落とさない。DB 変更なし（スペックの追加フィールドのみ）。

### 未対応（拡張の候補）

- `when: manual` ジョブ（ステージを止めて画面から開始）、ログ画面の自動更新（既存の外部 JS 配信方式でポーリング）。
- プラグインイベント `pipeline.finished`。
- 環境／デプロイ記録、ランナータグ、merged-result PR パイプライン、per-job の clone トークン（ワンタイム化）による読み取り権限の最小化。
- 隔離の残り：rootless（user namespace）実行、Windows ランナーでの隔離、イメージレジストリからの pull、ステップ単位の隔離指定（現行はジョブ単位）、services の隔離（現行はホストプロセスのまま）。

---

## 11. 設計上の決定

1. **`ci_required` の置き場所**：リポジトリ単位の新テーブル `ci_repo_settings`。承認ルール `repo_merge_rules` と並びを揃え、設定UIもプロジェクト設定ページの同じ並びに置く。
2. **自動マージ評価の合流**：`db::merge_check` に CI ブロッカー種別（CiPending／CiFailed）を追加する形で合流する。パイプライン終端（成功・失敗・キャンセル・打ち切り）を再評価トリガーとし、成功でマージ実行、失敗で予約解除＋理由コメント、CI待ちのみなら予約維持。
3. **ログ保持**：既定90日。削除の実行主体は「サーバー起動時の掃除＋ランナーのポーリングへの相乗り（最大で1時間に1回）」（`ci::cleanup_old_logs` / `ci::maybe_cleanup_logs`）。保持日数は定数 `LOG_RETENTION_DAYS`（環境変数化はしない）。
4. **PR パイプラインの対象 SHA**：ソースブランチ先端。
5. **設定ファイル名**：`.okuninushi-ci.yml`（リポジトリ直下）。
6. **YAML パーサ**：`[a, b]` のブラケット付きインラインリストと `a, b` のカンマ区切りリストの両方に対応する。フローマップ（`{...}`）はエラー。
7. **ランナートークン**：git アクセスは upload-pack のみ許可し、receive-pack は 403 で拒否する。ユーザートークンとランナートークンは相互に流用できない（CI API はランナートークンのみ、通常 API はユーザートークンのみ）。
8. **ランナーのプロキシ環境変数**：ランナーは `git clone` にプロキシ環境変数を引き継ぐ（`hayatama/README.md` にも記載）。
9. **未クレームパイプラインの打ち切り**：活動のないまま一定時間を超えた pending／running パイプライン（実行中ジョブがあるものを除く）を `error` として終端し、理由 `no runner: no runner claimed this pipeline within 24 hours` を保存する。既定は 24 時間（Gitea の放置ラン打ち切りと同方針）、環境変数 `OKUNINUSHI_CI_UNCLAIMED_TIMEOUT_SECS` で変更可。評価はマージ可否判定・PRチェック欄の描画・ランナーのポーリングに相乗りして遅延実行し、理由はパイプライン詳細とPRのチェック欄に表示される。`ci_required` のゲートでは失敗として扱われ、自動マージ予約があれば解除＋理由コメントまで連動する。
10. **パイプライン REST 表現**：エラー理由は `error_message` キーで返す（DB列名は `message`）。
11. **外部ランナー**：GitLab Runner と同じモデル。ランナーは `hayatama/runner.py`（Python 標準ライブラリのみ）で、インスタンスの URL とトークンだけで接続し、ポーリング型のため受付ポート不要。複数ランナーの同時稼働と原子的クレーム（単一DBロック内）に対応する。管理画面 `/admin/runners` で登録・一覧・削除ができ、トークンは登録時に一度だけ表示（保存は SHA-256 ハッシュ）。導入手順（設定ファイル／環境変数、systemd ユニット例 `hayatama/hayatama-runner.service`）は `docs/ci-guide.md` と `hayatama/README.md` にある。
12. **ステップ隔離は Torifune に委ねる**（v2.45）：ランナー（Python）は Torifune の CLI を駆動する。CLI は `libtorifune::run` の薄い層であり、実行そのものはライブラリが行う。ランナーに Rust を持ち込まず、Torifune 側の検証（受け入れ 20/20）をそのまま使える形を選んだ。隔離の指定はジョブ単位（`isolation`／`image`／`limits`）で、クレーム判定に影響しないため `ci_job_defs` には載せず、スペック JSON の追加フィールドだけで運ぶ（DB 変更なし。旧ランナーは無視する）。前提不足時は「隔離なしで実行」を絶対に選ばず、理由つきでジョブを失敗させる（Torifune 仕様の「制限が効かないのに成功扱いにしない」と同じ原則）。

**配置先**：サーバーとランナーを同居させるか、ランナーだけ別ホストにするかは運用で決める。CI は資源消費の中心になるため、小型の環境ではランナーを別ホストにすることを勧める。

**テスト**：パーサ単体テスト（Rust）と E2E（`tests/ci_check.py`、偽ランナー駆動＋実ランナーサブプロセス）で、ステージゲート、`allow_failure`、変数のマスクと保護、設定エラーの可視化、再実行・キャンセル、`ci_required` ゲート、マージ完了トリガー、自動マージの成功・失敗連動、未クレームパイプラインの打ち切り、トークンの権限分離、実ランナーでの完走とログ還流を確認している。サーバーと別ホストのランナーでの実機検証でも、push → 実行 → PR ゲート → マージまで通る。
