# offsave-server

offsave のサーバー。方針（ルール）の配布、利用の集計、友達への通知を行う。制限の強制は、デバイスの中で行う。アプリの説明は [offsave](https://github.com/3pino/offsave)。

ライブラリだけ。pino-works-server が `/offsave` の下に載せる。待ち受け・データの場所・開発モード・自動更新は、ホストの設定（[README](../../README.md)）。データは `<データ>/offsave/`（`offsave.db`）。

## 友達への通知

イベント（一時解除・連絡の途絶え・監視が外れた など）は、接続中のデバイスの WebSocket と、友達のデバイスの pinohub（push）の両方に送る。push の形は [pinohub の README](../pinohub/README.md#offsave-のメッセージ)。

## pinohub 経由のやり取り

デバイスの pinohub がサーバーにつながっているときは、アプリは自分の WebSocket（`/api/ws/device`）を開かずに、同じメッセージを pinohub の `up` で送れる（`src/up.rs`）。デバイスを起こす接続が 1 本で済む。

- `up` の `data`: `{"token":"<デバイスのトークン>","msg":<DeviceMsg>}`。認証は WebSocket と同じ（pinohub の接続の Tailscale のユーザーと、デバイスのトークン）
- 返事（`ServerMsg`）は、pinohub の push で、送ってきたデバイスだけに届く（3 分保持）
- `data` に `ref`（数か文字列）を付けると、その返事に同じ `ref` が付く。ルールの変更で送る方針には付かないので、アプリは、`ref` の合う方針で、送った利用区間が届いたと分かる
- 友達がルールを変えたときの方針も、最後の 10 分に `up` を送ってきたデバイスへ push で送る（WebSocket でつながっているデバイスには、WebSocket で）
- 友達のイベントは push で全デバイスに届くので、ハートビートの追いつき（`last_event_id`）は使わない
- 生存の確認（`OFFSAVE_SUSPECT_AFTER_SECS`）は、どちらの経路のハートビートも同じに数える

## 環境変数（offsave だけのもの）

| 環境変数 | 既定値 | 内容 |
|---|---|---|
| `OFFSAVE_DEFAULT_TZ` | `Asia/Tokyo` | 新しいユーザーのタイムゾーン |
| `OFFSAVE_SUSPECT_AFTER_SECS` | `600` | ハートビートがこの秒数途絶えたら、友達に「連絡が途絶えた」と通知する |
| `OFFSAVE_PROTECTION_GRACE_SECS` | `15` | 監視（Accessibility・デバイス管理者）が外れてから、この秒数のあいだに戻れば、通知しない（アプリの更新で一瞬外れるため） |

## バックアップ

ホストの自動更新で入れ替える直前に、DB を `<データ>/offsave/backup/offsave-<時刻>.db` に写す（VACUUM INTO）。新しい 5 個だけ残す。

## 注意

- 認証は Tailscale の whois（接続元の IP からユーザーを見分ける）。`PINO_DEV` は本番で使わない。
- 管理者は、全員のデータを見られ、DB も書き換えられる。相互監視の前提で、管理者を信頼する運用。
