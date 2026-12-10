# Okuninushi セキュリティ設計

Okuninushi の信頼境界、認証・認可モデル、想定脅威と対策、運用前提をまとめた文書です。
設計全体は [DESIGN.md](../DESIGN.md)、プラグインの信頼モデルは [docs/plugins.md](plugins.md)、
公開運用は [docs/reverse-proxy.md](reverse-proxy.md) を参照してください。

本書の内容は、全ルート・全処理をチェックリスト方式で点検し、
自動テスト（`tests/security_check.py`）で裏付けたものです。§5 に既知の制限と処置を載せています。

---

## 1. 信頼境界

```
[ブラウザ / git クライアント / AIワーカー]
        │  HTTPS（公開時）/ HTTP（閉域網）
        ▼
[ukihashi]  TLS終端・IP単位レート制限・セキュリティヘッダ付与・HTTP→HTTPS転送
        │  平文HTTP（同一ホストの 127.0.0.1 を想定）
        ▼
[okuninushi]    認証・認可・CSRF・入力検証・Markdown描画
        │
        ├── Omoikane (data/okuninushi.db) … ユーザー、セッション/トークンのハッシュ、権限
        ├── Gitストレージ (data/repos/<key>/<repo>.git) … git CLI を argv 配列で起動
        ├── Wiki添付 (data/wiki_files/<page_id>/) … 保存名はランダム+無害化
        └── イベント配信 ──▶ [プラグイン] 別プロセス（コマンド）/ HTTP POST
[Python AIワーカー] REST API + git 転送のみを使う通常のクライアントとして扱う
```

| 境界 | 信頼の置き方 |
|---|---|
| ブラウザ→okuninushi | すべての入力を信頼しない。認証はセッションCookie、状態変更はCSRFトークン必須 |
| ukihashi→okuninushi | okuninushi は `127.0.0.1` バインドが前提。ukihashi は同一ホストの信頼できる中継として扱う。`X-Forwarded-For` / `X-Forwarded-Proto` は、直接の接続元が `OKUNINUSHI_TRUSTED_PROXIES` に列挙された場合のみ信頼する（§5 R-1） |
| okuninushi→git CLI | シェルを介さず argv 配列で起動する。リポジトリパスは DB の `disk_path`（作成時に検証済みの slug から生成）のみを使う |
| okuninushi→プラグイン | プラグインは「サーバー管理者がファイルシステムに置いたコード」＝管理者と同等の信頼。ただし暴走・漏洩の被害範囲を小さくする多層防御（5.8節）を実装する |
| AIワーカー→okuninushi | ワーカーは通常クライアント。AIアカウントも人間と同じ認可チェックを受け、追加でプロジェクト設定のゲート（§2.3）がかかる |

---

## 2. 認証・認可モデル

### 2.1 認証

| 方式 | 用途 | 実装 |
|---|---|---|
| セッションCookie | Web画面 | ログイン成功時に毎回新しいランダムトークン（32バイト）を発行し、SHA-256ハッシュのみ DB 保存。Cookie は `HttpOnly; SameSite=Lax`、有効期間7日、期限切れはサーバー側で無効判定。実効スキームが HTTPS の場合は `Secure` も付く（§5 R-3） |
| パスワード | ログイン / Basic認証 | argon2id でハッシュ保存。平文は保存しない |
| APIトークン | REST API（Bearer）/ git転送（Basicのパスワード欄） | `okuninushi_` + ランダム64桁hex。SHA-256ハッシュのみ保存し、平文は発行時に1回だけ表示。失効はトークン単位で可能 |
| git転送の認証 | clone / push | Basic認証のみ（セッションCookieは意図的に受け付けない＝CSRF耐性）。トークンを先に照合し、次にパスワードを照合する。他人のトークンは弾く |

- ログイン試行は IP 単位でレート制限する（15分間に10回失敗でブロック、成功でリセット）。
  実装: `okuninushi/src/auth.rs`（LoginLimiter）、`web.rs`（login_submit）。
