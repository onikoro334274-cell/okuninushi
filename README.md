# Okuninushi

Lightweight, self-hosted DevOps for humans and AI agents — a GitLab + Redmine alternative built from
scratch in Rust. Git hosting, issues, time tracking, wiki, CI & AI workers. The app process itself
idles at ~8 MB RSS (measured idle on a 1 GB test instance with little data), so the stack runs comfortably
on a Raspberry Pi or a small VPS. Memory use does grow with the amount of data held: in a field
deployment with 455 issues and 17 repositories, the app process was reported at 22.9 MB RSS
ten minutes after startup. It also
ships its own web framework (kunitokotachi), reverse proxy (ukihashi), embedded database (omoikane),
a polling CI runner, an AI-worker integration, and migration tools for GitLab and Redmine.
Licensed under MIT. The documentation below is in Japanese.

人とAIが共に開発するための、ラズパイでも動く超軽量オールインワン開発基盤。

## 概要

- **何ができるか**：Gitホスティング（clone／push・PR・コードブラウザ）、チケット・かんばん・ガント、工数、Wiki／ナレッジベース、CI/CD（外部ランナー）、Webhook、プラグイン、テーマ、AIワーカー、GitLab／Redmine からの移行。
- **必要な物**：Rust（stable・edition 2021）、`git` CLI。CI ランナーと移行スクリプトは Python 3（標準ライブラリのみ）。SSH 経由の Git を使う場合は OpenSSH。
- **ビルド**：`cargo build --release`（詳細は下の「ビルドと起動」の「ビルド」）。移行ツール `mikazuchi/` はワークスペース外の独立クレートで、`cd mikazuchi && cargo build --release`。
- **起動**：`./target/release/okuninushi serve`（設定は `OKUNINUSHI_*` 環境変数。下の「起動（アプリ単体）」）。外部公開するときは `ukihashi`（TLS 終端）を前段に置く（`docs/reverse-proxy.md`）。
- **最初の管理者**：`OKUNINUSHI_ADMIN_USER`／`OKUNINUSHI_ADMIN_PASSWORD` を付けて初回起動するか、`okuninushi create-admin <ユーザー名> <パスワード> <表示名>`（下の「初期ユーザーの作成」）。
- **移行**：GitLab／Redmine／Subversion からの取り込み手順は下の「GitLab / Redmine からの移行」と `docs/migration.md`。
- **更新・運用**：`docs/update-procedure.md`・`docs/security.md`・`docs/performance.md`・`docs/ci-guide.md`・`docs/api.md`。テストは `tests/run_all.sh`。
- **ライセンス**：MIT（[LICENSE](LICENSE)）。

目次：概要／設計と実装／構成／ビルドと起動／最初の管理者／機能（Git ホスティング・チケット・工数・Wiki／ナレッジベース・
プルリクエスト・かんばん／ガント・CI/CD・AIワーカー・Webhook／プラグイン／テーマ・移行・ほか）／運用／開発／ライセンス。

## 設計と実装

GitHub／GitLab風のGitホスティングに、Redmineのチケット・工数・ナレッジ（Wiki）を統合する自前プラットフォーム。設計は [DESIGN.md](DESIGN.md) を参照。

Webフレームワークとリバースプロキシも自作で、外部のWebフレームワーク（axum等）には依存しません。機能ごとの設計は DESIGN.md の 5 節、変更の履歴は [CHANGELOG.md](CHANGELOG.md) にあります。

## 構成（Cargoワークスペース）

```
kunitokotachi/     自作Webフレームワーク（ライブラリ）
            tokio の TcpListener 上に HTTP/1.1 を自前実装。
            リクエスト解析・keep-alive・Content-Length / chunked 両対応、
            :param ルーター、Cookie / クエリ / フォーム解析、ミドルウェア
            （アクセスログ・セキュリティヘッダ）、ストリーミング応答。
            Git のスマートHTTPはボディを subprocess の stdin へ流し、
            stdout をそのままレスポンスとして流す（全体をメモリに載せない）。
okuninushi/     アプリ本体（バイナリ okuninushi）
            認証・プロジェクト・リポジトリ・コードブラウザ・Git転送。
ukihashi/   自作リバースプロキシ（バイナリ ukihashi）
            TLS終端（rustls）、ホスト／パス振り分け、X-Forwarded-* 付与、
            IP単位レート制限、セキュリティヘッダ、HTTP→HTTPSリダイレクト。
omoikane/      自作DB（バイナリ omoikane-cli）
            ログ構造化ストレージ＋SQLサブセット／JSONクエリAPI、
            全文（バイグラム）・ベクトル検索、変更ジャーナル。
            設計は omoikane/DESIGN.md。
mikazuchi/ 移行・取り込みツール（ワークスペース外の独立クレート）
            mikazuchi（SQLite→Omoikane変換）と mikazuchi-dumpimport
            （PostgreSQL／MySQLダンプ・CSV→Omoikane）、mikazuchi-import
            （GitLab／Redmine 移行の中間形式→Okuninushiデータ）。
migration/  GitLab／Redmine からの取得スクリプト（Python標準ライブラリのみ）
docs/       運用ドキュメント
```

## ビルドと起動

### ビルド

```bash
cargo build --release
# バイナリ: target/release/okuninushi, target/release/ukihashi
```

### 起動（アプリ単体）

```bash
./target/release/okuninushi serve
```

設定は環境変数で行います。

| 変数 | 既定値 | 説明 |
|---|---|---|
| `OKUNINUSHI_BIND` | `127.0.0.1:3000` | 待ち受けアドレス |
| `OKUNINUSHI_TIMEZONE` | （未設定＝UTC） | 画面表示の既定タイムゾーン（下記「表示タイムゾーン」参照）。`Asia/Tokyo` のような地域名か `+09:00` のような固定オフセット |
| `OKUNINUSHI_DATA_DIR` | `./data` | データ置き場（DB: `okuninushi.db`、リポジトリ: `repos/<プロジェクト>/<名前>.git`） |
| `OKUNINUSHI_BACKUP_DIR` | `<データ置き場の親>/backups` | `okuninushi backup` の保存先（`--backup-dir` が優先） |
| `OKUNINUSHI_LOCALES_DIR` | （「表示言語（ロケール）」参照） | ロケールファイルの置き場所 |
| `OKUNINUSHI_THEMES_DIR` | （「テーマ」参照） | テーマ（`<テーマID>/theme.css`）の置き場所。解決順はプラグインと同じ。「テーマ（CSSカスタマイズ）」参照 |
| `OKUNINUSHI_ALLOW_REGISTRATION` | `1` | `0` で新規登録ページを無効化 |
| `OKUNINUSHI_ADMIN_USER` / `OKUNINUSHI_ADMIN_PASSWORD` | — | ユーザーが1人もいない初回起動時に、この管理者を作成 |
| `OKUNINUSHI_TRUSTED_PROXIES` | （空） | `X-Forwarded-For` / `X-Forwarded-Proto` を信頼する直接接続元のIP（カンマ区切り）。同一ホストの ukihashi 配下では `127.0.0.1` を指定すると、試行レート制限が実IPで効き、セッションCookieに `Secure` が付く。本体に直接届く配置では指定しないこと（docs/security.md §5 R-1） |
| `OKUNINUSHI_LFS_DIR` | `<データ置き場>/lfs` | Git LFS の実体の置き場（リポジトリごとに分かれる）。data の外に出すと `okuninushi backup` に入らない。「Git LFS」参照 |
| `OKUNINUSHI_LFS_MAX_OBJECT_BYTES` | `268435456`（256 MiB） | LFS の 1 ファイルの上限（バイト）。ukihashi の `--max-body-mb`（既定 512）を超えない値にする |
| `OKUNINUSHI_LFS_MAX_REPO_BYTES` | `4294967296`（4 GiB） | 1 リポジトリの LFS 合計の上限（バイト）。`0` で無制限 |
| `OKUNINUSHI_JOURNAL_RETENTION_DAYS` | `90` | 変更ジャーナル（通常の変更）の保持期間。日数か `forever`（無期限）。詳細は「運用」の「変更ジャーナルの保持」 |
| `OKUNINUSHI_JOURNAL_AI_RETENTION_DAYS` | `180` | AIアカウントによる変更のジャーナルの保持期間。日数か `forever`（無期限） |
| `OKUNINUSHI_JOURNAL_SEGMENT_MB` | `16` | ジャーナルセグメントのサイズ上限（MiB）。本体ファイル内のジャーナルがこの量を超えるとセグメントへアーカイブされる |

データディレクトリの権限（700）は「運用」の「データディレクトリの権限（所有者のみ・700）」を参照してください。

### 表示タイムゾーン

画面に表示する時刻と「今日」の日付は、表示タイムゾーンで変換します
（サーバー側変換のみで、JavaScript は使いません）。

- **解決順**: ユーザーごとの設定（設定画面の「タイムゾーン」、
  DB の `user_timezones` テーブルに保存）→ サイト既定
  （管理画面 `/admin/site` のサイト設定、DB の `site_settings`
  テーブルのキー `timezone`）→ サイト既定（環境変数
  `OKUNINUSHI_TIMEZONE`）→ UTC。設定しなければ従来どおり UTC
  表示で、後方互換です。
- **指定方法**: `Asia/Tokyo` のような地域名か、`+09:00` の
  ような固定オフセット（`+0900`・`+09`・`UTC+09:00` も可）。
  地域名で表示ラベルは略号（`Asia/Tokyo` → `JST`）、オフセット
  指定ではオフセットそのもの（`+09:00`）になります。表示形式は
  `2026-12-05 10:47 JST` の形です。無効な値は保存されず
  （ユーザー設定・サイト設定）、起動時は警告を出して UTC に
  落とします（環境変数）。
- **方針（固定オフセットのみ）**: 外部の tz データベースには
  依存しません。地域名は主要な地域について標準時の固定
  オフセットへ対応付けます。**夏時間でオフセットが変わる地域
  （例: アメリカ・ヨーロッパの夏時間）は対象外**で、そうした
  地域名も標準時のオフセットで一年中表示されます。正確な夏時間
  対応が必要な場合は、季節ごとにオフセット指定へ切り替えて
  ください。
- **日付の区切りも表示タイムゾーン基準**です: 工数一覧の
  月・日グリッドと当月・当日の判定、祝日画面の当年判定、
  チケット一覧・かんばん・ガントの期日超過と「今日」、
  チケット一覧 CSV と工数一覧 CSV に含まれる日時。
- **変えないもの**: DB の保持は従来どおり Unix 時刻（UTC）の
  ままです。REST API の `*_at_iso` も UTC のままです。工数の
  作業日 `spent_on` は「YYYY-MM-DD」の日付文字列（時刻を持たない
  暦日）なので変換はしません。その代わり、新規入力時の既定値
  （＝今日）と、クイックアクション `/spend` の作業日は表示
  タイムゾーンの今日になります。バックアップのファイル名や
  マニフェストの日付も従来どおり UTC です。

