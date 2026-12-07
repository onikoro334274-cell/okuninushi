# GitLab / Redmine / Subversion からの移行ツール

GitLab と Redmine のプロジェクト、および Subversion（SVN）のリポジトリを Okuninushi へ移すためのツール群です。2段構えになっています。

1. **取得（fetch）**：`migration/` の Python スクリプト（標準ライブラリのみ）が移行元の API や DB ダンプからデータを読み、**中間形式**（JSON ファイル群＋git bare ミラー）に書き出します。
2. **取り込み（import）**：`mikazuchi` クレートの `mikazuchi-import` が中間形式を Okuninushi のデータディレクトリへ取り込みます。

```
GitLab ──fetch_gitlab.py──┐
Redmine ─fetch_redmine.py─┼─> 中間形式（export/） ─mikazuchi-import─> Okuninushi データディレクトリ
Redmine DBダンプ ─fetch_redmine_kb.py / fetch_redmine_wt.py─┘
Subversion ─fetch_svn.py（git svn clone で変換）─┘
```

## 前提

- Python 3.10 以上（取得側。標準ライブラリのみ、追加インストール不要）
- git（ミラーの clone に使用）
- SVN からの移行には追加で **git-svn** と **subversion**（Debian/Ubuntu では `apt install git-svn subversion`。`git svn` コマンドは git-svn パッケージ、`svn`／`svnadmin` は subversion パッケージ）
- ビルド済みの `mikazuchi-import`：

```sh
cd mikazuchi && cargo build --release   # target/release/mikazuchi-import
```

- 取り込み中は **Okuninushi サーバーを停止**してください（後述のロック規則）。

## 認証情報の扱い

- GitLab トークンは環境変数 `GITLAB_TOKEN`、Redmine API キーは環境変数 `REDMINE_API_KEY` からのみ読みます。
- 認証情報は中間形式・ログ・レポートのどこにも書きません。git のミラー clone では、トークンは HTTP ヘッダとして git の環境設定（`GIT_CONFIG_*`）経由で渡し、URL にもミラーの `config` にも残しません（clone 後にリモート URL のユーザー情報部は除去します）。

## 手順

### 1. 取得

GitLab（プロジェクト単位）:

```sh
export GITLAB_URL=https://gitlab.example.com
export GITLAB_TOKEN=xxxxxxxx
python3 migration/fetch_gitlab.py --out export --project group/myproject
```

- 取得対象：プロジェクト情報、メンバー（`/members/all`、メールはトークンの権限があれば `/users/:id` から補完）、issues＋notes、MR＋notes、Wiki（現行版のみ。GitLab API は Wiki の版履歴・作成者を返さないため版は1版として取り込みます）、リポジトリ（`git clone --mirror`）。
- `--no-repo` でミラーを省略できます。
- プロジェクトは数字 ID でも指定できます（`--project 42`、または `--project-id 42`）。パス指定時は通常 `group%2Fname` の形で引きますが、GitLab の手前のリバースプロキシが `%2F` を `/` に戻してしまう環境ではそのリクエストが 404 になります。その場合はプロジェクト一覧を検索してパスから数字 ID を解決し、ID で引き直します（自動フォールバック）。

Redmine（プロジェクト単位）:

```sh
export REDMINE_URL=https://redmine.example.com
export REDMINE_API_KEY=xxxxxxxx
python3 migration/fetch_redmine.py --out export --project myproject \
    --repo-url myproject=https://example.com/git/myproject.git
```

- 取得対象：プロジェクト、メンバーシップ、issues＋journals（履歴・コメント）、工数（time_entries）、Wiki（**全版**）、ユーザー一覧（管理者キーがある場合。メール含む）、ステータス／トラッカー／優先度／活動の一覧（`source_meta.json`、マッピング作成の参考用）。
- **journals はチケット一覧 API では返りません**（Redmine は `include=journals` を単体取得でしか解釈しません）。そのため取得時にチケットごとに `GET /issues/:id.json?include=journals` を追加で発行します。チケット数分のリクエストが増える点にご注意ください。
- **管理者でない API キーの場合の制限**：ユーザー一覧（`/users.json`）が読めず、チケット等に埋め込まれたユーザー参照には login が含まれません。login はユーザーごとに `GET /users/:id.json` を引いて補完を試みますが、それでも不明なユーザーについては取得終了時に警告（対象のユーザー ID と名前）を出し、取り込み時に `imported-redmine-<id>` という生成ログインが付きます。名前からの login 推測は行いません。login とメールアドレスを正確に引き継ぐには管理者キーの利用を推奨します。
- **login の手動補完**：`--login ID=LOGIN`（複数回指定可）で、API から判明しなかったユーザーの login を手で与えられます。例：`--login 5=erin`。自動補完の後に適用され、メンバー・ノート著者など埋め込み参照にも伝播します。形式が違う引数や、対象 ID がユーザー一覧に無い場合は警告／エラーになります。
- Redmine の REST API はプロジェクトのリポジトリ URL を返さないため、ミラーは `--repo-url プロジェクト識別子=URL` を明示したときだけ取得します。URL に認証情報を含めた場合、その情報は clone にだけ使い、保存されるリモート URL からは除去します。
- **カスタムフィールド**は Okuninushi に対応物がないため、値をチケットの説明文末尾に「Custom fields (from Redmine):」の節として追記して取り込みます（完全再現は対象外）。