- レート制限キーに使うクライアントIPは `auth::client_ip` で決める: 直接の接続元が
  `OKUNINUSHI_TRUSTED_PROXIES` に列挙された信頼済みプロキシの場合のみ `X-Forwarded-For` の
  **末尾**（プロキシが実際に見た接続元）を採用し、それ以外は TCP の接続元アドレスを使う（§5 R-1）。
- git転送と REST API の Basic 認証も失敗をレート制限する: キーは（クライアントIP, ログインID）の
  組で、15分間に20回失敗でブロックし、判定はパスワード検証の**前**に行う（argon2 の計算を
  攻撃者に使わせない）。成功でその組のカウンタをリセットする。git と API は同じリミッタを
  共有する。実装: `auth.rs`（auth_limiter）、`git_http.rs`（authenticate）、`api.rs`（api_user）。
  Bearer トークンは 256 ビットのランダム値で検証もハッシュ照合のみのため、総当たりの
  対象にならず制限対象外とした（§5 R-2）。
- 登録は `OKUNINUSHI_ALLOW_REGISTRATION=0` で無効化できる。ログインID・プロジェクトキー・
  リポジトリ名は `valid_slug`（小文字英数・`-`・`_`、先頭 `-`/`.` 不可）＋予約語チェックを通す。

### 2.2 認可（ロール）

- プロジェクト単位のロール: `admin`（メンバー管理・リポジトリ作成・AI設定・プラグイン設定・WIP上限）、
  `developer`（チケット/ Wiki / PR の作成・編集・コメント、push）、`viewer`（読み取りのみ）。
- **サイト管理者（`users.is_admin`）は全プロジェクトで暗黙に `admin` 扱い**になる
  （`db::member_role`）。サイト管理者の任命は CLI / 初回環境変数でのみ可能で、Web画面からは行えない。
- チェックは画面・REST API・git転送のすべてでサーバー側で行う。非メンバーに対しては
  プロジェクトの存在自体を隠す（404）。書き込み系はハンドラ冒頭でロールを確認し、
  画面にフォームを出さないことは認可の代わりにしない。
- **404 の理由はサーバーログにだけ残す**（構造化ログ）：
  応答文は「存在しない」と「メンバーでない」を区別しないまま変えない。一方、
  プロジェクトが実在して非メンバーだった場合は、画面・API・git の全経路で
  サーバーログに構造化した1行を残す：
  `okuninushi: access_denied surface=<web|api|git> reason=not_member user_login=<login> user_id=<id> project_key=<key> project_id=<id> remedy="okuninushi add-project-member <login> <key>"`
  運用者は `grep 'access_denied' <ログ>` や `grep 'project_key=demo' <ログ>` で
  理由と対処を確認できる。実在しないプロジェクトへのアクセスは記録しない
  （探索ノイズをメンバーシップの問題と混ぜないため）。管理画面への集約は
  行っていない：既存の監査表示は用途別の保存（リポジトリ保守ログ、プラグイン
  監査）しか無く、汎用のアクセスログ保存が無いため、この1件のために新規の
  永続テーブルを足すより、構造化ログで同じ項目（経路・ユーザー・
  プロジェクト・対処）を出す形にした。
- 工数エントリの編集・削除は「本人のエントリ」または「プロジェクト admin」のみ。

### 2.3 AIアカウントと設定ゲート

- AIアカウントは `users.is_ai` フラグを持つ通常ユーザー（`okuninushi create-ai-user` で作成、
  パスワードはランダムで使用不能、認証はAPIトークンのみ）。
- 人間と同じメンバーシップ/ロールチェックを受けたうえで、プロジェクト設定2点が追加で効く
  （`projects` テーブルの列、プロジェクト admin のみ変更可。**既定は両方とも許可**）:

| 設定 | 効く経路 | 実装箇所 |
|---|---|---|
| `ai_merge_allowed` | Web のマージボタン表示と送信処理、REST API のマージ | `pulls_web.rs`（pull_merge_submit / 詳細画面）、`api.rs`（merge_pull） |
| `ai_direct_push_allowed` | git-receive-pack のデフォルトブランチ宛 push | `git_http.rs`（service_rpc：pkt-line を先読みし、宛先がデフォルトブランチなら git 起動前に 403 で拒否。解析不能なリクエストは fail-closed で拒否） |