## 最初の管理者

### 初期ユーザーの作成

方法A（環境変数、初回起動時のみ）:

```bash
OKUNINUSHI_ADMIN_USER=admin OKUNINUSHI_ADMIN_PASSWORD='change-me-please' ./target/release/okuninushi serve
```

方法B（CLI サブコマンド）:

```bash
./target/release/okuninushi create-admin admin 'change-me-please' '管理者'
```

その後はブラウザでログインし、「APIトークン」画面から git 用トークンを発行できます。

## 機能

### Git ホスティング（HTTP・SSH）

#### 基本機能（認証・プロジェクト・Git ホスティング）

- ユーザー登録／ログイン（パスワードは argon2id ハッシュ、セッションCookie）
- プロジェクト CRUD（作成・一覧・詳細）と最小限のメンバー管理（作成者＝管理者、メンバーの追加と権限付与）
- リポジトリ作成（ディスク上に bare リポジトリを作成）
- Git スマート HTTP（`info/refs` / `git-upload-pack` / `git-receive-pack` を git CLI の subprocess で中継）
  - clone / push は認証必須（Basic認証：アカウントパスワード、または API トークン）
  - 書き込み（push）はプロジェクトの admin / developer のみ
- コードブラウザ：ツリー表示、ファイル表示、コミット履歴、コミット差分表示
- API トークンの発行・失効（トークンは SHA-256 ハッシュで保存、平文は発行時に1回だけ表示）
- セキュリティ：ログイン試行のレート制限（同一IPから15分間に10回失敗でブロック）、
  セキュリティヘッダ（CSP / X-Content-Type-Options / X-Frame-Options / Referrer-Policy）、
  フォームの CSRF 対策（double-submit cookie）、リクエストボディサイズ上限
  （Webフォーム 2MiB、Git転送 512MiB）
- **リポジトリ削除 UI**（プロジェクト管理者のみ、名前入力の二段階確認）
- **コード検索**（`/<プロジェクト>/<リポジトリ>/search`）：
  ブランチを選んで `git grep` で検索する。結果はファイル・
  行へのリンクになり、総件数と上限（200件）到達は常に表示
  される（黙って切り捨てない）
- ファイル表示の各行にコメントを付けられます（表示中のコミットに固定され、自分のものだけ削除可能）。

#### git clone / push の動作確認手順

```bash
# 1. ブラウザでログイン → プロジェクト作成 → リポジトリ作成
# 2. 「APIトークン」画面でトークンを発行（okuninushi_... を控える）

# 3. clone（空のリポジトリでも可）
git clone http://<ユーザー名>:<トークン>@127.0.0.1:3000/<プロジェクト>/<リポジトリ>.git
cd <リポジトリ>

# 4. コミットして push
git config user.email you@example.com
git config user.name you
echo hello > README.md
git add . && git commit -m "first commit"
git push origin HEAD:main

# 5. ブラウザでリポジトリを開き、ツリーとコミット履歴が見えることを確認
```

アカウントのパスワードも Basic 認証のパスワードとして使えます（トークン推奨）。

#### Git LFS（v2.47）

大きなバイナリは Git LFS で置けます（Batch API と basic transfer。設計は [docs/lfs-design.md](docs/lfs-design.md)）。
サーバー側の設定は不要で、クライアントに git-lfs があれば、普段の clone の URL がそのまま使えます。

```bash
git lfs install                  # 初回だけ
git lfs track "*.bin"
git add .gitattributes model.bin && git commit -m "add model" && git push
```

認証は git と同じ（ログインID＋APIトークン）。権限もリポジトリと同じで、閲覧者と読み取り専用トークンは取得だけ、
CI ランナーも取得だけです。1 ファイルの上限（既定 256 MiB）とリポジトリごとの合計（既定 4 GiB）は環境変数で変えられます
（上の表の `OKUNINUSHI_LFS_*`）。ロック API（`git lfs lock`）は未対応です。

#### Git over SSH

SSH の暗号処理自体は自作せず、システムの OpenSSH sshd に委譲します
（TLS を rustls に任せるのと同じ方針）。Okuninushi 側は2つのサブコマンドで
sshd と連携します。

1. ユーザーはブラウザの設定 →「SSHキー」画面で公開鍵を登録する
2. sshd 側に専用ユーザーと `AuthorizedKeysCommand` を設定する

```ini
# /etc/ssh/sshd_config.d/okuninushi.conf の例
Match User git
    AuthorizedKeysCommand /path/to/okuninushi ssh-authorized-keys
    AuthorizedKeysCommandUser git
    PasswordAuthentication no
    PubkeyAuthentication yes
```

`okuninushi` バイナリにはサーバーと同じ環境変数（少なくとも `OKUNINUSHI_DATA_DIR`）が
必要です。`AuthorizedKeysCommand` は sshd が実行するため、環境変数を渡す
ラッパースクリプト経由にするのが確実です。

なお、専用ユーザーのアカウントがパスワードロックされている場合、sshd の
設定で `UsePAM yes` が必要になることがあります（PAM が無効だと、正しい
公開鍵でもログインを拒否される環境があります）。

```sh
#!/bin/sh
# /usr/local/bin/okuninushi-authorized-keys
export OKUNINUSHI_DATA_DIR=/srv/okuninushi/data
exec /path/to/okuninushi ssh-authorized-keys
```

`ssh-authorized-keys` は登録済みの全公開鍵を、鍵ごとに所有者へ結びつける
強制コマンド（`okuninushi ssh-shell <ログイン名>`、ポート転送・PTY禁止つき）として
出力します。`ssh-shell` は `git-upload-pack` / `git-receive-pack` のみを受け付け、
HTTP と同じ認可（push は管理者／開発者のみ、AI のデフォルトブランチ保護を含む）を
適用してから git に中継します。利用者側は通常どおり：

```bash
git clone git@<ホスト>:<プロジェクト>/<リポジトリ>.git
# または
git clone ssh://git@<ホスト>/<プロジェクト>/<リポジトリ>.git
```

### チケット

- チケット：プロジェクト内連番（#1〜）、トラッカー（バグ／機能追加／タスク／サポート）、
  優先度（低／中／高／緊急）、担当者、開始日・期日、予定工数、進捗率、親子チケット
- ステータスワークフロー（seed運用）：新規 → 進行中 → レビュー中 → 完了／却下、
  完了・却下からは進行中へ再オープン。編集画面では許可された遷移先のみ選択でき、
  サーバー側でも検証します
- チケット一覧（ステータス／トラッカー／担当者／優先度で絞り込み、期日超過を強調、件数表示）、
  作成フォーム、詳細画面（説明・コメント・変更履歴・関連コミット）
- 説明とコメントは簡易 Markdown（見出し・リスト・コード・太字・リンク）で描画
- 権限：閲覧者は読み取りのみ、開発者以上が作成・編集・コメント可
- コミット連携：push 後に新規コミットのメッセージを走査し、`Refs #n` で関連付け、
  `Closes #n` でチケットを自動で「完了」に遷移（履歴に記録）
- **プロジェクトをまたぐ Refs**：`Refs <プロジェクトキー>#n` /
  `Closes <プロジェクトキー>#n` と書くと、他プロジェクトのチケットへも
  関連付け・完了遷移ができます（キーは `#` の直前に空白なしで付け、
  キーワードとの間は空白可。`@時間` 接尾辞もキー付きで効きます）。
  結び付けの条件は、push したユーザーが対象プロジェクトのメンバーで、
  書き込み可能なロール（開発者または管理者）であること。条件を満たさない
  参照や存在しないキーは黙って飛ばします（push 自体は失敗しません）。
  工数記録・完了遷移も同じ条件の下で行い、工数はコミット作者名義、
  履歴（ジャーナル）は push したユーザー名義です
- **履歴の再走査（rescan-refs）**：push 時に結び付かなかった参照
  （対象プロジェクトのメンバーでなかった等）は、後から全履歴を
  走査し直して結び付け直せます。CLI は
  `okuninushi rescan-refs <プロジェクトキー>/<リポジトリ名> [--apply-effects]`
  （サーバー稼働中はロックで拒否、行為者はプロジェクトの owner）、
  画面ではリポジトリ管理ページ（プロジェクト管理者のみ）の
  「履歴の再走査」ボタンから実行でき、結果の件数が表示されます。
  push 時の走査は新規コミット最大200件までですが、再走査は全履歴
  （すべての ref の先端からたどれる全コミット）が対象です。既定では
  結び付けだけを作り、完了遷移と `@時間` の工数は件数だけ数えて
  見送ります。`--apply-effects`（画面ではチェックボックス）を付けると
  完了遷移・工数も適用しますが、工数は結び付けが新規に作られた
  ときだけ記録されるため、結び付けだけの再走査を先に実行すると
  後から `--apply-effects` を付けてもそのコミットの工数は記録
  されません（工数を残したい場合は最初から付けてください）。
  再走査は何度実行しても安全です（結び付け・工数は二重に作られず、
  完了遷移は未完了のチケットにだけ効きます）
- REST API（`/api/v1`、Bearer トークンまたは Basic 認証）：
  `GET/POST /api/v1/projects/:key/issues`、`GET/PATCH /api/v1/issues/:id`
  （`GET /api/v1/projects/:key/issues/:number`＝画面の
  チケット番号で取得、`GET /api/v1/statuses`、`GET /api/v1/trackers`、
  チケット一覧の `subject~` 件名部分一致絞り込み）
- チケット API の拡張：`assignee=me` フィルタ、PATCH での `status_name` 指定、
  `POST /api/v1/issues/:id/comments`、`GET /api/v1/projects/:key/repos`
- **トラッカー／ステータス管理画面**（`/<プロジェクト>/workflow`、プロジェクト
  管理者のみ）：追加・改名・並び替え・削除と遷移マトリクスの編集。
  定義は全プロジェクト共通。使用中のものは削除不可
- **チケットの便利機能**：
  - **テンプレート**：件名・説明・優先度・担当者の初期値を DB 登録し、
    作成画面で選んで（または既定テンプレートの自動適用で）流し込む。
    グローバル分はワークフロー管理画面、プロジェクト分はプロジェクト
    設定ページで管理。API のチケット作成でも `template_id` が使える
  - **コピー**：詳細画面から「コピーして新規作成」。ステータス・親・
    履歴・工数は引き継がず、コピー元への関連が自動で付く
  - **一覧CSV**：現在のフィルタ条件の一覧を UTF-8（BOM付き）CSV で
    ダウンロード（`/<プロジェクト>/issues.csv`、権限は一覧と同じ）
  - **保存済みフィルタ**：一覧の条件に名前を付けて保存（個人用／
    プロジェクト共有）、一覧画面から呼び出し・削除
  - **関連チケット**：関連／ブロックする（される）／重複する（重複元）を
    詳細画面で追加・削除（期日の連動計算はなし）
  - **クイックアクション**：コメントの行頭コマンド `/assign @ログインID`、
    `/due 2026-12-31`、`/spend 1.5h`、`/close`、`/reopen` を実行し、
    変更は履歴に残る。Web のコメントでも API のコメント（AIワーカー
    経由）でも同じ解釈になる
  - **保存済み返信**：`/settings/replies` で個人の定型文を登録し、
    チケット／PR のコメント欄のピッカーから挿入できる
    （JavaScript 不要の GET 方式）
