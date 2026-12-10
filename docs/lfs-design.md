# Git LFS 対応の設計（未リリース）

Okuninushi を Git LFS のサーバーとして使えるようにした。大きなバイナリ（モデル・ライブラリ・画像）を
通常の git オブジェクトの外に置き、リポジトリを軽く保つ。実装は `okuninushi/src/lfs.rs`、試験は
`tests/lfs_check.py`（HTTP を直に叩く）・`tests/lfs_git_check.py`（本物の `git lfs`）・
`tests/lfs_proxy_check.py`（ukihashi 越し）と `lfs.rs` の単体試験。

## 1. 範囲

| 項目 | 今回 |
|---|---|
| Batch API（`POST …/info/lfs/objects/batch`）と basic transfer（PUT／GET） | 実装 |
| verify（`POST …/info/lfs/verify`） | 実装 |
| 認証・権限（git の HTTP と同じ） | 実装 |
| 1 ファイルの上限・リポジトリごとの合計の上限 | 実装（設定で変更） |
| 受信時の sha256 と大きさの照合 | 実装 |
| バックアップ（`okuninushi backup`）に含める | 実装（置き場が既定のとき） |
| locks API（`/locks`・`/locks/verify`） | **作らない**（あとで）。本物の git-lfs 3.7.0 は push のたびに `POST …/info/lfs/locks/verify` を呼び、404 を受けても push は通った（サーバーのログと試験で確認）。404 を「ロック非対応」と扱う仕様の原文は未確認 |
| 参照されなくなった物の片付け（GC） | **設計だけ**（7 章） |
| SSH 経由（`git-lfs-authenticate`） | 作らない（HTTP のみ） |
| tus・multipart など basic 以外の転送 | 作らない（`transfers` に basic が無い要求は 422） |
| フォーク先への実体の自動コピー | 作らない（5 章の制限） |

## 2. 経路

リポジトリの git のアドレス（`http(s)://ホスト/<プロジェクト>/<リポジトリ>.git`）に `/info/lfs` を足したもの。
git-lfs クライアントは remote の URL からこれを自動で導く（追加の設定は要らない）。

| メソッド | パス | 役目 | 必要な権限 |
|---|---|---|---|
| POST | `/<p>/<r>.git/info/lfs/objects/batch` | 転送の相談（上限 1000 件・本文 1 MiB まで） | download＝読める人・upload＝書ける人 |
| PUT | `/<p>/<r>.git/info/lfs/objects/<oid>?size=N` | 1 件の受信（ストリーム） | 書ける人 |
| GET | `/<p>/<r>.git/info/lfs/objects/<oid>` | 1 件の送信（ストリーム） | 読める人 |
| POST | `/<p>/<r>.git/info/lfs/verify` | 受信後の確認（`{"oid","size"}`） | 書ける人 |

応答の型は `application/vnd.git-lfs+json`。エラーは `{"message": "..."}`。

### Batch の応答

- 全体で `transfer: "basic"`・`hash_algo: "sha256"`。要求の `transfers` が空でなく `basic` を含まなければ 422。`ref` は無視。
- 物ごとの検査（oid＝小文字 16 進 64 桁ちょうど、size＝0 以上の整数で 2^53 以下）に落ちた物は、200 の中で
  `error: {code: 422}`。`hash_algo` が sha256 でなければ物ごとに 409。
- **download**: 置いてあれば `actions.download.href`、無ければ `error: {code: 404}`。
- **upload**: 既に同じ oid・同じ大きさがあれば `actions` を付けない（クライアントは飛ばす）。無ければ
  `actions.upload.href`（`…/objects/<oid>?size=<N>`）と `actions.verify.href`。1 件の上限を超える物と、合計の上限を超える物は
  `error: {code: 422}`。
- **href は絶対 URL**。スキームは、ukihashi など信頼するプロキシが `X-Forwarded-Proto: https` を付けたときだけ https
  （セッション Cookie の `Secure` 判定と同じ `request_is_https`）、それ以外は http。ホストは `X-Forwarded-Host`
  （信頼するプロキシのときだけ）か `Host`。文字を英数字・`.`・`-`・`:`・`[`・`]` に限り、外れたら 400。
  http の href を返すと、ukihashi の背後で PUT が 301 に当たって失敗する（試験 `lfs_proxy_check.py` で https を確認）。