Redmine の DB ダンプからの追加抽出（API で取れないプラグイン用）:

```sh
# ナレッジベースプラグイン（redmine_knowledgebase）の記事・カテゴリ
python3 migration/fetch_redmine_kb.py --out export --dump redmine.sql
# 工数プラグイン（redmine_work_time）の補助テーブル保全
python3 migration/fetch_redmine_wt.py --out export --dump redmine.sql
```

- 入力は pg_dump / mysqldump ファイル、またはテーブルごとの CSV を置いたディレクトリ（`--csv-dir`）です。
- KB の詳細は後述「ナレッジベース（KB）の移行」を参照。

Subversion（リポジトリのみ）:

```sh
python3 migration/fetch_svn.py --out export --project myproject \
    --url https://svn.example.com/repos/myproject \
    [--authors authors.txt] [--owner LOGIN]
```

- SVN リポジトリを `git svn clone` で変換し、bare ミラーとして中間形式に載せます。取り込みは他の移行元と同じく `mikazuchi-import` で、リポジトリを持つプロジェクトとして登録されます（チケット・Wiki は SVN 側に無いため空になります）。
- 詳細は後述「Subversion（SVN）からの移行」を参照。

### 2. 取り込み

```sh
mikazuchi/target/release/mikazuchi-import export /path/to/okuninushi-data \
    [--mapping my-mapping.json] [--force] [--incremental] [--owner LOGIN] \
    [--kb-project KEY] [--project-map <移行元キー>=<既存キー> ...] [--report report.json]
# 差分取り込みで更新・削除の伝播も行う場合（任意）:
#   --incremental --sync-updates --sync-deletes   （--sync で両方の省略形）
```

- サーバー稼働中（`<data-dir>/okuninushi.lock` の PID が生存）は拒否します（`okuninushi backup restore` と同じ規則。PID が検証できないロックも拒否します）。
- 取り込み先に同じプロジェクトキーが既にある場合は**何も書かずに終了（終了コード1）**します。`--force` を付けると、衝突したプロジェクトだけをスキップして残りを取り込みます（既存プロジェクトの中身には一切触れません）。`--incremental` を付けると、衝突したプロジェクトへ**差分取り込み（追記型）**を行います（下記「差分取り込み」参照。`--force` と併用した場合は `--incremental` が優先されます）。
- 取り込み結果はレポートファイル（既定は `<export>/import-report.json`、権限 0600）に書き出します。**作成したユーザーの初期パスワードはこのファイルにだけ**記録されます（標準出力・通常ログには出しません）。配布後は削除してください。
- プロジェクトのオーナーは、移行元のオーナー→管理者ロールのメンバー→`--owner` 指定→先頭メンバーの順で決まります。どれも無いプロジェクトはスキップしてレポートに理由を残します。
- PR（MR）は、枝がミラーに無いことを理由に**黙って落とすことはありません**。
  - **マージ済み**の PR は、枝がミラーに無くても「マージ済みの記録」として取り込みます（枝は通常マージ後に削除されるため。枝名は文字列として保持され、差分表示は空になります）。対象はレポートの `pull_requests_merged_without_branch` と警告に列挙されます。
  - 未マージ（open／closed）の PR は枝が無いと取り込めませんが、スキップした全件が理由つきでレポートの `pull_requests_skipped_detail` に列挙されます（件数は従来どおり `pull_requests_skipped`）。リポジトリ自体が無いプロジェクトの PR も同じ扱いです。
- 取り込みはプロジェクト単位で一括して書き込みます（Omoikane のバッチ）。プロジェクトの途中で失敗した場合、そのプロジェクトは**まるごと取り消され**（部分的に取り込まれた状態は残りません）、理由がレポートに残ります。Omoikane 自体の耐久性設定は変えていません。

## Okuninushi からの書き出し（export）

Okuninushi のプロジェクトを中間形式へ書き出す CLI です。別の Okuninushi インスタンスへの移転や、中間形式での保全に使います。

```sh
okuninushi export <プロジェクトキー> --out <ディレクトリ>
# 取り込み（--mapping に書き出しに同梱の mapping.json を必ず付ける）:
mikazuchi-import <ディレクトリ> /path/to/okuninushi-data \
    --mapping <ディレクトリ>/mapping.json
```