- チケット詳細には AI アカウントの操作だけを集めた「AIの活動」節が、AI の操作が
  あるチケットにだけ表示されます。

### 工数

- チケットごとに **予定工数（見積り）** と **実績工数** を保持し、
  作業記録（日付、時間〈0.25h単位〉、作業分類〈設計／開発／レビュー／調査…〉、
  コメント）を登録して、チケット別・メンバー別・月別に集計します
  （DESIGN.md 5.3 節）。
- **コミットメッセージで工数記録（Gitea 式）**: `Refs #3 @1.5h` や
  `Closes #3 @2h` のように、コミットメッセージのチケット参照へ
  `@時間` を付けると、そのチケットに工数が記録されます。単位は
  `30m`／`1.5h`／`1h30m`／`1d`（=8h）／`1w`（=40h）／`1mo`（=160h）
  の複合表記が使え、0.25h 単位に丸めます。記録者はコミット作者に
  対応するユーザー（特定できなければ push した人）で、同じ
  コミットの再 push では二重に記録されません。キー付き参照
  （`Closes other#3 @2h`）でも同様に記録されますが、対象
  プロジェクトへの結び付け条件（push したユーザーが対象
  プロジェクトの書き込み可能なメンバーであること）を満たす
  場合に限ります。再走査では、工数は結び付けが新規に作られた
  ときだけ記録されます（上記「履歴の再走査」参照）。
- **工数一覧（タイムシート）**（`/<プロジェクト>/time_entries/sheet`）：
  月表示の一覧表（行＝メンバー、列＝日、セル＝時間、行末・列末に合計、
  前月／翌月への移動つき）。閲覧のみで、入力はチケット詳細から。
  工数レポート画面からリンクされている。redmine_work_time プラグインの
  月次表に寄せた表示で、ヘッダーは日番号＋曜日の2段、土曜・日曜・
  祝日・当日の列には色が付き、祝日名は凡例にも出る。チケット別の
  月次集計表（行＝チケット、列＝日）も併せて表示する。グリッドの下
  にはその月の工数エントリの明細（日付・メンバー・チケット・時間・
  活動・コメント）と、移行で取り込んだ日次メモ（メンバーの分だけ）
  が並ぶ。CSVダウンロード（`/<プロジェクト>/time_entries/sheet.csv`）
  もあり、両グリッドと明細・日次メモを UTF-8（BOM付き）の
  1ファイルで書き出す（権限は画面と同じ）
- **祝日設定**（サイト管理者のみ、`/admin/holidays`）：工数一覧の
  色分けに使う祝日カレンダー。祝日APIのURLを登録して「取得」を押すと
  国民の祝日を一括で取り込める（対応形式は「日付→名称」のJSONマップ
  〈例：https://holidays-jp.github.io/api/v1/date.json〉と
  `{"date","name"}` の配列）。取得は日付ごとの上書き更新で、手動で
  登録した祝日は取得で消えたり書き換わったりしない。手動での追加・
  削除もできる
- AI ワーカーが担当チケットの作業時間を自動で工数登録します（「AIワーカー」参照）。

### Wiki・ナレッジベース

- **Wiki**：プロジェクトごとの Markdown Wiki で、ページ階層（親ページ指定）、
  版管理（編集履歴・差分・巻き戻し）、添付ファイル、チケットやコミットからの
  `[[ページ名]]`／`#12` での相互リンクを備えます（DESIGN.md 5.4 節）。
- **Wiki ページの削除**：論理削除（トンボストーン）。履歴は残り、復元できる
- **ナレッジベース（KB）**（`/<プロジェクト>/kb`）：Wiki とは別の知識ベース。
  階層カテゴリ（サブカテゴリ可）と版管理付き記事（履歴・旧版表示・
  ロールバック）を持ち、記事は ID で参照するので改名してもリンクが
  壊れない。権限は Wiki と同じ（メンバーは閲覧、管理者・開発者が
  書き込み）。横断検索にも種別「ナレッジベース」で載る。カテゴリを
  削除するとサブカテゴリは親へ移動し、記事は「カテゴリなし」になる
  （記事は消えない）。スキーマは DESIGN.md 6節に移行ツール向けに明記

### プルリクエスト

- PR の REST API：`GET/POST /api/v1/repos/:id/pulls`、`GET /api/v1/pulls/:id`、
  `POST /api/v1/pulls/:id/comments`、`POST /api/v1/pulls/:id/merge`
  （実装は Web 版と共用。AIアカウントのマージ可否はプロジェクト設定に従う）
- **PR の後片付け**：レビュアー指定（PR 詳細と API の `reviewers` に表示）、
  マージ後のソースブランチ削除（明示操作のみ、条件はサーバー側で再検証）、
  diff のファイル単位折りたたみ（`<details>`、JavaScript 不要）
- **PR・コードレビューまわりの機能**：
  - **ドラフトPR**：作成時に「ドラフトとして作成」を選べるほか、
    詳細画面で後から切り替えできる。下書き中はマージできず、
    一覧・詳細に「ドラフト」バッジが出る。API の PR 表現にも
    `draft` が入り、作成時に `"draft": true` も指定できる
    （省略時は従来どおり即レビュー扱い）
  - **PRテンプレート**：プロジェクト設定ページで PR の説明欄の
    テンプレート（1件）を登録すると、新規 PR の初期値になる
  - **承認ルールと自動マージ**：プロジェクト設定ページで
    リポジトリごとに「マージに必要な承認数」を設定できる
    （PR 作成者本人の承認は数えない）。詳細画面の「承認が揃ったら
    自動マージ」を予約しておくと、承認が揃った時点で自動で
    マージされる。失敗した場合は予約が取り消され、理由が
    PR コメントに残る。マージ可否の判定はサーバー内部の
    1箇所（`merge_check`）に集約されており、CI の合否もそこへ合流する
  - **前回レビュー以降の差分**：レビューした PR に新しい
    コミットが来ると、PR 画面にバナーが出て、前回レビュー
    時点からの差分だけを表示できる
  - **大きな diff の段階表示**：diff の先頭にファイル数と
    追加・削除行数の合計が出て、変更行の多いファイル
    （300行超）は最初から折りたたまれている
  - **PR コメントの `/close`**：クイックアクションが PR の
    コメントでも使える（チケット側のコマンド一式の移植では
    なく `/close` のみ）
- **クイックアクション追加**: PR コメントの `/draft`（ドラフト化）
  と `/ready`（レビュー準備完了）を Web／API 共通で解釈します。
- PR の差分ではファイルごとに追加／削除行数を表示し、「変更行だけ表示」に切り替えられます
  （その場合も行コメントは消えずに残ります）。

### かんばん・ガント

- **かんばん**：チケットのステータスを列にしたボード表示（列はワークフローと連動）。
  カードのドラッグ＆ドロップでステータスを変更でき（履歴にも残る）、
  担当者・トラッカー・優先度での絞り込み、期日超過の強調、
  列ごとの上限件数（WIP制限）、プロジェクト横断の「自分の担当ボード」
  （`/my/board`）があります（DESIGN.md 5.5 節）。ドラッグ＆ドロップは
  外部スクリプト `/assets/kanban.js` で配信します。
- **ガントチャート**：開始日・期日のバー表示、進捗率、親子チケットの階層表示、
  今日線（DESIGN.md 5.2 節）。
- **未整理（トリアージ）ビュー**：下の「キーボードショートカットと未整理ビュー」を参照。

### CI/CD

リポジトリ直下の `.okuninushi-ci.yml` でパイプラインを定義し、push／PR／
手動実行をきっかけに外部ランナーが実行します（GitLab Runner と同じ
分離モデル）。ランナーは `hayatama/runner.py`（Python 標準ライブラリ
のみ）で、インスタンスのURLとトークンだけで接続でき、別ホストのPC
でも動きます。リポジトリごとに「マージにCI成功を必須」を設定でき、
承認ルール・自動マージとも連動します。ランナーが
24時間クレームしないパイプラインは理由つきで自動的にエラー終了
します。設定ファイルの書き方とランナーの導入手順（systemd 例を含む）
は [docs/ci-guide.md](docs/ci-guide.md)、設計は DESIGN.md 5.10 節と
[docs/ci-design.md](docs/ci-design.md) を参照して
ください。

- **CI 失敗時のチケット自動起票**: プロジェクト設定で有効にすると、
  パイプラインの失敗時にチケットを自動で1件だけ起票します
  （担当者はパイプラインを動かした人、本文に失敗ジョブと
  パイプラインへのリンク。既定は無効）。
- **タグ契機**: `on:` に `tag` が書け、`tags:` のグロブで絞り込めます。
  タグのパイプラインではジョブに `CI_COMMIT_TAG` が渡ります。
- **after_script**: script の成否にかかわらず実行される後始末です。
  自身の失敗はジョブの結果を変えません。
- **成果物（artifacts）**: `artifacts` に `paths` と `expire_in` を書くと
  ファイルを保存でき、パイプライン画面からダウンロードできます。
- **成果物の受け渡し（downloads）**: 後段ジョブに `downloads: [ジョブ名]` と
  書くと、前段ジョブの成果物がワークスペースに展開されてから script が
  始まります。指定した成果物が1つも無い場合はそのジョブは失敗します。
- **ランナーの対象プロジェクト限定**: 管理画面 `/admin/runners` で
  ランナーごとに担当プロジェクトの許可リストを設定できます。
  リストが空のランナーは全プロジェクト対象です（従来どおり）。

各項目の詳細は [docs/ci-guide.md](docs/ci-guide.md) を参照してください。

### AIワーカー

- AIアカウント：`okuninushi create-ai-user` で作成（`users.is_ai`）、
  デフォルトブランチへの push を receive-pack 側でサーバー側強制
- Python AIワーカー（`yatagarasu/`）：担当チケットのポーリング → 作業 →
  コミット（`Refs #n` 必須）→ push → PR → 進捗コメント・ステータス遷移 →
  工数自動登録。エグゼキュータは差し替え可能（デモ用組み込み／外部コマンド）
