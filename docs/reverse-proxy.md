# リバースプロキシ（公開運用時）— ukihashi の設定方法

> 命名について：**ukihashi** は、天と地をつなぐ橋「天浮橋（Ame-no-Ukihashi）」の短縮形です（命名体系は DESIGN.md 10節）。

Okuninushi 本体は平文 HTTP で待ち受ける前提です。インターネットに公開する場合は
自作リバースプロキシ **ukihashi** を前段に置き、

- HTTPS（TLS）の終端を ukihashi で行う
- ukihashi 側でもレート制限をかける。本体側の試行レート制限も、okuninushi に
  `OKUNINUSHI_TRUSTED_PROXIES=127.0.0.1` を設定すれば `X-Forwarded-For` の末尾
  （＝実際の接続元）で数えるためプロキシ配下でも実IP単位で効く
  （docs/security.md §5 R-1。設定しない場合は本体側の制限は全利用者で
  共有され、ukihashi 側が主防御になる）
- 本体は `OKUNINUSHI_BIND=127.0.0.1:3000` のようにローカルホストだけに bind する

ことを守ってください。閉じたネットワーク（Tailscale 内など）だけで使う場合は
ukihashi は不要です。

TLS の暗号処理自体は rustls に任せています（自前実装はしません）。
証明書は PEM ファイルを指定する形式で、Let's Encrypt で取得した
`fullchain.pem` / `privkey.pem` がそのまま使えます。

## 起動方法

```bash
cargo build --release   # ワークスペースルートで

./target/release/ukihashi \
  --listen 0.0.0.0:443 \
  --cert /etc/letsencrypt/live/git.example.com/fullchain.pem \
  --key  /etc/letsencrypt/live/git.example.com/privkey.pem \
  --backend 127.0.0.1:3000 \
  --http-listen 0.0.0.0:80
```

## オプション

| オプション | 必須 | 既定値 | 説明 |
|---|---|---|---|
| `--listen` | ○ | — | HTTPS の待ち受けアドレス（例：`0.0.0.0:443`） |
| `--cert` | ○ | — | 証明書チェーンの PEM ファイル |
| `--key` | ○ | — | 秘密鍵の PEM ファイル |
| `--backend` | ○ | — | 既定の転送先（例：`127.0.0.1:3000`） |
| `--route` | | — | 振り分けルール `host[/prefix]=addr`。複数指定可。ホストが一致し、パスの前方一致が最長のルールが優先。マッチしなければ `--backend` に転送 |
| `--http-listen` | | なし | 指定すると平文 HTTP を待ち受け、全リクエストを HTTPS へ 301 リダイレクトする |
| `--rate-per-min` | | 600 | IP 単位の1分あたりリクエスト上限。超過すると 429 を返す（`0` で無効） |
| `--max-body-mb` | | 512 | Content-Length がこの値を超えるリクエストは 413 で拒否（git push の大きなボディを通すための上限） |

## Git LFS を通すとき（未リリース）

LFS の PUT／GET（本体のストリーム）も、ふつうのリクエストとして全体をメモリに載せずに中継されます。次の関係に注意してください
（設計は [docs/lfs-design.md](lfs-design.md) 5・6 章）。

- **1 ファイルの上限**：`--max-body-mb`（既定 512）は `Content-Length` がそれを超える要求を 413 で断ります。
  Okuninushi 本体の LFS の 1 ファイルの上限（`OKUNINUSHI_LFS_MAX_OBJECT_BYTES`・既定 256 MiB）は、これを**超えない値**にします
  （既定は 256 MiB ≤ 512 MiB）。本体の上限を上げるなら `--max-body-mb` も同じかそれ以上に上げてください。
  chunked の本体には ukihashi の上限は掛からず、本体側の上限が止めます。
- **レート制限**：`--rate-per-min`（既定 600・IP ごと）は 1 リクエストを 1 回と数えます。LFS は 1 ファイルあたり PUT と verify の 2 回なので、
  数百ファイルを一度に push するリポジトリでは 429 になりえます。そのときは `--rate-per-min` を上げます（git-lfs は失敗を再試行します）。
- **時間**：本体を読むときは「無通信 120 秒」で切れます（総時間の上限はありません）。遅い回線でも、データが流れ続けていれば切れません。
- **href**：batch の応答の href は `scheme://host/...` の絶対 URL です。https にするには、本体に `OKUNINUSHI_TRUSTED_PROXIES=127.0.0.1`
  を設定してください（ukihashi が付ける `X-Forwarded-Proto: https`・`X-Forwarded-Host` を信じます）。無いと http の href が返り、
  クライアントの PUT が 301 に当たって失敗します。

## 振り分けの例

```bash
./target/release/ukihashi \
  --listen 0.0.0.0:443 \
  --cert /path/to/fullchain.pem \
  --key  /path/to/privkey.pem \
  --backend 127.0.0.1:3000 \
  --route git.example.com=127.0.0.1:3000 \
  --route git.example.com/api=127.0.0.1:4000 \
  --route blog.example.com=127.0.0.1:8080
```

## ukihashi が行うこと

- **TLS終端**：rustls で TLS を終端し、平文 HTTP でバックエンドへ中継する
- **転送ヘッダ**：`X-Forwarded-For`（既存値があれば末尾に追加）、
  `X-Forwarded-Proto: https`、`X-Forwarded-Host` を付与する。
  hop-by-hop ヘッダ（Connection、Transfer-Encoding 等）は転送しない
- **レート制限**：送信元 IP ごとに固定ウィンドウ（1分）で数え、上限超過は
  `429 Too Many Requests`（`Retry-After: 60` つき）
- **セキュリティヘッダ**：バックエンドの応答に不足していれば
  `Strict-Transport-Security: max-age=31536000`、
  `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、
  `Referrer-Policy: same-origin` を補う（本体も同等のヘッダを出すため、
  通常は重複しないよう不足分だけ付与する）
- **ストリーミング中継**：リクエスト／レスポンスのボディは全体をメモリに
  載せず、Content-Length はそのまま、chunked はフレーム単位で中継する。
  バックエンド応答に長さ情報がない場合は chunked に変換して返す
- **502**：バックエンドに接続できない場合は `502 Bad Gateway` を返す
- **アクセスログ**：標準出力に `送信元IP "メソッド パス" ステータス 転送バイト数`
  を1リクエスト1行で出す

## 注意

- Basic 認証の資格情報は平文に近い形で流れるため、HTTPS 化は必須です。
- バックエンドへの接続はリクエストごとに張り直します（keep-alive の
  プーリングはしません）。個人〜小規模運用の前提です。
- 証明書の自動取得・更新は ukihashi の範囲外です。Let's Encrypt を使う場合は
  certbot 等で PEM を取得し、更新後に ukihashi を再起動してください。
- 長期運用ではアクセスログのローテーションと、データディレクトリ
  （`okuninushi.db` と `repos/`）の日次バックアップを別途設定してください。