- 取り込みと同じく、**サーバー稼働中（ロックが Live）は拒否**します。Okuninushi を停止してから実行してください。
- 出力先に同じプロジェクトの書き出し（`projects/<key>/` や `repos/<name>.git`）が既にある場合は**上書きせずにエラー**になります。別の `--out` を指定してください。
- **`--mapping` の同梱が前提です**：書き出しには、そのインスタンスのトラッカー名・ステータス名・ロール・活動名を同名へ対応付ける `mapping.json` が同梱されます。既定マッピングだけでは、ロール `admin` が `developer` に化けるなどの引き継ぎ漏れがあるため、取り込み時は必ず `--mapping <書き出し>/mapping.json` を付けてください。
- 書き出される物：プロジェクト情報とオーナー、メンバー（ロールは保存値のまま）、チケット（ジャーナル＝コメント／詳細、工数、親チケットの番号）、Wiki（全版）、最初のリポジトリのプルリクエスト（コメント・レビュー判定を含む）、KB（カテゴリ階層・記事の全版）、関係するユーザーだけの `users.json`、**全リポジトリ**の bare ミラー（`repos/<name>.git`、`git clone --mirror`）。
- ユーザーのメールアドレスは Okuninushi に列が無いため書き出されません。パスワードも移行されません（取り込み側の扱いは後述「パスワードの扱い」と同じです）。
- **含まれない物**（書き出し時の標準出力にも明示されます）:
  - 2つ目以降のリポジトリはミラーはありますが、取り込みで自動登録されるのは最初の1つだけです（中間形式の `project.repo` が単数のため）。残りは取り込み後に手で登録してください。同様に、最初のリポジトリ以外のプルリクエストは書き出されません。
  - チケットとコミットのリンク（`Refs #n` 等の紐付け）、PR の行コメントのアンカー（対象ファイル・行）。
  - CI パイプラインと CI 変数、Webhook の設定、プロジェクト設定（AI 許可トグル、カンバン WIP 上限、PR テンプレート等）。
  - 添付ファイル全般（チケット・Wiki・KB とも。「対象外（v1）」と同じ）。
- 往復の忠実度は `tests/export_check.py` で検証しています（書き出し→取り込み→再書き出しで、チケット／ジャーナル／工数／Wiki／PR／KB／メンバーのロール／リポジトリのコミットが一致すること）。

## 中間形式

```
export/
  manifest.json            {format: 1, source: "gitlab"|"redmine", projects: [...]}
  users.json               [{id, login, name, email}]（email は取得できた場合のみ）
  source_meta.json         Redmine の列挙一覧（任意）
  work_time.json           redmine_work_time 補助テーブルの保全（任意）
  kb_global.json           プロジェクトが特定できない KB データ（任意）
  repos/<key>.git          git bare ミラー
  projects/<key>/
    project.json           {key, name, description, owner, created_at, repo: {name, mirror}}
    members.json           [{user: {id, login, name}, role}]
    issues.json            [{number, subject, description, tracker, status{name, closed},
                             priority, labels, author, assignee, parent_number,
                             start_date, due_date, estimated_hours, done_ratio,
                             created_at, updated_at,
                             journals: [{kind: comment|detail, user, comment, details, created_at}],
                             time_entries: [{user, spent_on, hours, activity, comment, created_at}]}]
    wiki.json              [{title, parent_title, versions: [{version, body, author, comment, created_at}]}]
    pulls.json             [{number, source_branch, target_branch, title, body,
                             status: opened|merged|closed, author, merged_by, merged_at,
                             merge_method, created_at, updated_at,
                             comments: [{user, body, kind, created_at}]}]
    kb.json                KB 抽出（任意。後述）
```

- 日時は ISO-8601（UTC）文字列。ユーザー参照は `{id, login, name}` の形で埋め込まれ、`users.json` に無い参照先（コメントだけの投稿者など）も取り込み時に自動で作成されます。
- チケット番号は移行元の番号を優先して保持します（`#123` 参照を壊さないため）。既に使われている場合は空いている最大＋1 に振り直し、レポートの `issues_renumbered` に件数を記録します。PR 番号もリポジトリごとに同じ規則です。

## 対応付け（マッピング）

既定マッピングは `migration/mapping.default.json`、上書きは `--mapping` の JSON でキー単位に重ねます。

| 対象 | 既定の対応付け |
|---|---|
| トラッカー | Bug→バグ、Feature→機能追加、Task→タスク、Support→サポート。GitLab はトラッカーが無いため、ラベルにマッピングキーがあればそれを、無ければ `default_tracker`（タスク）を使います |
| ステータス | New/opened/open→新規、In Progress→進行中、In Review→レビュー中、Closed/closed→完了、Rejected→却下 |
| 優先度 | Low→1、Normal→2、High→3、Urgent/Immediate→4（GitLab は優先度が無いためラベルで代用、無ければ 2） |
| ロール | Owner/Manager→admin、Maintainer/Developer→developer、Guest/Reporter→viewer |
| 活動（工数） | Development→開発、Design→設計、Review→レビュー、Research→調査。それ以外は `default_activity`（その他）。Okuninushi の活動は 設計／開発／レビュー／調査／その他 の固定集合です |
| MR の状態 | opened→open、merged→merged、closed→closed |

- 対応先のトラッカー／ステータスが Okuninushi に無い場合は自動作成します。新規ステータスには「どのステータスからも／へも遷移可」の緩い遷移を付けます（取り込み後にワークフロー管理画面で締めてください）。新規トラッカーには、既定のトラッカーと同じ標準の遷移一式（新規→進行中、新規→却下、進行中→レビュー中／完了／却下、レビュー中→進行中／完了／却下、完了→進行中、却下→進行中の10組）を付けます。また、すでに存在するトラッカーで遷移が1件も無いもの（旧版の取り込みで作られたもの等）には、取り込みの実行時に標準の遷移を補います（遷移が1件でもあるトラッカーには触れないため、管理画面で調整済みのワークフローが上書きされることはありません）。
- **取り込み後でも補充できます**：取り込みを再実行しなくても、標準遷移の不足分だけを後から足せます。ワークフロー管理画面（プロジェクト設定 → ワークフロー）の「標準遷移の補充」ボタン、または CLI `okuninushi fill-standard-transitions` を実行してください。取り込み時の救済と違い、**一部だけあるトラッカーにも不足分だけ**を足します。すでにある遷移（手で調整した標準外の遷移を含む）は一切変更せず、実行結果にはトラッカーごとの追加件数が表示されます。何度実行しても、不足がなければ何も増えません（冪等）。
- **ステータス側の救済**：あるトラッカーが作られる**前に**作成されたカスタムステータス（例：解決、フィードバック）は、そのトラッカーとは遷移が1本も無い状態になり得ます。取り込み時に「そのトラッカーと一切つながっていないステータス」だけを検出し、双方向の遷移を補います。一部でもつながっているステータスには触れません（冪等で、管理画面で調整済みの遷移は上書きされません）。
- Redmine の journals は、メモ付きはコメント、フィールド変更のみは詳細（details）として取り込みます。GitLab の system notes は詳細、通常の notes はコメントです。
- 工数：Redmine の time_entries は全件取り込みます。GitLab は issue 単位の合計時間（time_stats）しか取れず、記録者・日付が無いため工数としては取り込まず、見積り（time_estimate）のみ予定工数に取り込みます。