- **AI の変更依頼フォローアップ**：PR に変更依頼（request_changes）が付くと、
  次のポーリングで AI ワーカーが同じブランチへ追加コミットを push する
  （エグゼキュータにはレビューコメントが文脈として渡る。設定
  `follow_up_reviews: false` で無効化可）
- **AIバッジ**: AI ワーカーのアカウントが書いた PR・コメント・
  担当者表示に「AI」バッジが付きます。

AIアカウントに割り当てたチケットを、Python製のAIワーカーが自動で処理します
（clone → `ai/issue-<番号>` ブランチで作業 → push → PR作成 → チケットへ
進捗コメントとステータス遷移 → 実測時間の工数登録）。ワーカーは REST API と
git 転送だけを使い、人間と同じ権限チェックを受けます。

#### 安全弁（サーバー側で強制）

- AIアカウントの **プルリクエストのマージ** と **デフォルトブランチへの直接 push** は、
  既定では許可されていますが、プロジェクト設定（プロジェクトページの「AI設定」）で
  プロジェクトごとに無効化できます。無効化した場合はサーバー側で拒否されます
  （マージは Web・API とも403、push は receive-pack の ref 更新をサーバー側で検査して拒否）
- AIアカウントにも通常のプロジェクトメンバー権限が必要です

#### セットアップ

```bash
# 1. AIアカウントを作成（APIトークンが一度だけ表示されます）
./target/release/okuninushi create-ai-user aibot 'AI Bot'
#    対象プロジェクトが決まっている場合は、その場でメンバーにもできます:
#    ./target/release/okuninushi create-ai-user aibot 'AI Bot' --project <プロジェクトキー>

# 2. ブラウザで対象プロジェクトに aibot をメンバーとして追加（developer以上）
#    CLI でも追加できます（既存ユーザーの後付けはこちら）:
#    ./target/release/okuninushi add-project-member aibot <プロジェクトキー> developer

# 3. ワーカーの設定ファイルを用意
cp yatagarasu/config.example.json yatagarasu/config.json
# config.json の token に 1. で表示されたトークンを入れ、
# targets に対象の project_key と repo を書く

# 4. 起動（常駐。--once で1サイクルだけ実行）
python3 yatagarasu/worker.py --config yatagarasu/config.json
```

> **トラブルシュート**: ワーカーが `project not found (or the caller is not
> a project member)`（404）で止まる場合、ほとんどの原因は「AIアカウントが
> 対象プロジェクトのメンバーでない」ことです。プロジェクトの存在自体を
> 隠す仕様（`docs/security.md` T-1）のため、「プロジェクトが無い」と
> 「メンバーでない」は API からは区別できません。どちらのケースかは
> サーバーのログに記録されます（`is not a member of project ...` の行）。
> 対処は上記 2. のメンバー追加（`add-project-member` でも可）です。

#### 設定ファイル（config.json）の主な項目

| キー | 内容 |
|---|---|
| `api_base` / `user_login` / `token` | APIのURL、AIアカウントのログインID、APIトークン |
| `targets` | 監視対象の `{project_key, repo}` のリスト |
| `poll_interval_secs` | ポーリング間隔（秒） |
| `work_dir` | 作業用 clone を置くディレクトリ |
| `max_commits_per_issue` | 1チケットあたりのコミット数上限（超過時は push を中止してチケットに報告） |
| `executor` | 作業の実行方法（下記） |
| `statuses` | 遷移先のステータス名（`todo` / `in_progress` / `review`、既定は 新規 / 進行中 / レビュー中） |

#### エグゼキュータ（作業実行部分の差し替え）

- `{"type": "demo"}`: LLMなしの組み込み実装。チケット内容を記した
  `ai-work/issue-<番号>.md` を追加するだけで、パイプライン全体の検証用です
- `{"type": "command", "command": ["..."], "timeout_secs": 1800}`:
  外部コマンド（LLM系CLI等）を作業ディレクトリで実行します。チケット情報は
  環境変数（`OKUNINUSHI_ISSUE_NUMBER`、`OKUNINUSHI_ISSUE_SUBJECT`、
  `OKUNINUSHI_ISSUE_FILE` など）と引数のプレースホルダ（`{number}`、
  `{subject}`、`{workdir}`）で渡ります。コマンドはファイルを変更するだけ
  でよく、コミットと push はワーカーが行います

PRが作られると、差分統計（変更ファイル数・追加/削除行数）の要約コメントが
自動で投稿されます。

### Webhook・自動化・プラグイン・テーマ

#### 自動化と Webhook

OneDev／Gitea の機能を参考にした機能です。

- **状態自動遷移ルール**: プロジェクト設定で「PR がマージされた
  とき」「CI が成功したとき」に、紐付くチケットを From→To へ
  自動で進めるルールを登録できます（ブランチ条件つき）。適用は
  チケットの履歴に「自動遷移」として残ります。適用順序は
  (1) push の `Closes #n` → (2) PR マージのルール → (3) CI 成功の
  ルール の固定順です。
- **Webhook**: プロジェクト設定（プロジェクト単位）と
  `/admin/webhooks`（サイト既定。新規プロジェクトへ作成時に
  コピー）で購読を登録します。イベントは `issue.created`／
  `issue.updated`／`pull_request.created`／`pull_request.merged`／
  `push`／`ci.completed`。シークレットを設定すると
  `X-Okuninushi-Signature-256`（HMAC-SHA256）で署名し、配信ごとに
  `X-Okuninushi-Delivery`（UUID）を付けます。配信は非同期で、結果は
  各 Webhook の「配信履歴」で確認でき、再送とテスト送信（ping）が
  できます（自動リトライはありません）。リンクローカルアドレス
  （クラウドのメタデータ帯）への配信は SSRF ガードで拒否します。
- （工数のコミットメッセージ記録は「工数」、CI 失敗時のチケット起票は「CI/CD」を参照）

#### プラグイン

Redmine風のプラグイン機構です。本体がイベント（チケット作成・更新・コメント、
push、PR作成・マージ、工数登録）を発行し、有効化されたプラグインへJSONで
通知します。プラグインは別プロセスで動き、HTTPエンドポイント（POST）か
外部コマンド（標準入力にJSON）で受け取るため、任意の言語で書けます。

- 置き場所: `plugins/<プラグインID>/plugin.yml` を置くとインストール済みとして
  認識されます。解決順は環境変数 `OKUNINUSHI_PLUGINS_DIR` → 実行ファイルと同じ
  階層の `plugins/` → カレントディレクトリの `plugins/` → データディレクトリの
  `plugins/`。
- **インストールはサーバー管理者がファイルシステム経由で行うものだけ**です
  （Web画面からのアップロード・インストール機能はありません）。
- 有効化: プロジェクトページ（管理者向け）の「プラグイン」セクションで、
  プロジェクトごとに有効化と設定（マニフェストのスキーマから生成した
  フォーム）ができます。既定は無効です。
- 同梱サンプル: `plugins/event-logger/`（受けたイベントを `events.log` に
  記録するPython製プラグイン。設定項目 `prefix` 付き）。
- マニフェストの書き方、イベントJSONの形式、信頼モデルと安全策は
  [docs/plugins.md](docs/plugins.md) を参照してください。

##### プロバイダ型プラグイン

イベント通知とは別に、本体がプラグインへ**同期で問い合わせて答えを
画面に使う**経路があります。マニフェストに `provides: code.symbols` と
精度宣言 `accuracy`（`heuristic`／`exact`、未記入は heuristic 扱い）を
書いたプラグインがプロバイダで、コード検索画面に定義候補を返せます。

- 有効化は2段：サイト管理者が `/admin/plugins` で許可し、その上で
  プロジェクト設定で有効にします。同じ能力はプロジェクトあたり1つまで。
- 本体側の強制：タイムアウト既定3秒（`OKUNINUSHI_PROVIDER_TIMEOUT_SECS`）、
  応答256KB、同時実行2枠、件数上限。失敗・不在・タイムアウトはすべて
  「答えなし」となり、本体の git grep 検索が通常表示されます。連続3回
  失敗すると60秒間は呼び出しを止めます（回路遮断）。
- 表示は本体の検索結果とは別セクションで、プラグイン名を明示。
  `heuristic` には本体固定の注意書きが必ず付き、インデックスの鮮度
  （対象コミットとの一致／不一致／不明）も表示されます。
- 同梱サンプル: `plugins/ctags-symbols/`（push のたびに専用ユーザーの
  トークンで取得したリポジトリを universal-ctags で索引化し、定義候補
  に答える。セットアップは同梱 README）。
- プロトコルと開発手順は [docs/plugins.md](docs/plugins.md) の8章、
  設計は DESIGN.md 5.15節と
  [docs/plugin-provider-design.md](docs/plugin-provider-design.md)
  を参照してください。

#### テーマ（CSSカスタマイズ）

Redmine のテーマ機能と同じ考え方で、見た目を CSS で差し替えられます。

```
themes/
  sample-dark/     ← テーマID = フォルダ名
    theme.css      ← 必須（このファイル名固定）
    theme.yml      ← 任意（表示名・説明のマニフェスト）
  my-theme/
    theme.css
```

- 置き場所: テーマフォルダをテーマディレクトリに置くと「配置済みテーマ」
  として認識されます。解決順は環境変数 `OKUNINUSHI_THEMES_DIR` → 実行ファイルと
  同じ階層の `themes/` → カレントディレクトリの `themes/` → データ
  ディレクトリの `themes/`（プラグインと同じ流儀）。
- テーマID（フォルダ名）の規則: 英小文字・数字・`-`・`_` のみ、64文字まで
  （ユーザー名等と同じ slug 規則）。`theme.css` の無いフォルダはテーマとして
  認識されません。
- 選択: サイト管理者（`users.is_admin`）がサイドバーの「テーマ」
  （`/admin/theme`）から配置済みテーマを選ぶだけです。選択はサイト設定
  として DB に保存され、サイト全体（ログイン画面を含む全画面）に効きます。
  「標準テーマ」を選べばいつでも追加 CSS なしに戻せます。
- 効き方: 選ばれたテーマの CSS は `/assets/themes/<テーマID>.css` として
  自オリジンから配信され、全画面で標準の `/assets/app.css` の**後に**
  `<link>` されるため、カスケードで標準デザインを上書きできます。
  標準デザインの大半は CSS 変数（`--surface`、`--border`、`--accent`、
  `--brand` 等）で駆動されているので、変数の再定義だけでも大きく印象を
  変えられます。
- 表示名マニフェスト（任意）: テーマフォルダに `theme.yml`（プラグインの
  `plugin.yml` と同じ平坦な YAML サブセット）を置くと、管理画面の一覧で
  フォルダ名の代わりに `name`（表示名）と `description`（説明）が表示
  されます。無いテーマは従来どおりフォルダ名で表示されます。
  例は同梱サンプルの `themes/sample-dark/theme.yml`（表示名「サンプルダーク」）。
