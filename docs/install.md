# インストーラー手順書（install.sh）

Okuninushi を Debian 系・systemd の機械へ導入・更新・削除するための
手順書。実施は `install.sh`（リポジトリ root）1 本に集約してある。
この文書は、人が読む説明であると同時に、AI エージェントがそのまま
読んで実行できる手順書として書く。コマンドはすべてコピーして
そのまま使える形にする（`<...>` の部分だけ環境に合わせて置き換える）。

`update.sh` は、SSH 経由でアプリディレクトリ内のバイナリを差し替える従来配置（systemd を使わず直接起動する形）専用の更新スクリプトとして別に残してある。
install.sh で導入した配置（systemd）では使わず、こちらを使うこと。

## 1. 前提

- OS: Debian 系（Debian / Raspberry Pi OS / Ubuntu）。systemd。
- CPU: aarch64 / x86_64。
- root（sudo）で実行する。
- 必要なコマンド: bash、systemctl、systemd-analyze、useradd、
  curl、tar、python3（ランナー／AI ワーカー用）、git。
- 配布バイナリを使うのが基本（版ごとの aarch64 / x86_64 バイナリを
  展開したディレクトリを `--source-dir` で指す）。ソースから
  ビルドするのは `--build` を付けたときだけ。

## 2. 導入（install）

```bash
sudo ./install.sh install \
  --source-dir <配布物を展開したディレクトリ> \
  --allow-cidr 192.168.1.0/24 \
  --runner-projects <プロジェクトキー> \
  --yes
```

配布ディレクトリの形（リポジトリのチェックアウトでもよい。その場合は
`target/release/` と `mikazuchi/target/release/` のバイナリが使われる）:

```text
<source-dir>/
  bin/  okuninushi omoikane-cli mikazuchi mikazuchi-import mikazuchi-dumpimport
  locales/  themes/  plugins/
  hayatama/runner.py
  yatagarasu/worker.py  yatagarasu/executors.py
```

主なオプション（`./install.sh install --help` が全文）:

| オプション | 既定 | 意味 |
|---|---|---|
| `--root DIR` | `/srv/okuninushi` | 置き場の root |
| `--port N` / `--bind HOST` | 3300 / 0.0.0.0 | 本体の待ち受け |
| `--admin-user NAME` | admin | 最初の管理者 |
| `--admin-password PW` | 乱数生成 | 最初の管理者のパスワード（指定可） |
| `--runner-projects K1,K2` | 聞く | ランナーの対象プロジェクト |
| `--ai-user NAME` / `--ai-project KEY` | aibot / なし | AI アカウントと所属プロジェクト |
| `--no-ci` / `--no-ai` | — | ランナー／AI ワーカーを入れない |
| `--with-ssh-git` | — | Git over SSH の設定も入れる（§5） |
| `--ssh-git-port N` | — | Tailscale SSH 併用時の追加ポート（§5） |
| `--allow-cidr CIDR` | — | ufw で LAN から許可する CIDR（繰り返し可） |
| `--backup-mode stop\|hot` | stop | 毎日のバックアップ方式（§4） |
| `--dry-run` | — | 差分だけ出して何も変えない |
| `--yes` | — | 確認を省略する |
| `--print-commands` | — | 人が手で打てる最小手順を出して終わる |

実行すると次が行われる。

1. 変更の一覧（計画）を表示し、確認する（`--yes` で省略）。
2. 専用ユーザー `okuninushi` / `hayatama` / `yatagarasu`
   （system・nologin）を作る。
3. 置き場を作る（§3 の権限）。
4. バイナリ 5 本（okuninushi / omoikane-cli / mikazuchi 3 本）と
   locales・**themes**・plugins、runner.py、worker.py を配置する。
5. 環境ファイル `okuninushi.env`（600、`OKUNINUSHI_ALLOW_REGISTRATION=0`
   を含む）を置く。初回だけ管理者作成用の
   `OKUNINUSHI_ADMIN_USER` / `OKUNINUSHI_ADMIN_PASSWORD` を含める。
   あわせて、機械のタイムゾーン（`timedatectl`、無ければ
   `/etc/localtime` のリンク先）を `OKUNINUSHI_TIMEZONE` の初期値
   として書く（妥当な文字種でない値は書かない）。これはサイト
   既定タイムゾーンの初期値にすぎず、後から管理画面
   `/admin/site` のサイト設定で変更できる（サイト設定が優先
   される）。再インストール・更新で環境ファイルを作り直すとき
   も、既存ファイルに `OKUNINUSHI_TIMEZONE` があればその値を
   引き継ぎ、機械の値で戻すことはしない。