## パスワードの扱い

- **パスワードは移行しません**（移行元から取得もできません）。
- 取り込みで新規作成されるユーザーはランダムな初期パスワードを持ち、**レポートファイル（権限 0600）にだけ**平文で記録されます。標準出力や通常のログには出しません。
- あわせて、作成したユーザーの初期パスワードは取り込みのたびに **`<data-dir>/initial-passwords.json`（権限 0600）へ追記され、1ファイルに集約されます**。複数プロジェクト・複数回に分けて移行しても、配布用の一覧はこのファイルだけを見れば足ります（同じログインは重複しません）。
- 利用者へ初期パスワードを配布し、初回ログイン後に変更してもらってください。配布が終わったらレポートファイルと集約ファイルは削除してください。
- **初回ログインでの変更を強制できます**：サイト設定（管理画面 → サイト設定 →「初回ログインでのパスワード変更」）をオンにしておくと、その後に取り込みで新規作成されるユーザーは、初回 Web ログイン時にパスワード変更画面へ誘導され、変更するまで他の Web 画面を使えません。強制は Web ログインだけが対象で、API トークン・git 認証は初期パスワードのまま使えるため、移行したサービス／AI アカウントの自動処理が止まることはありません（AI アカウントはそもそも対象外です）。既定はオフで、オンにする前に作成されたユーザーには影響しません。
- 移行先に同名ログインのユーザーが既にいる場合は、そのユーザーを再利用し、パスワードは変更しません（レポートにも載りません）。
- Okuninushi の `users` テーブルにはメールアドレスの列がないため、メールはレポート（作成ユーザーのみ）と中間形式にのみ残ります。

## ナレッジベース（KB）の移行

対象プラグイン：alexbevi/redmine_knowledgebase（スキーマはプラグインのリポジトリで確認済み。`kb_categories`（階層、parent_id）、`kb_articles`、`kb_article_versions`（acts_as_versioned）、タグは Redmine 本体の `tags`／`taggings`）。

- **取得**：`fetch_redmine_kb.py` が DB ダンプ（pg_dump／mysqldump）または CSV から `kb_*` テーブルを読み、プロジェクトごとに `projects/<key>/kb.json`、プロジェクトが特定できない分は `kb_global.json` に書き出します。記事の版履歴・タグ・作成者／更新者・日時も中間形式に保持します。記事の `project_id` が無い古いダンプではカテゴリからプロジェクトを導出します。
- **取り込み先は Wiki ではなく、Okuninushi の KB 機能**です（`kb_categories`／`kb_articles`／`kb_article_versions`、DESIGN.md 6 節）。対応付け：
  - カテゴリ → `kb_categories`（title→name、description→description、parent_id は移行元 ID→移行先 id の対応表で読み替え）。作成順は「親→子」の順で、兄弟内では移行元の nested set（lft）順を優先し、`position` は兄弟内の連番。**同名の兄弟カテゴリは作りません**：移行先に同名の兄弟が既にある場合はそちらへ統合し、レポートの `categories_merged` に数えます。カテゴリには作成者欄が無いため `created_by` はプロジェクトのオーナーになります。
  - 記事 → `kb_articles`＋`kb_article_versions`。版は古い順に version=1..N とし、最大の N を `current_version` にします。本文は summary があれば「summary＋空行＋content」、無ければ content です（版ごとのタイトル差分は Okuninushi の版テーブルに保持先が無いため取り込みません）。版が1つも無い記事は現在の summary／content から1版を合成します。カテゴリが特定できない記事は「カテゴリなし」（NULL）になります。
  - タイトルはプロジェクト内で一意のため、衝突時は末尾に「(元記事ID: n)」を付けて回避し（さらに衝突する場合は連番）、レポートの `articles_renamed` に数えます。
  - 作成者・編集者は移行先ユーザー ID に読み替えます（版の編集者は updater を優先）。検索ドキュメントは kind=`kb` で登録します（起動時 backfill は search_docs が完全に空のときだけ動くため、チケット等と同時取り込みでは KB 分も明示的に書きます）。
  - プロジェクトが特定できない分（`kb_global.json`）は、`mikazuchi-import --kb-project <キー>` で配置先プロジェクトを指定したときだけ取り込みます。指定が無い／キーが見つからない場合は取り込まず、レポートに `pending_project_assignment` として残ります。
  - **対象外**：タグと添付ファイル（Okuninushi の KB 自体が対応していないため。中間形式にはタグを保持してあります）、記事へのコメント（Redmine 本体の comments テーブル。記事本文ではないため）、評価（ratings）とウォッチ。