- **信頼モデル（プラグインと同じ）**: インストールはサーバー管理者が
  ファイルシステム経由でフォルダを置くことだけです。**Web画面からの
  アップロード・インストール機能はありません。** Web画面でできるのは
  配置済みテーマの選択だけです。CSS は自オリジン配信のため CSP の変更は
  不要で（`style-src 'self'` の範囲内）、スクリプト実行にも影響しません。
- 安全側のフォールバック: 選択中のテーマフォルダが削除された場合は、
  リンク自体を出さず標準デザインで動き続けます（管理画面にはその旨が
  表示されます）。テーマ名の検証でパストラバーサルは受け付けず、配信時も
  テーマディレクトリの外を指すシンボリックリンクは拒否します。
- 同梱サンプル: `themes/sample-dark/`（標準デザインのダーク版。変数の
  再定義＋部品ごとの上書きの実例）。自分のテーマを作るときは、この
  フォルダを別名でコピーして編集するのが手早い方法です。
- **サンプルテーマ追加**: `themes/linear-dark/`（Linear 風の
  ダークテーマ。基本テーマには手を入れていません）。

### 移行

#### DBの移行（SQLite → Omoikane）

DB層は自作DB「Omoikane」のため、SQLite時代のデータディレクトリを引き継ぐ場合は、DBファイルだけを移行ツールで変換します（Gitリポジトリ実体 `repos/` とWiki添付 `wiki_files/` はファイルのまま使えます）。

```sh
# 移行ツールのビルド（ワークスペース外の独立クレート）
cd mikazuchi && cargo build --release && cd ..

# 変換（対象ファイルが既にある場合は --force が必要）
mikazuchi/target/release/mikazuchi <旧データ>/okuninushi.db <新データ>/okuninushi.db
```

- 旧IDはOmoikaneのrowidに付け替えられ、外部キー列も自動で追随します。参照先が存在しない行があると、NULL可の列はNULL化、不可の列はエラーで停止します。
- 全文検索のドキュメントは移行されませんが、初回起動時に自動で再構築されます。
- 移行の最後にテーブルごとの件数照合が行われ、不一致なら異常終了します。
- SQLiteファイル（マジック `SQLite format 3`）をそのまま新バイナリで開こうとすると、変換を促すエラーを出して停止します（データを壊さないため）。

#### 他DBからのインポート（PostgreSQL / MySQL / CSV → Omoikane）

PostgreSQLやMySQLのデータをOmoikaneファイルへ取り込むツール `mikazuchi-dumpimport` が、`mikazuchi` クレートに同梱されています（本体ワークスペースの外部依存ゼロ原則を守るため、移行ツールと同じ独立クレートに置いています。依存は std と omoikane のみ）。

DBサーバへの直接接続はしません。**各DBのクライアントでダンプを取ってから取り込む**のが正式な運用です。

```sh
# ダンプの取得（接続先DB側で）
pg_dump --format=plain mydb > mydb.sql          # PostgreSQL
mysqldump mydb > mydb.sql                        # MySQL

# インポートツールのビルド
cd mikazuchi && cargo build --release && cd ..

# 取り込み（出力ファイルが既にある場合は --force が必要）
mikazuchi/target/release/mikazuchi-dumpimport pgdump    mydb.sql out.omoikane
mikazuchi/target/release/mikazuchi-dumpimport mysqldump mydb.sql out.omoikane

# CSV（テーブルごと）。--columns で列名:型を指定（型は int/float/text/bool/timestamp/json）
mikazuchi/target/release/mikazuchi-dumpimport csv people.csv out.omoikane \
  --table people --columns id:int,name:text,score:float,joined:timestamp
# --columns を省略するとヘッダ行が列名になり、全列 Text で取り込みます。
# CSVは既存のOmoikaneファイルへ別テーブルとして追加できます（--force で作り直し）。
```

読み込みはストリーミング処理で、ファイル全体をメモリに載せません。pg_dump のプレーン形式は `CREATE TABLE` と `INSERT` に加えて、データ部の `COPY ... FROM stdin` も解釈します。

##### 型マッピング

| 元の型 | Omoikane |
|---|---|
| integer / bigint / smallint / serial系、MySQL int / bigint / mediumint / year | Int |
| tinyint(1)（MySQLの真偽値慣行） | Bool |
| real / float / double precision | Float |
| **numeric / decimal** | **Float（精度注意・下記）** |
| boolean | Bool |
| char / varchar / text 系、uuid、enum / set | Text |
| date / time以外の日時系（timestamp / datetime、日付だけの date も） | Timestamp（エポックマイクロ秒） |
| json / jsonb | Json |
| 配列型、bytea、BLOB系、time、interval、money、その他未知の型 | Text（警告つき・下記） |

- **numeric / decimal → Float の精度注意**：Omoikane の Float は f64 です。金額などの厳密な10進数を Float に落とすと、2進浮動小数の誤差や、15〜17桁を超える精度の欠落が起き得ます。厳密さが必要な列は、取り込み後に値を確認してください（列ごとに精度警告が出ます）。
- **日時の解釈**：タイムゾーン情報のない日時は **UTC** として解釈します。オフセット付き（PostgreSQL の timestamptz）は UTC に換算します。`date` 型はその日の 00:00:00 UTC です。MySQL のゼロ日付（`0000-00-00`）や PostgreSQL の `infinity` は変換できず、NULL + 警告になります。`time` 型（日付を持たない時刻）と `interval` は Text として取り込みます。
- **主キー**：元の主キー値は通常の列としてそのまま保持されます（Omoikane の rowid は取り込み時に新規採番されます）。
- **外部キー**：外部キーの付け替え（参照先 rowid への変換）は行いません。元のID値を保持した列同士で対応づけてください。制約そのものも取り込みません。
- **対応外の型**：配列・bytea・BLOB等の値は、警告を出して **元のリテラル表記の Text** として取り込みます（bytea の16進表記はそのまま文字列になります）。行の列ずれを防ぎ、値の存在自体は失わないための方針です。
- **値の変換に失敗した項目**（例：Int列に数値でない文字列）は、警告を出して NULL で取り込みます。列数が合わない行や、CREATE TABLE のないテーブルへの INSERT は警告つきでスキップします。何も取り込めなかった場合はエラー終了します。
- スキーマ修飾（`public.users`）は落として取り込みます。同名テーブルが衝突した場合は、後方を `<スキーマ>_<テーブル>` という名前にして警告します。
- 取り込み速度は Omoikane の耐久性仕様（書き込みごとの fsync）に律速されます。このVM実測で概ね数十〜百行/秒台です。大量データの一括移行では時間がかかる点にご注意ください。

テスト（フィクスチャによる自動検証）は独立に回します。

```sh
cd mikazuchi && cargo test   # pg_dump / mysqldump / CSV フィクスチャで検証
```

#### GitLab / Redmine からの移行

既存の GitLab / Redmine プロジェクト（チケット・履歴・工数・Wiki・
リポジトリ・MR→PR）を Okuninushi へ移す移行ツールを同梱しています。

```bash
# 1. 取得（中間形式への書き出し。認証情報は環境変数からのみ読む）
GITLAB_URL=https://gitlab.example.com GITLAB_TOKEN=... \
  python3 migration/fetch_gitlab.py --out export --project group/myproject
# または
REDMINE_URL=https://redmine.example.com REDMINE_API_KEY=... \
  python3 migration/fetch_redmine.py --out export --project myproject
# または Subversion のリポジトリ（git-svn / subversion パッケージが必要）
python3 migration/fetch_svn.py --out export --project myproject \
  --url https://svn.example.com/repos/myproject [--authors authors.txt]

# 2. 取り込み（サーバー停止中に行う。パスワードは移行されず、
#    初期パスワードは権限600のレポートファイルにのみ記録される）
(cd mikazuchi && cargo build --release)
mikazuchi/target/release/mikazuchi-import export /path/to/okuninushi-data
```

Subversion からはリポジトリのみを移行します（trunk→デフォルトブランチ、
branches→ブランチ、tags→タグ。空ディレクトリは各先端への .gitkeep
移行用コミットで保持）。

Redmine のナレッジベースプラグイン（redmine_knowledgebase）の記事は
Okuninushi の KB 機能へ、工数プラグイン（redmine_work_time）の補助データは
中間形式への保全に対応します。
手順・マッピング・対象外の詳細は **docs/migration.md** を参照。

- **差分取り込み**：初回取り込み後の増分は、`mikazuchi-import` の
  `--incremental` で差分取り込み（追記型）できます。
- **更新・削除の伝播**：`--sync-updates`／`--sync-deletes`（両方の省略形
  `--sync`、既定はオフ）を付けると、既存行の更新・削除も伝播します。
  取り込み後に移行先で編集された行は、ベースライン照合で「ローカル編集
  あり」と判定され、上書きも削除もされず、競合としてレポートに残ります。
  詳細は docs/migration.md の「差分取り込み」を参照してください
  （DESIGN.md 5.27 節）。

### 通知と自分宛て

- **自分宛て（To-Do）**：ダッシュボードに、担当チケット・
  レビュー依頼された PR・コメントでのメンションが理由
  ラベル付きで並ぶ。「完了」で消せ、チケットが更新されると
  再び出る。通知メールは送らない（サイト内集約のみ）
- **メンション検出の精度**: To-Do 集約の `@login` 検出で、
  フェンス／インデントのコードブロックとインラインコード内を
  除外します。

**通知センター**: メンション（コメント内、自分宛て集約と同じ
判定でコードの中は除く）、担当者の割当、レビュー依頼、自分の
PR の CI 結果、担当チケットの状態変更が起きると、ヘッダーの
「通知」に未読数が付きます。`/notifications` で一覧でき、開くと
既読になって対象へ移動します。自分の操作では自分に通知は
届きません。ダッシュボードの自分宛て（To-Do）が「まだ対応が
要る作業」なのに対して、通知は「起きた出来事の履歴」です。

**メール通知（任意機能・既定オフ）**: 通知の写しをメールでも
受け取れます。サイト管理者が「サイト設定」の SMTP 節でホスト
等を設定し（パスワードは保存後表示されません）、各ユーザーが
「設定」の通知節でアドレスを登録して有効化した場合にだけ、
curl 経由で非同期に送信されます。どちらか一方でも欠けると
メールは送られません（サイト内通知は常に届きます）。

**その他の追加**: ダッシュボード下部に所属プロジェクトの活動フィード（履歴・
PR・CI の時系列）を追加しました。

### キーボードショートカットと未整理ビュー

GitHub／GitLab の「操作が重い・学習コストが高い」という不満への
対策として、Linear のキーボードファーストな操作感を最小セットで
取り入れました。サインイン中の全画面で使えます。