- 注意: デフォルトブランチ保護の先読みは git プロトコル v0 前提。v2 の push は解析できず
  fail-closed（拒否）になる（保護を有効にしたプロジェクトでのみ発生する可用性の制限）。

### 2.4 プラグインの信頼モデル

詳細は [docs/plugins.md](plugins.md)。要点のみ再掲する。

- インストールはサーバー管理者がファイルシステムに置くことだけ（Webにアップロード/インストール手段なし）。
- コマンド型は argv 配列でシェルなし起動、イベントJSONは標準入力のみ、環境変数は最小限にクリア
  （サーバー側の秘密情報は継承しない）、作業ディレクトリはプラグインのディレクトリ。
- HTTP型は http:// のみ、リンクローカル（169.254.0.0/16、fe80::/10）は解決後のアドレスで拒否（SSRFガード）。
- イベントJSONには認証情報を一切含めない（トークン、パスワードハッシュ、セッション情報は構造上入らない）。
  含まれるのはイベント種別、プロジェクト、実行者（login/表示名/is_ai）、対象エンティティ、
  そのプロジェクトのプラグイン設定値のみ。
- 制限: 配信タイムアウト10秒、同時配信4件まで、取り込む出力は64KBまで。配送は非同期・最大1回・順序保証なし。
- 有効化/無効化/設定変更と配送結果は監査ログ（plugin_audit / plugin_deliveries）に残る。

---

## 3. 脅威と対策の対応表

「テスト」列は `tests/security_check.py` の自動テストで検証しているかを示します（○＝検証あり）。

