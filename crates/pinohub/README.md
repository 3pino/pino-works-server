# pinohub-server

最終更新: v0.3.22

[Pinohub](https://github.com/3pino/pinohub) のサーバー側。4 つの役目を持つ。

- **通知の配達（push）**: 各デバイスの Pinohub が WebSocket を 1 本つなぐ。他のアプリ（Disnans など）は、同じプロセスの中から `Pinohub::send` でメッセージを渡す。Pinohub がデバイスで宛先のアプリに渡す（Google の FCM の代わり）
- **クリップボードとファイルの共有**: サーバーの利用者どうしで、テキスト・画像・ファイルを送る。履歴はどのデバイスでも同じ。30 日で消す
- **診断ログの受け取り**: アプリが送るレポートを保存する。見られるのは送った本人のみ。30 日で削除する（下の「診断ログ（レポート）」）
- **ジャンプのインデックス**: ネットワークの場所の名前の一覧を、アプリの検索に渡す（下の「ジャンプのインデックス」）

ライブラリのみ。pino-works-server が `/pinohub` の下に載せる。データは `<データ>/pinohub/`（`pinohub.db`・`clips/`・`reports/`・`indexes/`）。

## API

利用者は、他のアプリと同じく、接続元の Tailscale のログイン名で決まる（Tailscale Serve 経由なら、Serve のヘッダー）。

| パス | 内容 |
| --- | --- |
| `GET /api/ws` | デバイスの WebSocket（下の「やり取り」） |
| `GET /api/me` | 自分と、自分のデバイスの一覧。`reports: true` は、レポートを受け付けること |
| `GET /api/users` | 他の利用者（クリップの宛先にできる人）。`/pinohub` に一度でも来た人 |
| `POST /api/test` | 自分のデバイスに、試しのメッセージを送る |
| `POST /api/clips?kind=&to=&name=&mime=&device=` | クリップを送る。本文がその中身。`kind` は `text`・`image`・`file`。`to` はログイン名をカンマで区切る（空なら自分のデバイスのみ）。サイズの制限は無い |
| `GET /api/clips?before=&limit=` | 履歴（自分が送った・受け取ったもの。新しい順） |
| `GET /api/clips/{id}`・`GET /api/clips/{id}/data` | 1 件の情報・中身（中身は `Range` で一部を読める） |
| `DELETE /api/clips/{id}` | 全員の履歴から消す（送った人のみ） |
| `/api/reports` | 診断ログ（下） |
| `/api/share-index`・`/api/indexes` | ジャンプのインデックス（下） |

## 診断ログ（レポート）

見る・削除できるのは、送った本人（同じ Tailscale のユーザー）のみ。他の人の ID には、存在しない ID と同じ応答を返す。管理者が全件を見る機能は無い。

対応の有無は、`GET /api/me` の `reports: true` で判断する（古いサーバーには項目が無く、`/api/reports` は 404）。

`/api` は CORS と `Origin` を持つブラウザからの要求をすべて拒否する。アプリは画面の JavaScript ではなく、ネイティブのコードか CLI から呼ぶ。

| パス | 内容 | 成功 |
| --- | --- | --- |
| `POST /api/reports` | 1 件を保存する（下の JSON。`Content-Type: application/json`） | `201` `{"id","created_at","expires_at"}` |
| `GET /api/reports?app=&limit=` | 自分のレポートの一覧（新しい順。本文なし）。`limit` は既定 50、1〜200 に丸める | `200` 配列 |
| `GET /api/reports/{id}` | 1 件の情報と本文 | `200` 一覧の 1 件に `text` を足した形 |
| `GET /api/reports/{id}/raw` | 本文のみ（`text/plain; charset=utf-8`、`attachment; filename="report-<id>.txt"`、`nosniff`） | `200` |
| `DELETE /api/reports/{id}` | 削除する | `204` |

送る JSON（これ以外の項目は無視する）:

```json
{
  "schema": 1,
  "app": "disnans",
  "version": "v0.2.98-beta.3",
  "platform": "android",
  "os": "Android 16 (API 36) / Pixel 9",
  "summary": "通知が表示されない",
  "device": "Pixel 9",
  "text": "===== app =====\n..."
}
```

| 項目 | 必須 | 形式 |
| --- | --- | --- |
| `schema` | はい | `1` |
| `app` | はい | 英小文字で始まる、英小文字・数字・`-` の 32 文字まで |
| `platform` | はい | `app` と同じ形式 |
| `version` | はい | 英数字と `.`・`_`・`+`・`-` の 1〜64 文字 |
| `os` | はい | 1〜128 文字。改行などの制御文字は不可 |
| `summary` | いいえ（既定は空） | 200 文字まで。制御文字は不可 |
| `device` | いいえ | 1〜64 文字。制御文字は不可 |
| `text` | はい | 空でない UTF-8。2 MiB まで |

一覧の 1 件は `{"id","app","version","platform","os","device","summary","size","created_at","expires_at"}`。時刻は Unix のミリ秒、`size` は本文のバイト数。`device` は、送られていないときは項目が無い。

サーバーは本文の秘密情報を除去しない。アプリが除去してから送る。本文はサーバーのログに出さない。

### 保存の上限と期間

- 30 日（クリップと同じ）。期限を過ぎたものは表示せず、1 時間ごとの掃除で削除する
- 1 人あたり 200 件（一覧の `limit` の最大と同じで、1 回で全件を取得できる）と、本文の合計 100 MiB（2 MiB のレポートで 50 件）。超えたら古いものから削除する

### エラー

本文は、他の API と同じ `{"code","message"}`。

| 状態 | `code` | 場合 |
| --- | --- | --- |
| `400` | `bad_request` | 項目の形式か長さ、JSON、クエリが正しくない |
| `400` | `unsupported_schema` | `schema` が `1` ではない |
| `401` | `unauthorized` | Tailscale のユーザーを特定できない |
| `404` | `not_found` | 存在しない・期限切れ・他の人のレポート |
| `408` | `timeout` | 要求の本文を 180 秒以内に受け取れない |
| `413` | `too_large` | 本文が 2 MiB を超える（要求全体は約 12 MiB まで） |
| `415` | `unsupported_media_type` | `Content-Type` が `application/json` ではない |
| `429` | `busy` | 同時に受け付けるのは 4 件まで（全員の合計）。少し待ってから送り直す。何も保存しない |
| `500` | `internal` | 保存や読み出しの失敗。レポートは保存されない |

前の版のサーバーに戻すときは、[サーバーの README の「前の版に戻す」](../../README.md#前の版に戻す) に従う。

## ジャンプのインデックス

一覧の本文は、相対パスを 1 行に 1 つ並べた UTF-8 を gzip にしたもの（`application/gzip`）。フォルダは末尾が `/`。

### Pinohub Share

`GET /api/share-index` は、共有の中の名前を返す。`ETag` があり、`If-None-Match` が同じなら `304`。共有が無いサーバーは `404`、共有に接続できない間は `503`。

- 出さないもの: `.` で始まる名前、隠し属性の項目、リンク、SMB で別の名前になる文字（`\ : * ? " < > |` と制御文字）を含む名前、UTF-8 でない名前
- 要求されたときに作成して保持する。次の要求でフォルダの更新日時を確認し、変わっていれば作成し直す。隠し属性の変更は更新日時に出ないため、作成から 5 分たった一覧も作成し直す

### 他の場所

デバイスが作成した一覧を、利用者ごとに保管する。サーバーは中を見ない。`{key}` は、デバイスが接続先から作る SHA-256（英小文字の 16 進数 64 文字）。大きさの制限は無い。バックアップしない。

| パス | 内容 |
| --- | --- |
| `GET /api/indexes` | 自分の一覧（`{"key","etag","age_ms"}` の配列） |
| `PUT /api/indexes/{key}?age_ms=` | 保存する。`age_ms` は、一覧の作成を始めてからの時間。後から作成を始めたものがある場合は保存せず、`{"stored":false}` |
| `GET /api/indexes/{key}` | 本文。`ETag` と、作成を始めてからの時間（`pinohub-index-age-ms`）。`If-None-Match` が同じなら `304` |
| `DELETE /api/indexes/{key}` | 削除する（`204`）。削除より前に作成を始めた一覧は、後から届いても保存しない |

## やり取り（WebSocket）

```text
デバイス -> {"type":"hello","device":"<ID>","name":"Pixel 9a","platform":"android","os":"Android 16","apps":{"pinohub":"0.3.24"}}
サーバー -> {"type":"ready","login":"alice@github","name":"alice","up":true,"peer":true}
サーバー -> {"type":"msg","seq":12,"app":"disnans","data":{...},"at":1765400000000}
デバイス -> {"type":"ack","seq":12}
デバイス -> {"type":"up","app":"offsave","data":{...}}
デバイス -> {"type":"peer","to":"<ID>","data":{...}}
サーバー -> {"type":"peer","from":"<ID>","name":"Laptop","data":{...}}   （宛先のデバイスに）
サーバー -> {"type":"peer_gone","to":"<ID>"}
サーバー -> {"type":"error","message":"...","to":"<ID>"}   （`peer` が大きすぎる）
```

- デバイスの ID は、デバイスの Pinohub が作る乱数（16〜64 文字の `A-Za-z0-9_-`）。他の利用者の ID は使えない
- `os` は OS の名前と版、`apps` はインストールされている 3pino Works のアプリと版。デバイスごとに最後の値を保存し、`pino-works-server devices` で表示する。版が変わったデバイスは接続し直して送る。どちらも省略できる（古い Pinohub は送らないので、前の値を削除する）
- メッセージは、期限まで DB に置く（送る側が決める。最長 30 日）。つなぎ直したデバイスには、最後に `ack` した番号より後を、古い順に送る
- 新しいデバイスには、それより前のメッセージを送らない
- Pinohub が入ったデバイスが 1 台も無い利用者へのメッセージは、置かない（`Pinohub::send` が `None` を返す。アプリは自分の配達を使う）
- クリップは `app: "pinohub"` のメッセージで知らせる: `{"type":"clip","clip":{...}}`・`{"type":"clip_deleted","id":"..."}`。4 KB までのテキストは、メッセージに中身も入る
- サーバーは 1 分ごとに ping を送り、3 分なにも来なければ切る
- `peer` は、同じ利用者のデバイス同士の合図（マウスとキーボードの共有の許可と状態）。保存せず、宛先が接続中のときにのみ渡す。`from` と `name` はサーバーが付ける。宛先が、接続していない・無い・他の利用者のもの・自分・読まずにためている（64 件まで）場合は、どれも `peer_gone`。tag 付きのデバイス（ログイン名 `tagged-devices`）同士は渡さない。`data` は 16 KiB まで（超えると `to` の付いた `error`）。デバイスの一覧と接続中かどうかは `GET /api/me`。`ready` の `peer: true` は、このサーバーが `peer` を受けること
- デバイスから送る 1 つのメッセージは 1 MiB まで（超えると接続を切る）
- `up` は、デバイスのアプリからサーバーのアプリへのメッセージ（Pinohub が中継する）。サーバーのアプリが `Pinohub::on_up` でハンドラーを登録する。返事は、送ってきたデバイスのみに、通常のメッセージ（`msg`）として届く。ハンドラーの無いアプリの `up` は捨てる。`ready` の `up: true` は、このサーバーが `up` を受けること（古いサーバーは読まずに捨てるので、Pinohub はアプリに「使えない」と答える）

## Disnans のメッセージ

`app: "disnans"` の `data`。Disnans は、これまでの WebSocket にも同じ通知を流す（古いアプリが残っている間）。アプリは `message_id` で重複を見分ける。

| `type` | 中身 | 保持 |
| --- | --- | --- |
| `notify` | `user_id`・`title`・`body`・`message_id`（サンプルは null）・`sample` | メンション・返信は 1 時間、全体向けの投稿は 10 分、サンプルは 1 分 |
| `read` | `user_id`・`last_read_id`（既読の位置が進んだ。表示中の通知を消す） | 1 日 |

`user_id` は Disnans のユーザー ID（アプリがアカウントごとに既読の位置を持つため）。サンプルの通知は、ユーザーのすべてのデバイスに送る。

## Offsave のメッセージ

`app: "offsave"` の `data`。Offsave は、デバイスの WebSocket（`/offsave/api/ws/device`）にも同じイベントを流す（移行の間）。アプリは、イベントの `id` で重複を見分ける。

| `type` | 中身 | 保持 |
| --- | --- | --- |
| `event` | `event`（WebSocket の `ServerMsg::Event` と同じ形: `id`・`user`・`kind`・`message`・`at` など） | 1 日 |
| `policy`・`error` | `up` の返事と、友達がルールを変えたときの方針（WebSocket の `ServerMsg` と同じ形）。`up` を送ってきたデバイスのみ | 3 分 |

宛先は、イベントの本人の友達のみ（本人には送らない。アプリが自分のことは通知しないため）。

Offsave のアプリは、自分の WebSocket の代わりに、同じメッセージ（`DeviceMsg`: ハートビート・利用の区間など）を `up` で送れる。`data` は `{"token":"<デバイスのトークン>","msg":{"type":"heartbeat",...}}`（[offsave の README](../offsave/README.md#pinohub-経由のやり取り)）。
