# offsave-server

最終更新: v0.3.23

Offsave のサーバー。方針（ルール）の配布、利用の集計、友達への通知を行う。制限の強制は、デバイスの中で行う。アプリの説明は [Offsave](https://github.com/3pino/offsave)。

ライブラリのみ。pino-works-server が `/offsave` の下に載せる。待ち受け・データの場所・開発モード・自動更新は、ホストの設定（[README](../../README.md)）。データは `<データ>/offsave/`（`offsave.db`）。

## 友達への通知

イベント（一時解除・連絡なし・監視が外れた など）は、接続中のデバイスの WebSocket と、友達のデバイスの Pinohub（push）の両方に送る。push の形は [pinohub の README](../pinohub/README.md#offsave-のメッセージ)。

## デバイスの名前

デバイスの名前は tailnet の名前です。アプリが `PUT /api/devices/{id}/name` で送ります（本人のデバイスのみ）。記録の文の中の名前も変わります。

## 複数のデバイス

利用の記録はデバイスごとに保存し、利用時間と制限は利用者ごとに合計します。

- 状態（`/api/users/{id}/status`）と、履歴（`/api/users/{id}/usage`）の各区切りには、利用の合計 `total_seconds` と、非表示のアプリを除いた `visible_total_seconds` があります。サイトは数えません。別のアプリを同時に使った時間は 1 回と数えます
- 方針の `others`（他のデバイスの今日の利用区間）は、有効なルールの対象のみです
- `limit_reached` の報告の `key` が同じものは、利用者ごとに 1 回のみ通知します。サーバーを再起動した直後は、もう一度通知することがあります

## 電源オフ

デバイスの状態 `off`（電源オフ）。通知はしない。`src/power.rs`。

| デバイスが送るもの | いつ | サーバーがすること |
|---|---|---|
| `{"type":"bye","reason":"shutdown"}` | 電源を切る・再起動するとき | `off` にする（「連絡なし」の見張りの対象外） |
| ハートビートの `off_at`・`uptime_ms` | 起動したあと | 「連絡なし」を通知していたら「電源オフでした」を送る。電源オフの前に連絡が途切れていなければ、元の「連絡なし」の記録は消す |

電源オフはデバイスの自己申告。電源オフの期間に、そのデバイスの利用の記録があれば「電源オフの間に使用の記録があります」を通知する。電源を切ってから、Offsave を動かさずに使う場合は見分けられない（「電源オフ」のまま）。

## 全員で 1 つの設定

次の 2 つは、ユーザーごとではなく、サーバーの全員で 1 つ。誰でも変えられる。

| 設定 | 読む | 変える | 変えたとき |
|---|---|---|---|
| 監視を一時停止するアプリ（`android:…` のみ、20 件まで） | `GET /api/pause-apps` | `POST /api/pause-apps` `{"add":[…],"remove":[…]}` | 全員に通知（`rule_changed`）し、全員のデバイスに方針を送り直す |
| 非表示のアプリ（「今日の利用」で初めは隠す） | `GET /api/hidden` | `POST /api/hidden` `{"add":[…],"remove":[…]}` | 通知しない（表示のみの設定） |

どちらも、各ユーザーの状態（`UserStatus` の `pause_apps`・`hidden`）とデバイスの方針（`Policy.pause_apps`）にも入る。

### 他のアプリから読む（Widfull など）

`GET /api/shared-settings` が、全員で 1 つの設定をまとめて返す。認証は他の API と同じ（Tailscale の whois）。CORS はアプリの Tauri の画面（`tauri://localhost`・`http://tauri.localhost`。開発モード時は `http://localhost:5183` も）のみを許可し、許可外の `Origin` を持つ要求は `403` で拒否する。

```json
{ "pause_apps": ["android:jp.ne.paypay.android.app"], "hidden": ["android:com.example"] }
```

項目は足すことはあっても、名前や意味は変えない（読む側は、知らない項目を無視する）。変わったことを知りたいときは、`GET /api/events` の `rule_changed` か、もう一度読む。

## Pinohub 経由のやり取り

デバイスの Pinohub がサーバーにつながっているときは、アプリは自分の WebSocket（`/api/ws/device`）を開かずに、同じメッセージを Pinohub の `up` で送れる（`src/up.rs`）。デバイスを起こす接続が 1 本で済む。

- `up` の `data`: `{"token":"<デバイスのトークン>","msg":<DeviceMsg>}`。認証は WebSocket と同じ（Pinohub の接続の Tailscale のユーザーと、デバイスのトークン）
- 返事（`ServerMsg`）は、Pinohub の push で、送ってきたデバイスのみに届く（3 分保持）
- `data` に `ref`（数か文字列）を付けると、その返事に同じ `ref` が付く。ルールの変更で送る方針には付かないので、アプリは、`ref` の合う方針で、送った利用区間が届いたと分かる
- 友達がルールを変えたときの方針も、最後の 10 分に `up` を送ってきたデバイスへ push で送る（WebSocket でつながっているデバイスには、WebSocket で）
- 友達のイベントは push で全デバイスに届くので、ハートビートの追いつき（`last_event_id`）は使わない
- 生存の確認（`OFFSAVE_SUSPECT_AFTER_SECS`）は、どちらの経路のハートビートも同じに数える

## 環境変数（Offsave のみのもの）

| 環境変数 | 既定値 | 内容 |
|---|---|---|
| `OFFSAVE_DEFAULT_TZ` | `Asia/Tokyo` | 新しいユーザーのタイムゾーン |
| `OFFSAVE_SUSPECT_AFTER_SECS` | `600` | ハートビートがこの秒数途絶えたら、友達に「連絡なし」を通知する |
| `OFFSAVE_PROTECTION_GRACE_SECS` | `15` | 監視（Accessibility・デバイス管理者）が外れてから、この秒数のあいだに戻れば、通知しない（アプリの更新で一瞬外れるため） |

## バックアップ

ホストの自動更新で入れ替える直前に、DB を `<データ>/offsave/backup/offsave-<時刻>.db` に写す（VACUUM INTO）。新しい 5 個のみ残す。

## 注意

- 認証は Tailscale の whois（接続元の IP からユーザーを見分ける）。`PINO_DEV` は本番で使わない。
- 管理者は、全員のデータを見られ、DB も書き換えられる。相互監視の前提で、管理者を信頼する運用。