## redmine_work_time プラグインについて

調査結果（プラグインのソースで確認）：

- **工数そのものは Redmine 標準の `time_entries` にあり、全件移行対象**です（本プラグイン経由で入力された工数も同じテーブルです）。
- プラグイン独自テーブルは6つあります。そのうち `wt_holidays`（休日設定）と `wt_daily_memos`（日次メモ）は、それぞれ Okuninushi に対応機能（祝日カレンダー／日次メモ）ができたため取り込み対象になりました。残り4つは表示・集計用の補助データで、Okuninushi に対応物がありません：`user_issue_months`（入力画面に固定したチケットの並び）、`wt_project_orders`／`wt_member_orders`（表示順）、`wt_ticket_relays`（コスト集計のリレー設定）。
- 6テーブルとも `fetch_redmine_wt.py` がダンプ／CSV から読み、`work_time.json` にそのまま保全します。`mikazuchi-import` は件数をレポートに `preserved_only` として記録します。
- **`wt_holidays` の取り込み**：有効な行（論理削除 `deleted_on` が入った行は除く）だけを Okuninushi の `holidays` テーブルへ、出所 `import` で取り込みます。日付列は本家形式の `holiday` とフォーク形式の `day` の両方に対応します。プラグイン側に名称の列が無いため、名称は空で取り込まれます（工数一覧では日付だけが凡例に出ます。名称は `/admin/holidays` で手動登録するか、祝日APIの取得で付けられます）。取り込み先に同じ日付が既にある場合はそちらを優先してスキップします（再実行しても重複しません）。件数はレポートの `work_time.holidays`（`imported`／`skipped`）に記録されます。
- **`wt_daily_memos` の取り込み**：日次メモは「ユーザー×日付」の自由文で、チケットやプロジェクトには紐付きません（工数エントリのコメントとは別物で、そちらは Redmine 標準の `time_entries.comments` として全件移行されます）。Okuninushi の `daily_memos` テーブルへ取り込み、工数一覧の明細の下に、そのプロジェクトのメンバーのメモだけを表示します。行の `user_id` は Redmine のユーザーIDで、移行で取り込まれたユーザーに対応付いた行だけが対象です（対応付けできない行・日付が不正な行・メモが空の行はスキップ）。同じ（ユーザー, 日付）のメモが既にある場合はそちらを優先してスキップします（再実行しても重複しません）。件数はレポートの `work_time.daily_memos`（`imported`／`skipped`）に記録されます。なお Okuninushi 側に日次メモの入力・編集 UI はありません（表示専用です）。

## Subversion（SVN）からの移行

対象は**リポジトリのみ**です（SVN にはチケットや Wiki の概念が無いため、プロジェクトのチケット・Wiki・PR は空で取り込まれます）。

```sh
python3 migration/fetch_svn.py --out EXPORT_DIR --project KEY --url SVN_URL \
    [--repo-name NAME] [--project-name NAME] \
    [--trunk PATH] [--branches PATH] [--tags PATH] [--no-layout] \
    [--trunk-branch NAME] [--authors FILE] [--owner LOGIN] \
    [--revision RANGE] [--username NAME] [--no-gitkeep] [--git PATH]
mikazuchi-import EXPORT_DIR /path/to/okuninushi-data
```

- `--url` にはローカルパス、`file://`、`svn://`、`http(s)://` のいずれも指定できます。
- 同じ `--out` へ別の `--project` で繰り返し実行すると、複数リポジトリを1つの中間形式にまとめられます（manifest と users.json はマージされます）。

### 変換の対応付け

| SVN | Git（Okuninushi） |
|---|---|
| trunk | デフォルトブランチ（既定名 `main`、`--trunk-branch` で変更可） |
| branches/<名前> | ブランチ <名前> |
| tags/<名前> | タグ <名前> |
| コミット | コミット（メッセージ末尾の `git-svn-id:` に SVN の URL とリビジョンが残ります） |

- レイアウトは既定で標準レイアウト（trunk/branches/tags）です。パスが異なる場合は `--trunk`／`--branches`／`--tags` で指定し、レイアウト自体が無い（ルート直下にファイルがある）リポジトリには `--no-layout` を使います。
- `--revision 100:HEAD` のようにリビジョン範囲を指定できます。大規模なリポジトリでは変換に時間がかかるため、古い履歴が不要なら範囲指定が有効です。

### 著者（authors）

- `--authors FILE` に git-svn 形式の著者ファイル（`svnユーザー名 = 名前 <メール>`、1行に1人）を指定すると、コミット著者がその名前・メールに書き換わり、ファイルの内容が users.json／メンバーにも使われます（オーナーは先頭の著者、`--owner LOGIN` で変更可。他の著者は開発者メンバーになります）。
- `svn` コマンドが使える環境では、著者ファイルに無い著者が履歴にいると自動で補完します（`login <login@localhost>` の仮の同一性。標準出力に注意書きが出ます）。git-svn は著者ファイルに無い著者で停止するため、その回避策です。
- 著者ファイルが無い場合は、変換後履歴の著者情報からユーザーを作ります（git-svn の既定では著者名＝SVN ユーザー名、メール＝`ユーザー名@リポジトリUUID` になります）。