| # | 脅威 | 対策 | 実装箇所 | テスト |
|---|---|---|---|---|
| T-1 | 未認証・非メンバーによるプロジェクト情報の閲覧 | 全画面/API/git で認証＋メンバーシップ必須。非メンバーには404で存在を隠す | `web.rs` load_project_for、`api.rs` require_project_role 系、`git_http.rs` authorize | ○ |
| T-2 | 閲覧者（viewer）による書き込み | 書き込み系ハンドラ全てで admin/developer チェック（画面・API両方） | 各 `*_web.rs` の can_write、`api.rs` の write 判定 | ○ |
| T-3 | CSRF（ログイン済みブラウザの悪用） | double-submit Cookie 方式。全状態変更POSTで検証。git/API は Cookie 認証を受けないため対象外 | `auth.rs` csrf_valid、各ハンドラ、`main.rs` csrf_cookie_layer | ○ |
| T-4 | XSS（チケット題名・コメント・Wiki・ファイル名等） | テンプレートは全面 `esc()`。Markdown は「先にエスケープしてから装飾」方式で、リンクは http(s) かつ引用符なしのみ許可。検索スニペットの mark 挿入もエスケープ後に実施 | `web.rs` esc、`markdown.rs`、`wiki_web.rs` search_page | ○ |
| T-5 | SQLインジェクション | DB層が Omoikane のため：アプリはクエリ文字列を一切組み立てず、型付き値（Value）の読み書きとRust側フィルタのみでアクセスするため、インジェクションの余地自体がない。全文検索も検索語を値として渡す方式で、旧FTS5の MATCH 束縛・LIKE エスケープは廃止 | `db.rs`（全データアクセス） | ○ |
| T-6 | パストラバーサル（コードブラウザ・添付ファイル） | リポジトリ内パスは `valid_repo_path` で検証し、絶対パス・`\`・`.`・`..` セグメントを拒否。添付は数値IDで引き、保存ファイル名はランダム化＋無害化した名前だけを使う | `git_ops.rs` valid_repo_path、`wiki_web.rs` serve_attachment / attachment_path | ○ |
| T-7 | git引数インジェクション（オプション風ブランチ名） | ref名をそのまま git の引数に渡さず、`rev-parse` でコミットSHAに解決してから渡す。`--output=<path>` のようなブランチ名を作られても、ブランチ一覧の閲覧でファイルが書かれることはない | `git_ops.rs` resolve_commit（list_commits / list_tree / read_blob） | ○ |
| T-8 | 添付ファイル経由の保存型XSS | content-type は拡張子からの固定マップでのみ決め、画像と .txt 以外（.html / .svg / .pdf を含む）は `application/octet-stream`。配信時も画像以外は `Content-Disposition: attachment` でダウンロードさせる | `wiki_web.rs` guess_content_type / serve_attachment | ○ |
| T-9 | プラグインイベントへの秘密情報の混入 | イベントJSONの構造自体に認証情報を含めない（§2.4）。自動テストで、実イベントにパスワード・APIトークン・ハッシュ断片が含まれないことを確認する | `plugins.rs`（イベント構築）、`tests/security_check.py` §10 | ○ |
| T-10 | AIアカウントによる設定ゲート迂回 | AIも人間と同じ認可を受けたうえで、プロジェクト設定2点（§2.3）が Web / REST API / git転送の全経路で効く。push先ブランチの判定は git 起動前の pkt-line 先読みで行い、解析不能な場合は fail-closed で拒否する | `pulls_web.rs`、`api.rs`、`git_http.rs`（service_rpc） | ○ |
| T-11 | セキュリティヘッダ欠落・Cookie属性の不備 | 全応答に `X-Frame-Options: DENY`、`X-Content-Type-Options: nosniff`、CSP を付与する（kunitokotachi のミドルウェア。ukihashi も不足分を補う）。セッションCookie は `HttpOnly; SameSite=Lax` | `kunitokotachi/src/middleware.rs`、`ukihashi/src/main.rs`、`web.rs` login_submit | ○ |
| T-16 | ログアウト後の「戻る」で認証済み画面が復元表示される | HTML 応答に `Cache-Control: no-store` を中央（kunitokotachi のセキュリティヘッダ・ミドルウェア）で付与し、ブラウザの履歴キャッシュ（bfcache）から認証済みページが復元されないようにする。対象は HTML のみ（ログイン画面等の未認証 HTML も含む＝再取得で困らない範囲）。静的アセット・API・git 転送・ダウンロードには付けない。サーバー側のセッション削除と Cookie 消去は従来どおり | `kunitokotachi/src/middleware.rs`、`tests/security_check.py` §17 | ○ |
| T-12 | ログイン総当たり | Webログインは IP単位のレート制限（15分間に10回失敗でブロック、成功でリセット）。制限中は正しいパスワードでも 429 を返す。git転送／REST API の Basic 認証も（IP, ログインID）単位で制限する（15分間に20回失敗、検証前に判定。§5 R-2）。プロキシ配下では信頼設定に基づき実IPで数える（§5 R-1） | `auth.rs` LoginLimiter / auth_limiter、`web.rs` login_submit、`git_http.rs` authenticate、`api.rs` api_user | ○ |
| T-13 | プラグインHTTP配信を踏み台にしたSSRF | 宛先はマニフェストのみが情報源。ホスト名を解決し、リンクローカル（169.254.0.0/16、fe80::/10）が1つでも含まれれば配信を拒否する。接続先は解決済みアドレスで、再解決しない | `plugins.rs` is_link_local / deliver_http | ― |
| T-14 | 巨大リクエスト・配信暴走によるリソース枯渇 | ルート別のボディ上限（通常2MiB、Wiki添付12MiB、git転送512MiB）。ukihashi の IP単位レート制限（既定600回/分）とボディ上限（既定512MB）。プラグイン配信は10秒タイムアウト・同時4件・出力取込64KB上限 | `okuninushi/src/main.rs` の RouteOpts、`kunitokotachi/src/router.rs`、`ukihashi/src/main.rs`、`plugins.rs` | ― |
| T-15 | 認証情報の平文保存・セッション固定 | パスワードは argon2id、APIトークンとセッションは SHA-256 ハッシュのみを保存する。セッショントークンはログイン成功のたびに新規発行され、利用者が値を固定することはできない | `auth.rs`、`db.rs` create_session / create_api_token、`web.rs` login_submit | ― |
| T-17 | Git LFS 経由の不正な保存・容量の食いつぶし・パスの細工（v2.47） | 認証・権限は git の HTTP と同じ `git_http::authorize`（viewer と読み取り専用トークンは取得のみ・CI ランナーは取得のみ・非メンバー 404）。oid は小文字 16 進 64 桁だけをパスに使う。受信は一時ファイルに流しながら sha256 と大きさを照合し、一致したときだけ本名にする。1 ファイルとリポジトリ合計の上限（実際に受けた byte で数える）。置き場はリポジトリごと（他リポジトリの oid は取れない）。batch の JSON は深さ・件数・本文の大きさを制限 | `lfs.rs`、設計は [docs/lfs-design.md](lfs-design.md) | ○（`tests/lfs_check.py`・`lfs_git_check.py`。`security_check.py` には未収録） |

> 注: 実装とテストで裏付けられない対策は載せていない（「テスト」列が ― の項目は、
> 実装は存在するが自動テストでは検証していないことを示す）。

---

## 4. 運用前提

- okuninushi は `127.0.0.1` バインドを前提とし、公開時は同一ホストの ukihashi 経由で
  TLS 終端する（[docs/reverse-proxy.md](reverse-proxy.md)）。平文HTTPのまま広域網に晒さない。
- ukihashi と同一ホストで運用する場合は `OKUNINUSHI_TRUSTED_PROXIES=127.0.0.1` を設定する
  （レート制限が実IPで効き、セッションCookieに `Secure` が付くようになる。§5 R-1 / R-3）。
  逆に、okuninushi に広域網から直接届く配置でこの設定をしてはいけない
  （`X-Forwarded-For` の偽装でレート制限を回避される）。
- 配置範囲は当面 Tailscale 内のみを推奨する（DESIGN.md §9）。
- サーバー管理者（ファイルシステムにアクセスできる人）は信頼済みとする。
  プラグインのインストール可否もこの境界で決まる（§2.4）。
- バックアップはデータディレクトリ一式（`okuninushi.db` ＋ `repos/` ＋ `wiki_files/`）の
  コピーで足りる。復元はコピー先を `OKUNINUSHI_DATA_DIR` に指定して起動するだけで、
  ログイン・チケット表示・検索・git clone がそのまま動く（`tests/backup_check.py` で検証）。
- Omoikane は変更ごとに追記＋fsync する。書き込み途中の強制終了では、末尾の不完全な
  レコードだけが次回オープン時に切り捨てられ、確定済みの書き込みは保持される
  （`tests/recovery_check.py` と `omoikane/tests/recovery.rs` で検証）。

---

## 5. 既知の制限と処置

本節の R-1〜R-7 は、点検で見つかった課題と処置の一覧である。R-4 は理由を明記のうえ
受け入れている（既知の制限）。あわせて、かんばんボードのスクリプトは、CSP が
インラインスクリプトを許可しないため `/assets/kanban.js` として外部ファイル配信している
（CSP 自体は緩和していない）。検証は `tests/security_check.py` §13（配信形態と CSP 指令の確認）と、
配信されたスクリプトへの `node --check`（構文確認）で行っている。実ブラウザそのものでの
動作確認は自動テストに含まれず、上記は配信形態からの判断である。

| # | 内容 | 処置と理由 |
|---|---|---|
| R-1 | ukihashi 経由では okuninushi から見た送信元が常に 127.0.0.1 になるため、ログイン試行のレート制限（T-12）が全利用者で共有される | **解決**。環境変数 `OKUNINUSHI_TRUSTED_PROXIES`（カンマ区切りのIP列挙）で信頼範囲を明示する設計にした。直接の接続元が列挙にある場合のみ `X-Forwarded-For` を採用し、採用する値は**末尾の要素**とする — ukihashi は実際に見た接続元を末尾に追記し、それより左はクライアントが自由に書けるため、左側を信じると偽装でレート制限を回避される。末尾がIPとして解釈できない場合は接続元アドレスにフォールバックする。未設定時は転送ヘッダを一切信頼しない（従来動作）＝安全側の既定。テスト: `security_check.py` §15（信頼時／非信頼時の両構成で検証） |
| R-2 | git転送と REST API の Basic / Bearer 認証には試行レート制限がない（Webログインにはある） | **解決**。Basic 認証の失敗を（クライアントIP, ログインID）の組で数え、15分間に20回でブロックする。判定はパスワード検証の前に行い、ブロック中は argon2 の計算コストも発生しない。組単位にしたのは、同一IP（NAT等）の無関係な利用者を巻き込まないためで、単一アカウントへの総当たりは組単位でも十分に抑止できる。閾値を Web ログイン（10回）より緩くしたのは、git クライアントが1操作で複数の認証付きリクエストを送り、資格情報ヘルパの再試行もありうるため。git転送と REST API は同じリミッタを共有する。Bearer トークンは 256 ビットのランダム値で検証もハッシュ照合のみ（argon2 を使わない）ため、総当たりの対象にならず制限対象外とした。テスト: `security_check.py` §14 |
| R-3 | セッションCookie に `Secure` 属性がない | **一部解決**。実効スキームが HTTPS の場合に `Secure` を付けるようにした。判定は「信頼済みプロキシ（R-1）からの `X-Forwarded-Proto: https`」で、ukihashi は TLS 終端時に必ずこのヘッダを付けるため、推奨構成（プロキシ配下）では常時 `Secure` が付く。直接の平文HTTP（閉域網での利用）では付けない — 付けるとブラウザが Cookie を送らなくなりログイン自体ができなくなるためで、平文で使う構成の盗聴弱さ自体は §4 の運用前提（平文のまま広域網に晒さない）で担保する。CSRF Cookie は認証情報ではないランダム値のため対象外とした。テスト: `security_check.py` §15 |
| R-4 | 再ログインしても旧セッションは失効しない（失効するのは logout したセッションのみ） | **受け入れ（直さない）**。セッションは7日で自然失効する。端末紛失時の対処手段として、パスワード変更時に「現在のセッション以外の全セッションを失効」する機能が既にある（`web.rs` change_password）ため、被害者はパスワード変更で全セッションを即時無効化できる。通常の再ログインでも他セッションを落とす案は、複数端末で使う正規利用者を毎回ログアウトさせる利便性の損失が大きく、残余リスク（盗まれたセッションが最長7日有効）に見合わないと判断した |
| R-5 | リポジトリ作成は、画面の導線はプロジェクト admin のみだが、ハンドラは developer でも受け付ける | **解決**。ハンドラを admin のみに統一し、画面導線と §2.2 のロールモデル（リポジトリ作成は admin の職務）に一致させた。テスト: `security_check.py` §16 |
| R-6 | REST API のチケット作成では、存在する任意の `status_id` を初期ステータスに指定できる | **解決**。API 作成時も画面と同じく初期ステータスは既定（新規）固定とし、既定以外の `status_id` は 400 で拒否する。以後のステータス変更は PATCH のワークフロー遷移検証を通る。テスト: `security_check.py` §16 |
| R-7 | kunitokotachi にボディ受信のタイムアウトがない | **解決**。kunitokotachi の `ConnReader`（全読み取りの共通経路）にアイドルタイムアウト（120秒）を入れた。期限はバイトとバイトの**間隔**に対するもので、受信が進むたびに張り直す — 総量の締切にすると低速回線での 512MB 級 push を切ってしまうため。ukihashi も同じ読み取り部品を使うため、その中継読み取りにも同じ期限が効く。残余: 間隔内に少しずつ送り続ける極端な滴り（dribble）は継続しうるが、ボディ上限と ukihashi の IP 単位レート制限で被害範囲は bounded と判断した。テスト: kunitokotachi 単体テスト（無応答ピアで TimedOut になること） |

---

## 6. テストの実行方法

```bash
cargo build --release
tests/run_all.sh               # 全スイート（単体 / E2E / セキュリティ / 復旧 / バックアップ / i18n / HTTP互換）
tests/run_all.sh --with-perf   # 性能測定（tests/perf_check.py）も含める
python3 tests/security_check.py  # セキュリティだけを単独で実行する場合
cargo test                       # Rust 単体テストだけの場合
```

- 各 Python スイートは隔離した一時ディレクトリで実サーバーを起動して検証し、
  プロジェクトの `data/` には触れない。
- 本書の「テスト」列の ○ は、`tests/security_check.py`（61項目）で検証している項目。
  機能面の回帰は `tests/e2e_check.py`、障害・復旧は `tests/recovery_check.py` と
  `omoikane/tests/recovery.rs`、バックアップは `tests/backup_check.py` が担う。
