# 3pino Works Server

最終更新: v0.3.24

3pino Works のアプリのサーバーを、1 つにまとめたもの（axum + SQLite）。Tailscale の中のみで動かす。

| アプリ | パス | 中身 |
| --- | --- | --- |
| [disnans](https://github.com/3pino/disnans) | `/disnans/…`（`/disnans/api/…`・`/disnans/dav/…`） | [crates/disnans](crates/disnans/README.md) |
| [offsave](https://github.com/3pino/offsave) | `/offsave/…`（`/offsave/api/…`） | [crates/offsave](crates/offsave/README.md) |
| [pinohub](https://github.com/3pino/pinohub) | `/pinohub/…`（`/pinohub/api/…`） | [crates/pinohub](crates/pinohub/README.md)（通知の配達、クリップボード・ファイルの共有、診断ログの受け取り、ジャンプのインデックス）、[crates/sync](crates/sync/README.md)（Pinohub Sync） |

- 今は、アプリごとに DB・データ・ユーザーが別々。ユーザーの共通化は未実装。
- サーバー全体の死活: `GET /api/health`（認証なし。版と、各アプリの DB の応答）。
- ログインは Tailscale のアカウントで自動（接続元の IP を tailscaled の whois に問い合わせる）。

## Pinohub Share

サーバー機の共有フォルダ。`smb://<ホスト>/pinohub-share/`（Windows は `\\<ホスト>\pinohub-share`）で開く。

- ユーザー名とパスワードは、どちらも `pinohub`。
- Tailscale と LAN（`192.168.x.x`・`172.16`〜`31.x.x`）から接続できる。445 番を許可した相手を含め、接続できる人は誰でも `public/` を読み書き・削除できる。
- サーバー機の他の Samba の共有も同じ 445 番で届くので、それぞれに `valid users` とパスワードを設定する。

| フォルダ | 中身 | SMB |
| --- | --- | --- |
| `public/` | 利用者のファイル | 読み書き |
| `disnans-attachments/` | Disnans の添付 | 読み取りのみ |
| `.trash/` | ゴミ箱 | 見えない |
| `.pino-data/` | アプリのデータ（`PINO_DATA_DIR`） | 見えない |
| `.disnans-sync/` | Pinohub Sync の版と競合の内容 | 見えない |

- 直下には、フォルダもファイルも作れない。
- Disnans の「ファイル」は、`public/` の中身と添付（`attachments`）を表示する。
- `public/` で削除したファイルは、Pinohub Share のゴミ箱に入る。戻すときは、Disnans の「ファイル」のゴミ箱を開く。

設定は [crates/disnans/README.md](crates/disnans/README.md) と [CONTRIBUTING.md](CONTRIBUTING.md#smb-で公開する)。

## Pinohub Sync

`public/` の中のフォルダを、デバイスと同じ内容に保ちます。SMB で変えたファイルもデバイスに反映します。「アプリの設定」は、利用者ごとに分けて `PINO_DATA_DIR` に保ちます。既定は無効です。

- Pinohub Share（`DISNANS_SHARED_DIR`）を設定した環境で、`PINOHUB_SYNC=1` を付けると有効になります。
- 以前の版と削除したファイルは、Pinohub Sync の履歴に残ります。
- デバイスから同期で削除したファイルは、ゴミ箱に入りません。
- 共有の空きが 20 GB 未満のときは、新しい内容を受け取りません。
- 無効にするには、`PINOHUB_SYNC` を削除して再起動します。`public/` のファイルは残ります。

詳しくは [crates/sync/README.md](crates/sync/README.md)。

## 動かす（管理者）

必要なもの: Tailscale。PDF のサムネイルを作るなら poppler-utils（`pdftoppm`。詳しくは [crates/disnans/README.md](crates/disnans/README.md)）。本番は [scripts/deploy.sh](scripts/deploy.sh) で、リリースのバイナリを systemd のユーザーサービスとして入れる。

1. サーバー機で Tailscale を動かし、参加者にノード共有する（これが招待になる）
   - アクセスルールで接続先を制限している場合は、共有した人に `8100`（アプリ。`PINO_BIND` のポート）と `445`（Pinohub Share）を許可する
2. Tailscale の IP で待ち受けて起動する

   ```sh
   PINO_BIND=<Tailscale の IP>:8100 PINO_DATA_DIR=/var/lib/pino-works ./pino-works-server
   ```

注意:

- tailscaled の LocalAPI のソケットに接続できるユーザーで動かす（`401` / `500` になるときは、ソケットのパスと権限を確認する）。
- Tailscale の IP 以外（`0.0.0.0` など）で待ち受けない。インターネットに公開する想定はない。
- `PINO_DEV=1` は本番で絶対に付けない（誰でも任意のユーザーになれる）。
- バックアップは `PINO_DATA_DIR` を丸ごと取ればよい（SQLite は WAL モード。止めてから取るのが確実）。Disnans と Offsave は、自分のバックアップも持つ。
- `PINO_DATA_DIR` を共有の中に置く場所は、`<共有>/.pino-data` のみ。所有者のみ読める権限にする。

## デバイスの版の確認

サーバーの PC で実行すると、デバイスごとの持ち主、OS とアプリの版、最後に接続した日時を表示します。版は、各デバイスの Pinohub が送ったものです。`--json` で JSON を出力します。

```sh
./pino-works-server devices
```

## 環境変数

| 変数 | 既定値 | 内容 |
| --- | --- | --- |
| `PINO_BIND` | `127.0.0.1:8100` | 統合の待ち受け（`/pinohub/…`・`/disnans/…`・`/offsave/…`・`/api/health`）。本番では Tailscale の IP |
| `PINO_LOCAL_BIND` | なし | ループバックの待ち受け（例 `127.0.0.1:8100`。中身は `PINO_BIND` と同じ）。Tailscale Serve 用。ループバック以外は起動時に拒否 |
| `PINO_DATA_DIR` | `./data` | データの置き場所。アプリごとに `pinohub/`・`disnans/`・`offsave/` を作る |
| `PINO_DEV` | なし | `1` で開発モード（whois を使わない。`X-Dev-User` か `?dev_user=` でユーザーを決める） |
| `PINO_ORIGIN_CHECK` | `enforce` | `Origin` と `Host` の検査。`enforce` は `403` で拒否し警告を記録。`log` は拒否せず警告のみ記録し、CORS も要求の `Origin` を返す。不正な値は警告を出して `enforce` で動く |
| `PINO_TAILSCALE_SOCKET` | `/var/run/tailscale/tailscaled.sock`（なければ snap 版の `/var/snap/tailscale/common/socket/tailscaled.sock`） | tailscaled の LocalAPI のソケット |
| `PINO_AUTO_UPDATE` | なし | `1` で自動更新（下記。Linux x86_64 のみ） |
| `PINOHUB_SYNC` | なし | `1` で [Pinohub Sync](#pinohub-sync) を有効にします |
| `PINO_LEGACY_DISNANS_BIND` | なし | 旧 disnans-server と同じ形（根に `/api/…`・`/dav/…`）で Disnans を出す待ち受け。`,` 区切りで複数 |
| `PINO_LEGACY_OFFSAVE_BIND` | なし | 同じく、旧 offsave-server の形で Offsave を出す待ち受け |
| `RUST_LOG` | `info,pino_works_server=debug,disnans_server=debug,offsave_server=debug,pinohub_server=debug,sync_server=debug` | ログの出し方（`tracing-subscriber` の書式） |

アプリごとの設定（`DISNANS_IMAGE_MAX_EDGE`・`OFFSAVE_DEFAULT_TZ` など）は、各アプリの README。

古い待ち受け（`PINO_LEGACY_*`）は、アプリが新しい URL に移るまでの間のもの。閉じる手順は [docs/migration.md](docs/migration.md)。

## 自動更新

`PINO_AUTO_UPDATE=1` のときのみ動く（既定は無効。開発やテストでは動かない）。

- 起動の 1 分後と、その後 10 分ごとに、このリポジトリの最新リリース（GitHub API。トークン不要。6 回/時）を見る。取得先は固定で、環境変数では変えられない。
- 自分の版より新しい正式版（プレリリース・ビルド情報付きは除く）のときのみ進む。下げない。
- 資産 `pino-works-server_linux-x64` と `.sha256` を取る。sha256 が合わなければ入れない。
- 実行ファイルの隣の一時ファイルに書き、`--version` が `pino-works-server <版>` と答えるか確認する。
- Disnans（`DISNANS_BACKUP=0` のときを除く）・Offsave・Pinohub・Pinohub Sync のバックアップを取ってから、今のバイナリを `pino-works-server.prev` に残し、`rename` で置き換える。
- 置き換えたら、WebSocket の接続を閉じ、HTTP の接続を穏やかに止め（5 秒まで待つ）、**終了コード 75** で終わる。
- **前提**: systemd のユニットが `Restart=on-failure`（`scripts/deploy.sh` の書き方）。`SuccessExitStatus=75` や `RestartPreventExitStatus=75` を入れない。
- 失敗は警告のログのみで、次の周期に再試行する。同じ版で 3 回失敗したら、その版は再起動まで諦める。
- 元に戻すときは、下の「前の版に戻す」の手順に従う。
- 置き換えの前のバックアップは、各アプリのデータの `backup/` に残る（Pinohub は `pinohub/backup/pinohub-<時刻>.db`。DB のみで、5 世代）。Pinohub のバックアップは、診断ログの受け取りを追加した版より後の更新から取る。

### 前の版に戻す

1. 自動更新を止める（止めないと、10 分以内に最新の版に置き換わる）。`systemctl --user edit pino-works-server` で次を書く。

   ```ini
   [Service]
   Environment=PINO_AUTO_UPDATE=0
   ```

2. `systemctl --user stop pino-works-server` で停止する。

   停止したら、Disnans の添付の名前変更などが、途中で残っていないことを確認する。次の結果が `0` 以外の間は、前の版に戻さない（戻すと添付の中身が失われることがある）。`systemctl --user start pino-works-server` で今の版を起動すると、サーバーが続きを行う（失敗する場合は、1 分ごとに再試行し、理由をログに残す）。

   ```sh
   sqlite3 "<PINO_DATA_DIR>/disnans/disnans.db" 'SELECT count(*) FROM attachment_change;'
   ```

   `sqlite3` コマンドが無い場合は、代わりに次を実行する。

   ```sh
   python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); print(c.execute("SELECT count(*) FROM attachment_change").fetchone()[0])' "<PINO_DATA_DIR>/disnans/disnans.db"
   ```

3. **v0.3.14 以前へ戻す場合のみ**: Pinohub の DB から、診断ログの表を追加した移行の記録を削除する。削除しないと、サーバー全体（Disnans・Offsave を含む）が起動しない。`reports` の表と `reports/` は、残しても古い版に影響しない（古い版の実行中は、30 日を過ぎたレポートも削除されない）。

   ```sh
   sqlite3 "<PINO_DATA_DIR>/pinohub/pinohub.db" 'DELETE FROM _sqlx_migrations WHERE version >= 2;'
   ```

   `sqlite3` コマンドが無い場合は、代わりに次を実行する。

   ```sh
   python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM _sqlx_migrations WHERE version >= 2"); c.commit()' "<PINO_DATA_DIR>/pinohub/pinohub.db"
   ```

4. **送信の重複の判定を追加した版（Disnans の DB の移行 22）より前へ戻す場合のみ**: Disnans の DB から、移行 22 の記録を削除する。削除しないと、サーバー全体が起動しない。`sent_messages` と `sent_uploads` の表は、残す。古い版に影響せず、次の更新でそのまま使う。

   ```sh
   sqlite3 "<PINO_DATA_DIR>/disnans/disnans.db" 'DELETE FROM _sqlx_migrations WHERE version = 22;'
   ```

   `sqlite3` コマンドが無い場合は、代わりに次を実行する。

   ```sh
   python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM _sqlx_migrations WHERE version = 22"); c.commit()' "<PINO_DATA_DIR>/disnans/disnans.db"
   ```

5. `pino-works-server.prev` を元の名前に戻して、`systemctl --user start pino-works-server` で起動する。

v0.3.18 以前へ戻すと、Pinohub Sync の対象外の条件の行は何にも当たらず、前の版のアプリは条件で対象外にした分も送受信する（戻す前に、条件の行があるフォルダを確認する）。

Pinohub Sync がファイルの権限の r・w を記録する版（Pinohub Sync の DB の移行 0005）より前へ戻す場合、追加の手順は要らない。移行は列の追加のみで、前の版は移行の記録を無視して起動する。戻している間は r・w が伝わらない（実行の権限は伝わる）。戻している間に変わったファイルは r・w の記録が無くなり、更新し直した後は、各デバイスの権限がそのまま残る。

診断ログの受け取りを追加した版より後の版から、その版以降へ戻すときは、手順 3 は要らない。Pinohub は、自分より新しい版の移行の記録を無視して起動する（Disnans と Offsave は無視しないので、これらの DB の移行が増えた版から戻すには、手順 4 のように記録の削除が要る）。自動更新を再開するときは、手順 1 の設定を削除して、サービスを再起動する。

## 障害の切り分け

```sh
curl http://<Tailscale の IP>:8100/api/health
journalctl --user -u pino-works-server --since "2026-12-10 18:00" | grep -E "WARN|ERROR"
```

- 応答がない → 経路（Tailscale）か、サーバーが止まっている
- アプリは使えるが、Pinohub Share が開けない → アクセスルールに 445 番が無い
- `ok: false` / `503` → `apps` の `false` のアプリの DB の問題
- `403` が出る → ログで `origin/host check` を検索する。`reason`・`method`・`path`・`origin`・`host` を記録し、同じ `reason` と値の組は 1 分に 1 回まで出る
  - 許可する `Host` の形: IP アドレス、1 語の名前（`localhost` や短いホスト名）、`*.ts.net`
  - 開発中のアプリ（`tauri dev`）を本番のサーバーにつなぐと `403` になる。開発時は `PINO_DEV=1` のサーバーを使う
  - 一時的に拒否を止めて記録のみにするには、`systemctl --user edit pino-works-server` に次を書いて再起動する

    ```ini
    [Service]
    Environment=PINO_ORIGIN_CHECK=log
    ```

    確認が終わったら、この設定を削除して再起動する
- アプリごとの詳しい見方は、各アプリの README

開発・リリースは [CONTRIBUTING.md](CONTRIBUTING.md)。

## ライセンス

MIT