### 空ディレクトリの保持（.gitkeep）

Git は空ディレクトリを保持できないため、SVN の空ディレクトリはそのままでは変換で消えます。対策として、変換後の各ブランチ／タグの**先端**について、Git 側に残らない空ディレクトリ（中身が空のサブディレクトリしかないディレクトリを含む）を検出し、該当する末端ディレクトリに `.gitkeep` を置く**移行用コミットを1つだけ追加**します（著者は `Okuninushi Migration <okuninushi-migration@localhost>`、メッセージは "Preserve empty directories from Subversion (.gitkeep)"）。

- `--no-gitkeep` で無効化できます（既定は有効）。
- **履歴の書き換えはしません**：過去リビジョンのコミットには .gitkeep は入りません。したがって、過去リビジョンをチェックアウトしても空ディレクトリは再現されません（再現されるのは各ブランチ／タグの先端だけです）。
- タグにも同じ移行用コミットが1つ載ります（タグの指す先が移行用コミットになります）。
- 検出は `svn list` で先端リビジョンのツリーを見て行います。`svn` コマンドが使えない場合は trunk（デフォルトブランチ）についてのみ作業コピーから検出し、それ以外はスキップして注意書きを出します。

### 既知の制約（SVN）

- 空ディレクトリは上記 .gitkeep の範囲（先端のみ）での保持です。それ以外の空ディレクトリ情報は落ちます。
- `svn:externals` は変換されません（参照先は取り込まれません）。
- `svn:ignore` は `.gitignore` へ自動変換しません（必要なら移行後に手で書いてください）。その他の svn プロパティ（`svn:eol-style` 等）も変換されません。
- 大規模リポジトリでは `git svn clone` の変換に時間がかかります（リビジョン単位に取得するため）。`--revision` で範囲を絞れます。
- 認証が必要な http(s)/svn:// のリポジトリでは、URL に認証情報を含めるか、`--username` と資格情報ヘルパーを利用してください（対話プロンプトはスクリプトからは扱えません）。
- 環境によっては `git` のラッパーが `svn-remote` 設定を除去してしまい素の `git svn` が使えません。その場合このスクリプトは実体の git バイナリ（`git.real`）を自動検出して shim 経由で使います。`--git PATH` または環境変数 `OKUNINUSHI_GIT` で明示もできます。

## 対象外（v1）

- 添付ファイル全般（チケット・Wiki・KB とも）。
- GitLab CI/CD 設定、グループ・インスタンス単位の設定、スニペット等。
- Redmine のカスタムフィールドの完全再現（値は説明文へ追記する劣化策を採用。上記参照）。
- GitLab の Wiki 版履歴（API が返さないため現行版のみ）。
- GitLab の issue 単位の合計工数（記録者・日付が無く、工数として再現できないため）。
- MR のレビュー承認状態の詳細（コメントとして取り込む範囲まで）、Redmine のチケットのウォッチャー。
- KB のタグ・添付・コメント・評価（上記「ナレッジベース（KB）の移行」参照）。
- SVN の svn:externals／svn プロパティ全般、過去リビジョン時点の空ディレクトリ（上記「Subversion（SVN）からの移行」参照）。

## 再実行時の挙動

- 同じ export を同じ取り込み先に再実行すると、プロジェクトキーの衝突で拒否されます（終了コード1、何も書きません）。
- `--force` では衝突プロジェクトをスキップし、それ以外のプロジェクトとユーザーだけを取り込みます。既存データの上書き・重複作成はしません（ユーザーはログイン名で再利用されます）。
- `--incremental` では衝突プロジェクトへ差分取り込み（追記型）を行います（下記）。
- 部分的に失敗したプロジェクト（オーナーが決まらない等）はスキップされ、理由がレポートに残ります。他プロジェクトの取り込みは続行します。

## 差分取り込み（`--incremental`）

初回取り込みの後に移行元で増えた分だけを取り込むためのモードです。取得をやり直して新しい export を作り、同じ取り込み先へ `--incremental` で実行します。

- 対象プロジェクトは「取り込み先に同じキーのプロジェクトが既にあるもの」です。まだ無いプロジェクトは通常どおり新規取り込みになります。
- **追加されるもの**（追記型）:
  - 新しいチケット（移行元の番号で対応付け。番号が空いていればその番号のまま、埋まっていれば新しい番号を振ります）
  - 既存チケットへの新しいノート（journals）と工数。重複判定は（ユーザー・作成日時・本文／明細）／（ユーザー・作業日・時間・活動・コメント・作成日時）の一致で行うため、**同じ export を再実行しても二重には入りません**
  - 新しい PR（番号で対応付け。既に取り込み済みの番号はそのまま残し、再取り込みしません）、新しい Wiki ページ（タイトルで対応付け）、新しい KB 記事（タイトルで対応付け。カテゴリは同名のものを再利用します）
  - 新しいメンバー・ユーザー（従来どおりログイン名で再利用し、不足分だけ追加します）
