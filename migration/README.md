# 移行ツール（取得側スクリプト）

GitLab / Redmine から Okuninushi へ移行するための取得スクリプト群です。
使い方はプロジェクトの **docs/migration.md** を参照してください。

| ファイル | 役割 |
|---|---|
| `fetch_gitlab.py` | GitLab REST API v4 → 中間形式（プロジェクト・メンバー・issues・MR・Wiki・git ミラー） |
| `fetch_redmine.py` | Redmine REST API → 中間形式（プロジェクト・メンバー・issues＋履歴・工数・Wiki 全版） |
| `fetch_redmine_kb.py` | redmine_knowledgebase プラグインのテーブルを DB ダンプ／CSV から抽出 → `kb.json` |
| `fetch_redmine_wt.py` | redmine_work_time プラグインの補助テーブルを DB ダンプ／CSV から保全 → `work_time.json` |
| `fetch_svn.py` | Subversion リポジトリを `git svn clone` で変換 → bare ミラー＋プロジェクト（空フォルダは .gitkeep 移行用コミットで保持。要 git-svn / subversion） |
| `dumpparse.py` | pg_dump／mysqldump／CSV のテーブル読み取りライブラリ |
| `fetch_common.py` | 取得スクリプト共通の補助（HTTP・日時・git ミラー） |
| `mapping.default.json` | 取り込み時の既定マッピング（`mikazuchi-import --mapping` で上書き可） |
| `tests/` | 記録済みフィクスチャによる取得側テスト（`tests/run_migration_tests.sh` で一括実行） |

取り込みは `mikazuchi` クレートの `mikazuchi-import` が行います。
認証情報は環境変数（`GITLAB_TOKEN` / `REDMINE_API_KEY`）からのみ読み、
中間形式やログには残しません。
