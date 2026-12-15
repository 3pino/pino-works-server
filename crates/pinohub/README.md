# pinohub-server

[pinohub](https://github.com/3pino/pinohub) のサーバー側。2 つの役目を持つ。

- **通知の配達（push）**: 各デバイスの pinohub が WebSocket を 1 本つなぐ。ほかのアプリ（disnans など）は、同じプロセスの中から `Pinohub::send` でメッセージを渡す。pinohub がデバイスで宛先のアプリに渡す（Google の FCM の代わり）
- **クリップボードとファイルの共有**: サーバーの利用者どうしで、テキスト・画像・ファイルを送る。履歴はどのデバイスでも同じ。30 日で消す

ライブラリだけ。pino-works-server が `/pinohub` の下に載せる。データは `<データ>/pinohub/`（`pinohub.db` と `clips/`）。

## API

利用者は、ほかのアプリと同じく、接続元の Tailscale のログイン名で決まる（Tailscale Serve 経由なら、Serve のヘッダー）。

| パス | 内容 |
| --- | --- |
| `GET /api/ws` | デバイスの WebSocket（下の「やり取り」） |
| `GET /api/me` | 自分と、自分のデバイスの一覧 |
| `GET /api/users` | ほかの利用者（クリップの宛先にできる人）。`/pinohub` に一度でも来た人 |
| `POST /api/test` | 自分のデバイスに、試しのメッセージを送る |
| `POST /api/clips?kind=&to=&name=&mime=&device=` | クリップを送る。本文がその中身。`kind` は `text`・`image`・`file`。`to` はログイン名をカンマで区切る（空なら自分のデバイスだけ）。サイズの制限は無い |
| `GET /api/clips?before=&limit=` | 履歴（自分が送った・受け取ったもの。新しい順） |
| `GET /api/clips/{id}`・`GET /api/clips/{id}/data` | 1 件の情報・中身 |
| `DELETE /api/clips/{id}` | 全員の履歴から消す（送った人だけ） |

## やり取り（WebSocket）

```text
デバイス -> {"type":"hello","device":"<ID>","name":"Pixel 9a","platform":"android"}
サーバー -> {"type":"ready","login":"alice@github","name":"alice","up":true}
サーバー -> {"type":"msg","seq":12,"app":"disnans","data":{...},"at":1765400000000}
デバイス -> {"type":"ack","seq":12}
デバイス -> {"type":"up","app":"offsave","data":{...}}
```

- デバイスの ID は、デバイスの pinohub が作る乱数（16〜64 文字の `A-Za-z0-9_-`）。ほかの利用者の ID は使えない
- メッセージは、期限まで DB に置く（送る側が決める。最長 30 日）。つなぎ直したデバイスには、最後に `ack` した番号より後を、古い順に送る
- 新しいデバイスには、それより前のメッセージを送らない
- pinohub が入ったデバイスが 1 台も無い利用者へのメッセージは、置かない（`Pinohub::send` が `None` を返す。アプリは自分の配達を使う）
- クリップは `app: "pinohub"` のメッセージで知らせる: `{"type":"clip","clip":{...}}`・`{"type":"clip_deleted","id":"..."}`。4 KB までのテキストは、メッセージに中身も入る
- サーバーは 1 分ごとに ping を送り、3 分なにも来なければ切る
- `up` は、デバイスのアプリからサーバーのアプリへのメッセージ（pinohub が中継する）。サーバーのアプリが `Pinohub::on_up` で受け口を登録する。返事は、送ってきたデバイスだけに、ふつうのメッセージ（`msg`）として届く。受け口の無いアプリの `up` は捨てる。`ready` の `up: true` は、このサーバーが `up` を受けること（古いサーバーは読まずに捨てるので、pinohub はアプリに「使えない」と答える）

## Disnans のメッセージ

`app: "disnans"` の `data`。disnans は、これまでの WebSocket にも同じ通知を流す（古いアプリが残っている間）。アプリは `message_id` で重複を見分ける。

| `type` | 中身 | 保持 |
| --- | --- | --- |
| `notify` | `user_id`・`title`・`body`・`message_id`（サンプルは null）・`sample` | メンション・返信は 1 時間、全体向けの投稿は 10 分、サンプルは 1 分 |
| `read` | `user_id`・`last_read_id`（既読の位置が進んだ。表示中の通知を消す） | 1 日 |

`user_id` は disnans のユーザー ID（アプリがアカウントごとに既読の位置を持つため）。サンプルの通知は、ユーザーのすべてのデバイスに送る。

## Offsave のメッセージ

`app: "offsave"` の `data`。offsave は、デバイスの WebSocket（`/offsave/api/ws/device`）にも同じイベントを流す（移行の間）。アプリは、イベントの `id` で重複を見分ける。

| `type` | 中身 | 保持 |
| --- | --- | --- |
| `event` | `event`（WebSocket の `ServerMsg::Event` と同じ形: `id`・`user`・`kind`・`message`・`at` など） | 1 日 |
| `policy`・`error` | `up` の返事と、友達がルールを変えたときの方針（WebSocket の `ServerMsg` と同じ形）。`up` を送ってきたデバイスだけ | 3 分 |

宛先は、イベントの本人の友達だけ（本人には送らない。アプリが自分のことは通知しないため）。

offsave のアプリは、自分の WebSocket の代わりに、同じメッセージ（`DeviceMsg`: ハートビート・利用の区間など）を `up` で送れる。`data` は `{"token":"<デバイスのトークン>","msg":{"type":"heartbeat",...}}`（[offsave の README](../offsave/README.md#pinohub-経由のやり取り)）。