6. systemd ユニット 3 本＋バックアップ timer を置く
   （置く前に `systemd-analyze verify`、`systemctl enable` まで）。
7. ufw がある場合のみ、アプリのポートを `--allow-cidr` の LAN と
   `tailscale0` からだけ許可する。既存の規則は変えない。
   追加した規則は状態ファイルに記録され、uninstall でそれだけ消す。
8. 本体を起動し、最初の管理者を作る。続けて本体を止め、
   ランナー登録（`okuninushi create-runner`）と AI アカウント作成
   （`okuninushi create-ai-user --project ...`）を行う。
   トークンは画面・ログに出さず、ランナーは token_file
   （`<root>/hayatama/token.txt`、600）、AI は worker の設定
   （`<root>/yatagarasu/config.json`、600）にだけ書く。
9. 環境ファイルから `ADMIN_*` を外して本体を再起動し、
   ランナー・AI ワーカー・バックアップ timer を起動する。
10. スモーク結果を表で出す（§6）。最初の管理者のパスワードは
    `<root>/initial-admin-password.txt`（600）にだけある。
    値は画面・ログに出ない。1 回読んだら消すこと。

### ランナーの対象プロジェクト

導入時に必ず聞かれる。空で答えると警告が出て、そのランナーは
**全プロジェクト**のジョブを取りうる（別の機械のランナーと
取り合う）。プロジェクトがまだ無い新規導入では、プロジェクトを
作ったあとに管理画面 `/admin/runners` で対象を設定するか、
サーバー側で `okuninushi create-runner` をやり直すこと。
インストーラーは指定されたキーのプロジェクトが無い場合、
警告して対象なしで登録する（導入自体は止めない）。

同じ機械にランナーを置く場合の警告も導入時に出る。ランナーは
任意のコードを実行するため、本体と分けるのは専用ユーザーと
data の 700 だけである。

### AI ワーカーの初期設定

導入直後の worker 設定は executor が `demo`、targets が空。
実作業をさせる前に `<root>/yatagarasu/config.json` の
`executor` と `targets`（プロジェクトとリポジトリ）を編集し、
`systemctl restart yatagarasu.service` すること。
`--ai-project` を付けなかった場合、AI アカウントはどの
プロジェクトのメンバーでもなく、API は存在秘匿のため 404 を
返す。メンバー追加は
`okuninushi add-project-member <AIユーザー> <プロジェクトキー>`。

### ソースからビルドする（--build）

```bash
sudo ./install.sh install --build --source-dir <チェックアウト>
```

- `cargo build --release --locked`（本体ワークスペース＋mikazuchi）を
  `systemd-run --scope` で包み、`MemoryMax`（既定 2G）/
  `CPUQuota`（既定 80%）/ `Nice`（既定 10）で制限する
  （`--build-memory-max` 等で変更可）。同居サービスを守るため。
- **target/ は使い回す**。`cargo clean` はしないこと。
  Cargo.lock が同じなら依存の組み直しは起きず、ビルドは短い。
  逆に、target/ を消すと小さい機械では 10 分級の全ビルドになる。
- Rust は rustup（minimal）で入れる。導入先ユーザーのホームに
  入れるのが基本で、インストーラーは既存の cargo を使うだけ。

## 3. 置き場と権限

```text
<root>/                      711  root
  app/bin/                   バイナリ 5 本＋バックアップ実行スクリプト
  app/locales/ app/themes/ app/plugins/
  data/                      700  okuninushi（DB・リポジトリ）
  backups/                   700  okuninushi
  tmp/                       700  okuninushi
  hayatama/                  ランナー（runner.py / runner.json / token.txt は 600）
  yatagarasu/                AI ワーカー（config.json は 600）
  okuninushi.env             600
  initial-admin-password.txt 600（初回のみ・読んだら消す）
  install-backup/<日時>/     700（置き換えた既存ファイルの控え）
  installer-state/           700（update / uninstall が読む設定と ufw 記録）
```