- **やらないこと**（既定では完全な同期ではありません）:
  - 既存チケット・PR・Wiki・KB の**内容の更新**（件名・本文・状態などの書き換えは反映されません。ただし次項の `--sync-updates` を付けた場合はチケット・ノート・工数・Wiki・PR について伝播します。KB は対象外で従来どおり追記型のみです）
  - 移行元で**削除されたものの削除**の反映（次項の `--sync-deletes` を付けた場合のみ伝播します）
  - Wiki ページ・KB 記事の新しい版の追記（既存のものはそのままです。ただし `--sync-updates` 時は Wiki の版も含めて伝播します）
- レポートにはプロジェクトごとに `mode: "incremental"` と、追加分（`issues`／`journals_appended`／`time_entries_appended`／`pull_requests` など）と既存分（`issues_existing`／`pull_requests_existing`／KB の `articles_existing`）の件数が出ます。
- 取り込みは従来どおりプロジェクト単位の一括書き込みで、失敗したプロジェクトはまるごと取り消されます。

### 更新・削除の伝播（`--sync-updates`／`--sync-deletes`）

`--incremental` に `--sync-updates`（更新の伝播）、`--sync-deletes`（削除の伝播）、または両方の省略形 `--sync` を付けると、追記に加えて既存行の同期も行います。**既定はどちらもオフ**で、付けない差分取り込みは従来どおり追記型のままです（安全側の既定）。

- **対象**: チケット（件名・説明・トラッカー・状態・担当・優先度・日付・予定工数・進捗率・親チケット）、ノート（journals）、工数、Wiki ページ（版ごと）、PR（タイトル・本文・状態・枝など）。KB 記事・カテゴリ、プロジェクト行、メンバーは対象外（従来どおり追記型のみ）です。
- **競合判定の仕組み（ベースライン照合）**: 「移行後に Okuninushi 側で編集された行」を移行元の古い内容で黙って上書きしないため、取り込み時に各行の**内容ハッシュ（取り込んだ時点の内容）をベースラインとして記録**し、同期時に「ベースライン」「現在の移行先」「現在の移行元」の3つのハッシュを比べます。ベースラインは DB の外のサイドカー・ファイル **`<データディレクトリ>/migration-sync/<プロジェクトキー>.json`** に置きます（DB のディスク形式は変更しません）。プロジェクトの取り込みバッチがコミットされた後にだけ書き換え、ロールバック時は破棄します。
  - 移行先 == ベースライン かつ 移行元 != ベースライン → 移行元だけが変わったので、更新（または削除）を伝播します。
  - 移行先 != ベースライン かつ 移行元 != 移行先 → **ローカルで変更された行**です。上書きも削除もせず、**競合としてレポートの `sync_conflicts` に記録してスキップ**します（種別・移行元の識別子・理由入り）。競合は解消されるまで実行のたびに再報告されます。
  - 移行先 == 移行元 → 両側が同じ内容（または同じ変更をした）ため、その内容を新しいベースラインとして採用します。
  - ベースラインが無い行（同期伝播の導入より前の取り込みで入った行）は、移行先と移行元が既に一致していればベースラインを採用し、食い違っていれば「どちらが変わったか判定できない」ため競合として扱います（安全側）。
  - ローカルで新規作成された行（ベースラインが無い行）は削除伝播の対象に**決してなりません**。
- **更新の適用範囲**: ノートと工数は（ユーザー・作成日時〔工数は作業日も〕）を同一性として、内容だけが変わったものをその場で書き換えます。Wiki は版単位で書き換え・追加し、移行元で版が減った場合は `--sync-deletes` も付いているときだけ余分な版を消します。チケットの削除は、そのチケットのノート・工数・コミット紐付け・検索ドキュメントも一緒に消し、子チケットの親リンクは外します（チケット本体か配下のノート・工数のどれか1つでもローカル変更があれば、チケットごと競合にして何も消しません）。
- **前提**: 削除の伝播は「export がプロジェクトの全量である」ことを前提にします（取得は常にプロジェクト全量です）。部分的な export に対して `--sync-deletes` を実行すると、export に含まれない既存行が「移行元で削除された」とみなされますのでご注意ください。
- **冪等性**: 同じ export を同じフラグで再実行しても、更新・削除は二度起きず、件数はすべて 0 に戻ります（未解消の競合だけが再報告されます）。
- **レポート**: プロジェクトごとに `issues_updated`／`issues_deleted`、`journals_updated`／`journals_deleted`、`time_entries_updated`／`time_entries_deleted`、`wiki_updated`／`wiki_deleted`、`pull_requests_updated`／`pull_requests_deleted` の件数と、`sync_conflicts`（競合の一覧）が出ます。

## 既存プロジェクトへの取り込み（`--project-map`）

移行元ごとにプロジェクトが分かれてしまうケースのための取り込み方法です。典型的な流れは、同じ対象を扱う複数の移行元を1つのプロジェクトへ集約することです。

1. 先に GitLab／Git 側を通常どおり移行し、取り込み先にプロジェクトを作ります（リポジトリもこの時点で入ります）。
2. 次に Redmine 側を取得し、`--project-map` で Redmine のプロジェクトを、手順1で作った既存プロジェクトへ対応付けて取り込みます。

```sh
# 手順1：GitLab 側を先に取り込み、プロジェクト（例：キー existing）を作る
mikazuchi/target/release/mikazuchi-import export-gitlab /path/to/okuninushi-data

# 手順2：Redmine 側を取り込み、移行元キー myproject を既存キー existing へ対応付ける
mikazuchi/target/release/mikazuchi-import export-redmine /path/to/okuninushi-data \
    --project-map myproject=existing
```