- actions に `header` は付けない。クライアントは同じホストの href に、git に渡した認証（URL の `user:token@`・credential helper）を
  そのまま使う（本物の git-lfs 3.7.0 で確認: URL に鍵を入れた場合と、credential helper の `store` を使い URL に鍵が無い場合の両方。
  後者では最初の batch／GET が認証なしで出て 401 を受け、鍵つきで再試行されるのをサーバーのログで確認した。20 MB の PUT でも成功）。
  `authenticated` は付けない（batch.md の原文は、省略すると「クライアントがその URL の認証情報を探す」とする。`true` にした場合の挙動は未確認）。

## 3. 認証・権限

git の HTTP と**同じ関数**（`git_http::authorize`）を通す。

- HTTP Basic の `ログインID:APIトークン`（またはパスワード）。失敗回数のレート制限（15 分に 20 回）も共通。セッション Cookie は受け付けない。
- 非メンバーは 404（プロジェクトの存在を隠す・サーバーログに理由）。viewer は読み取りだけ（upload は 403）。
- 読み取り専用スコープのトークンは download だけ（upload の batch・PUT・verify は 403）。
- CI ランナーのトークン（Bearer）は、git の upload-pack と同じく **download だけ**（LFS 付きリポジトリを CI が clone すると batch と GET が来る）。upload は 403。
- 401 には `LFS-Authenticate: Basic realm="Okuninushi"`（と `WWW-Authenticate`）を付ける。
- 認証の失敗・権限の拒否の応答文は、git 側の文を `{"message"}` に包み直したもの。

## 4. 保存

```
<lfs_dir>/<リポジトリID>/objects/<oid[0..2]>/<oid[2..4]>/<oid>     本体（拡張子なし）
<lfs_dir>/<リポジトリID>/tmp/<oid>.<乱数>.part                      受信中
```

- **リポジトリごとに分ける**（GitHub と同じ）。ほかのリポジトリで置いた物は、oid を知っていても取れない
  （他リポジトリの GET は 404・試験あり）。リポジトリを別プロジェクトへ移しても id は変わらないので、実体はそのまま使える。
- `lfs_dir` は設定で変える（`OKUNINUSHI_LFS_DIR`・既定 `<OKUNINUSHI_DATA_DIR>/lfs`）。置き場を data の外に出した場合、
  `okuninushi backup` の対象に入らないので別に控える。
- 受け取り方: tmp に流しながら sha256 と byte 数を計算し、**oid と一致し、予告された大きさと一致したときだけ** rename で本名にする。
  tmp は同じファイルシステムの中（rename が原子的）。失敗したとき（不一致・上限・切断・I/O エラー）は tmp を残さない。
  既に本名があれば tmp を捨てて成功にする（同じ oid＝同じ内容。並行した二重 PUT でも壊れない）。
- 受信の検査の順: 認証 → oid の形 → `?size=` と Content-Length の一致 → 1 件の上限 → 残り容量 → （本体を流しながら）上限・残り容量・sha256・大きさ。
  本体を読む前に弾ける物は読まずに答える。小さい本体（1 MiB 以下）は、答える前に読み捨てる
  （ストリームの経路は応答のあと接続を閉じる。読まずに閉じると相手に RST が行き、クライアントが状態コードを受け取れない）。
- 受信の応答: 200（空）／422（sha・大きさの不一致）／413（上限超過）／507（容量超過）／400（切断・不正な本体）／500（ディスクの異常）。

## 5. 上限と容量

| 設定（環境変数） | 既定 | 意味 |
|---|---|---|
| `OKUNINUSHI_LFS_MAX_OBJECT_BYTES` | 268435456（256 MiB） | 1 ファイルの上限。**ukihashi の `--max-body-mb`（既定 512）を超えない値にする**（docs/reverse-proxy.md） |
| `OKUNINUSHI_LFS_MAX_REPO_BYTES` | 4294967296（4 GiB） | 1 リポジトリの合計の上限。0 で無制限 |
| `OKUNINUSHI_LFS_DIR` | `<data>/lfs` | 置き場 |

- 合計は**実際に受けた byte**で数える（申告ではない）。batch は「すでに入っている byte ＋ 今回新しく置く物の申告の合計」が上限を
  超える物を 422 にして早めに知らせる。PUT でも、実際の byte で残り容量を超えれば 507。同じ oid が既にあれば数えない。
- 並行した upload どうしは、容量の確認が厳密に直列ではない（同時に残りぎりぎりを狙うと、上限を少し超えうる）。個人〜小規模の運用では許容する。
  厳密にするなら予約の仕組みが要る（今回は入れない）。