data が 700 でないと、ランナーのユーザーから DB が読めてしまう。
インストーラーは導入・更新のたびに 700 を確認し、
スモークでも「ランナーのユーザーから DB が読めないこと」を確かめる。

systemd ユニット（3 本とも `Restart=on-failure`、
`NoNewPrivileges=true`、`PrivateTmp=true`、
`RequiresMountsFor=<root>`）:

| ユニット | User | 起動 |
|---|---|---|
| okuninushi.service | okuninushi | `app/bin/okuninushi serve`（EnvironmentFile=okuninushi.env） |
| hayatama.service | hayatama | `python3 hayatama/runner.py hayatama/runner.json`（After=okuninushi.service） |
| yatagarasu.service | yatagarasu | `python3 yatagarasu/worker.py --config yatagarasu/config.json`（After=okuninushi.service） |

## 4. バックアップ timer

毎日 `03:30`（`--backup-time` で変更可）に
`okuninushi-backup.timer` が `okuninushi backup create` を実行し、
最新 `--backup-generations` 世代（既定 7）を残す。

- `--backup-mode stop`（既定）: 本体を止めてから backup し、必ず
  再起動する。稼働中の DB の写しは「熱い」ため、整合を取るなら
  こちら（停止は数秒）。
- `--backup-mode hot`: 止めずに `--allow-running` で backup する。

## 5. Git over SSH（--with-ssh-git）

付けたときだけ次を入れる。data を 700 のままにできる設計:

1. `git` ユーザー（権限なし・シェル `/bin/sh`・home は root 所有）。
2. root 所有の固定入口 `/usr/local/bin/okuninushi-ssh-shell`。
   sshd の強制コマンドは `sudo -u okuninushi <入口>` で、本体は
   この入口からしか呼ばれない。sudoers は
   `/etc/sudoers.d/okuninushi-git` に 1 行
   （`git ALL=(okuninushi) NOPASSWD: <入口>`）＋
   `SSH_ORIGINAL_COMMAND` の env_keep と `!use_pty` の Defaults。
3. `AuthorizedKeysCommand` 用の
   `/usr/local/bin/okuninushi-authorized-keys`（本体の
   `ssh-authorized-keys` を呼び、出てくる `command=` を上の入口に
   書き換える）。実行ユーザーは `AuthorizedKeysCommandUser` で
   okuninushi を指定する（data を読めるのは本体ユーザーだけ）。
4. `/etc/ssh/sshd_config.d/okuninushi.conf` の `Match User git` 節
   （`AuthorizedKeysCommand`・`AuthorizedKeysCommandUser`・
   `PasswordAuthentication no`・`PubkeyAuthentication yes`・
   `AuthorizedKeysFile none`・`PermitTTY no`・`DisableForwarding yes`）。
5. 検査: sudoers は置く前に `visudo -c -f`、sshd は置いた後に
   `sshd -t`。通らなければ置いた物をすべて外して中止する。
   反映は `systemctl reload ssh` のみ（restart はしない）。
   既存の `Port` や認証設定は書き換えない。

### Tailscale SSH との併用

Tailscale SSH が有効な機械では、Tailscale のアドレスの 22 番は
Tailscale SSH が受け、通常の sshd に Git over SSH は届かない。
インストーラーは `tailscale status --json` の `RunSSH` を見て
検出し、警告したうえで別ポートの追加を提案する:

```bash
sudo ./install.sh install --with-ssh-git --ssh-git-port 2223
```

追加時は `/etc/ssh/sshd_config.d/00-okuninushi-ports.conf` に
`Port 22` と `Port 2223` の両方を書く。**元の 22 を消すと管理用
ログインを失うため、必ず残す**。ufw がある場合、追加ポートも
LAN CIDR と tailscale0 からだけ許可する。利用者は
`git clone ssh://git@<ホスト>:2223/<プロジェクト>/<リポジトリ>.git`
のようにポートを指定する。

## 6. スモーク（導入・更新の最後に自動）

| 確認 | 内容 |
|---|---|
| /login が 200 | `curl http://127.0.0.1:<port>/login` |
| ユニット active | okuninushi / hayatama / yatagarasu |
| data が 700 | stat で確認 |
| DB が読めない | `runuser -u hayatama -- test -r data/okuninushi.db` が失敗すること |