**キーボードショートカット**（入力欄にフォーカスしているときは
効きません。削除やマージなどの確定操作には割り当てていません）:

| キー | 動作 |
|---|---|
| `?` | ショートカット一覧のヘルプを開く／閉じる |
| `Esc` | ヘルプを閉じる |
| `g` のあと `d` | ダッシュボードへ移動 |
| `g` のあと `b` | マイかんばんへ移動 |
| `g` のあと `s` | 設定へ移動 |
| `g` のあと `i` | プロジェクトのチケット一覧へ移動 |
| `g` のあと `k` | プロジェクトのかんばんへ移動 |
| `j` / `k` | チケット一覧・未整理で行を移動 |
| `Enter` | 選択中のチケットを開く |
| `u` | チケット・PR の詳細から一覧へ戻る |

**未整理（トリアージ）ビュー**: プロジェクトのチケット一覧から
「未整理を見る」で開きます。初期ステータス（新規）のまま担当者が
付いていないチケットだけを古い順に並べた固定の入口で、詳細を
開いて担当者やステータスを付けると一覧から外れます。保存済み
フィルタ（任意の条件を保存するもの）や、ダッシュボードの
自分宛て集約（すでに自分の担当になったもの）とは役割が違い、
「まだ誰も拾っていない仕事」を先に処理するための画面です。

### UIデザイン（GitLab風）

- GitLab 風のデザイン定義のデザイントークンを
  そのまま採用：主アクセント `--gitlab-orange` `#FC6D26`、ブランド補助
  `--gitlab-aubergine` `#554488`、暗色帯 `--gitlab-black` `#171321`、
  淡い紫みの面 `--gitlab-surface` `#F8F5FF`、紫みの境界
  `--gitlab-border` `#E4DFF1`、文字 `--gitlab-ink` `#1F1F2D` と
  `--gitlab-muted` `#667085`。資料の禁止事項（「汎用的なクラウドSaaSの
  青にしない」）に従い、青アクセントは使わない
- 主ボタンはオレンジ背景・白文字・角丸999px（ピル型）・太字、副ボタンは
  白＋`#E4DFF1` 枠＋ピル型。リンクと強調はオーベルジーヌ／オレンジを
  「点」として使い、全面には広げない。カード類（PRのファイル枠等）は
  角丸22px＋柔らかい影 `0 12px 24px rgba(23,19,33,.07)`
- フォントは GitLab Sans / Inter / システム（日本語フォントを補完）、
  等幅は JetBrains Mono 系。ヘッダーは `#171321` の暗色帯、サイドバーと
  面・境界は紫みのトークンで統一。ステータス／優先度バッジは色分けの
  意味（完了＝グレー等）を保ちつつ資料の色味に合わせた
- スタイルシートは単一の外部ファイル `/assets/app.css`
  （`okuninushi/src/assets.rs` の `APP_CSS`）で配信し、各画面は `<link>` で
  参照する。`<style>` ブロックは置かないため、CSP は従来どおり
  （`default-src 'self'`、インラインスクリプト禁止）で緩和なし。
  かんばんのドラッグ＆ドロップ（`/assets/kanban.js`）にも影響なし
- UI/UX の基本：GitLab Pajamas／GitHub Primer／Redmine から
  構造と作法を学び、色は資料トークンのまま改善した。狭幅（〜1020px）ではサイドバーが
  上部帯になり、かんばんの列は折り返すため横はみ出ししない。幅広の表は
  枠内スクロール（`.tbl-wrap`）、フィルタはバー（`.filters`）、
  一覧はゼブラ縞の密な表（`.list`、閉じたチケットは打ち消し表示）、
  詳細の属性表は `.attrs`、進捗率はバー併記、履歴は `.journal`、
  空状態は `.blankslate`、バッジは枠線付きピル、diff は符号ガター付き
- ナビゲーション：ヘッダー左端の
  ハンバーガーボタンでサイドバーを畳める（狭幅ではナビ項目と
  ユーザー名・ログアウトを集約したメニューパネルが開く）。挙動は
  外部スクリプト `/assets/nav.js` で、CSP は無変更。JS が無効な場合は
  サイドバーが常時表示される。あわせて、ログイン・登録と
  ダッシュボードを除く全画面に階層パンくず（プロジェクト一覧／
  プロジェクト／セクション／要素）を付けた。区切りは CSS で描画し、
  現在地には `aria-current="page"` が付く
- フォーム・ボタン・フィードバックなど：ナビ以外の領域
  （フォーム／ボタン／フィードバック／一覧／詳細／空状態／
  タイポグラフィ／アクセシビリティ）も同じ3製品＋GitHub の作法に
  合わせている。
  全画面にスキップリンク、成功通知は `.notice` の帯、ページ単位の
  エラーには `role="alert"`、削除の最終確認には `.btn-danger`、
  リポジトリ削除は `.danger-zone` の専用区画、PR のマージ部は
  `.merge-box`＋`.btn-row`、PR の会話は `.journal` に統一。
  表は等幅数字（tabular-nums）で工数系の数値列は右揃え、任意項目の
  ラベルには「（任意）」の印、無効なコントロールは弱化表示、
  プロジェクト0件のダッシュボードは `.blankslate` 表示になる。
  色トークンと CSP は無変更
- 入力エラー時の内容保持：入力エラーで送信内容が
  消えません。チケット作成/編集・Wiki 作成/編集・
  プロジェクト作成・PR 作成・登録・ログイン（IDのみ）・
  API トークン/SSH キー追加・工数編集・ワークフロー管理では、
  検証エラー時に送信した値がそのままフォームに戻り、フォーム上部に
  全エラーの一覧（`.error-summary`、各エラーから該当欄へのリンク付き）と
  欄直下の個別メッセージが表示されます。パスワード欄だけは
  安全のため再表示されません
- プロジェクトトップ：
  プロジェクトのトップページに、状態を一望できる統計ストリップ
  （未完了チケット／オープンPR／リポジトリ／メンバー／Wikiページ／
  総工数）があります。リポジトリ表には最終コミット
  （短縮SHA・件名・日時）・ブランチ数・オープンPR数が付き、
  更新順5件の「最近のチケット」も表示されます。リポジトリの
  git データが読めない場合はその行の該当セルだけ「—」になり、
  ページ全体は表示され続けます。リポジトリやチケットが
  0件のときは空の表ではなく案内表示（`.blankslate`）になります
- 画面ごとの部品の統一：全画面を GitLab
  Pajamas／GitHub Primer／Redmine の対応画面に合わせて型を統一
  しています。
  ログイン／登録は狭幅カード（`.auth-card`）になり、残っていた
  フォームにも縦型フォーム（`.vform`）が行き渡りました。
  ダッシュボードやコミット一覧など残っていた素の表は一覧表
  （`.list`＋枠内スクロール）に統一され、PR 一覧の状態フィルタは
  下線タブになりました。かんばんカードの優先度はバッジ表示に、
  ファイル画面は行番号と行数・容量のヘッダー付きボックスに、
  リポジトリツリーのアイコンは絵文字から SVG に、検索結果の
  種別は文字バッジになりました。色トークンと CSP は無変更です
- ブランチ切替と工数フォームのエラー保持：リポジトリ画面で
  ブランチを切り替えられます。ヘッダーの
  ブランチ選択（プルダウン）から選ぶと、そのブランチの
  ツリー／ファイル／コミット一覧に切り替わり、フォルダや
  ファイルを開いた状態で切り替えても同じパスが保たれます
  （JavaScript が無効な場合は「切り替え」ボタンで遷移します）。
  あわせて、チケット詳細の工数追加フォームでも入力エラー時に
  内容が消えなくなりました。エラー時は詳細ページがそのまま
  再表示され、入力した作業日・時間・活動・コメントが残り、
  フォームの上に全エラーの一覧と欄ごとのメッセージが出ます
- プロジェクト画面の構成：プロジェクト
  配下の全画面に共通のタブ列（概要／チケット／カンバン／ガント／
  リポジトリ／Wiki／ナレッジベース／工数／設定）が付きました。
  現在地は太字＋下線で示され、チケットとリポジトリには未完了件数の
  ピルが付きます。狭い画面ではタブ列だけが横スクロールします。
  プロジェクトトップに同居していた管理フォーム（リポジトリ作成・
  メンバー追加・AI設定・プラグイン設定）は、プロジェクト管理者
  だけが開ける設定ページ（`/:key/settings`）へ移し、ワークフロー
  管理への導線もそちらに寄せました。トップは状態を見る画面に
  なりました。色トークンと CSP は無変更です

### 表示言語（ロケール）

画面に出る文言はすべてコードから分離し、外部テキストファイルから読み込みます。

- ファイル: `locales/ja.yml`（日本語）、`locales/en.yml`（英語）
- 形式: 1行に `key: value` を1つ書くフラットな YAML サブセット。
  `#` で始まる行と空行は無視されます。値に `: ` を含めたい場合は `"..."` で囲みます。
  値の中の `{name}` のようなプレースホルダは表示時に置換されます。
- 置き場所の解決順: 環境変数 `OKUNINUSHI_LOCALES_DIR` → 実行ファイルと同じ階層の
  `locales/` → カレントディレクトリの `locales/`。見つからない場合は
  ビルド時に埋め込まれたコピーが使われます。
  ディレクトリが見つかった場合、その言語のファイルが埋め込みコピーより
  優先されます（ファイル全体が正となります）。
- フォールバック: ユーザーの選択言語 → 日本語 → キー名そのもの。
  英語ファイルからキーが欠けていても、日本語で表示されます。
- 言語の切り替え: ログイン後、ナビゲーションの「設定」画面で
  日本語／English を選んで保存します（ユーザーごとに DB に保存）。
  ログイン前の画面は既定で日本語ですが、`Accept-Language` が英語優先の
  場合は英語で表示します。

キーを追加するには:

1. 画面コード側で `i18n::t(lang, "group.name")`（プレースホルダ付きは
   `i18n::tf(lang, "group.name", &[("name", &value)])`）を呼ぶ
2. `locales/ja.yml` と `locales/en.yml` の両方に同じキーを追加する

新しい言語を追加するには、`locales/<言語コード>.yml` を日本語ファイルと
同じキーで作成し、`okuninushi/src/i18n.rs` の埋め込み対象と
設定画面の選択肢にその言語を加えます。

対象外（ローカライズしません）: トラッカー名・ステータス名・作業分類など
DB に保存されるデータ、変更履歴の詳細文、REST API の JSON キー名、
Git プロトコルのメッセージ。

## 運用

### インストーラー（install.sh）

- リポジトリ root の `install.sh` 1本で、導入（`install`）・更新
  （`update`）・削除（`uninstall`）ができます。対象は Debian 系・
  systemd の機械で、aarch64／x86_64 に対応します。