- **集計の方法と時間の見込み**: 使用量は、プロセスの起動後にそのリポジトリへ最初に upload が来たときに 1 回だけ
  `objects/` の下を歩いて足し、以後はメモリの数値を upload の成功ごとに増やす（再起動・別プロセスでは歩き直し）。
  歩くのは `spawn_blocking` の中なので、ほかのリクエストは止まらない（その upload の batch／PUT は走査の間だけ待つ）。
  時間は**推測（Pi では未計測）**: 1 ファイルあたりの stat をローカル SSD で 10〜50 µs、NAS／SD カードで 0.2〜1 ms と見ると、
  1 万ファイルで 0.1〜10 秒、10 万ファイルで 1〜100 秒。1 ファイルが 1 MiB 以上の運用なら 10 万ファイル＝100 GiB 超で、
  既定の 4 GiB の上限では到達しない。上限を大きく増やす運用や、数十万ファイルになったら、使用量をディスクへ小さなファイル
  （`<repo>/usage`）に書いておく形か、DB の表に移すこと（将来の選択肢・今回は作らない）。
- 走査は tmp を数えない。

## 6. ukihashi（リバースプロキシ）を通るとき

- ukihashi は本体を全部メモリに載せずに流す（Content-Length はそのまま・chunked はフレームごと）。LFS の PUT／GET もその経路で、
  3 MiB の往復を試験で確認した（`lfs_proxy_check.py`）。
- 大きさの上限: ukihashi は `Content-Length` が `--max-body-mb`（既定 512）を超える要求を 413 で断る。chunked の本体には掛からない
  （本体側が `OKUNINUSHI_LFS_MAX_OBJECT_BYTES` で止める）。そのため 1 ファイルの既定は 256 MiB に決めた。
  本体の上限を 512 MiB 以上に上げるなら、ukihashi の `--max-body-mb` も同じかそれ以上に上げる。
- 時間: 本体を読む側は「無通信 120 秒」で切る（`READ_IDLE_TIMEOUT`）。進んでいる限り長くかかってよい（総時間の上限は無い）。
  遅い回線で 256 MiB を送る場合も、止まらなければ切れない。
- `--rate-per-min`（既定 600・IP ごと）は 1 リクエストを 1 回と数える。LFS は 1 オブジェクトが PUT 1 回＋verify 1 回なので、
  数百ファイルを一度に push すると 429 になりうる（推測: 数百ファイルでの実測はしていない。git-lfs は並行して送り、batch.md は 429 を返してよい応答として挙げている）。多いリポジトリでは `--rate-per-min` を上げる。
- href のスキームとホストは、本体が `OKUNINUSHI_TRUSTED_PROXIES=127.0.0.1` を設定していて、ukihashi の
  `X-Forwarded-Proto`／`X-Forwarded-Host` を信じられるときに正しくなる。設定が無いと href は http になる。

## 7. 片付け（設計だけ・今回は作らない）

参照されなくなった物（どの commit からも指されない oid）と、消されたリポジトリの `<lfs_dir>/<id>/` の扱い。

- **リポジトリの削除**: `db::delete_repository` は DB しか見ない。`<lfs_dir>/<id>/` は残る（容量を食うだけで、見えない・取れない）。
  案: 削除の画面のハンドラから、DB の削除に成功したあと `<lfs_dir>/<id>/` を消す。
- **参照されない oid の GC**: `okuninushi lfs-gc <プロジェクト>/<リポジトリ> [--dry-run] [--older-than 7d]`。リポジトリの全 ref から
  `git rev-list --objects --all` と `git cat-file --batch` で LFS ポインタ（`version https://git-lfs.github.com/spec/v1`・`oid sha256:`）を集め、
  集合に無く、かつ最終更新から指定期間（既定 7 日）過ぎた物を消す。期間を置くのは「upload 済みでまだ push 前」の物を消さないため。
  実行中は upload と競合しうるので、サーバー停止中か、短い排他で行う。PR のフォークの head も参照に含める（`pr_heads`）。
- **古い tmp**: クラッシュで残った `tmp/*.part` は、GC と同じ道具で一定時間（既定 1 日）より古い物を消す。
- **管理画面**: 容量の表示（リポジトリごとの使用量・上限）は、使用量の記録（5 章の将来の選択肢）と一緒に。

## 8. 同種の処理への影響

- **フォーク（`repo_forks`）・フォークからの PR**: 置き場がリポジトリごとなので、フォーク先には実体が無い。フォーク元の LFS ファイルを
  フォーク先で使うには、フォーク先で `git lfs push --all <フォークのremote>` が要る。自動コピーは今回作らない（制限）。
