# disnans-server

最終更新: v0.3.13

Disnans のサーバー（axum + SQLite）。API は Disnans の [API](https://github.com/3pino/disnans/blob/master/docs/api/shared-folder.md) を参照。

ライブラリのみ。pino-works-server が `/disnans` の下に載せる。待ち受け・データの場所・開発モード・自動更新は、ホストの設定（[README](../../README.md)）。
下の URL は、Disnans の中のパス（統合の待ち受けでは `/disnans` を前に付ける。古い待ち受けではそのまま）。

## 環境変数（Disnans のみのもの）

| 変数 | 既定値 | 内容 |
|---|---|---|
| `DISNANS_IMAGE_MAX_EDGE` | `800` | 保存する静止画の長辺の最大ピクセル数（これより大きい画像は縮小する） |
| `DISNANS_BACKUP` | なし | `0` で内蔵のバックアップ（`<データ>/disnans/backup/`）を止める |
| `DISNANS_SHARED_DIR` | なし | [Pinohub Share](../../README.md#pinohub-share) の絶対パス |
| `DISNANS_SHARED_ID` | なし | その直下の `.pino-shared-id` の値。英数字・`-`・`_` で最大128文字 |
| `DISNANS_SHARED_MODE` | なし | `external` で共有フォルダに保存する（[切り替え](../../CONTRIBUTING.md#共有に切り替える)の後に設定する）。`rehearsal`・`write-rehearsal` は[移行の予行](../../CONTRIBUTING.md#disnans-の添付移行を試す) |
| `DISNANS_SMB_GROUP` | なし | Samba が書き込む Unix グループ。`public/` をこのグループに書き込み可にする（Linux のみ） |

`DISNANS_SMB_GROUP` を設定すると、SMB の変更をアプリに知らせ、SMB で削除したファイルをゴミ箱に入れます。次のものはゴミ箱に入りません。

- 上書きされる前の内容（削除してから書き直すアプリでは入ります）
- `~$*`・`*.tmp`・`*.part` の名前のファイル

`DISNANS_SHARED_DIR` と `DISNANS_SHARED_ID` のみを設定すると、保存先を変えずに共有フォルダを確認します。`GET /disnans/api/health` の `shared_storage` と、`GET /api/health` の `storage.disnans_shared` に `ready`・`unavailable`・`not_configured` のいずれかが出ます。

## PDF のサムネイル

PDF の 1 ページ目を、長辺 480px の WebP にする。poppler-utils（`pdftoppm`）が必要（無いと作らない。警告を 1 回出す）。PDF かどうかは拡張子や種類ではなく、中身（先頭 1KB の `%PDF-`）で決める。外のプログラムなので、一回 20 秒で打ち切る。作れなかったときはサムネイル無し（画面が従来の方法に戻る）。

- **添付**: アップロードのときに作り、画像と同じ置き場（`files/<ID>.thumb`・`has_thumb`）へ。`GET /api/files/{id}/thumb`。この機能より前にアップロードされたものは、起動のあとに 1 件ずつ作る。本体の種類・名前は変えない。
- **共有フォルダ**: `GET /api/shared/{パス}?thumb=1` で頼まれたときに作り、`<データ>/thumbs/` に置く。置き場の名前は、場所と更新日時・大きさで決まる（ファイルが変わると名前も変わり、古い版は消す）。180 日を超えたものは捨てる（要るものは作り直す）。PDF でない・作れないなら 404。同時に作るのは 2 つまで。

## 開発

```sh
PINO_DEV=1 cargo run -p pino-works-server
```

開発モードでは Tailscale を使わず、リクエストごとにユーザーを指定する。

- ヘッダー `X-Dev-User: alice@example`
- クエリ `?dev_user=alice@example`（ブラウザの WebSocket はヘッダーを付けられないため）
- どちらもなければ `dev@local`

初めて見るユーザーは自動で作られる。

```sh
curl -H 'X-Dev-User: alice@example' http://127.0.0.1:8100/disnans/api/me
```

CORS は `/api` について、アプリの Tauri の画面（`tauri://localhost`・`http://tauri.localhost`。開発モード時は `http://localhost:5173` も）のみを許可している。許可外の `Origin` を持つ要求は、CORS・WebSocket・`/dav` を含め `403` で拒否する。

テスト:

```sh
cargo test -p disnans-server
```

## 本番（Tailscale）

動かし方はホストの [README](../../README.md)。

- サーバーは接続元のアドレスを tailscaled の LocalAPI（`/localapi/v0/whois`）に問い合わせ、
  Tailscale のユーザー（`LoginName`）でアカウントを特定する。初めてのユーザーは自動で作られる
  （表示名の初期値は Tailscale の表示名）

注意:

- LocalAPI のソケットに接続できるユーザーで動かすこと（whois は読み取りのみの操作なので、
  通常は一般ユーザーでも使える。`401` / `500` になるときはソケットのパスと権限を確認する）
- `PINO_DEV=1` は絶対に付けないこと（誰でも任意のユーザーになれてしまう）
- Tailscale の IP 以外（`0.0.0.0` など）で待ち受けないこと。whois で特定できない接続は `401` になるが、
  インターネットに公開する想定はない
- バックアップは `<データ>/disnans` を丸ごと取り、`external` では共有フォルダも取ります（サーバーを止めて取るのが確実です）

## 障害の切り分け（ログ・診断）

記録されるもの（全リクエストのアクセス記録はしない）:

- HTTP: 5xx（`サーバーエラーを返しました`、WARN）、5 秒を超えたもの（`遅いリクエストです`、WARN）、
  クライアントが応答を待たずに切ったもの（本文の送信の途中を含む。INFO）。
  メソッド・パス（クエリは出さない）・ステータス・所要ミリ秒・利用者（ログイン名）を出す。
  401 / 403 / 404 は通常の運用なので記録しない。`Origin` と `Host` の検査による 403 は、ホスト側が警告として記録する。
- WebSocket: 接続（`WebSocket 接続`）と切断（`WebSocket 切断: …`）。切断の理由は次のどれか。
  - クライアントが閉じた（コードと理由。通常の 1000 / 1001 は INFO、それ以外は WARN）
  - 閉じる合図なしに途切れた（アプリが落ちた・回線が切れた。INFO）
  - 応答がないので切った（最後に受け取ってからの秒数。WARN）
  - 受信エラー・送信エラー（WARN）
  - サーバー都合（送信が詰まって外した、または終了・再起動。WARN）
  切断の行には、継続秒数と接続元の種類（`tailscale` / `ローカル` / `その他`）を添える。
  IP アドレスそのものは出さない。`ローカル` には Tailscale Serve 経由の接続も含む。
- 起動の記録はホストが出す（`3pino Works Server started`、`listening on …`）。

記録しないもの: トークン・Authorization・クエリ文字列（`dev_user` を含む）。

### 本番での確認

1. 死活と経路: 障害のときは、Tailscale 経由で `GET /disnans/api/health` を叩く（認証は不要）。
   - 応答がない → 経路（Tailscale・ネットワーク）か、サーバーが止まっている
   - `ok: false` / `503` → DB の問題
   - 応答が返る → サーバーは生きている。クライアント側（アプリの接続）を見る
2. ログ: 障害の時間帯を指定して、警告と切断を抜き出す（systemd user の例）。

   ```sh
   journalctl --user -u pino-works-server --since "2026-10-26 18:00" --until "2026-10-26 19:00" | grep -E "WARN|切断"
   ```

   - `応答がないので切断しました` が多い → 接続の死（回線・省電力）
   - `クライアントの接続が閉じる合図なしに途切れました` → アプリ側が落ちた・回線が切れた
   - `サーバーエラーを返しました` / `遅いリクエストです` → サーバー側の問題（行の path と ms を見る）
   - `サーバー都合で切断しました` → 送信が詰まった（相手の回線が遅い）、または再起動

## 共有フォルダ（WebDAV）

`/dav/` で、全員が同じ共有フォルダを WebDAV として使う（エクスプローラーやファイルマネージャーからネットワークドライブとしてつなぐ）。規則（メソッド・名前の検査・`attachments/`・書き込みの方式・CORS）は [共有フォルダの API](https://github.com/3pino/disnans/blob/master/docs/api/shared-folder.md)。

応答の中のパス（`href`）は `/dav/…` になる。そのため、外からは `/dav` で見えるようにする（Tailscale Serve で `/dav` を、統合の `/disnans/dav` か、古い待ち受けの `/dav` につなぐ）。統合の `/disnans/dav` を直に開いても、一覧のリンクが合わない。ここには運用（認証・Tailscale Serve・OS 側の制限）のみを書く。

- 認証は `/api` と同じ（whois）。Tailscale Serve 経由では接続元がループバックになるため、その場合のみ `Tailscale-User-Login` / `-Name` / `-Profile-Pic` を使う。RFC 2047 の Q 符号化も復号する。外部からの同名ヘッダーは無視する。サーバーのホスト上のプロセスは信頼する前提。タグ付きノードのように利用者の情報が無い場合の接続は保証しない。
- Serve の例: `tailscale serve --bg --https=8445 --set-path /dav http://127.0.0.1:8100/disnans/dav`（`PINO_LOCAL_BIND=127.0.0.1:8100` が要る）。移行の間は、古い待ち受け（`PINO_LEGACY_DISNANS_BIND` に `127.0.0.1:8080`）で、今までの `http://127.0.0.1:8080/dav` もそのまま使える。TLS は Serve で終端する。ポートは既存のサービスと衝突しないものを選ぶ。
  - Windows: `\\<ホストのTailscale名>@SSL@8445\dav`
  - Linux: `davs://<ホストのTailscale名>:8445/dav`
  - Windows WebClient には OS 側の転送サイズ制限などがあり、大きなファイルやプレビューの動作はファイラーに依存する。CLI の `disnans files` も使える。Basic 認証を新設したり、レジストリを自動変更したりはしない。

## 添付の別名の移行

- 適用済みの migration は変更しない。`0015_attachment_names.sql` で `alias_key`・`library`・`deleted_at` と一意インデックスを追加する。
- `0016_first_posted.sql` で `first_posted_at`（初回の投稿の時刻）を追加する。起動時の移行（`links::plan_backfill`）で、投稿済みの添付を本文の埋め込みにし、時刻を入れる（冪等。変更がある起動の前に `data/backup/` に残す）。
- 既存の別名は起動時に Rust で割り当てる。Unicode の `to_lowercase()` を比較キーに使うため、SQL の `lower()` のみでは処理しない。
- `alias_key IS NULL` の行を 1 トランザクションで処理する。投稿の古い順（同時刻は ID 順）、その後に投稿前の行を処理し、同名には ` (2)` 以降を付ける。再起動しても付け直さない。失敗したら起動を止める。
- 禁止文字 `[` `]` `|` を含む既存名の補正も、必要なときのみ実行する。DB の移行・名前の補正前に `data/backup/pre-migrate-*.db` を残す。
- 未投稿アップロードの別名も予約される。`library = 0` の未投稿分は 24 時間で片付けるが、共有フォルダから直接作った `library = 1` は対象外。

## バックアップ

`<データ>/disnans/backup/` に、DB と共有フォルダ・添付の実体などを組で残す（既定で有効。`DISNANS_BACKUP=0` で止める）。

- 組の名前は時刻（UTC、`YYYYMMDD-HHMMSS-mmm`）: `disnans-<時刻>.db`（DB を VACUUM INTO で複製）、`shared-<時刻>/`（共有フォルダ）、`files-<時刻>/`（添付の実体）、`avatars-<時刻>/`、`plugins-<時刻>/`、`trash-<時刻>/`（ゴミ箱の項目）。
- 各フォルダはハードリンクで写す（失敗した場合はコピーする）。ファイルの中身は書き換えないので、上書き・削除をしてもバックアップの中身は古いまま残る。
- 取る時: ホストの自動更新で入れ替える直前、と、前回から 24 時間たったとき（起動の数分後から 10 分ごとに確認）。
- 残す数: 20 組。古い組の DB とフォルダは消す。
- 含まないもの: 一時ファイル（`.disnans-tmp-*`）。アバターとプラグインも含む（どちらも書き換えず、一時ファイルから差し替える）。
- 注意: 外から（エディタなどで）直接ファイルの中身を書き換えると、バックアップも変わる。Disnans の経路で書けば安全。

`DISNANS_SHARED_MODE=external` では、`backup/generations/<時刻>/` の `data/` と `share/` に全体をコピーします。残すのは7世代です。空きが必要な量の2倍より少ないときは作りません。

## 自動更新

ホスト（pino-works-server）が行う。詳しくはホストの [README](../../README.md)。Disnans に関わるのは次の 2 つ。

- 入れ替える直前に、上のバックアップを取る（`DISNANS_BACKUP=0` なら取らない）。
- 入れ替えたら、WebSocket の接続を閉じる。**通話は再起動で一瞬切れる**。通話中でも入れ替える（ユーザーの決定）。再起動は数秒程度。

## 構成

| ファイル | 内容 |
|---|---|
| `src/lib.rs` | アプリの組み立て（ホストとテストから使う） |
| `src/webdav/` / `src/trash.rs` | WebDAV の共有フォルダと、ゴミ箱 |
| `src/backup.rs` | 内蔵のバックアップ |
| `src/config.rs` | 設定（ホストから受け取るものと、`DISNANS_*`） |
| `src/auth.rs` | 認証ミドルウェア（LocalAPI の whois は `crates/kit`） |
| `src/routes/` | REST のハンドラー |
| `src/ws.rs` / `src/hub.rs` | WebSocket と、接続への配信 |
| `src/chat.rs` | メッセージ・リアクションの操作 |
| `src/notify.rs` | 通知（`Notifier` で送り方を抽象化。WebSocket と pinohub の push） |
| `src/files.rs` / `src/image_proc.rs` | ファイルの保存、画像の WebP 変換、未投稿ファイルの掃除 |
| `src/pdf_thumb.rs` | PDF の 1 ページ目のサムネイル（`pdftoppm`。置き場の名前・古い版の掃除） |
| `src/plugins.rs` | プラグインの配布・更新・削除（manifest の検証、ファイルの入れ替え、アナウンス） |
| `src/sessions.rs` | プラグインのセッションとカード、一時的なイベントの中継、プラグインからの通知 |
| `src/store/` | DB の読み書き |
| `migrations/` | SQLite のスキーマ（起動時に自動で適用） |