- `--dry-run`（差分だけ出して何も変えない）、`--yes`（確認を省略）、
  `--print-commands`（人が手で打てる最小手順を表示）があります。
  何度流しても同じ結果になる冪等な作りです。
- 配置は専用ユーザー（`okuninushi`／`hayatama`／`yatagarasu`）で動き、
  データディレクトリは 700（所有者のみ）になります。
- 手順の詳細は [docs/install.md](docs/install.md) を参照してください
  （設計は DESIGN.md 5.26 節）。

### 公開運用（ukihashi）

インターネットに公開する場合は、自作リバースプロキシ `ukihashi` を前段に置いて
HTTPS 化します。本体は平文 HTTP のまま `127.0.0.1` に bind してください。
設定方法は [docs/reverse-proxy.md](docs/reverse-proxy.md)。

```bash
./target/release/ukihashi \
  --listen 0.0.0.0:443 \
  --cert /etc/letsencrypt/live/git.example.com/fullchain.pem \
  --key  /etc/letsencrypt/live/git.example.com/privkey.pem \
  --backend 127.0.0.1:3000 \
  --http-listen 0.0.0.0:80
```

閉じたネットワーク（Tailscale 内など）だけで使う場合は ukihashi なしでも構いません
（DESIGN.md 9章）。

### データディレクトリの権限（所有者のみ・700）

データディレクトリ（`OKUNINUSHI_DATA_DIR`）には DB 本体と変更ジャーナル、
リポジトリ実体、Wiki 添付が入ります。**作成したら必ず所有者だけが
読み書きできる権限（700）にしてください**（既定の権限のままだと、同じ機械の別OSユーザー——例えば CI ランナーの
専用ユーザー——から DB や設定が読めてしまいます）。

```bash
mkdir -m 700 /srv/okuninushi/data   # 新規に作る場合
chmod 700 /srv/okuninushi/data     # 既にある場合
chmod -R go-rwx /srv/okuninushi/data  # 中のファイルにも付け直す場合
```

systemd で常駐させる場合は、ユニットに `UMask=0077` を足すと新規作成
されるファイルも所有者のみになります（ディレクトリ自体の `chmod 700`
も併せて行ってください）。CI ランナーを同じ機械で動かす場合は特に
重要です: ランナーは専用OSユーザーで動かし、そのユーザーからデータ
ディレクトリが読めないことを確認してください（`docs/ci-guide.md` 参照）。
`update.sh` は更新時にデータディレクトリの権限が広いと警告を出します
（自動では変更しません）。

**リストア後の権限は保証されます**：
`okuninushi backup restore` は、復元の最後にデータディレクトリ全体を
所有者のみにそろえます（ディレクトリ 700、ファイル 600、実行ビットの
あるファイルは 700）。以前はアーカイブに記録された権限と復元した
シェルの umask に依存していたため、umask 002 の環境では復元後に
775 に戻ることがありました。バックアップ元の権限がどうであれ、
復元後の状態は常に上記のとおりです。`update.sh` のスモーク確認にも
「data が 700 であること」の項目があり、広い場合は警告します
（自動では直さず失敗にもしません）。ランナー専用
ユーザー `okuninushi-ci` が存在するホストでは、そのユーザーから DB
が読めないことも併せて確認し、結果を表示します。

### 変更ジャーナルの保持

Omoikaneはすべての変更（挿入・更新・削除）の前後イメージを変更ジャーナルとして記録します。ジャーナルはまず本体ファイル `okuninushi.db` にデータと一緒に書かれ（1回の fsync で原子的に確定）、一定量を超えると横のセグメントファイル `okuninushi.db.jrn-<連番>`（通常）／`okuninushi.db.jai-<連番>`（AIの変更）へ自動でアーカイブされます。アーカイブは起動時・コンパクション時にも行われます。

- 保持期間は上記の環境変数で変更できます（通常とAIで別々。どちらも日数指定か `forever`＝無期限）。期間を過ぎたエントリだけを含むセグメントは、起動時とアーカイブ時に自動削除されます。
- AIかどうかの印は、認証で解決したユーザー（`users.is_ai`）から付けます。印のない過去分は通常扱いです。
- `okuninushi backup` はセグメントファイルも一緒に収めます。`omoikane-cli backup` はジャーナル全体を含む単一ファイルとして書き出します。
- ジャーナルの状態は `omoikane-cli <db> journal-info` で確認でき、`journal-archive` で即時アーカイブ、`journal` で内容（AIの変更には `[ai]` 表示）を見られます。

### バックアップ／リストア（コマンド）

GitLab の `gitlab-backup` のように、サイト全体を1つのアーカイブにまとめ、
コマンドで作成・復元します（管理画面のボタンはありません。コマンドが正です）。

```bash
# 作成（対象は OKUNINUSHI_DATA_DIR）
./target/release/okuninushi backup create [--backup-dir DIR] [--allow-running] [--data-dir DIR]
# 一覧
./target/release/okuninushi backup list [--backup-dir DIR]
# 整合性検証だけを行う
./target/release/okuninushi backup verify <アーカイブ>
# 復元（--yes 必須）
./target/release/okuninushi backup restore <アーカイブ> --yes [--backup-dir DIR] [--data-dir DIR]
# 使い方
./target/release/okuninushi backup --help
./target/release/okuninushi backup restore --help
```

保存先 `DIR` の決まり: `--backup-dir` → 環境変数 `OKUNINUSHI_BACKUP_DIR` →
`<データ置き場の親>/backups`。ファイル名は GitLab 風の
`<unix時刻>_<YYYYMMDD>_<バージョン>_okuninushi_backup.tar` です。

データ置き場の決まり：`--data-dir DIR`（全サブコマンド
共通）→ 環境変数 `OKUNINUSHI_DATA_DIR` → `./data`。演習用ディレクトリへ
復元するときは環境変数を書き換えず `--data-dir` で指定できます。
バックアップ関連の環境変数はこの2つだけです
（`OKUNINUSHI_DATA_DIR`、`OKUNINUSHI_BACKUP_DIR`）。

#### 形式と対象範囲

- 形式は単一の tar（ustar、無圧縮）。先頭エントリの `manifest.json` に
  形式ID・形式バージョン・作成日時・okuninushi のバージョン・対象ファイル
  一覧（パス、サイズ、SHA-256）・シンボリックリンク一覧を記録します。
- 対象: `okuninushi.db`（全テーブル）とジャーナルセグメントファイル
  （`okuninushi.db.jrn-*` / `okuninushi.db.jai-*`）、`repos/` 配下すべて（bare リポジトリ）、
  `wiki_files/`（Wiki 添付ファイル）、`plugins/`（データ置き場内に
  プラグインを置いている場合）。
- 検索インデックスは DB 内のテーブル（`search_docs`）として DB ファイル
  ごと含まれます。派生データなので、欠けていても起動時に自動で
  再構築（backfill）されます。
- 含めないもの: ロックファイルや一時ファイルなどの運用ファイル、
  サーバ設定（環境変数）とバイナリ自体。復元先では別途用意してください。

#### サーバ稼働中の実行可否

原則として**サーバを停止してから**実行してください。`serve` は起動中、
データ置き場に `okuninushi.lock`（PID 入り）を置きます。

- `create`: 稼働中は拒否されます。`--allow-running` を明示した場合のみ
  ホットバックアップを取ります。Omoikane はレコード単位で fsync される
  追記型なので DB はクラッシュ整合性のあるコピーになりますが、
  push 途中のリポジトリは不整合になりうるため、確実な復元が要る場合は
  停止してから取ってください。
- `restore`: 稼働中は常時拒否されます（上書き先が動いているため、
  上書き許可フラグはありません）。
- ロックファイルが残っていても、その PID のプロセスが既に存在しなければ
  stale として無視されます（強制終了後の再実行で詰まりません）。

#### 復元の安全策

- `--yes` が無いと実行されません。
- 復元前にアーカイブ全体を検証します（マニフェスト照合、全ファイルの
  サイズと SHA-256、同梱 DB のリプレイ検証）。壊れたアーカイブは
  拒否され、データ置き場には一切触れません。
- 復元実行前に、現在の状態が `pre-restore` バックアップとして自動で
  退避されます。この退避に失敗したら復元自体を中止します。
- 展開は隣接するステージングディレクトリに行い、DB が開けることを
  確認してからディレクトリごと入れ替えるため、途中で失敗しても
  元のデータは残ります。
- 復元はデータ置き場**全体**の入れ替えです（実測で確認済み）。
  アーカイブに無い `repos/<key>` フォルダーは復元後の置き場には
  **残りません**（入れ替え前の状態は `pre-restore` バックアップに
  保全されます）。黙って消えないよう、復元の要約には消えるフォルダー名を
  `warning:` 行で列挙します。

#### リストア演習（定期的な復旧訓練）

バックアップは「復元できること」を確かめて初めて意味を持ちます。
四半期に一度を目安に、本番データには触れない隔離環境で復元を
演習してください。手順は次のとおりです。

1. 演習用の空ディレクトリを用意し、最新のバックアップ
   アーカイブをコピーします（本番のデータ置き場では実行しません）。
2. まず検証だけを行います:
   `./target/release/okuninushi backup verify <アーカイブ>`
   （マニフェスト照合と全ファイルの SHA-256、同梱 DB の
   リプレイ検証が通ることを確認）。
3. 演習用のデータ置き場を指定して復元します:
   `OKUNINUSHI_DATA_DIR=<演習用> ./target/release/okuninushi backup restore <アーカイブ> --yes`
4. 別ポートで起動し、ログイン・プロジェクト一覧・リポジトリの
   ブランチ一覧・チケット1件の表示を確認します:
   `OKUNINUSHI_DATA_DIR=<演習用> OKUNINUSHI_BIND=127.0.0.1:13000 ./target/release/okuninushi serve`
5. 確認できたら演習環境を停止し、ディレクトリごと削除します。
   実施日・使ったアーカイブ名・結果を運用メモに残してください。

復元が失敗する場合は、アーカイブの破損か手順の問題かを切り分け、
本番のバックアップ取得方法（停止してから取る／`--allow-running`
の扱い）を見直してください。自動テストでも作成→検証→復元の
往復は担保しています（`tests/backup_check.py` /
`tests/backup_cli_check.py`）が、実データでの演習はそれとは
別に必要です。

#### Omoikane 単体のバックアップ／リストア

DB ファイルだけを対象にするコマンドが `omoikane-cli` にあります。

```bash
./target/release/omoikane-cli <dbfile> backup <出力ファイル>
./target/release/omoikane-cli <dbfile> restore <バックアップファイル> --yes
```

- `backup`: ソースを開き、`export_standalone` でジャーナル全体を含む
  単一ファイルとして書き出します（セグメントに退避済みのジャーナルも
  取りこぼしません）。サイズと CRC32 を表示します。