## 7. 更新（update）

```bash
sudo ./install.sh update --source-dir <新しい配布物> --yes
```

update.sh の更新手順を、systemd・パス・
ユニット名・ポートをインストーラーの状態ファイル
（`<root>/installer-state/state.env`）と引数から読む形に一般化
したもの:

1. 全テーブルの件数を控える。
2. 待ちジョブが 0 か確認する（`GET /api/v1/ci/pending`。
   ランナートークンで照会。0 でなければ中止。`--force` で続行）。
3. ユニットを止める（停止時間を最後に表示する）。
4. data を `backups/data-update-<日時>.tar` にバックアップする。
5. バイナリを `.prev` に退避して差し替え、locales と **themes**
   も `.prev` を取って同期する（themes を同期し忘れると、改名した
   テーマ等が実機に届かない）。同梱テーマの名前が変わる版では、
   サイト設定の `theme` の値は自動で読み替えられるが、それだけでは
   テーマフォルダー自体は置き換わらないため、この同期が別途必要になる。
6. data の権限が 700 であることを確認し、違えば 700 に戻す。
7. 起動し、スモーク＋件数比較。前の表が消えた・件数が変わった
   （schema_meta と新規テーブルは除く）場合は失敗として戻す。
8. 失敗したら `.prev` に戻して再起動する。件数不一致のときは
   data のバックアップも復元する。

## 8. 削除（uninstall）

```bash
sudo ./install.sh uninstall            # データは残る
sudo ./install.sh uninstall --purge-data --remove-users
sudo ./install.sh uninstall --dry-run  # 何を消すかだけ見る
```

- 止めて無効化し、ユニット・sshd の drop-in・sudoers・入口
  スクリプト・インストーラーが追加した ufw 規則を消す。
- アプリ本体（app/・hayatama/・yatagarasu/・環境ファイル・状態）は消す。
- **データとバックアップは既定で残す**。`--purge-data` のときだけ、
  件数と容量を表示し確認したうえで消す。
- 専用ユーザーは `--remove-users` のときだけ消す（git も含む）。

## 9. 冪等・控え・失敗時

- 何度流しても同じ結果になる。ファイルは中身・モードを比べ、
  同じなら `unchanged` と出して触らない。違う既存ファイルは
  `<root>/install-backup/<日時>/`（700）に控えを取ってから置き換える。
- `--dry-run` は差分（テキストは unified diff）を出して何も変えない。
- root で走る物のため、対話では最初に計画を出して確認する。
  自動化で止められる場合に備え、`--print-commands` で人が手で
  打てる最小手順を出せる（§2 の実施内容と等価）。

## 10. Windows のランナー

別の機械の Windows にランナーだけを置く場合は
`hayatama/install-runner.ps1` を使う。1 本で「入れて動く」形に
なっている。

> **未検証の明記**: このスクリプトは PowerShell の無い環境で
> 書かれ、静的な精査（構文パーサーでの検証・runner.py との
> 設定キー照合・DryRun の計画表示の確認）までは済んでいるが、
> **Windows 実機ではまだ実行検証していない**。窓が出ないこと
> （`wscript.exe` / `run-hidden.vbs` 経由の起動・
> `CreateNoWindow`・実体の `pythonw.exe` の選択）についても、
> Linux 上の PowerShell パーサーでの構文確認とシム環境での
> `-DryRun` 計画表示の確認までで、**Windows 実機で窓が
> 1 つも出ないことの最終確認は未検証**である。最初の実行は
> テストのつもりで、出力を見ながら行うこと。

### 使い方

```powershell
cd <展開した hayatama ディレクトリ>
.\install-runner.ps1 -ApiBase https://<ホスト> -Projects demo,website -Mode ScheduledTask
```

実行ポリシーで止まる場合は、そのセッションだけ緩める:

```powershell
powershell -ExecutionPolicy Bypass -File .\install-runner.ps1 -ApiBase https://<ホスト> -Projects demo,website -Mode ScheduledTask
```

主なパラメータ:

| パラメータ | 既定 | 意味 |
|---|---|---|
| `-ApiBase` | （必須・無ければ聞く） | Okuninushi の URL |
| `-Projects` | （必須） | 対象プロジェクトのキー（カンマ区切り）。空だと警告して止まる |
| `-Mode` | （無ければ聞く） | 常駐の形。`Service` / `ScheduledTask` / `Manual` の 3 択（下記） |
| `-InstallDir` | `%ProgramData%\okuninushi\hayatama` | 置き場。C ドライブを避けたい場合は変更する |
| `-TokenFile` | `<InstallDir>\token.txt` | トークンファイルの場所 |
| `-RunnerName` | コンピュータ名 | 管理画面に出るランナー名 |
| `-Shell` | pwsh（無ければ powershell） | CI ジョブを実行するシェル |
| `-PassEnv` | `PYTHONUTF8`, `TMP`, `TEMP`, `PATH` | ジョブへ引き継ぐ環境変数名（いずれも値全体を引き継ぐ。PATH も全体をそのまま引き継ぐ） |
| `-DryRun` | — | 何も変えず、やることだけ出す |
| `-Uninstall` | — | 入れた物を外す（下記） |
| `-RegisterTask` / `-Manual` | — | 旧スイッチ。`-Mode ScheduledTask` / `-Mode Manual` と等価 |

実行すると次が行われる。

1. Python（3.10 以上。runner.py が使う型注釈の記法に必要）と
   git の有無を確認する。Python が無ければ入れ方
   （python.org または `winget install Python.Python.3.12`）を
   案内して止まる。同梱はしない。
2. トークンを token_file 方式で置く。既存のファイルがあれば
   そのまま使い、無ければ 1 回だけ隠し入力で受け取って書く。
   ファイルは icacls で現在の利用者だけが読める権限にし、
   トークンの値は画面・ログ・runner.json のどこにも出ない
   （runner.json の `token` は常に null）。
3. `runner.json` を書く。`shell` は pwsh（無ければ
   powershell）、`prelude` に UTF-8 設定と
   `$ErrorActionPreference = 'Stop'`、`pass_env` に上の既定を
   設定する。キーは runner.py の実装と一致している。
   PATH の扱いは引き継ぎ方式で統一されている：runner.py は
   ジョブの基本環境に PATH を含め、ランナーを起動した環境の
   PATH 全体をそのままジョブへ引き継ぐ。`pass_env` に PATH を
   挙げた場合も、引き継がれるのは PATH の値全体であり、
   追加分だけを引き継ぐ方式ではない（他の `pass_env` 変数も
   同様に値全体を引き継ぐ）。
4. 待ちジョブを確認する（`GET /api/v1/ci/pending`、
   ランナートークンで照会）。トークンファイルが既にある場合は
   導入前にも確認し、起動前にも確認する。0 でなければ警告する
   （止めはしない）。生成される start-runner.ps1 も起動のたびに
   同じ確認をする。
5. 接続を 1 回確かめる（`POST /api/v1/ci/runners/heartbeat`）。
   401 が返ればトークン違いとして警告し、ランナーは起動しない。
   成功するとサーバー側で「最後に見た時刻」（last_seen_at）が
   更新されるので、表示された時刻が管理画面 `/admin/runners` に
   出ることを目で確認すること（この時刻を読み戻す API は無い
   ため、確認は heartbeat の成功＋管理画面の目視で行う）。
6. 選んだ常駐の形で起動する（Manual の場合は起動しない）。

### 対象プロジェクトの導線

対象プロジェクトは必須で、空なら警告して止まる（対象が無い
ランナーは全プロジェクトのジョブを取りうるため）。
ただし**制限そのものはサーバー側の保持**であり、正は管理画面
`/admin/runners` のランナー登録にある「対象プロジェクト」設定
である。インストーラーからサーバー側の登録を変更する API は
無いので、登録時（または登録の編集時）に `/admin/runners` で
同じリストを設定すること。インストーラーは指定されたリストを
`<InstallDir>\runner-scope.txt` に控えとして残し、画面でも
この導線を案内する。

### 常駐の形（3 択）