- **CI（hayatama）**: ランナーのトークンで download できる（3 章）。LFS ファイルの取得は、ランナー側の clone に git-lfs が入っているときに働く。
- **バックアップ（`ukemochi.rs`）**: `DIR_COMPONENTS` に `lfs` を足した。既定の置き場なら `okuninushi backup` に入る。復元で戻る。
  `OKUNINUSHI_LFS_DIR` で data の外へ出した置き場は入らない。
- **中間形式への書き出し（`export.rs`）**: リポジトリの git の物だけで、LFS の実体は入らない（今回は対応しない）。
- **リポジトリの移動（`repo_move.rs`）**: id が変わらないので実体はそのまま。旧 URL からの 301／308 の対象は git の経路だけで、LFS の
  経路は 404（クライアントは移動後の URL に remote を直す）。

## 9. 試験

| 試験 | 内容 |
|---|---|
| `lfs.rs` の単体（9 件） | oid・size の検査・JSON の深さ・保存の成功／sha 不一致／大きさ不一致／上限／容量・tmp が残らないこと・走査 |
| `tests/lfs_check.py`（46 件） | Batch の応答・upload→verify→download の一巡・権限（401／404／viewer／読み取り専用トークン／ランナー）・sha 不一致（422・未保存・tmp 無し）・上限（ヘッダだけで 413・chunked の途中超過）・容量（batch と PUT）・再起動後の容量の数え直し・他リポジトリから取れないこと・`backup create`→`restore` したインスタンスから取れること |
| `tests/lfs_git_check.py`（15 件） | 本物の `git lfs`（push・clone・ポインタの確認・SHA-256 の一致・読み取り専用トークン・上限超過の push の失敗・URL に鍵を入れず credential helper で 20 MB の push と clone） |
| `tests/lfs_proxy_check.py`（4 件） | ukihashi 越しの https の href・3 MiB の往復・`--max-body-mb` 超過の 413 |

## 10. 本番（Raspberry Pi）へ入れるとき

この機能は DB を変えない（追加の表・設定の変換は無い）ので、入れ替えは普通のバイナリの更新と同じ。

1. 本体を止めずに新しいソースをビルドする（過去の実績: `cargo build --release --locked --offline -j 2` で約 9〜10 分・止める時間には入らない）。
2. 待ちの CI ジョブが 0 であることを確かめ、`hayatama`・`yatagarasu`・`okuninushi` を止める。
3. 止めたまま `okuninushi backup create` で控えを取る（LFS の実体が増えると控えも大きくなる。Pi の空き容量を先に見る）。
4. 旧 `bin` を退避して新しい `bin` を置き、起動する。`/login` が 200 を返すこと・件数が同じことを確かめる。
5. 環境ファイル（`okuninushi.env`）の変更は**要らない**（既定の置き場は `<data>/lfs`・data の権限 700・所有 okuninushi のまま動く）。
   上限を変えたいときだけ `OKUNINUSHI_LFS_MAX_OBJECT_BYTES`・`OKUNINUSHI_LFS_MAX_REPO_BYTES` を足す。ukihashi を使うなら
   `OKUNINUSHI_TRUSTED_PROXIES=127.0.0.1` と、`--max-body-mb` が 1 ファイルの上限以上であることを確かめる（6 章）。
6. 確かめ: 試験用のリポジトリで `git lfs track`・push・clone（数 MB）。

止まる時間の見込み: 過去の入れ替え記録（v2.24〜v2.29・SETUP.md）では、本体の停止から `/login` が 200 に戻るまで **42〜43 秒**
（3 つのユニットが戻るまで 45〜46 秒）。同じ手順なので同程度の見込み（推測: この変更で起動時間は変わらない。LFS の走査は起動時に行わず、
最初の upload まで遅らせている）。止めずに下見する手順（写しの DB で別ポートに立てて `/login` を確かめる）も使える。
戻し方は旧 `bin` を戻すだけ（データは変わらない。`<data>/lfs` に入った実体は旧版からは見えないだけで残る）。

## 11. 未確認・既知の制限

- Pi（本番の環境・実際の NAS の速度）での実測は無い。5 章の時間は推測。
- ブラウザの画面（リポジトリの画面に LFS ファイルをどう見せるか）は未対応。ツリーにはポインタが見える。
- 100 MiB を超える実ファイルの往復は試験していない（試験は数 MiB まで）。
- Windows では開いているファイルへの rename が失敗しうるため、rename の失敗時に本名が既にあれば成功とみなす実装にした（Linux では起きない）。