- `restore`: `--yes` 必須。候補ファイルを隣にステージングして
  全リプレイ検証し、再生でファイルが縮む（＝末尾が破損している）
  場合は拒否します。現在の DB は `<dbfile>.pre-restore-<unix時刻>`
  として残してから差し替えます。
- なお `okuninushi backup` は `omoikane-cli` を呼びません。DB ファイルを
  不透明な部品として tar に含める独立実装で、整合性はマニフェストの
  SHA-256 と復元時の Omoikane リプレイ検証で担保します。

### リポジトリのプロジェクト間移動（コマンド）

リポジトリを別のプロジェクトへ移すコマンドです（管理画面のボタンは
ありません。コマンドが正です）。ディスク上の bare リポジトリを
rename するため、`backup restore` と同じく**サーバを停止してから**
実行してください。稼働中（ロックが Live）は拒否されます。

```bash
# サーバ停止中に実行（対象は OKUNINUSHI_DATA_DIR）
./target/release/okuninushi repo-move <元プロジェクトキー>/<リポジトリ名> <先プロジェクトキー>
# 使い方
./target/release/okuninushi repo-move --help
```

- 移るもの: ディスクのディレクトリ
  （`repos/<元キー>/<名前>.git` → `repos/<先キー>/<名前>.git`）と
  `repositories` 行（`project_id` と `disk_path`）。`ci_pipelines` は
  `project_id` と `repo_id` の両方を持つため、対象リポジトリの行の
  `project_id` を先プロジェクトへ付け替えます（付け替え件数は
  コマンドの出力に表示されます）。リポジトリの行 ID で引くもの
  （プルリクエスト、チケットのコミットリンク、ブランチ保護、
  マージルール、CI リポジトリ設定、blob コメント、メンテナンス
  ログ）は ID が変わらないため自動で追随します。チケット自体は
  元プロジェクトに残りますが、コミットリンクは移動先の URL で
  引き続き辿れます。
- 移らないもの: CI 変数、Webhook、プロジェクトプラグイン、自動化
  設定、ランナーのプロジェクトスコープなど、プロジェクト単位の
  設定は元プロジェクトに残ります。必要なものは移動後に先
  プロジェクトで設定し直してください。
- 旧 URL の扱い: 移動後、旧パス（`/<元キー>/<名前>` とその git
  リモート）は 404 になります。clone し直すかリモート URL を
  先プロジェクトのものへ変更してください。アクセス権は先
  プロジェクトのメンバーシップで決まります（先プロジェクトの
  メンバーがアクセスできるようになり、元プロジェクトだけの
  メンバーはアクセスできなくなります）。
- 安全策: 前提（元・先プロジェクトの存在、先での同名リポジトリ
  不在、ディスク上の元ディレクトリ存在・先ディレクトリ不在）は
  すべて変更前に検査し、1つでも満たさなければ何も変更しません。
  DB の更新は Omoikane のバッチで原子的に行い、失敗したら
  ディスクのディレクトリを元へ戻すため、途中状態は残りません。
- 自動テストは `tests/repo_move_check.py` が担保しています
  （移動の往復確認、エラー系、稼働中拒否）。

### 堅牢化（セキュリティと保守）

外部レビューの提案から採用した運用・セキュリティの底上げです。

- **git リポジトリの自動メンテナンス**: push のあと一定間隔（既定
  24時間、`OKUNINUSHI_MAINTENANCE_INTERVAL_HOURS` で変更可）で、その
  リポジトリに `git commit-graph write --reachable` と `git gc --auto` を
  相乗り実行します（push 自体は待たせません）。サイト管理者は
  `/admin/maintenance` から即時実行（個別／全件）でき、実行結果は
  監査ログとして同画面に残ります。
- **ユーザー登録の制御**: `/admin/site` で新規登録の受付／停止を
  切り替えます（既定は受付）。停止中は登録画面・送信とも丁寧な
  案内文で断ります。環境変数 `OKUNINUSHI_ALLOW_REGISTRATION=0` は
  従来どおりのハードキルスイッチで、設定より優先します。
- **二要素認証（TOTP）**: `/settings/totp` で認証アプリ方式の
  2FA を任意に有効化できます（RFC 6238、自前実装、時刻ずれ
  許容は前後1ステップ）。秘密は設定中のみ表示、リカバリコード
  （10件）は発行時に一度だけ表示し、保存はハッシュのみ。
  無効化にはパスワード再確認＋コードが必要です。管理者による
  他人の強制リセットはありません。git／API の Basic 認証は
  チャレンジできないため対象外です。
- **パスワード変更画面**（設定画面内。現在のパスワード確認つき、変更時に
  他のセッションを失効）

### 更新

更新は `update.sh` の1コマンドで、回帰テスト → ビルド → アップロード → バックアップ → 差し替え → スモーク確認までを自動で行い、失敗時は自動で旧版へ戻します。手順とロールバックは [docs/update-procedure.md](docs/update-procedure.md)。

セキュリティ設計は [docs/security.md](docs/security.md)、性能の実測値は [docs/performance.md](docs/performance.md)、API は [docs/api.md](docs/api.md) を参照。

## 開発

### ディレクトリ構成

```
Cargo.toml           ワークスペース定義
locales/
  ja.yml             UI文言（日本語）
  en.yml             UI文言（英語）
kunitokotachi/src/
  lib.rs             公開APIの再エクスポート
  http.rs            HTTP/1.1 の低レイヤ（ヘッダ解析、フレーミング、
                     ConnReader、chunked デコード、ストリーミングボディ）
  router.rs          Request / Response / ルーター / ミドルウェア型
  server.rs          接続処理とレスポンス書き出し
  middleware.rs      アクセスログ、セキュリティヘッダ
okuninushi/src/
  main.rs            起動・設定・ルーティング・CSRF Cookie ミドルウェア
  db.rs              Omoikane上のスキーマ初期化＋版数管理と全クエリ（旧SQLite層の後継）
  auth.rs            argon2id、セッション／トークン、CSRF、ログイン試行制限
  web.rs             画面（サーバーサイド描画）
  i18n.rs            ロケールファイルの読み込みと文言参照（フォールバック付き）
  issues_web.rs      チケット画面（一覧・作成・詳細・編集・コメント）
  api.rs             REST API（/api/v1、JSON手組み＋最小パーサ）
  markdown.rs        簡易 Markdown レンダラ（説明・コメント用）
  git_http.rs        Git スマート HTTP の中継（ストリーミング）、push 後のチケット連携
  git_ops.rs         git CLI によるリポジトリ操作・閲覧
  plugins.rs         プラグイン機構（マニフェスト読込、イベント配信、設定UI）
  themes.rs          テーマ機構（テーマ走査、CSS配信、サイト管理者の選択画面）
  backup.rs          バックアップ／リストア CLI（tar＋マニフェスト、稼働中ロック判定）
  kanban_web.rs      かんばんボード画面（ドラッグ＆ドロップは外部スクリプト配信）
  pulls_web.rs       プルリクエスト画面（レビュー・マージ・レビュアー指定）
  gantt_web.rs       ガントチャート画面
  wiki_web.rs        Wiki画面（版管理・添付・論理削除）
  kb_web.rs          ナレッジベース画面（階層カテゴリ・版管理付き記事）
  workflow_web.rs    トラッカー／ステータス管理画面
  ssh.rs             SSH gitアクセス（ssh-authorized-keys / ssh-shell）
omoikane/src/           自作DB本体（詳細は omoikane/DESIGN.md、CLI は src/bin/omoikane-cli.rs）
mikazuchi/          移行・取り込みツール（独立クレート。mikazuchi / mikazuchi-dumpimport）
plugins/
  event-logger/      サンプルプラグイン（イベントをファイルに記録）
themes/
  sample-dark/       サンプルテーマ（標準デザインのダーク版、theme.css のみ）
ukihashi/src/
  main.rs            TLS終端・振り分け・レート制限・中継
yatagarasu/
  worker.py          AIワーカー本体（ポーリング〜PR〜工数登録、標準ライブラリのみ）
  executors.py       作業実行部分（demo / command の差し替え可能な実装）
  config.example.json 設定ファイルの雛形
docs/
  reverse-proxy.md   ukihashi の設定方法
  plugins.md         プラグイン開発ガイド（マニフェスト、イベント形式、信頼モデル）
  security.md        セキュリティ設計（信頼境界、認証・認可、脅威と対策、既知の制限）
tests/
  run_all.sh         回帰ランナー（全スイートを1コマンドで実行）
  e2e_check.py       機能E2Eテスト（ログイン〜push〜チケット〜PR〜Wiki〜AIワーカー）
  e2e_hardening.py   堅牢化のE2E（登録制御／TOTP／保守／AIバッジ／クイックアクション）
  ci_check.py        CI のE2E（ランナー登録〜パイプライン実行〜CI必須ゲート）
  onedev_check.py    自動化・Webhook のE2E（@時間の工数記録／自動遷移／CI失敗起票／Webhook署名・配信・再送）
  theme_check.py     テーマテスト（配置→選択→配信順、拒否ケース、削除時のフォールバック）
  security_check.py  セキュリティ自動テスト（実行方法は docs/security.md 参照）
  recovery_check.py  障害・復旧テスト（書き込み中の SIGKILL、DB末尾破損、再起動）
  backup_check.py    バックアップ／リストアテスト（データ一式のコピーで復元）
  backup_cli_check.py バックアップ CLI テスト（作成→検証→復元、破損拒否、pre-restore 退避、稼働中ロック、omoikane-cli 往復）
  i18n_check.py      ロケール整合性テスト（ja/en のキー集合・プレースホルダ一致）
  http_compat_check.py HTTP/1.1互換性テスト（keep-alive、chunked の端ケース）
  perf_check.py      性能測定（tests/run_all.sh --with-perf で実行）
  bench-omoikane/       Omoikane単体ベンチマークのドライバ
```

### テスト

```bash
cargo build --release
tests/run_all.sh               # 全スイート実行（単体 / 移行 / E2E / セキュリティ / 復旧 / バックアップ / i18n / HTTP互換）
tests/run_all.sh --with-perf   # 性能測定も含める（数分かかる）
cargo test                       # Rust 単体テストだけ
python3 tests/e2e_check.py     # 個別スイートの実行も可（tests/*.py）
```

- 単体テストは `cargo test`（kunitokotachi の HTTP 解析・ルーター、Markdown、ロケール、
  コミットメッセージ解析、Omoikane の各機能＋復旧）。
- Python スイートはいずれも隔離した一時ディレクトリで実サーバーを起動し、
  プロジェクトの `data/` には触れない。
- セキュリティ設計とテストの対応は docs/security.md、性能の実測値は
  docs/performance.md を参照。

## ライセンス

MIT（[LICENSE](LICENSE)）。