| 形 | 実装 | 制約 |
|---|---|---|
| `Service` | Windows サービス。外部のサービス化ツールには頼らず、インストーラーが小さな C# のサービスホストを生成し、Windows 付属の .NET Framework コンパイラ（csc.exe）でビルドして登録する。ホストは runner.py を窓なしの子プロセスとして起動し、PID を runner.pid に記録し、停止時にそのプロセス木だけを `taskkill /T` で止める | 管理者権限が必要。csc.exe が無い機械では使えない（その場合は他の 2 択を案内して止まる）。サービスは LocalSystem で動くため、トークンファイルの ACL には SYSTEM の読み取りも追加される（他の 2 択では現在の利用者のみ）。サービスの環境はシステムのものになる |
| `ScheduledTask` | ログオン時のタスクスケジューラ。窓を出さない起動は `wscript.exe` で `run-hidden.vbs` を呼び、`WScript.Shell` の `Run`（ウィンドウスタイル 0）経由で start-runner.ps1 を実行する形に統一し、タスク自体も非表示設定。`-WindowStyle Hidden` には頼らない | ログオン中だけ動く（ログオフすると止まる） |
| `Manual` | 常駐しない。start-runner.ps1 / stop-runner.ps1 / run-hidden.vbs だけを置く。窓なし起動は ScheduledTask と同じ `wscript.exe` / `run-hidden.vbs` 経路（`run-hidden.vbs` のダブルクリックでも同じ） | CI を走らせる間だけ手で起動する。他プロジェクトのジョブを取りたくない運用はこちら |

窓を出さないための扱いは共通で、`-WindowStyle Hidden` には
頼らない（既定の端末が Windows Terminal の環境では、それでも
窓が出る場合があるため）。手動起動とタスクスケジューラは
どちらも `wscript.exe` → `run-hidden.vbs`
（`WScript.Shell` の `Run`、ウィンドウスタイル 0）→
start-runner.ps1 という 1 本の経路で起動する。ランナー本体は
窓なしインタプリタとして実体の `pythonw.exe`（拡張子が
`.exe` のもの）だけを採用して立ち上げる。pyenv の shim の
ような `pythonw.bat` は `cmd.exe` 経由で窓が出うるため採用
しない。実体の `pythonw.exe` が無い場合は、start-runner.ps1
（サービス形ではサービスホスト）が
`ProcessStartInfo` の `CreateNoWindow = true`
（`CREATE_NO_WINDOW`）で起動する。サービスホストの
`CreateNoWindow` は従来どおりである。起動したプロセスの
PID を runner.pid に記録する。停止は
stop-runner.ps1 が PID を読み、コマンドラインが runner.py で
あることを確かめてから、そのプロセス木だけを `taskkill /T /F`
で止める（他の Python プロセスは巻き込まない）。サービス形の
停止は `Stop-Service -Name OkuninushiHayatamaRunner`。
なお、Windows 実機で窓が 1 つも出ないことの最終確認は
未検証である（上の「未検証の明記」を参照）。

### 削除（uninstall）

```powershell
.\install-runner.ps1 -Uninstall
# または導入先に置かれる uninstall-runner.ps1
```

サービス・タスクスケジューラ・記録済みプロセスを止めて外し、
置いたファイルと作業ディレクトリを消す。トークンファイルは
残すか消すかを聞く（`-DeleteTokenFile` / `-KeepTokenFile` で
事前に決めることもできる）。サーバー側のランナー登録は残る
ので、不要なら `/admin/runners` で削除すること。

### 冪等と DryRun

- 2 回流しても同じ結果になる（既存のトークンファイルは保持し、
  設定ファイルは同じ内容で書き直され、タスク／サービスは
  同じ定義で登録し直される）。
- `-DryRun` はファイル・サービス・タスクを一切変えず、
  runner.json の内容を含む計画だけを出す。接続の確かめ
  （heartbeat）はサーバー側の時刻を更新するので DryRun では
  行わない。

## 11. テスト（systemd の無い環境での検証）

`tests/installer_check.py` が、systemctl / useradd / ufw / sshd /
visudo / curl / tailscale 等を PATH スタブにしたサンドボックスで
次を自動確認する（`tests/run_all.sh` に登録済み）:

- `--dry-run` が何も変えないこと
- サンドボックスへの install が完走し、2 回目で差分が出ないこと
- `--with-ssh-git` の検証失敗（sshd -t が落ちる）で置いた物が
  外れて中止すること
- update で差し替えと `.prev` 退避が行われること
- uninstall で入れた物が戻り、データが残ること
- `--print-commands` が手順を出すこと