- **引数の使い方**：`--project-map <移行元キー>=<既存キー>` の形で指定し、複数プロジェクトを対応付けるときは繰り返し指定できます。移行元キーは中間形式のプロジェクトキーで、Redmine ではプロジェクト識別子です。指定が無いプロジェクトは従来どおり、そのキーで新規作成します（キーが既にあれば従来の衝突時の扱いに従います）。
- **追記型マージ**：指定したプロジェクトは、新規作成ではなく「既存プロジェクトへの追記型マージ」になります。プロジェクト行（名前・説明・オーナー）は書き換えません。メンバー・チケット・履歴・工数・Wiki・KB などは、既存プロジェクトへ追加されます。
- **対応先が存在しない場合**：既存キーに対応するプロジェクトが取り込み先に無いときは、そのプロジェクトだけを取り込まず、プロジェクトも作りません。レポートにはそのプロジェクトが `skipped_error` として理由つきで残ります。他のプロジェクトの取り込みは続行します。

### 対応付けの規則

- **チケット番号**：移行元の番号が取り込み先で空いていれば、その番号を保持します。既に別のチケットが使っている場合は、衝突したチケットを黙って既存チケットへ結びつけたりはせず、使用中の最大番号＋1の空き番号を割り当てます。振り直しはレポートの `issues_renumbered`（件数）と `issues_renumbered_detail`（一覧）に出ます。一覧の各要素には `source_number`（移行元の番号）・`assigned_number`（割り当てた番号）・`subject`（件名）が入るので、移行後に参照を直す必要があるチケットをここで確認できます。履歴（journals）・工数は振り直し先のチケットに付き、親チケットのリンクも振り直し後の番号で正しく解決されます。
- **ユーザー**：`login` で既存ユーザーに結びつきます。取り込み先のユーザーテーブルにはメールアドレスの列が無いため、照合は `login` のみで行います（メールアドレスでは結びつきません）。同じ `login` のユーザーがいれば再利用し、いなければ新規作成します。
- **トラッカー・状態**：名前で既存のものを再利用し、無いものだけを作成します。
- **Wiki・KB**：タイトルで対応付けます。同名のページ／記事が既にある場合は既存を残し、新規のものだけを追加します（同名ページの内容同士をマージはしません。下記「再実行時の扱い」も参照）。

### 再実行時の扱い

- 同じ `--project-map` 指定でもう一度取り込みを実行しても、二重にはなりません。取り込み側は移行元専用のベースライン記録で「自分の取り込み分」を認識し、既に取り込んだチケット・履歴・工数などを再追加しません。
- **注意点（1）同期伝播は効きません**：指定したプロジェクトには `--sync-updates`／`--sync-deletes` は適用されません（追記型のみです）。両フラグを指定して実行した場合は、その旨の警告がレポートに残ります。移行元の更新・削除を既存プロジェクトへ伝播させたい場合でも、この方法では行えません。
- **注意点（2）ベースラインのファイルを消さないでください**：ベースラインはサイドカーファイル `<data-dir>/migration-sync/<対象キー>.json`（対象キーは対応先の既存プロジェクトキー）に記録されます。このファイルが失われると、再実行時に自分の取り込み分を認識できず、重複して取り込まれることがあります。バックアップやデータディレクトリの整理では、このファイルも対象に含めてください。
- **注意点（3）Wiki・KB の同名ページはマージされません**：再実行でも初回でも、同名の Wiki ページ／KB 記事がある場合は既存の内容がそのまま残り、移行元の内容は追加されません。内容を寄せたい場合は、取り込み後に手で編集してください。

## テスト

```sh
bash migration/tests/run_migration_tests.sh
```

- 取得側：記録済み API 応答フィクスチャ（GitLab／Redmine）に対するスタブサーバーで変換を検証。KB／work_time は pg_dump・mysqldump・CSV の各フィクスチャで検証。SVN は `svnadmin` で作る実フィクスチャ（trunk/branches/tags・複数著者・空ディレクトリ）で変換・著者・ブランチ／タグ・.gitkeep を検証（`migration/tests/test_fetch.py`。svn ツールが無い環境では SVN 分はスキップ）。
- 取り込み側：フィクスチャの中間形式→空データディレクトリ→Omoikane の内容検証（KB のカテゴリ階層・版・検索ドキュメント含む。`mikazuchi/tests/migration_check.rs`）。既存プロジェクトへの取り込み（`--project-map`）は、番号衝突時の振り直しとレポート、履歴・工数の付け先、ユーザーの再利用、再実行で二重にならないことを `mikazuchi/tests/project_map_check.rs` で検証します。
- 結合スモーク：取り込み後のデータで okuninushi を起動し、移行ユーザーでログインしてプロジェクト・チケット・Wiki・リポジトリ・KB（カテゴリと記事本文）が画面で見えることを確認。SVN も同様に、変換→取り込み→リポジトリ画面とブランチ一覧を確認（`tests/migration_check.py`）。同期伝播も同スイートで確認します（移行元だけの変更が伝播する／ローカル編集した行は競合になって残る／未変更行の削除は伝播する／ローカル変更行は削除伝播でも消えない／再実行で変わらない冪等性）。
- `tests/run_all.sh` の `migration` スイートとして組み込み済みです。
