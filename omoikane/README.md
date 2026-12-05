# Omoikane

Okuninushi用の自作データベース。設計は [DESIGN.md](DESIGN.md) を参照。

構成は **ストレージ基盤＋クエリ層＋AI機能**：

- 単一ファイル（`.omoikane`）へのログ構造化ストレージ。すべての変更は CRC32 付きレコードとして追記され、更新は新バージョンの追記、削除は tombstone で表す
- テーブルは型付き列（Int / Float / Text / Bool / Timestamp / Json / Vector(n)）を持ち、各行はそれに加えて JSON 拡張属性（スキーマレスな自由項目）を保持できる
- インデックスはメモリ内（BTreeMap）。起動時にファイル全体を再生して再構築する
- スナップショット／コンパクション：現行データのみを一時ファイルに書き出し、fsync してから原子的に置き換える
- クラッシュ復旧：末尾の破損レコード（CRC不一致・途中切断）を検出し、そこまでを切り捨てて正常レコードを復旧する
- 同時実行：RwLock による単一書き込み＋複数読み取り
- 書き込みは1件ごとに fsync してから確定する（Okuninushi規模では十分な速度で、復旧保証の根拠になる）
- 依存クレートはゼロ（Rust標準ライブラリのみ）。レコード形式も自前のバイナリエンコード
- **クエリ層**：SQLサブセット（SELECT/INSERT/UPDATE/DELETE、WHERE、INNER JOIN、ORDER BY、LIMIT）とJSONクエリAPI、二次インデックス（定義は永続化・内容はメモリ）、外部キーチェック、部分更新（列単位＋attrsマージ）
- **AI機能**：全文検索（日本語向け文字バイグラム方式）、ベクトル検索（コサイン類似度）、変更ジャーナル（全変更を変更前後つきで記録し、`seq` で差分取得）

## ライブラリとしての使い方

```rust
use omoikane::{ColType, Column, Db, Value};

let db = Db::open("app.omoikane")?;
db.create_table("tickets", vec![
    Column::new("title", ColType::Text),
    Column::new("embedding", ColType::Vector(3)),
])?;
let rowid = db.insert("tickets", vec![
    Value::Text("直して".into()),
    Value::Vector(vec![0.1, 0.2, 0.3]),
], "{\"priority\":\"high\"}")?;
let row = db.get("tickets", rowid)?;      // Option<Row>
let all = db.scan("tickets")?;            // Vec<Row>（rowid順）
db.update("tickets", rowid, values, "{}")?; // 全行置換
db.update_partial("tickets", rowid, &Patch::new().set("title", Value::Text("直した".into())))?; // 部分更新
db.delete("tickets", rowid)?;
db.compact()?;

// クエリ層
db.execute_sql("SELECT title FROM tickets WHERE attrs.priority = 'high' ORDER BY rowid")?;
db.query_json(r#"{"table":"tickets","where":{"field":"title","cmp":"like","value":"%直%"}}"#)?;
db.create_index("tickets", "title")?;
db.add_foreign_key("comments", "ticket_id", "tickets", "rowid")?;

// AI機能
let hits = db.full_text_search("tickets", "ログイン画面", Some(10))?;
let near = db.vector_search("tickets", "embedding", &[0.1, 0.2, 0.3], 5)?;
let diff = db.journal_since(last_seen_seq, None); // 変更差分（seq・変更前後つき）
```

- 主キーはテーブルごとの自動採番 `rowid`（u64）。削除＋コンパクション＋再起動を経ても再利用されない
- `Timestamp` は Unix epoch からのマイクロ秒（i64）
- `Value::Null` はどの型の列にも入る
- `update` は行全体の置換、`update_partial`（`Patch`）は列単位の部分更新＋attrsの全体置換／マージ

## CLI

動作確認用の小さなCLI（`omoikane-cli`）が付属する。

```console
$ omoikane-cli demo.omoikane create-table tickets id:int title:text embedding:vector(3) meta:json
$ omoikane-cli demo.omoikane insert tickets int:1 text:hello vec:0.1,0.2,0.3 'json:{"a":1}' --attrs '{"source":"cli"}'
$ omoikane-cli demo.omoikane scan tickets
$ omoikane-cli demo.omoikane query "SELECT title FROM tickets WHERE id >= 1 ORDER BY rowid"
$ omoikane-cli demo.omoikane search tickets hello
$ omoikane-cli demo.omoikane vsearch tickets embedding 0.1,0.2,0.3 5
$ omoikane-cli demo.omoikane create-index tickets title
$ omoikane-cli demo.omoikane patch tickets 1 'title=text:直した' --merge-attrs '{"reviewed":true}'
$ omoikane-cli demo.omoikane journal --since 0
$ omoikane-cli demo.omoikane compact
$ omoikane-cli demo.omoikane backup demo.bak
$ omoikane-cli demo.omoikane restore demo.bak --yes
```

値リテラルは `型:値` 形式（`int:` / `float:` / `text:` / `bool:` / `ts:` / `json:` / `vec:` / `null:`）。

### バックアップ／リストア

DBファイル単体のバックアップと復元もCLIで行う。

- `backup <出力ファイル>`: ソースを一度開いて検証（＝末尾の破損があれば
  通常のオープンと同じく復旧）してから、テンポラリ経由でバイトコピーする。
  完了時にサイズとファイル全体のCRC32を表示する。
- `restore <バックアップファイル> --yes`: `--yes` が無いと実行されない。
  候補ファイルを対象の隣にステージングして全リプレイ検証し、再生の結果
  ファイルが縮んだ場合（末尾破損）は破損として拒否する。検証を通ったら
  現在のDBを `<dbfile>.pre-restore-<unix時刻>` として残し、原子的に
  差し替える。

サイト全体（DB＋Gitリポジトリ＋Wiki添付）のバックアップは、Okuninushi側の
`okuninushi backup` コマンドを使う（プロジェクトの README 参照）。

## 他DBからのインポート（PostgreSQL / MySQL / CSV）

PostgreSQL／MySQL の SQL ダンプ（pg_dump プレーン形式・mysqldump）と
CSV から Omoikane ファイルへ取り込むツール `mikazuchi-dumpimport` が、独立クレート
`mikazuchi` に同梱されている（このクレート自体の外部依存ゼロは維持し、
ツール側の依存も std と omoikane のみ）。

```console
$ mikazuchi-dumpimport pgdump    mydb.sql out.omoikane     # pg_dump（COPYデータ部にも対応）
$ mikazuchi-dumpimport mysqldump mydb.sql out.omoikane     # mysqldump
$ mikazuchi-dumpimport csv people.csv out.omoikane --table people --columns id:int,name:text
```

DBサーバへの直接接続はせず、ダンプを取ってから取り込む運用とする。
型マッピング表・運用上の注意（numeric→Float の精度、主キー／外部キーの
扱い、対応外型の Text 化方針）はプロジェクト側 README の
「他DBからのインポート」節を参照。

## テスト

```console
$ cargo test
```

永続化、更新・削除の再起動後の反映、末尾ゴミ・CRC不一致からのクラッシュ復旧、コンパクション後の整合性、rowid再利用防止、型検証、同時読み書きのスモークテストを含む。
