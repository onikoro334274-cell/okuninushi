# 更新手順（オオクニヌシ／SSH で到達できる運用ホスト）

対象：SSH で入れるホストの設置ディレクトリ（既定 `/srv/okuninushi`・ポート8090）。
更新は **`update.sh` の1コマンド** で行う。手作業のデータ変換は不要（互換方針は末尾）。

## 手順

```bash
cd <リポジトリのチェックアウト>
export OKUNINUSHI_UPDATE_HOST=<user>@<host>      # 必須
# 任意: OKUNINUSHI_UPDATE_APP（既定 /srv/okuninushi）・OKUNINUSHI_UPDATE_BIND（既定 0.0.0.0:8090）
#       OKUNINUSHI_UPDATE_SSH_KEY（既定 ~/.ssh/id_ed25519）
./update.sh            # 通常更新（全テスト＋ビルド込み）
./update.sh --skip-tests   # テストを省略（緊急時のみ）
```

スクリプトが自動で行うこと：

1. **回帰テスト**：`tests/run_all.sh`（全17スイート）。1件でも失敗したらそこで中止し、
   サーバーには一切触れない。
2. **ビルド**：ワークスペース＋ mikazuchi を release ビルド。
3. **アップロード**：バイナリ6本（okuninushi / omoikane-cli / ukihashi / mikazuchi /
   mikazuchi-import / mikazuchi-dumpimport）を `bin/<name>.new` として、locales
   （ja.yml / en.yml）と MD5SUMS をボックスの `upload/` へ転送し、md5 で検証する。
   **locales はバイナリと必ず同期する**（過去のデプロイで得た教訓）。
4. **件数記録**：差し替え前の全テーブル行数を記録する。
5. **停止**：サーバーを停止する。
6. **データバックアップ**：`data/` を `backups/data-<版>-<日時>.tar` に保存（最新5件保持）。
7. **差し替え**：旧バイナリを `bin/<name>.prev` に退避してから新バイナリを配置し、
   locales も差し替える（旧 locales は `locales.prev/`）。
8. **起動＋スモーク確認**：`/login` と `/` の応答、**全テーブル行数が差し替え前と一致**
   することを確認する。

> **注意（themes の同期）**：`update.sh` は themes を同期しない
> （同期するのはバイナリと locales のみ）。同梱テーマの名前が変わる版では、
> サイト設定の `theme` の値は自動で読み替えられるが、テーマフォルダーは
> 自動では置き換わらないため、更新時に `themes/` を手作業で同期すること。
> 同期しないと旧名のフォルダーが残り、新名のテーマが実機に届かない。

## 所要時間

- 通常更新（テスト込み）：約10分（テスト約5分＋ビルド・転送・再起動約4分）。
- `--skip-tests`：約4分。サーバーの停止時間は1分未満。

## ロールバック

- **自動**：手順5以降で失敗したら、スクリプトが自動で旧バイナリ（`.prev`）・旧 locales・
  データバックアップを復元して旧版を再起動し、異常終了する。
- **手動**（更新後に問題が見つかった場合）：ボックス上で以下を実行する。

```bash
cd /srv/okuninushi
pkill -f 'bin/okuninushi serve'; sleep 2
for b in okuninushi omoikane-cli ukihashi mikazuchi mikazuchi-import mikazuchi-dumpimport; do
  mv bin/$b.prev bin/$b
done
rm -rf locales && mv locales.prev locales
# データも戻す場合のみ（通常は不要。形式互換のため新版のデータも旧版で読める）:
#   rm -rf data && tar -xf backups/data-<版>-<日時>.tar
OKUNINUSHI_BIND=0.0.0.0:8090 \
OKUNINUSHI_DATA_DIR=/srv/okuninushi/data \
OKUNINUSHI_LOCALES_DIR=/srv/okuninushi/locales \
OKUNINUSHI_PLUGINS_DIR=/srv/okuninushi/plugins \
OKUNINUSHI_THEMES_DIR=/srv/okuninushi/themes \
nohup ./bin/okuninushi serve >> okuninushi.log 2>&1 &
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8090/login   # 200 を確認
```

## 互換方針（更新で守ること）

- DB形式・バックアップ形式・設定・環境変数（`OKUNINUSHI_*` / `OMOIKANE_*`）は、現行形式の
  範囲で後方互換を維持する。新版は現行形式の既存データをそのまま読む。改名前に由来する
  旧形式の読み替え（旧マジック・旧DBファイル名・旧CI設定名・旧環境変数・旧バックアップ
  形式）は v2.25 で外したため、旧形式のままのデータは現行版では読めない（残っている場合は、
  外す前の版で一度開いて移行しておくこと）。
- 形式変更が必要な変更は、既存の現行形式データを無変換で読める形（追加型の変更）で
  入れる。無変換で読めない変更は、その項目を実施せず別途判断する。
- 版番号は `DESIGN.md` の版と `CHANGELOG.md` の先頭エントリを必ず揃える。
